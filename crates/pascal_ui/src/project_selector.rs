//! The choice of the project, its build mode and its target.

use std::{path::PathBuf, sync::Arc};

use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity,
    Window,
};
use language::Buffer;
use pascal_language_server::{
    features::projects::{ProjectsReport, ReportedKind},
    project::target::Target,
    server::capabilities::{PROJECTS, SELECT_PROJECT},
};
use picker::{Picker, PickerDelegate};
use project::Project;
use serde_json::json;
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace, notifications::NotifyTaskExt as _};

use crate::commands::{ServerDocument, indicator};

/// Lets the user choose among the projects which the server has found for the document.
pub(crate) fn toggle(
    workspace: &mut Workspace,
    buffer: Entity<Buffer>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let request = ServerDocument::require(&project, &buffer, cx).map(|document| {
        let argument = json!({ "uri": document.uri });
        document.execute::<ProjectsReport>(PROJECTS, argument, cx)
    });
    let task = cx.spawn_in(window, async move |workspace, cx| {
        let report = request?.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            let workspace_handle = workspace.weak_handle();
            workspace.toggle_modal(window, cx, |window, cx| {
                ProjectSelector::new(workspace_handle, project, buffer, report, window, cx)
            });
        })
    });
    task.detach_and_notify_err(workspace.weak_handle(), window, cx);
}

pub(crate) struct ProjectSelector {
    pub(crate) picker: Entity<Picker<ProjectSelectorDelegate>>,
}

impl ProjectSelector {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        report: ProjectsReport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let choices: Arc<[Choice]> = choices(&report).into();
        let selected_index = choices
            .iter()
            .position(|choice| choice.is_active)
            .unwrap_or(0);
        let delegate = ProjectSelectorDelegate {
            selector: cx.entity().downgrade(),
            workspace,
            project,
            buffer,
            candidates: Arc::new(
                choices
                    .iter()
                    .enumerate()
                    .map(|(index, choice)| {
                        StringMatchCandidate::new(
                            index,
                            &format!("{}{}", choice.label, choice.description),
                        )
                    })
                    .collect(),
            ),
            matches: unfiltered(choices.len()),
            choices,
            selected_index,
        };
        Self {
            picker: cx.new(|cx| Picker::uniform_list(delegate, window, cx)),
        }
    }
}

impl Render for ProjectSelector {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("PascalProjectSelector")
            .child(self.picker.clone())
    }
}

impl Focusable for ProjectSelector {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ProjectSelector {}
impl ModalView for ProjectSelector {}

/// One line: a project with one of its build modes and, for Delphi, one of its platforms.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Choice {
    pub label: SharedString,
    pub description: SharedString,
    pub is_active: bool,
    /// `None` for the project that suits each file.
    pub project_file: Option<PathBuf>,
    pub build_mode: Option<String>,
    pub target: Option<String>,
}

pub(crate) fn choices(report: &ProjectsReport) -> Vec<Choice> {
    let selected = report.active.as_ref().filter(|active| !active.automatic);
    let mut choices = vec![Choice {
        label: "Automatic".into(),
        description: match &report.active {
            Some(active) if active.automatic => {
                format!("  The project each file belongs to, here {}", active.name).into()
            }
            _ => "  The project each file belongs to".into(),
        },
        is_active: selected.is_none(),
        project_file: None,
        build_mode: None,
        target: None,
    }];
    for candidate in &report.candidates {
        let optional = |names: &[String]| -> Vec<Option<String>> {
            if names.is_empty() {
                vec![None]
            } else {
                names.iter().cloned().map(Some).collect()
            }
        };
        let is_selected =
            selected.is_some_and(|selected| selected.project_file == candidate.project_file);
        for build_mode in optional(&candidate.build_modes) {
            for platform in optional(&candidate.platforms) {
                let names = [
                    Some(candidate.name.as_str()),
                    build_mode.as_deref(),
                    platform.as_deref(),
                ];
                let label = names.into_iter().flatten().collect::<Vec<_>>().join(" · ");
                let kind = match candidate.kind {
                    ReportedKind::Package => "  Package  ",
                    ReportedKind::None => "  Not readable  ",
                    _ => "  ",
                };
                choices.push(Choice {
                    label: label.into(),
                    description: format!("{kind}{}", candidate.relative_path).into(),
                    is_active: is_selected
                        && selected.is_some_and(|selected| {
                            build_mode
                                .as_ref()
                                .is_none_or(|name| *name == selected.build_mode)
                                && platform.as_ref().is_none_or(|platform| {
                                    Target::parse(platform)
                                        .is_some_and(|target| target.to_string() == selected.target)
                                })
                        }),
                    project_file: Some(candidate.project_file.clone()),
                    build_mode: build_mode.clone(),
                    target: platform,
                });
            }
        }
    }
    choices
}

pub(crate) struct ProjectSelectorDelegate {
    selector: WeakEntity<ProjectSelector>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    pub(crate) choices: Arc<[Choice]>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    pub(crate) matches: Vec<StringMatch>,
    selected_index: usize,
}

fn unfiltered(count: usize) -> Vec<StringMatch> {
    (0..count)
        .map(|candidate_id| StringMatch {
            candidate_id,
            score: 0.0,
            positions: Vec::new(),
            string: Default::default(),
        })
        .collect()
}

impl PickerDelegate for ProjectSelectorDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "pascal project selector"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Select a Pascal project and build mode…".into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if query.is_empty() {
            // The selection remains on the active project when the selector opens.
            self.matches = unfiltered(self.choices.len());
            return Task::ready(());
        }
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = match_strings(
                candidates,
                &query,
                false,
                true,
                100,
                Default::default(),
                executor,
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let choice = self
            .matches
            .get(self.selected_index)
            .and_then(|string_match| self.choices.get(string_match.candidate_id));
        if let Some(choice) = choice {
            let request =
                ServerDocument::require(&self.project, &self.buffer, cx).map(|document| {
                    let argument = json!({
                        "uri": document.uri,
                        "projectFile": choice.project_file,
                        "buildMode": choice.build_mode,
                        "target": choice.target,
                    });
                    document.execute::<ProjectsReport>(SELECT_PROJECT, argument, cx)
                });
            let buffer = self.buffer.clone();
            let workspace = self.workspace.clone();
            let task = cx.spawn(async move |_, cx| {
                let report = request?.await?;
                workspace.update(cx, |workspace, cx| {
                    if let Some(indicator) = indicator(workspace, cx) {
                        indicator.update(cx, |indicator, cx| {
                            indicator.show_report(&buffer, &report, cx);
                        });
                    }
                })
            });
            task.detach_and_notify_err(self.workspace.clone(), window, cx);
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selector
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        index: usize,
        is_selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let string_match = self.matches.get(index)?;
        let choice = self.choices.get(string_match.candidate_id)?;
        let (label_positions, mut description_positions) =
            string_match
                .positions
                .iter()
                .copied()
                .partition::<Vec<_>, _>(|position| *position < choice.label.len());
        for position in &mut description_positions {
            *position -= choice.label.len();
        }
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(is_selected)
                .child(
                    h_flex()
                        .child(HighlightedLabel::new(choice.label.clone(), label_positions))
                        .child(
                            HighlightedLabel::new(
                                choice.description.clone(),
                                description_positions,
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .when(choice.is_active, |item| {
                    item.end_slot(Icon::new(IconName::Check).color(Color::Muted))
                }),
        )
    }
}
