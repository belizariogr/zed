use gpui::App;
use pascal_language_server::project::settings::ServerSettings;
use project::lsp_store::language_server_settings_for;
use serde_json::Value;
use settings::{RegisterSetting, Settings, SettingsContent, SettingsLocation, WorktreeId};
use util::{ResultExt as _, merge_json_value_into, rel_path::RelPath};

use crate::SERVER_NAME;

/// The section `pascal` of the settings.
#[derive(Clone, Debug, PartialEq, RegisterSetting)]
pub struct PascalSettings {
    pub server: ServerSettings,
}

impl Settings for PascalSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let server = serde_json::to_value(&content.project.pascal)
            .log_err()
            .map(|content| ServerSettings::from_json(&content).0)
            .unwrap_or_default();
        Self { server }
    }
}

/// The settings of a worktree as the language server gets them: the section `pascal`, together with
/// what `lsp.pascal-language-server.settings` overrides.
pub fn server_settings_json(
    worktree_id: Option<WorktreeId>,
    cx: &App,
) -> serde_json::Result<Value> {
    // Every project has settings of its own, but not every file belongs to a project.
    let location = worktree_id.map(|worktree_id| SettingsLocation {
        worktree_id,
        path: RelPath::empty(),
    });
    let mut settings = serde_json::to_value(&PascalSettings::get(location, cx).server)?;
    let overrides = location
        .and_then(|location| language_server_settings_for(location, &SERVER_NAME, cx))
        .and_then(|settings| settings.settings.clone());
    if let Some(overrides) = overrides {
        merge_json_value_into(without_section(overrides), &mut settings);
    }
    Ok(settings)
}

pub fn server_settings(worktree_id: Option<WorktreeId>, cx: &App) -> ServerSettings {
    server_settings_json(worktree_id, cx)
        .log_err()
        .map(|settings| ServerSettings::from_json(&settings).0)
        .unwrap_or_default()
}

/// Other editors expect the section in the settings of a server, so `{"pascal": {...}}` is accepted
/// besides `{...}`.
fn without_section(mut settings: Value) -> Value {
    match settings.get_mut("pascal") {
        Some(section) => section.take(),
        None => settings,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::BorrowAppContext as _;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use util::rel_path::rel_path;

    use super::*;

    #[gpui::test]
    fn test_default_settings_are_documented(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        assert_eq!(server_settings(None, cx), ServerSettings::default());

        let documented = cx
            .global::<SettingsStore>()
            .raw_default_settings()
            .project
            .pascal
            .clone();
        fn keys(value: Value) -> Vec<String> {
            let mut keys: Vec<String> = value
                .as_object()
                .into_iter()
                .flatten()
                .flat_map(|(key, value)| {
                    let nested = keys(value.clone())
                        .into_iter()
                        .map(move |nested| format!("{key}.{nested}"));
                    [key.clone()].into_iter().chain(nested)
                })
                .collect();
            keys.sort();
            keys
        }
        assert_eq!(
            keys(serde_json::to_value(documented).unwrap()),
            keys(serde_json::to_value(ServerSettings::default()).unwrap()),
        );
    }

    #[gpui::test]
    fn test_projects_override_settings(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        let worktree_id = WorktreeId::from_usize(1);
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    &json!({
                        "pascal": {
                            "lazarus_directory": "~/lazarus",
                            "build_mode": "Debug",
                            "defines": ["USER"],
                        }
                    })
                    .to_string(),
                    cx,
                )
                .unwrap();
            store
                .set_local_settings(
                    worktree_id,
                    LocalSettingsPath::InWorktree(Arc::from(rel_path(""))),
                    LocalSettingsKind::Settings,
                    Some(
                        &json!({
                            "pascal": { "build_mode": "Release", "defines": ["PROJECT"] },
                            "lsp": {
                                "pascal-language-server": {
                                    "settings": {
                                        "pascal": { "max_diagnostics": 5, "from_the_future": true }
                                    }
                                }
                            }
                        })
                        .to_string(),
                    ),
                    cx,
                )
                .unwrap();
        });

        let settings = server_settings(None, cx);
        assert_eq!(settings.build_mode.as_deref(), Some("Debug"));
        assert_eq!(settings.max_diagnostics, 200);
        let settings = server_settings(Some(worktree_id), cx);
        assert_eq!(settings.lazarus_directory.as_deref(), Some("~/lazarus"));
        assert_eq!(settings.build_mode.as_deref(), Some("Release"));
        assert_eq!(settings.defines, ["PROJECT"]);
        assert_eq!(settings.max_diagnostics, 5);
        let json = server_settings_json(Some(worktree_id), cx).unwrap();
        assert_eq!(json["from_the_future"], json!(true));
    }
}
