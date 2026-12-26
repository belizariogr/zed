//! Pascal in the editor and in the remote server: the language, its settings, the language server
//! and tasks. The language server itself is in the crate `pascal_language_server`.

mod debugger;
mod grammar;
#[cfg(test)]
mod grammar_tests;
mod language_server;
mod settings;
mod tasks;

use std::sync::Arc;

use ::settings::{SemanticTokenRules, SettingsStore};
use futures::FutureExt as _;
use gpui::{App, UpdateGlobal as _};
use language::{LanguageRegistry, LoadedLanguage};
use util::ResultExt as _;

pub use debugger::*;
pub use grammar::*;
pub use language_server::*;
pub use settings::*;
pub use tasks::*;

pub fn init(languages: Arc<LanguageRegistry>, cx: &mut App) {
    #[cfg(feature = "load-grammars")]
    languages.register_native_grammars(native_grammars());

    let Some(config) = load_config().log_err() else {
        return;
    };
    if let Some(rules) = load_semantic_token_rules().log_err() {
        SettingsStore::update_global(cx, |store, _| {
            store.set_language_semantic_token_rules(config.name.0.clone(), rules);
        });
    }
    languages.register_lsp_adapter(config.name.clone(), Arc::new(PascalLspAdapter));
    let context_provider = Arc::new(PascalContextProvider::default());
    languages.register_language(
        config.name.clone(),
        config.grammar.clone(),
        config.matcher.clone(),
        config.hidden,
        None,
        Arc::new(move || {
            let config = config.clone();
            let context_provider = context_provider.clone();
            async move {
                Ok(LoadedLanguage {
                    config,
                    queries: load_queries(),
                    context_provider: Some(context_provider),
                    toolchain_provider: None,
                    manifest_name: None,
                })
            }
            .boxed()
        }),
    );
}

fn load_semantic_token_rules() -> anyhow::Result<SemanticTokenRules> {
    SemanticTokenRules::parse(include_str!(
        "../languages/pascal/semantic_token_rules.json"
    ))
}

#[cfg(test)]
mod tests {
    use ::settings::{FormatOnSave, Settings as _};
    use fs::FakeFs;
    use futures::StreamExt as _;
    use gpui::TestAppContext;
    use language::{LanguageName, language_settings::AllLanguageSettings};
    use lsp::notification::DidChangeConfiguration;
    use pretty_assertions::assert_eq;
    use project::Project;
    use serde_json::json;
    use util::path;

    use super::*;

    #[gpui::test]
    async fn test_language_server_follows_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work"),
            json!({
                "unit1.pas": "unit Unit1;\n",
                ".zed": { "settings.json": r#"{ "pascal": { "build_mode": "Release" } }"# },
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/work").as_ref()], cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        cx.update(|cx| init(languages.clone(), cx));
        let (options_sender, mut options) = futures::channel::mpsc::unbounded();
        let mut servers = languages.register_fake_lsp_server(
            SERVER_NAME,
            Default::default(),
            Some(Box::new(move |server| {
                let options_sender = options_sender.clone();
                server.set_request_handler::<lsp::request::Initialize, _, _>(move |params, _| {
                    options_sender
                        .unbounded_send(params.initialization_options)
                        .unwrap();
                    async move { Ok(lsp::InitializeResult::default()) }
                });
            })),
        );

        let (buffer, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/work/unit1.pas"), cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        buffer.read_with(cx, |buffer, _| {
            let language = buffer.language().unwrap();
            assert_eq!(language.name(), LanguageName::new_static(LANGUAGE_NAME));
            assert!(language.context_provider().is_some());
        });

        let mut server = servers.next().await.unwrap();
        let options = options.next().await.flatten().unwrap();
        assert_eq!(options["build_mode"], "Release");
        let settings = server
            .receive_notification::<DidChangeConfiguration>()
            .await
            .settings;
        assert_eq!(settings["pascal"]["build_mode"], "Release");
        assert_eq!(settings["pascal"]["target"], json!(null));

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.project.pascal.get_or_insert_default().target = Some("win64".to_owned());
            });
        });
        let settings = server
            .receive_notification::<DidChangeConfiguration>()
            .await
            .settings;
        assert_eq!(settings["pascal"]["build_mode"], "Release");
        assert_eq!(settings["pascal"]["target"], "win64");
    }

    #[gpui::test]
    fn test_default_language_settings(cx: &mut App) {
        // The settings for tests leave out the languages.
        let settings_store = SettingsStore::new(cx, &::settings::default_settings());
        cx.set_global(settings_store);
        let settings = AllLanguageSettings::get_global(cx).language(
            None,
            Some(&LanguageName::new_static(LANGUAGE_NAME)),
            cx,
        );
        assert_eq!(settings.tab_size.get(), 2);
        assert!(settings.semantic_tokens.enabled());
        assert_eq!(settings.format_on_save, FormatOnSave::Off);
    }

    #[test]
    fn test_semantic_token_rules_match_the_server() {
        let legend = pascal_language_server::features::semantic_tokens::legend();
        let rules = load_semantic_token_rules().unwrap().rules;
        for rule in &rules {
            assert!(
                rule.token_type.as_ref().is_none_or(|token_type| {
                    legend
                        .token_types
                        .iter()
                        .any(|known| known.as_str() == token_type)
                }),
                "the server has no such type: {rule:?}"
            );
            for modifier in &rule.token_modifiers {
                assert!(
                    legend
                        .token_modifiers
                        .iter()
                        .any(|known| known.as_str() == modifier),
                    "the server has no such modifier: {rule:?}"
                );
            }
        }

        // The first matching rule decides.
        let style = |token_type: &str, modifiers: &[&str]| {
            rules
                .iter()
                .find(|rule| {
                    rule.token_type
                        .as_deref()
                        .is_none_or(|expected| expected == token_type)
                        && rule
                            .token_modifiers
                            .iter()
                            .all(|modifier| modifiers.contains(&modifier.as_str()))
                        && !rule.style.is_empty()
                })
                .and_then(|rule| rule.style.first())
                .map(String::as_str)
        };
        assert_eq!(style("macro", &[]), Some("preproc"));
        assert_eq!(style("inactiveCode", &["inactive"]), Some("ignored"));
        assert_eq!(style("usedUnit", &[]), Some("keyword.control"));
        assert_eq!(
            style("exitRoutine", &["defaultLibrary"]),
            Some("keyword.control")
        );
        assert_eq!(style("haltRoutine", &["defaultLibrary"]), Some("error"));
    }
}
