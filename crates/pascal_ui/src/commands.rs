//! The commands of the language server: how they are sent, and what is done with their answers.

use std::{ops::Range, path::Path, sync::Arc};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use editor::{Editor, SelectionEffects, hover_links::HoverLink, scroll::Autoscroll};
use gpui::{App, AppContext as _, AsyncWindowContext, Context, Entity, Task, Window};
use language::{
    Bias, Buffer, LineEnding, PointUtf16, ToPointUtf16 as _, Unclipped, point_to_lsp,
    range_from_lsp,
};
use lsp::{LanguageServerId, Uri};
use pascal::SERVER_NAME;
use pascal_language_server::{
    features::projects::ProjectsReport,
    server::capabilities::{COMPLETE_CODE, RELOAD, TOGGLE_DECLARATION},
};
use project::{
    LspStore, Project, ProjectTransaction, lsp_command::file_path_to_lsp_url,
    lsp_store::LanguageServerStatus,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use util::{ResultExt as _, paths::PathStyle};
use workspace::{
    Toast, Workspace,
    notifications::{NotificationId, NotifyTaskExt as _},
};

use crate::{active_pascal_buffer, project_indicator::ActiveProjectIndicator};

/// A document and the language server that knows it.
pub(crate) struct ServerDocument {
    lsp_store: Entity<LspStore>,
    pub server_id: LanguageServerId,
    pub uri: Uri,
}

impl ServerDocument {
    /// `None` when no language server is running for the document.
    pub fn find(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Result<Option<Self>> {
        let project = project.read(cx);
        let buffer = buffer.read(cx);
        let file = buffer.file().context("The document is not a file.")?;
        let worktree_id = file.worktree_id(cx);
        // The server gets to know a document some time after it was opened, but it can already tell
        // the project.
        let is_running = |(server_id, status): (LanguageServerId, &LanguageServerStatus)| {
            (status.name == SERVER_NAME && status.worktree == Some(worktree_id))
                .then_some(server_id)
        };
        let server_id = project
            .language_server_id_for_name(buffer, &SERVER_NAME, cx)
            .or_else(|| project.language_server_statuses(cx).find_map(is_running));
        let Some(server_id) = server_id else {
            return Ok(None);
        };
        let worktree = project
            .worktree_for_id(worktree_id, cx)
            .context("The document does not belong to the project.")?;
        let path = worktree.read(cx).absolutize(file.path());
        Ok(Some(Self {
            lsp_store: project.lsp_store(),
            server_id,
            uri: uri_of_path(&path, project.path_style(cx))?,
        }))
    }

    pub fn require(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Result<ServerDocument> {
        Self::find(project, buffer, cx)?.context("The language server for Pascal is not running.")
    }

    pub fn execute<T: DeserializeOwned + Send + 'static>(
        &self,
        command: &'static str,
        argument: Value,
        cx: &mut App,
    ) -> Task<Result<T>> {
        let response = self.lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.execute_lsp_command(self.server_id, command.to_owned(), vec![argument], cx)
        });
        cx.background_spawn(async move {
            let response = response.await?.unwrap_or_default();
            T::deserialize(response)
                .with_context(|| format!("The answer to {command} has an unknown format."))
        })
    }
}

/// Like `file_path_to_lsp_url`, which only knows the paths of this system. The project may be on
/// another one.
fn uri_of_path(path: &Path, path_style: PathStyle) -> Result<Uri> {
    if path_style == PathStyle::local() {
        return file_path_to_lsp_url(path);
    }
    let path = path.to_string_lossy();
    let mut url = url::Url::parse("file:///")?;
    url.path_segments_mut()
        .map_err(|()| anyhow!("file URLs have segments"))?
        .clear()
        .extend(
            path.split(path_style.separators_ch())
                .filter(|segment| !segment.is_empty()),
        );
    Ok(url.as_str().parse()?)
}

/// Sends a command about the cursor. There is no request for documents in other languages.
fn execute_at_cursor<T: DeserializeOwned + Send + 'static>(
    editor: &Editor,
    command: &'static str,
    cx: &mut Context<Editor>,
) -> Result<Option<AtCursor<T>>> {
    let Some(buffer) = active_pascal_buffer(editor, cx) else {
        return Ok(None);
    };
    let project = editor
        .project()
        .cloned()
        .context("The document does not belong to a project.")?;
    let document = ServerDocument::require(&project, &buffer, cx)?;
    let server_id = document.server_id;
    let uri = document.uri.clone();

    let head = editor.selections.newest_anchor().head();
    let (_, head) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(head, cx)
        .context("The cursor is not in a document.")?;
    let snapshot = buffer.read(cx).snapshot();
    let position = head.to_point_utf16(&snapshot);
    let version = snapshot.version().clone();
    let argument = json!({ "uri": uri, "position": point_to_lsp(position) });

    // Requests about positions wait until the host has the latest edits, but commands do not.
    let synchronized = (!project.read(cx).is_local()).then(|| {
        project.update(cx, |project, cx| {
            project.document_highlights(&buffer, position, cx)
        })
    });
    let answer = cx.spawn(async move |_, cx| {
        if let Some(synchronized) = synchronized {
            synchronized.await.log_err();
        }
        cx.update(|cx| document.execute(command, argument, cx))
            .await
    });
    Ok(Some(AtCursor {
        project,
        buffer,
        version,
        uri,
        server_id,
        answer,
    }))
}

struct AtCursor<T> {
    project: Entity<Project>,
    buffer: Entity<Buffer>,
    /// The positions in the answer refer to this version.
    version: clock::Global,
    uri: Uri,
    server_id: LanguageServerId,
    answer: Task<Result<T>>,
}

pub(crate) fn toggle_declaration(
    editor: &mut Editor,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let request = execute_at_cursor::<Option<lsp::Location>>(editor, TOGGLE_DECLARATION, cx);
    let workspace = editor.workspace();
    let task = cx.spawn_in(window, async move |editor, cx| {
        let Some(request) = request? else {
            return Ok(());
        };
        let Some(location) = request.answer.await? else {
            show_hint(
                workspace,
                "There is no other declaration or body for the cursor position.",
                cx,
            );
            return Ok(());
        };
        let link = HoverLink::LspLocation(location, request.server_id);
        editor
            .update_in(cx, |editor, window, cx| {
                editor.navigate_to_hover_links(None, vec![link], None, false, window, cx)
            })?
            .await?;
        anyhow::Ok(())
    });
    editor.detach_and_notify_err(task, window, cx);
}

/// The answer to `pascal.completeCode`.
#[derive(Deserialize)]
struct CodeCompletion {
    edit: lsp::WorkspaceEdit,
    /// In the document of the cursor, after the edit.
    selection: Option<lsp::Range>,
}

pub(crate) fn complete_code(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    if editor.read_only(cx) {
        return;
    }
    let request = execute_at_cursor::<Option<CodeCompletion>>(editor, COMPLETE_CODE, cx);
    let workspace = editor.workspace();
    let task = cx.spawn_in(window, async move |editor, cx| {
        let Some(request) = request? else {
            return Ok(());
        };
        let AtCursor {
            project,
            buffer,
            version,
            uri,
            server_id,
            answer,
        } = request;
        let Some(completion) = answer.await? else {
            show_hint(workspace, "There is nothing to complete at the cursor.", cx);
            return Ok(());
        };

        let mut other_documents = Vec::new();
        let mut edits = Vec::new();
        for (edited_uri, text_edits) in text_edits(completion.edit)? {
            if edited_uri == uri {
                edits = text_edits;
            } else {
                let buffer = project
                    .update(cx, |project, cx| {
                        project.open_local_buffer_via_lsp(edited_uri, server_id, cx)
                    })
                    .await?;
                other_documents.push((buffer, text_edits));
            }
        }

        let mut transaction = ProjectTransaction::default();
        editor.update_in(cx, |editor, window, cx| {
            if buffer.read(cx).version() != version {
                bail!("The document has changed in the meantime.");
            }
            for (buffer, edits) in other_documents {
                buffer.update(cx, |buffer, cx| {
                    buffer.finalize_last_transaction();
                    buffer.start_transaction();
                    apply_edits(buffer, edits, cx);
                    if buffer.end_transaction(cx).is_some()
                        && let Some(edited) = buffer.finalize_last_transaction()
                    {
                        transaction.0.insert(cx.entity(), edited.clone());
                    }
                });
            }
            editor.transact(window, cx, |editor, window, cx| {
                buffer.update(cx, |buffer, cx| apply_edits(buffer, edits, cx));
                if let Some(selection) = completion.selection {
                    select(editor, &buffer, selection, window, cx);
                }
            });
            Ok(())
        })??;

        // Nobody would notice and save changes in documents which are not open.
        if !transaction.0.is_empty()
            && let Some(workspace) = workspace
        {
            Editor::open_project_transaction(
                &editor,
                workspace.downgrade(),
                transaction,
                "Complete Code".to_owned(),
                cx,
            )
            .await?;
        }
        anyhow::Ok(())
    });
    editor.detach_and_notify_err(task, window, cx);
}

fn text_edits(edit: lsp::WorkspaceEdit) -> Result<Vec<(Uri, Vec<lsp::TextEdit>)>> {
    let mut result: Vec<(Uri, Vec<lsp::TextEdit>)> = Vec::new();
    let documents = match edit.document_changes {
        None => {
            result.extend(edit.changes.unwrap_or_default());
            return Ok(result);
        }
        Some(lsp::DocumentChanges::Edits(documents)) => documents,
        Some(lsp::DocumentChanges::Operations(operations)) => operations
            .into_iter()
            .map(|operation| match operation {
                lsp::DocumentChangeOperation::Edit(document) => Ok(document),
                lsp::DocumentChangeOperation::Op(_) => {
                    Err(anyhow!("The code cannot be completed by changing files."))
                }
            })
            .collect::<Result<_>>()?,
    };
    let mut indices = HashMap::default();
    for document in documents {
        let edits = document
            .edits
            .into_iter()
            .map(|edit| match edit {
                lsp::Edit::Plain(edit) => Ok(edit),
                lsp::Edit::Annotated(edit) => Ok(edit.text_edit),
                lsp::Edit::Snippet(_) => Err(anyhow!("The code cannot be completed by a snippet.")),
            })
            .collect::<Result<Vec<_>>>()?;
        let uri = document.text_document.uri;
        let index = *indices.entry(uri.clone()).or_insert_with(|| {
            result.push((uri, Vec::new()));
            result.len() - 1
        });
        if let Some((_, collected)) = result.get_mut(index) {
            collected.extend(edits);
        }
    }
    Ok(result)
}

fn apply_edits(buffer: &mut Buffer, edits: Vec<lsp::TextEdit>, cx: &mut Context<Buffer>) {
    let mut edits: Vec<(Range<PointUtf16>, Arc<str>)> = edits
        .into_iter()
        .map(|edit| {
            let range = range_from_lsp(edit.range);
            let mut text = edit.new_text;
            LineEnding::normalize(&mut text);
            let range = buffer.clip_point_utf16(range.start, Bias::Left)
                ..buffer.clip_point_utf16(range.end, Bias::Left);
            (range, text.into())
        })
        .collect();
    // Insertions at the same position keep their order.
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    buffer.edit(edits, None, cx);
}

fn select(
    editor: &mut Editor,
    buffer: &Entity<Buffer>,
    selection: lsp::Range,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let range = {
        let multi_buffer = editor.buffer().read(cx);
        let snapshot = buffer.read(cx).snapshot();
        let anchor = |position: Unclipped<PointUtf16>| {
            let position = snapshot.clip_point_utf16(position, Bias::Left);
            let point = snapshot.point_utf16_to_point(position);
            multi_buffer.buffer_point_to_anchor(buffer, point, cx)
        };
        let range = range_from_lsp(selection);
        anchor(range.start).zip(anchor(range.end))
    };
    if let Some((start, end)) = range {
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::fit()).nav_history(true),
            window,
            cx,
            |selections| selections.select_anchor_ranges([start..end]),
        );
    }
}

pub(crate) fn reload_toolchain(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    let Some(((workspace, project), buffer)) = editor
        .workspace()
        .zip(editor.project().cloned())
        .zip(active_pascal_buffer(editor, cx))
    else {
        return;
    };
    let document = match ServerDocument::find(&project, &buffer, cx) {
        Ok(Some(document)) => document,
        Ok(None) => {
            // It is either disabled or has crashed.
            project.update(cx, |project, cx| {
                project.restart_language_servers_for_buffers(vec![buffer], Default::default(), cx);
            });
            return;
        }
        Err(error) => {
            editor.detach_and_notify_err(Task::ready(Err::<(), _>(error)), window, cx);
            return;
        }
    };
    let report = document.execute::<ProjectsReport>(RELOAD, json!({}), cx);
    let workspace = workspace.downgrade();
    let task = cx.spawn_in(window, {
        let workspace = workspace.clone();
        async move |_, cx| {
            let report = report.await?;
            workspace.update(cx, |workspace, cx| {
                workspace.show_toast(
                    Toast::new(
                        NotificationId::unique::<ToolchainReloaded>(),
                        describe_toolchain(&report).unwrap_or_else(|| {
                            "Neither Lazarus nor Free Pascal nor Delphi was found.".to_owned()
                        }),
                    )
                    .autohide(),
                    cx,
                );
                if let Some(indicator) = indicator(workspace, cx) {
                    indicator.update(cx, |indicator, cx| indicator.invalidate(cx));
                }
            })
        }
    });
    task.detach_and_notify_err(workspace, window, cx);
}

pub(crate) fn indicator(workspace: &Workspace, cx: &App) -> Option<Entity<ActiveProjectIndicator>> {
    workspace
        .status_bar()
        .read(cx)
        .item_of_type::<ActiveProjectIndicator>()
}

/// What was found, one line per tool.
/// `None` when nothing is installed.
pub(crate) fn describe_toolchain(report: &ProjectsReport) -> Option<String> {
    let toolchain = &report.toolchain;
    let mut lines = Vec::new();
    let mut describe = |name: &str, version: Option<&str>, path: Option<&Path>| {
        if let Some(path) = path {
            let version = version.unwrap_or_default();
            let separator = if version.is_empty() { "" } else { " " };
            lines.push(format!("{name}{separator}{version}: {}", path.display()));
        }
    };
    describe(
        "Lazarus",
        toolchain.lazarus_version.as_deref(),
        toolchain.lazarus_directory.as_deref(),
    );
    describe(
        "Free Pascal",
        toolchain.fpc_version.as_deref(),
        toolchain
            .compiler
            .as_deref()
            .or(toolchain.fpc_source_directory.as_deref()),
    );
    describe("Delphi", None, toolchain.delphi_directory.as_deref());
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub(crate) struct CommandHint;
pub(crate) struct ToolchainReloaded;

fn show_hint(
    workspace: Option<Entity<Workspace>>,
    message: &'static str,
    cx: &mut AsyncWindowContext,
) {
    if let Some(workspace) = workspace {
        workspace.update(cx, |workspace, cx| {
            workspace.show_toast(
                Toast::new(NotificationId::unique::<CommandHint>(), message).autohide(),
                cx,
            );
        });
    }
}
