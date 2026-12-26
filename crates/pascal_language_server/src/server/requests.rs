//! Hands the requests of the editor to the features. All of this runs on worker threads.

use std::path::PathBuf;

use lsp_types::{
    CodeActionParams, CompletionResponse, DocumentSymbol, DocumentSymbolResponse,
    GotoDefinitionResponse, Location, LocationLink, SemanticTokens, SemanticTokensDelta,
    SemanticTokensEdit, SemanticTokensFullDeltaResult, SymbolInformation,
    TextDocumentPositionParams, Uri, WorkspaceSymbolResponse,
    request::{self, Request},
};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};

use super::{
    capabilities::{self, ClientSupport},
    connection::{self, ResponseError},
    worker_pool::Priority,
};
use crate::{
    features::{
        FeatureError, FeatureResult, call_hierarchy, code_actions, code_completion, code_lenses,
        completion, document_links, folding, formatting, hover, inlay_hints, navigation, on_type,
        path_of_uri, projects, references, selection,
        semantic_tokens::{self, NUMBERS_PER_TOKEN},
        signature_help, symbols, type_hierarchy, workspace_symbols,
    },
    workspace::Workspace,
};

pub enum RequestError {
    /// By the editor, or because of an edit.
    Cancelled,
    Response(ResponseError),
}

impl From<FeatureError> for RequestError {
    fn from(error: FeatureError) -> Self {
        match error {
            FeatureError::Cancelled => Self::Cancelled,
            FeatureError::Failed(message) => {
                Self::Response(ResponseError::new(connection::REQUEST_FAILED, message))
            }
        }
    }
}

pub struct RequestContext<'a> {
    pub workspace: &'a Workspace,
    pub support: ClientSupport,
    pub semantic_tokens: &'a SemanticTokensCache,
}

/// `None` for methods the server does not know.
pub fn priority(method: &str) -> Option<Priority> {
    Some(match method {
        request::Completion::METHOD
        | request::ResolveCompletionItem::METHOD
        | request::SignatureHelpRequest::METHOD
        | request::HoverRequest::METHOD
        | request::OnTypeFormatting::METHOD
        | request::GotoDefinition::METHOD
        | request::GotoDeclaration::METHOD
        | request::GotoTypeDefinition::METHOD
        | request::PrepareRenameRequest::METHOD
        | request::ExecuteCommand::METHOD => Priority::Immediate,
        request::GotoImplementation::METHOD
        | request::References::METHOD
        | request::DocumentHighlightRequest::METHOD
        | request::Rename::METHOD
        | request::DocumentSymbolRequest::METHOD
        | request::WorkspaceSymbolRequest::METHOD
        | request::CodeActionRequest::METHOD
        | request::CodeActionResolveRequest::METHOD
        | request::CodeLensRequest::METHOD
        | request::CodeLensResolve::METHOD
        | request::FoldingRangeRequest::METHOD
        | request::SelectionRangeRequest::METHOD
        | request::Formatting::METHOD
        | request::RangeFormatting::METHOD
        | request::DocumentLinkRequest::METHOD
        | request::SemanticTokensFullRequest::METHOD
        | request::SemanticTokensFullDeltaRequest::METHOD
        | request::SemanticTokensRangeRequest::METHOD
        | request::InlayHintRequest::METHOD
        | request::InlayHintResolveRequest::METHOD
        | request::CallHierarchyPrepare::METHOD
        | request::CallHierarchyIncomingCalls::METHOD
        | request::CallHierarchyOutgoingCalls::METHOD
        | request::TypeHierarchyPrepare::METHOD
        | request::TypeHierarchySupertypes::METHOD
        | request::TypeHierarchySubtypes::METHOD => Priority::Normal,
        _ => return None,
    })
}

/// The document a request is about. Its answer is worthless once the document has changed, because
/// all positions refer to the text the editor had when it asked.
pub fn document_of_request(params: &Value) -> Option<PathBuf> {
    let uri = params
        .get("textDocument")
        .and_then(|document| document.get("uri"))
        .or_else(|| {
            params
                .get("arguments")?
                .get(0)?
                .as_object()
                .filter(|argument| argument.contains_key("position"))?
                .get("uri")
        })?;
    path_of_uri(&Uri::deserialize(uri).ok()?)
}

fn parse_parameters<T: DeserializeOwned>(params: Value) -> Result<T, RequestError> {
    T::deserialize(params).map_err(|error| {
        RequestError::Response(ResponseError::new(
            connection::INVALID_PARAMS,
            format!("invalid parameters: {error}"),
        ))
    })
}

fn to_response(result: &impl serde::Serialize) -> Result<Box<RawValue>, RequestError> {
    to_raw_value(result).map_err(|error| {
        RequestError::Response(ResponseError::new(
            connection::INTERNAL_ERROR,
            format!("failed to serialize the answer: {error}"),
        ))
    })
}

fn run<R: Request>(
    context: &RequestContext,
    params: Value,
    feature: impl FnOnce(&Workspace, R::Params) -> FeatureResult<R::Result>,
) -> Result<Box<RawValue>, RequestError> {
    let params = parse_parameters::<R::Params>(params)?;
    to_response(&feature(context.workspace, params)?)
}

pub fn handle(
    context: &RequestContext,
    method: &str,
    params: Value,
) -> Result<Box<RawValue>, RequestError> {
    let support = context.support;
    match method {
        request::Completion::METHOD => {
            run::<request::Completion>(context, params, |workspace, params| {
                let support = completion::CompletionSupport {
                    snippets: support.snippets,
                };
                completion::completion(workspace, &params, support)
                    .map(|list| Some(CompletionResponse::List(list)))
            })
        }
        request::ResolveCompletionItem::METHOD => {
            run::<request::ResolveCompletionItem>(context, params, completion::resolve_completion)
        }
        request::SignatureHelpRequest::METHOD => {
            run::<request::SignatureHelpRequest>(context, params, |workspace, params| {
                signature_help::signature_help(workspace, &params)
            })
        }
        request::HoverRequest::METHOD => {
            run::<request::HoverRequest>(context, params, |workspace, params| {
                hover::hover(workspace, &params.text_document_position_params)
            })
        }
        request::GotoDefinition::METHOD => {
            run::<request::GotoDefinition>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                navigation::definition(workspace, &position)
                    .map(|links| goto_response(links, support.definition_links))
            })
        }
        request::GotoDeclaration::METHOD => {
            run::<request::GotoDeclaration>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                navigation::declaration(workspace, &position)
                    .map(|links| goto_response(links, support.declaration_links))
            })
        }
        request::GotoTypeDefinition::METHOD => {
            run::<request::GotoTypeDefinition>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                navigation::type_definition(workspace, &position)
                    .map(|links| goto_response(links, support.type_definition_links))
            })
        }
        request::GotoImplementation::METHOD => {
            run::<request::GotoImplementation>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                navigation::implementation(workspace, &position)
                    .map(|links| goto_response(links, support.implementation_links))
            })
        }
        request::References::METHOD => {
            run::<request::References>(context, params, |workspace, params| {
                references::references(workspace, &params).map(Some)
            })
        }
        request::DocumentHighlightRequest::METHOD => {
            run::<request::DocumentHighlightRequest>(context, params, |workspace, params| {
                references::document_highlights(workspace, &params.text_document_position_params)
                    .map(Some)
            })
        }
        request::PrepareRenameRequest::METHOD => {
            run::<request::PrepareRenameRequest>(context, params, |workspace, params| {
                references::prepare_rename(workspace, &params)
            })
        }
        request::Rename::METHOD => run::<request::Rename>(context, params, |workspace, params| {
            references::rename(workspace, &params)
        }),
        request::DocumentSymbolRequest::METHOD => {
            run::<request::DocumentSymbolRequest>(context, params, |workspace, params| {
                let uri = params.text_document.uri;
                let symbols = symbols::document_symbols(workspace, &uri)?;
                Ok(Some(if support.hierarchical_symbols {
                    DocumentSymbolResponse::Nested(symbols)
                } else {
                    DocumentSymbolResponse::Flat(flat_symbols(symbols, &uri))
                }))
            })
        }
        request::WorkspaceSymbolRequest::METHOD => {
            run::<request::WorkspaceSymbolRequest>(context, params, |workspace, params| {
                workspace_symbols::workspace_symbols(workspace, &params.query)
                    .map(|symbols| Some(WorkspaceSymbolResponse::Flat(symbols)))
            })
        }
        request::CodeActionRequest::METHOD => {
            run::<request::CodeActionRequest>(context, params, |workspace, params| {
                let actions = code_actions::code_actions(workspace, &params)?;
                Ok(Some(retain_requested_actions(actions, &params)))
            })
        }
        request::CodeActionResolveRequest::METHOD => run::<request::CodeActionResolveRequest>(
            context,
            params,
            code_actions::resolve_code_action,
        ),
        request::CodeLensRequest::METHOD => {
            run::<request::CodeLensRequest>(context, params, |workspace, params| {
                code_lenses::code_lenses(workspace, &params.text_document.uri).map(Some)
            })
        }
        request::CodeLensResolve::METHOD => {
            run::<request::CodeLensResolve>(context, params, code_lenses::resolve_code_lens)
        }
        request::FoldingRangeRequest::METHOD => {
            run::<request::FoldingRangeRequest>(context, params, |workspace, params| {
                folding::folding_ranges(
                    workspace,
                    &params.text_document.uri,
                    support.line_folding_only,
                )
                .map(Some)
            })
        }
        request::SelectionRangeRequest::METHOD => {
            run::<request::SelectionRangeRequest>(context, params, |workspace, params| {
                selection::selection_ranges(workspace, &params).map(Some)
            })
        }
        request::Formatting::METHOD => {
            run::<request::Formatting>(context, params, |workspace, params| {
                formatting::format_document(workspace, &params).map(Some)
            })
        }
        request::RangeFormatting::METHOD => {
            run::<request::RangeFormatting>(context, params, |workspace, params| {
                formatting::format_range(workspace, &params).map(Some)
            })
        }
        request::OnTypeFormatting::METHOD => {
            run::<request::OnTypeFormatting>(context, params, |workspace, params| {
                on_type::on_type_formatting(workspace, &params).map(Some)
            })
        }
        request::DocumentLinkRequest::METHOD => {
            run::<request::DocumentLinkRequest>(context, params, |workspace, params| {
                document_links::document_links(workspace, &params.text_document.uri).map(Some)
            })
        }
        request::SemanticTokensFullRequest::METHOD => {
            run::<request::SemanticTokensFullRequest>(context, params, |workspace, params| {
                let uri = params.text_document.uri;
                let tokens = semantic_tokens::semantic_tokens(workspace, &uri, None)?;
                let tokens = semantic_tokens::encode(&tokens);
                Ok(Some(context.semantic_tokens.store(&uri, tokens).into()))
            })
        }
        request::SemanticTokensFullDeltaRequest::METHOD => {
            run::<request::SemanticTokensFullDeltaRequest>(context, params, |workspace, params| {
                let uri = params.text_document.uri;
                let tokens = semantic_tokens::semantic_tokens(workspace, &uri, None)?;
                let tokens = semantic_tokens::encode(&tokens);
                let previous = params.previous_result_id;
                Ok(Some(
                    context.semantic_tokens.store_delta(&uri, &previous, tokens),
                ))
            })
        }
        request::SemanticTokensRangeRequest::METHOD => {
            run::<request::SemanticTokensRangeRequest>(context, params, |workspace, params| {
                let uri = params.text_document.uri;
                let range = Some(params.range);
                let tokens = semantic_tokens::semantic_tokens(workspace, &uri, range)?;
                let tokens = SemanticTokens {
                    result_id: None,
                    data: semantic_tokens::encode(&tokens),
                };
                Ok(Some(tokens.into()))
            })
        }
        request::InlayHintRequest::METHOD => {
            run::<request::InlayHintRequest>(context, params, |workspace, params| {
                inlay_hints::inlay_hints(workspace, &params).map(Some)
            })
        }
        request::InlayHintResolveRequest::METHOD => run::<request::InlayHintResolveRequest>(
            context,
            params,
            inlay_hints::resolve_inlay_hint,
        ),
        request::CallHierarchyPrepare::METHOD => {
            run::<request::CallHierarchyPrepare>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                call_hierarchy::prepare_call_hierarchy(workspace, &position).map(none_if_empty)
            })
        }
        request::CallHierarchyIncomingCalls::METHOD => {
            run::<request::CallHierarchyIncomingCalls>(context, params, |workspace, params| {
                call_hierarchy::incoming_calls(workspace, &params.item).map(Some)
            })
        }
        request::CallHierarchyOutgoingCalls::METHOD => {
            run::<request::CallHierarchyOutgoingCalls>(context, params, |workspace, params| {
                call_hierarchy::outgoing_calls(workspace, &params.item).map(Some)
            })
        }
        request::TypeHierarchyPrepare::METHOD => {
            run::<request::TypeHierarchyPrepare>(context, params, |workspace, params| {
                let position = params.text_document_position_params;
                type_hierarchy::prepare_type_hierarchy(workspace, &position).map(none_if_empty)
            })
        }
        request::TypeHierarchySupertypes::METHOD => {
            run::<request::TypeHierarchySupertypes>(context, params, |workspace, params| {
                type_hierarchy::supertypes(workspace, &params.item).map(Some)
            })
        }
        request::TypeHierarchySubtypes::METHOD => {
            run::<request::TypeHierarchySubtypes>(context, params, |workspace, params| {
                type_hierarchy::subtypes(workspace, &params.item).map(Some)
            })
        }
        request::ExecuteCommand::METHOD => {
            let params = parse_parameters::<lsp_types::ExecuteCommandParams>(params)?;
            let argument = params.arguments.into_iter().next().unwrap_or_default();
            execute_command(context, &params.command, argument)
        }
        _ => Err(unknown_method(method)),
    }
}

fn unknown_method(method: &str) -> RequestError {
    RequestError::Response(ResponseError::new(
        connection::METHOD_NOT_FOUND,
        format!("unknown method {method}"),
    ))
}

/// The commands which only read. The others are handled by the main loop.
fn execute_command(
    context: &RequestContext,
    command: &str,
    argument: Value,
) -> Result<Box<RawValue>, RequestError> {
    let workspace = context.workspace;
    match command {
        capabilities::TOGGLE_DECLARATION => {
            let position = parse_parameters::<CommandPosition>(argument)?.into_position();
            to_response(&navigation::toggle_declaration(workspace, &position)?)
        }
        capabilities::COMPLETE_CODE => {
            let position = parse_parameters::<CommandPosition>(argument)?.into_position();
            to_response(&code_completion::complete_code(workspace, &position)?)
        }
        capabilities::PROJECTS => {
            let argument = parse_parameters::<CommandDocument>(argument)?;
            let path = argument.uri.as_ref().and_then(path_of_uri);
            to_response(&projects::projects_report(workspace, path.as_deref()))
        }
        _ => Err(RequestError::Response(ResponseError::new(
            connection::INVALID_PARAMS,
            format!("unknown command {command}"),
        ))),
    }
}

#[derive(Deserialize)]
struct CommandPosition {
    uri: Uri,
    position: lsp_types::Position,
}

impl CommandPosition {
    fn into_position(self) -> TextDocumentPositionParams {
        TextDocumentPositionParams::new(
            lsp_types::TextDocumentIdentifier::new(self.uri),
            self.position,
        )
    }
}

#[derive(Default, Deserialize)]
struct CommandDocument {
    #[serde(default)]
    uri: Option<Uri>,
}

fn none_if_empty<T>(items: Vec<T>) -> Option<Vec<T>> {
    (!items.is_empty()).then_some(items)
}

fn goto_response(links: Vec<LocationLink>, supports_links: bool) -> Option<GotoDefinitionResponse> {
    if links.is_empty() {
        return None;
    }
    Some(if supports_links {
        GotoDefinitionResponse::Link(links)
    } else {
        GotoDefinitionResponse::Array(
            links
                .into_iter()
                .map(|link| Location::new(link.target_uri, link.target_selection_range))
                .collect(),
        )
    })
}

/// For clients without a tree of symbols.
#[allow(deprecated, reason = "the field has no default")]
fn flat_symbols(symbols: Vec<DocumentSymbol>, uri: &Uri) -> Vec<SymbolInformation> {
    let mut result = Vec::new();
    let mut remaining: Vec<(DocumentSymbol, Option<String>)> = symbols
        .into_iter()
        .rev()
        .map(|symbol| (symbol, None))
        .collect();
    while let Some((symbol, container_name)) = remaining.pop() {
        let children = symbol.children.unwrap_or_default().into_iter().rev();
        remaining.extend(children.map(|child| (child, Some(symbol.name.clone()))));
        result.push(SymbolInformation {
            name: symbol.name,
            kind: symbol.kind,
            tags: symbol.tags,
            deprecated: None,
            location: Location::new(uri.clone(), symbol.range),
            container_name,
        });
    }
    result
}

/// Features offer everything that is possible, and the editor may ask for certain kinds only, for
/// example when it formats on save.
fn retain_requested_actions(
    mut actions: lsp_types::CodeActionResponse,
    params: &CodeActionParams,
) -> lsp_types::CodeActionResponse {
    if let Some(only) = &params.context.only {
        actions.retain(|action| {
            let lsp_types::CodeActionOrCommand::CodeAction(action) = action else {
                return false;
            };
            action.kind.as_ref().is_some_and(|kind| {
                only.iter().any(|requested| {
                    kind.as_str()
                        .strip_prefix(requested.as_str())
                        .is_some_and(|rest| {
                            rest.is_empty()
                                || rest.starts_with('.')
                                || requested.as_str().is_empty()
                        })
                })
            })
        });
    }
    actions
}

/// The last tokens sent for each document, so that only the difference has to be sent again.
#[derive(Default)]
pub struct SemanticTokensCache {
    state: Mutex<SemanticTokensState>,
}

#[derive(Default)]
struct SemanticTokensState {
    next_id: u64,
    documents: FxHashMap<Uri, SemanticTokens>,
}

impl SemanticTokensCache {
    fn store(&self, uri: &Uri, data: Vec<u32>) -> SemanticTokens {
        self.replace(uri, data).1
    }

    fn store_delta(
        &self,
        uri: &Uri,
        previous_id: &str,
        data: Vec<u32>,
    ) -> SemanticTokensFullDeltaResult {
        let (previous, tokens) = self.replace(uri, data);
        match previous {
            Some(previous) if previous.result_id.as_deref() == Some(previous_id) => {
                SemanticTokensDelta {
                    result_id: tokens.result_id,
                    edits: token_edits(&previous.data, &tokens.data),
                }
                .into()
            }
            _ => tokens.into(),
        }
    }

    fn replace(&self, uri: &Uri, data: Vec<u32>) -> (Option<SemanticTokens>, SemanticTokens) {
        let mut state = self.state.lock();
        state.next_id += 1;
        let tokens = SemanticTokens {
            result_id: Some(state.next_id.to_string()),
            data,
        };
        let previous = state.documents.insert(uri.clone(), tokens.clone());
        (previous, tokens)
    }

    pub fn remove(&self, uri: &Uri) {
        self.state.lock().documents.remove(uri);
    }
}

/// One edit for everything between the common start and the common end. The positions of tokens are
/// relative to each other, so what lies behind a change stays the same.
fn token_edits(old: &[u32], new: &[u32]) -> Vec<SemanticTokensEdit> {
    let old: Vec<&[u32]> = old.chunks(NUMBERS_PER_TOKEN).collect();
    let new: Vec<&[u32]> = new.chunks(NUMBERS_PER_TOKEN).collect();
    let start = old
        .iter()
        .zip(&new)
        .take_while(|(old, new)| old == new)
        .count();
    let old = old.get(start..).unwrap_or_default();
    let new = new.get(start..).unwrap_or_default();
    let common_end = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let deleted = old.len() - common_end;
    let inserted = new.get(..new.len() - common_end).unwrap_or_default();
    if deleted == 0 && inserted.is_empty() {
        return Vec::new();
    }
    vec![SemanticTokensEdit {
        start: (start * NUMBERS_PER_TOKEN) as u32,
        delete_count: (deleted * NUMBERS_PER_TOKEN) as u32,
        data: Some(inserted.concat()),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_describe_the_new_tokens() {
        let lists: [&[u32]; 6] = [&[], &[1], &[1, 2, 3], &[1, 3], &[1, 1, 1], &[2, 1, 2, 3]];
        let tokens = |list: &[u32]| -> Vec<u32> {
            list.iter().flat_map(|kind| [1, 0, 1, *kind, 0]).collect()
        };
        for old in lists {
            for new in lists {
                let (old, new) = (tokens(old), tokens(new));
                let mut result = old.clone();
                for edit in token_edits(&old, &new) {
                    let start = edit.start as usize;
                    let end = start + edit.delete_count as usize;
                    result.splice(start..end, edit.data.unwrap_or_default());
                }
                assert_eq!(result, new);
            }
        }
    }

    #[test]
    fn documents_of_requests() {
        if cfg!(windows) {
            return;
        }
        let expected = Some(PathBuf::from("/a/b.pas"));
        let uri = "file:///a/b.pas";
        assert_eq!(
            document_of_request(&serde_json::json!({ "textDocument": { "uri": uri } })),
            expected
        );
        let command = |argument: Value| serde_json::json!({ "arguments": [argument] });
        assert_eq!(
            document_of_request(&command(serde_json::json!({ "uri": uri, "position": 1 }))),
            expected
        );
        assert_eq!(
            document_of_request(&command(serde_json::json!({ "uri": uri }))),
            None
        );
    }
}
