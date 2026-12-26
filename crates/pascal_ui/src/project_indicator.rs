//! The active project and build mode in the status bar.

use std::time::Duration;

use collections::HashMap;
use editor::Editor;
use gpui::{
    App, Context, Entity, EntityId, IntoElement, Render, Subscription, Task, WeakEntity, Window,
};
use language::{Buffer, BufferEvent};
use lsp::LanguageServerId;
use pascal::SERVER_NAME;
use pascal_language_server::{
    features::projects::{ProjectsReport, ReportedKind},
    server::capabilities::PROJECTS,
};
use project::{LspStore, LspStoreEvent, Project, ProjectPath};
use proto::update_language_server::Variant;
use serde_json::json;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{HideStatusItem, StatusItemView, Workspace, item::ItemHandle};

use crate::{
    SelectLazarusDirectory, SelectProject,
    commands::{ServerDocument, describe_toolchain},
    is_pascal, lazarus_directory, project_selector,
};

/// How long a document has to be active until the server is asked, so that switching through tabs
/// costs nothing.
const ACTIVATION_DELAY: Duration = Duration::from_millis(100);
/// The server tells about changes several times in a row, for example while many files are saved.
const INVALIDATION_DELAY: Duration = Duration::from_millis(500);

pub struct ActiveProjectIndicator {
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    active_buffer: Option<ActiveBuffer>,
    indication: Option<Indication>,
    /// What the server has told since projects have changed, by document.
    known_indications: HashMap<EntityId, Option<Indication>>,
    request: Task<()>,
    _subscription: Subscription,
}

struct ActiveBuffer {
    buffer: Entity<Buffer>,
    path: Option<ProjectPath>,
    _subscription: Subscription,
}

/// Everything that is rendered, so that rendering does no work.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Indication {
    pub label: SharedString,
    pub details: SharedString,
    pub is_lazarus_missing: bool,
    pub has_problems: bool,
}

impl Indication {
    /// `None` when there is nothing to tell and nothing to choose.
    pub fn new(report: &ProjectsReport) -> Option<Self> {
        let toolchain = &report.toolchain;
        let is_delphi = match &report.active {
            Some(active) => active.kind == ReportedKind::Delphi,
            None => toolchain.delphi_directory.is_some(),
        };
        let is_lazarus_missing = !is_delphi
            && toolchain.lazarus_directory.is_none()
            && toolchain.compiler.is_none()
            && toolchain.fpc_source_directory.is_none();

        let label = if is_lazarus_missing {
            "Lazarus not found".to_owned()
        } else if let Some(active) = &report.active {
            if active.build_mode.is_empty() {
                active.name.clone()
            } else {
                format!("{} · {}", active.name, active.build_mode)
            }
        } else if report.candidates.is_empty() {
            return None;
        } else {
            "No Pascal project".to_owned()
        };

        let mut details = Vec::new();
        if let Some(active) = &report.active {
            details.push(active.project_file.display().to_string());
            details.push(format!("Target: {}", active.target));
        }
        if !is_lazarus_missing {
            details.push(describe_toolchain(report));
        }
        details.extend(
            report
                .problems
                .iter()
                .map(|problem| problem.message.clone()),
        );
        Some(Self {
            label: label.into(),
            details: details.join("\n").into(),
            is_lazarus_missing,
            has_problems: !report.problems.is_empty(),
        })
    }
}

impl ActiveProjectIndicator {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project();
        let lsp_store = project.read(cx).lsp_store();
        Self {
            workspace: workspace.weak_handle(),
            project: project.downgrade(),
            active_buffer: None,
            indication: None,
            known_indications: HashMap::default(),
            request: Task::ready(()),
            _subscription: cx.subscribe(&lsp_store, Self::on_lsp_store_event),
        }
    }

    fn on_lsp_store_event(
        &mut self,
        lsp_store: Entity<LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        let is_pascal_server = |id: &LanguageServerId| {
            lsp_store
                .read(cx)
                .language_server_statuses()
                .any(|(server_id, status)| server_id == *id && status.name == SERVER_NAME)
        };
        let has_changed = match event {
            LspStoreEvent::LanguageServerAdded(_, name, _) => *name == SERVER_NAME,
            // The server has loaded the projects, at the start or because settings have changed.
            LspStoreEvent::LanguageServerUpdate {
                language_server_id,
                message: Variant::WorkEnd(_),
                ..
            } => is_pascal_server(language_server_id),
            // This is how the server tells that files or the selection of the project have changed.
            LspStoreEvent::RefreshSemanticTokens { server_id } => is_pascal_server(server_id),
            _ => false,
        };
        if has_changed {
            self.invalidate(cx);
        }
    }

    fn on_buffer_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            BufferEvent::LanguageChanged(_) => {}
            // This also happens whenever the file is saved.
            BufferEvent::FileHandleChanged => {
                let path = project_path(&buffer, cx);
                let Some(active) = &mut self.active_buffer else {
                    return;
                };
                if active.path == path {
                    return;
                }
                active.path = path;
            }
            _ => return,
        }
        self.known_indications.remove(&buffer.entity_id());
        self.update(ACTIVATION_DELAY, cx);
    }

    /// Asks the server again, since projects or the toolchain may have changed.
    pub(crate) fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.known_indications.clear();
        self.update(INVALIDATION_DELAY, cx);
    }

    /// Shows an answer of the server that another command has got.
    pub(crate) fn show_report(
        &mut self,
        buffer: &Entity<Buffer>,
        report: &ProjectsReport,
        cx: &mut Context<Self>,
    ) {
        self.known_indications.clear();
        self.known_indications
            .insert(buffer.entity_id(), Indication::new(report));
        self.update(INVALIDATION_DELAY, cx);
    }

    fn show(&mut self, indication: Option<Indication>, cx: &mut Context<Self>) {
        if self.indication != indication {
            self.indication = indication;
            cx.notify();
        }
    }

    fn update(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.request = Task::ready(());
        let active_buffer = self.active_buffer.as_ref().map(|active| &active.buffer);
        let Some(buffer) = active_buffer.filter(|buffer| is_pascal(buffer, cx)) else {
            self.show(None, cx);
            return;
        };
        if let Some(indication) = self.known_indications.get(&buffer.entity_id()) {
            self.show(indication.clone(), cx);
            return;
        }
        let buffer = buffer.clone();
        self.request = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let request = this.update(cx, |this, cx| {
                let project = this.project.upgrade()?;
                let document = ServerDocument::find(&project, &buffer, cx).log_err()??;
                let argument = json!({ "uri": document.uri });
                Some(document.execute::<ProjectsReport>(PROJECTS, argument, cx))
            });
            // Without a server there will be an event when it has started.
            let Ok(Some(request)) = request else {
                return;
            };
            let Some(report) = request.await.log_err() else {
                return;
            };
            this.update(cx, |this, cx| {
                let indication = Indication::new(&report);
                this.known_indications
                    .insert(buffer.entity_id(), indication.clone());
                this.show(indication, cx);
            })
            .ok();
        });
    }

    fn click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_lazarus_missing = self
            .indication
            .as_ref()
            .is_some_and(|indication| indication.is_lazarus_missing);
        let buffer = self
            .active_buffer
            .as_ref()
            .map(|active| active.buffer.clone());
        self.workspace
            .update(cx, |workspace, cx| {
                if is_lazarus_missing {
                    lazarus_directory::select(workspace, window, cx);
                } else if let Some(buffer) = buffer {
                    project_selector::toggle(workspace, buffer, window, cx);
                }
            })
            .log_err();
    }

    #[cfg(test)]
    pub(crate) fn indication(&self) -> Option<&Indication> {
        self.indication.as_ref()
    }
}

fn project_path(buffer: &Entity<Buffer>, cx: &App) -> Option<ProjectPath> {
    ProjectPath::from_file(buffer.read(cx).file()?.as_ref(), cx).into()
}

impl Render for ActiveProjectIndicator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(indication) = &self.indication else {
            return div().hidden();
        };
        let is_lazarus_missing = indication.is_lazarus_missing;
        let details = indication.details.clone();
        div().child(
            Button::new("pascal-project", indication.label.clone())
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .aria_label(format!("Pascal Project: {}", indication.label))
                .when(indication.has_problems, |button| {
                    button.start_icon(
                        Icon::new(IconName::Warning)
                            .size(IconSize::XSmall)
                            .color(Color::Warning),
                    )
                })
                .on_click(cx.listener(|this, _, window, cx| this.click(window, cx)))
                .tooltip(move |_, cx| {
                    if is_lazarus_missing {
                        Tooltip::with_meta(
                            "Select Lazarus Directory",
                            Some(&SelectLazarusDirectory),
                            details.clone(),
                            cx,
                        )
                    } else {
                        Tooltip::with_meta(
                            "Select Pascal Project",
                            Some(&SelectProject),
                            details.clone(),
                            cx,
                        )
                    }
                }),
        )
    }
}

impl StatusItemView for ActiveProjectIndicator {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let buffer = active_pane_item
            .and_then(|item| item.downcast::<Editor>())
            .and_then(|editor| editor.read(cx).active_buffer(cx));
        let is_same = match (&self.active_buffer, &buffer) {
            (Some(active), Some(buffer)) => active.buffer == *buffer,
            (None, None) => true,
            _ => false,
        };
        if is_same {
            return;
        }
        self.active_buffer = buffer.map(|buffer| ActiveBuffer {
            path: project_path(&buffer, cx),
            _subscription: cx.subscribe(&buffer, Self::on_buffer_event),
            buffer,
        });
        self.update(ACTIVATION_DELAY, cx);
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // It is only there for documents in Pascal.
        None
    }
}
