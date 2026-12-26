//! What the server offers, and what the client understands.

use lsp_types::{
    CallHierarchyServerCapability, ClientCapabilities, CodeActionOptions,
    CodeActionProviderCapability, CodeLensOptions, CompletionOptions,
    CompletionOptionsCompletionItem, DeclarationCapability, DocumentLinkOptions,
    DocumentOnTypeFormattingOptions, ExecuteCommandOptions, FoldingRangeProviderCapability,
    HoverProviderCapability, ImplementationProviderCapability, InlayHintOptions,
    InlayHintServerCapabilities, OneOf, RenameOptions, SelectionRangeProviderCapability,
    SemanticTokensFullOptions, SemanticTokensOptions, ServerCapabilities, SignatureHelpOptions,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
    TypeDefinitionProviderCapability, WorkDoneProgressOptions, WorkspaceFoldersServerCapabilities,
    WorkspaceServerCapabilities,
};
use serde_json::{Value, json};

use crate::features::{code_actions, completion, on_type, semantic_tokens};

pub const TOGGLE_DECLARATION: &str = "pascal.toggleDeclaration";
pub const COMPLETE_CODE: &str = "pascal.completeCode";
pub const PROJECTS: &str = "pascal.projects";
pub const SELECT_PROJECT: &str = "pascal.selectProject";
pub const RELOAD: &str = "pascal.reload";

pub const COMMANDS: &[&str] = &[
    TOGGLE_DECLARATION,
    COMPLETE_CODE,
    PROJECTS,
    SELECT_PROJECT,
    RELOAD,
];

/// The part of the client's capabilities that makes a difference for the server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientSupport {
    pub snippets: bool,
    pub declaration_links: bool,
    pub definition_links: bool,
    pub type_definition_links: bool,
    pub implementation_links: bool,
    pub hierarchical_symbols: bool,
    pub line_folding_only: bool,
    pub configuration: bool,
    pub work_done_progress: bool,
    pub registers_watchers: bool,
    pub semantic_tokens_refresh: bool,
    pub inlay_hint_refresh: bool,
    pub code_lens_refresh: bool,
}

impl ClientSupport {
    pub fn new(client: &ClientCapabilities) -> Self {
        let documents = client.text_document.as_ref();
        let workspace = client.workspace.as_ref();
        let has_links = |goto: Option<&lsp_types::GotoCapability>| {
            goto.and_then(|goto| goto.link_support).unwrap_or_default()
        };
        Self {
            snippets: documents
                .and_then(|documents| documents.completion.as_ref())
                .and_then(|completion| completion.completion_item.as_ref())
                .and_then(|item| item.snippet_support)
                .unwrap_or_default(),
            declaration_links: has_links(
                documents.and_then(|documents| documents.declaration.as_ref()),
            ),
            definition_links: has_links(
                documents.and_then(|documents| documents.definition.as_ref()),
            ),
            type_definition_links: has_links(
                documents.and_then(|documents| documents.type_definition.as_ref()),
            ),
            implementation_links: has_links(
                documents.and_then(|documents| documents.implementation.as_ref()),
            ),
            hierarchical_symbols: documents
                .and_then(|documents| documents.document_symbol.as_ref())
                .and_then(|symbols| symbols.hierarchical_document_symbol_support)
                .unwrap_or_default(),
            line_folding_only: documents
                .and_then(|documents| documents.folding_range.as_ref())
                .and_then(|folding| folding.line_folding_only)
                .unwrap_or_default(),
            configuration: workspace
                .and_then(|workspace| workspace.configuration)
                .unwrap_or_default(),
            work_done_progress: client
                .window
                .as_ref()
                .and_then(|window| window.work_done_progress)
                .unwrap_or_default(),
            registers_watchers: workspace
                .and_then(|workspace| workspace.did_change_watched_files.as_ref())
                .and_then(|watched_files| watched_files.dynamic_registration)
                .unwrap_or_default(),
            semantic_tokens_refresh: workspace
                .and_then(|workspace| workspace.semantic_tokens.as_ref())
                .and_then(|semantic_tokens| semantic_tokens.refresh_support)
                .unwrap_or_default(),
            inlay_hint_refresh: workspace
                .and_then(|workspace| workspace.inlay_hint.as_ref())
                .and_then(|inlay_hint| inlay_hint.refresh_support)
                .unwrap_or_default(),
            code_lens_refresh: workspace
                .and_then(|workspace| workspace.code_lens.as_ref())
                .and_then(|code_lens| code_lens.refresh_support)
                .unwrap_or_default(),
        }
    }
}

pub fn initialize_result() -> serde_json::Result<Value> {
    let mut capabilities = serde_json::to_value(server_capabilities())?;
    // Not known to the types of this version of the protocol.
    if let Some(capabilities) = capabilities.as_object_mut() {
        capabilities.insert("typeHierarchyProvider".to_owned(), Value::Bool(true));
    }
    Ok(json!({
        "capabilities": capabilities,
        "serverInfo": {
            "name": "pascal-language-server",
            "version": env!("CARGO_PKG_VERSION"),
        },
    }))
}

/// Diagnostics are pushed, so `diagnosticProvider` is missing on purpose: clients which know both
/// ways would show everything twice.
fn server_capabilities() -> ServerCapabilities {
    let strings = |values: &[&str]| -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    };
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                ..TextDocumentSyncOptions::default()
            },
        )),
        selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(strings(completion::TRIGGER_CHARACTERS)),
            completion_item: Some(CompletionOptionsCompletionItem {
                label_details_support: Some(true),
            }),
            ..CompletionOptions::default()
        }),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(strings(&["(", "["])),
            retrigger_characters: Some(strings(&[","])),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
        implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(code_actions::KINDS.to_vec()),
            resolve_provider: Some(true),
            ..CodeActionOptions::default()
        })),
        code_lens_provider: Some(CodeLensOptions {
            resolve_provider: Some(true),
        }),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        document_on_type_formatting_provider: on_type::TRIGGER_CHARACTERS.split_first().map(
            |(first, more)| DocumentOnTypeFormattingOptions {
                first_trigger_character: (*first).to_owned(),
                more_trigger_character: Some(strings(more)),
            },
        ),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        })),
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: None,
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: strings(COMMANDS),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            file_operations: None,
        }),
        call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
        semantic_tokens_provider: Some(
            SemanticTokensOptions {
                legend: semantic_tokens::legend(),
                range: Some(true),
                full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
                ..SemanticTokensOptions::default()
            }
            .into(),
        ),
        inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
            InlayHintOptions {
                resolve_provider: Some(true),
                ..InlayHintOptions::default()
            },
        ))),
        ..ServerCapabilities::default()
    }
}
