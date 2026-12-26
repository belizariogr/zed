//! Choosing the directory of Lazarus. The language server decides which directories are accepted, and
//! tells what is wrong with others.

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use fs::Fs;
use gpui::{App, AsyncApp, Context, Entity, PathPromptOptions, ReadGlobal as _, Window};
use project::{DirectoryLister, Project};
use settings::{SettingsContent, SettingsStore, update_settings_file};
use workspace::{
    OpenPathPromptMode, Workspace,
    notifications::{NotifyResultExt as _, NotifyTaskExt as _},
};

fn prompt_options() -> PathPromptOptions {
    PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Select Lazarus Directory".into()),
    }
}

fn set_lazarus_directory(content: &mut SettingsContent, directory: PathBuf) {
    content
        .project
        .pascal
        .get_or_insert_default()
        .lazarus_directory = Some(directory.to_string_lossy().into_owned());
}

/// Chooses the directory on the system with the project, and saves it in the settings of that system.
pub(crate) fn select(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().clone();
    let fs = workspace.app_state().fs.clone();
    let is_remote = project.read(cx).is_via_remote_server();
    let lister = if is_remote {
        DirectoryLister::Project(project.clone())
    } else {
        DirectoryLister::Local(project.clone(), fs.clone())
    };
    let answer = workspace.prompt_for_open_path(
        prompt_options(),
        lister,
        OpenPathPromptMode::SelectPath,
        window,
        cx,
    );
    let task = cx.spawn(async move |_, cx| {
        let Ok(Some(answer)) = answer.await else {
            return Ok(());
        };
        let Some(directory) = answer.paths.into_iter().next() else {
            return Ok(());
        };
        if is_remote {
            save_on_host(&project, directory, cx).await?;
        } else {
            cx.update(|cx| save_for_user(fs, directory, cx));
        }
        anyhow::Ok(())
    });
    task.detach_and_notify_err(workspace.weak_handle(), window, cx);
}

/// For windows without a workspace, like the one of the settings.
pub(crate) fn select_for_user(cx: &mut App) {
    let answer = cx.prompt_for_paths(prompt_options());
    let fs = <dyn Fs>::global(cx);
    cx.spawn(async move |cx| {
        let Ok(answer) = answer.await else {
            return;
        };
        cx.update(|cx| {
            if let Some(directory) = answer
                .notify_app_err(cx)
                .flatten()
                .and_then(|directories| directories.into_iter().next())
            {
                save_for_user(fs, directory, cx);
            }
        });
    })
    .detach();
}

fn save_for_user(fs: Arc<dyn Fs>, directory: PathBuf, cx: &App) {
    update_settings_file(fs, cx, move |content, _| {
        set_lazarus_directory(content, directory);
    });
}

/// The settings of the user are used on all hosts, but the directory only exists on this one.
async fn save_on_host(
    project: &Entity<Project>,
    directory: PathBuf,
    cx: &mut AsyncApp,
) -> Result<()> {
    let buffer = project
        .update(cx, |project, cx| project.open_server_settings(cx))
        .await
        .context("The settings of the host cannot be opened.")?;
    let text = buffer.read_with(cx, |buffer, _| buffer.text());
    let text = cx.update(|cx| {
        SettingsStore::global(cx).new_text_for_update(text, |content| {
            set_lazarus_directory(content, directory);
        })
    })?;
    buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
    project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
        .context("The settings of the host cannot be saved.")
}
