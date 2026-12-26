//! Quick fixes and refactorings.

use std::path::PathBuf;

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Position, Range,
    TextDocumentIdentifier, TextDocumentPositionParams, Uri,
};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use super::{
    FeatureResult, FileView, code_completion,
    source_edit::{CodeStyle, EditBuilder, Gap, line_indentation, line_start},
    uses::{self, UsesSection},
};
use crate::{
    semantics::Semantics,
    syntax::{
        Name,
        ast::{DeclarationKind, StatementKind},
        token::{TokenIndex, TokenKind},
    },
    workspace::Workspace,
};

pub const KINDS: &[CodeActionKind] = &[
    CodeActionKind::QUICKFIX,
    CodeActionKind::REFACTOR,
    CodeActionKind::REFACTOR_EXTRACT,
    CodeActionKind::REFACTOR_REWRITE,
    CodeActionKind::SOURCE,
    CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
];

const MAX_IMPORT_FIXES: usize = 5;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ActionData {
    AddUnit {
        uri: Uri,
        token: u32,
        unit_name: String,
        unit_path: PathBuf,
    },
    CompleteCode {
        uri: Uri,
        position: Position,
    },
    RemoveUnusedUses {
        uri: Uri,
    },
    ExtractLocal {
        uri: Uri,
        range: Range,
    },
}

/// Actions without `edit` and `command` are completed by [`resolve_code_action`].
pub fn code_actions(
    workspace: &Workspace,
    parameters: &CodeActionParams,
) -> FeatureResult<Vec<CodeActionOrCommand>> {
    let uri = &parameters.text_document.uri;
    let Some(view) = FileView::new(workspace, uri)? else {
        return Ok(Vec::new());
    };
    let semantics = Semantics::new(workspace);
    let start = view.offset(parameters.range.start);
    let end = view.offset(parameters.range.end);

    let mut actions = Vec::new();
    let wants = |kind: &CodeActionKind| {
        parameters.context.only.as_ref().is_none_or(|only| {
            only.iter()
                .any(|requested| kind.as_str().starts_with(requested.as_str()))
        })
    };

    // 1. Quick fixes for unresolved identifiers intersecting the requested range.
    if wants(&CodeActionKind::QUICKFIX)
        && let Some(token) = view.token_at(start)
        && let Some(resolution) = semantics.resolution_at(view.unit, token)?
    {
        let mut offered_units: FxHashSet<(Name, String)> = FxHashSet::default();
        for unresolved in &resolution.unresolved {
            let Some(unresolved_token) = view.parsed.token(unresolved.token) else {
                continue;
            };
            if unresolved_token.file != view.file
                || unresolved_token.kind != TokenKind::Identifier
                || unresolved_token.end < start
                || unresolved_token.start > end
            {
                continue;
            }
            if workspace.is_symbol_index_ready(view.unit) {
                let mut candidates = workspace.visible_symbols(view.unit, unresolved_token.name)?;
                candidates.retain(|symbol| symbol.origin.is_found_by_compiler());
                let mut count = 0;
                for candidate in candidates {
                    let unit_name = candidate.unit_name.to_string();
                    if !offered_units.insert((unresolved_token.name, unit_name.to_lowercase())) {
                        continue;
                    }
                    let data = serde_json::to_value(ActionData::AddUnit {
                        uri: uri.clone(),
                        token: unresolved.token.0,
                        unit_name: unit_name.clone(),
                        unit_path: candidate.unit_path.to_path_buf(),
                    })
                    .ok();
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: format!("Add '{unit_name}' to uses"),
                        kind: Some(CodeActionKind::QUICKFIX),
                        is_preferred: Some(count == 0),
                        data,
                        ..CodeAction::default()
                    }));
                    count += 1;
                    if count >= MAX_IMPORT_FIXES {
                        break;
                    }
                }
            }
        }
    }

    // 2. Class / code completion (Lazarus Ctrl+Shift+C) when applicable at the cursor.
    if (wants(&CodeActionKind::REFACTOR) || wants(&CodeActionKind::QUICKFIX))
        && let Ok(Some(_)) = code_completion::complete_code(
            workspace,
            &TextDocumentPositionParams {
                text_document: TextDocumentIdentifier::new(uri.clone()),
                position: parameters.range.start,
            },
        )
    {
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: "Complete code (class / method / variable)".to_owned(),
            kind: Some(CodeActionKind::REFACTOR),
            data: serde_json::to_value(ActionData::CompleteCode {
                uri: uri.clone(),
                position: parameters.range.start,
            })
            .ok(),
            ..CodeAction::default()
        }));
    }

    // 3. Extract local variable when a non-empty expression inside a routine body is selected.
    if wants(&CodeActionKind::REFACTOR_EXTRACT)
        && start < end
        && find_selected_expression(&view, &semantics, start, end)?.is_some()
    {
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: "Extract local variable".to_owned(),
            kind: Some(CodeActionKind::REFACTOR_EXTRACT),
            data: serde_json::to_value(ActionData::ExtractLocal {
                uri: uri.clone(),
                range: parameters.range,
            })
            .ok(),
            ..CodeAction::default()
        }));
    }

    // 4. Organize uses (remove unused units) when explicitly requested or when cursor is on uses.
    let explicitly_organize = parameters.context.only.as_ref().is_some_and(|only| {
        only.iter().any(|kind| {
            *kind == CodeActionKind::SOURCE_ORGANIZE_IMPORTS || *kind == CodeActionKind::SOURCE
        })
    });
    let on_uses_clause = is_offset_in_uses(&view, start);
    if wants(&CodeActionKind::SOURCE_ORGANIZE_IMPORTS) && (explicitly_organize || on_uses_clause) {
        let unused = uses::unused_units(&semantics, view.unit)?;
        if !unused.is_empty() {
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!(
                    "Remove {} unused unit{} from uses",
                    unused.len(),
                    if unused.len() == 1 { "" } else { "s" }
                ),
                kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
                data: serde_json::to_value(ActionData::RemoveUnusedUses { uri: uri.clone() }).ok(),
                ..CodeAction::default()
            }));
        }
    }

    Ok(actions)
}

/// Computes the edit of an action the user has chosen from its `data`.
pub fn resolve_code_action(
    workspace: &Workspace,
    mut action: CodeAction,
) -> FeatureResult<CodeAction> {
    let Some(data) = action.data.clone() else {
        return Ok(action);
    };
    let Ok(parsed) = serde_json::from_value::<ActionData>(data) else {
        return Ok(action);
    };
    match parsed {
        ActionData::AddUnit {
            uri,
            token,
            unit_name,
            unit_path,
        } => {
            if let Some(view) = FileView::new(workspace, &uri)? {
                let target = uses::section_at(&view.parsed, TokenIndex(token));
                let edits = uses::add_unit(
                    workspace,
                    view.unit,
                    &view.parsed,
                    &unit_name,
                    &unit_path,
                    target,
                );
                let mut builder = EditBuilder::new(&view.source.text);
                for edit in edits {
                    if edit.file == view.file {
                        builder.insert_between(edit.range, edit.before, edit.text, edit.after);
                    }
                }
                if !builder.is_empty() {
                    action.edit = Some(builder.workspace_edit(workspace, &view)?);
                }
            }
        }
        ActionData::CompleteCode { uri, position } => {
            if let Some(completed) = code_completion::complete_code(
                workspace,
                &TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier::new(uri),
                    position,
                },
            )? {
                action.edit = Some(completed.edit);
            }
        }
        ActionData::RemoveUnusedUses { uri } => {
            if let Some(view) = FileView::new(workspace, &uri)? {
                let semantics = Semantics::new(workspace);
                let unused = uses::unused_units(&semantics, view.unit)?;
                let mut builder = EditBuilder::new(&view.source.text);
                for edit in uses::remove_unused_units(&view.parsed, &unused) {
                    if edit.file == view.file {
                        builder.delete(edit.range);
                    }
                }
                if !builder.is_empty() {
                    action.edit = Some(builder.workspace_edit(workspace, &view)?);
                }
            }
        }
        ActionData::ExtractLocal { uri, range } => {
            if let Some(view) = FileView::new(workspace, &uri)? {
                let semantics = Semantics::new(workspace);
                let start = view.offset(range.start);
                let end = view.offset(range.end);
                if let Some(extracted) = find_selected_expression(&view, &semantics, start, end)? {
                    let style = CodeStyle::of(&view.parsed, view.file);
                    let text = &*view.source.text;
                    let expr_text = text
                        .get(extracted.expr_range.start as usize..extracted.expr_range.end as usize)
                        .unwrap_or_default()
                        .to_owned();
                    let stmt_indent = line_indentation(
                        text,
                        if extracted.wrap_branch {
                            extracted.wrap_indent
                        } else {
                            extracted.statement_start
                        },
                    )
                    .to_owned();
                    let var_name = "Extracted";
                    let mut builder = EditBuilder::new(text);

                    // Insert `var Extracted: <Type>;` in the enclosing routine.
                    let var_line = format!("{var_name}: {};", extracted.type_name);
                    if let Some(last_var_end) = extracted.last_var_end {
                        let indent = line_indentation(text, extracted.last_var_start);
                        builder.insert(
                            last_var_end,
                            Gap::NewLine,
                            format!("{indent}{var_line}"),
                            Gap::NewLine,
                        );
                    } else {
                        let begin_indent = line_indentation(text, extracted.begin_offset);
                        let var_kw = if style.upper_case_keywords {
                            "VAR"
                        } else {
                            "var"
                        };
                        builder.insert(
                            line_start(text, extracted.begin_offset),
                            Gap::NewLine,
                            format!(
                                "{begin_indent}{var_kw}\n{begin_indent}{}{var_line}",
                                style.indentation
                            ),
                            Gap::NewLine,
                        );
                    }

                    // Insert `Extracted := <expr>;` before the statement and replace selection.
                    if extracted.wrap_branch {
                        let statement_end = extracted.statement_end;
                        let statement = text
                            .get(extracted.statement_start as usize..statement_end as usize)
                            .unwrap_or_default();
                        let replacement = format!(
                            "{stmt_indent}begin\n{stmt_indent}{}{var_name}{}{expr_text};\n{stmt_indent}{}{}\n{stmt_indent}end",
                            style.indentation,
                            style.assignment,
                            style.indentation,
                            statement
                                .replacen(
                                    text.get(
                                        extracted.expr_range.start as usize
                                            ..extracted.expr_range.end as usize
                                    )
                                    .unwrap_or_default(),
                                    var_name,
                                    1
                                )
                                .trim_start()
                        );
                        builder.replace(
                            line_start(text, extracted.statement_start)..statement_end,
                            replacement,
                        );
                    } else {
                        builder.insert(
                            line_start(text, extracted.statement_start),
                            Gap::NewLine,
                            format!("{stmt_indent}{var_name}{}{expr_text};", style.assignment),
                            Gap::NewLine,
                        );
                        builder.replace(extracted.expr_range, var_name);
                    }
                    action.edit = Some(builder.workspace_edit(workspace, &view)?);
                }
            }
        }
    }
    Ok(action)
}

struct SelectedExpression {
    expr_range: std::ops::Range<u32>,
    type_name: String,
    statement_start: u32,
    statement_end: u32,
    wrap_branch: bool,
    wrap_indent: u32,
    begin_offset: u32,
    last_var_start: u32,
    last_var_end: Option<u32>,
}

fn find_selected_expression(
    view: &FileView,
    semantics: &Semantics<'_>,
    start: u32,
    end: u32,
) -> FeatureResult<Option<SelectedExpression>> {
    let tree = &*view.parsed;
    let Some(token) = view.token_at(start) else {
        return Ok(None);
    };
    let Some(resolution) = semantics.resolution_at(view.unit, token)? else {
        return Ok(None);
    };

    // Find enclosing routine with a body.
    let routine_info = tree.declarations.iter().find_map(|(_, decl)| {
        let DeclarationKind::Procedure(routine) = &decl.kind else {
            return None;
        };
        let body = routine.body.as_ref()?;
        let block = tree.statements.get(body.block)?;
        let block_range = view.span_range(block.span)?;
        if block_range.start <= start && end <= block_range.end {
            Some((body, block_range.start))
        } else {
            None
        }
    });
    let Some((body, begin_offset)) = routine_info else {
        return Ok(None);
    };

    // Find expression matching the selected range.
    let mut best_expr: Option<(std::ops::Range<u32>, String)> = None;
    for (&expr_id, info) in &resolution.expressions {
        if info.ty.is_unknown() || info.is_type {
            continue;
        }
        let Some(expr) = tree.expressions.get(expr_id) else {
            continue;
        };
        let Some(range) = view.span_range(expr.span) else {
            continue;
        };
        if range.start == start && range.end == end {
            best_expr = Some((range.start..range.end, semantics.render_type(&info.ty)));
            break;
        }
    }
    let Some((expr_range, type_name)) = best_expr else {
        return Ok(None);
    };

    // Find innermost non-compound statement containing the expression.
    let mut statement_start = None;
    let mut statement_end = None;
    let mut statement_id = None;
    let mut best_width = u32::MAX;
    for (id, statement) in tree.statements.iter() {
        if matches!(statement.kind, StatementKind::Compound(_)) {
            continue;
        }
        let Some(range) = view.span_range(statement.span) else {
            continue;
        };
        if range.start <= expr_range.start && expr_range.end <= range.end {
            let width = range.end - range.start;
            if width < best_width {
                best_width = width;
                statement_start = Some(range.start);
                statement_end = Some(range.end);
                statement_id = Some(id);
            }
        }
    }
    let Some(statement_start) = statement_start else {
        return Ok(None);
    };
    let statement_end = statement_end.unwrap_or(statement_start);
    let wrap_parent = statement_id.and_then(|id| {
        tree.statements.iter().find_map(|(_, statement)| {
            let wraps = match &statement.kind {
                StatementKind::If {
                    then_branch,
                    else_branch,
                    ..
                } => *then_branch == id || *else_branch == Some(id),
                StatementKind::While { body, .. }
                | StatementKind::For { body, .. }
                | StatementKind::ForIn { body, .. }
                | StatementKind::With { body, .. } => *body == id,
                _ => false,
            };
            wraps
                .then(|| view.span_range(statement.span).map(|range| range.start))
                .flatten()
        })
    });
    let wrap_branch = wrap_parent.is_some();
    let wrap_indent = wrap_parent.unwrap_or(statement_start);

    let last_var = body.declarations.iter().rev().copied().find_map(|id| {
        let decl = tree.declarations.get(id)?;
        if matches!(
            &decl.kind,
            DeclarationKind::Variable(v) if v.kind == crate::syntax::ast::VariableKind::Variable
        ) {
            let range = view.span_range(decl.span)?;
            Some((range.start, range.end))
        } else {
            None
        }
    });

    Ok(Some(SelectedExpression {
        expr_range,
        type_name,
        statement_start,
        statement_end,
        wrap_branch,
        wrap_indent,
        begin_offset,
        last_var_start: last_var.map_or(begin_offset, |(s, _)| s),
        last_var_end: last_var.map(|(_, e)| e),
    }))
}

fn is_offset_in_uses(view: &FileView, offset: u32) -> bool {
    let tree = &*view.parsed;
    let sections = [tree.interface.as_ref(), tree.implementation.as_ref()];
    for section in sections.into_iter().flatten() {
        for clause in &section.uses {
            if let Some(range) = view.span_range(clause.span)
                && range.start <= offset
                && offset <= range.end
            {
                return true;
            }
        }
    }
    false
}

const _: UsesSection = UsesSection::Main;

#[cfg(test)]
mod tests {
    use lsp_types::{CodeActionContext, DocumentChanges, Edit, TextDocumentIdentifier};

    use super::*;
    use crate::features::test_support::{Fixture, no_progress};

    #[test]
    fn quickfix_adds_missing_unit_to_uses() {
        let helper = "\
unit MathHelpers;
interface
function DoubleIt(X: Integer): Integer;
implementation
function DoubleIt(X: Integer): Integer;
begin
  Result := X * 2;
end;
end.
";
        let main = "\
unit Main;
interface
implementation
procedure Go;
var
  Y: Integer;
begin
  Y := DoubleIt«cursor»(5);
end;
end.
";
        let fixture = Fixture::new(&[("MathHelpers.pas", helper), ("Main.pas", main)]);
        let main_unit = fixture.files.view("Main.pas").unit;
        fixture
            .workspace()
            .index_visible_symbols(main_unit)
            .unwrap();
        let pos = fixture.position("cursor").position;
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier::new(fixture.files.uri("Main.pas")),
            range: Range::new(pos, pos),
            context: CodeActionContext::default(),
            work_done_progress_params: no_progress(),
            partial_result_params: Default::default(),
        };
        let actions = code_actions(fixture.workspace(), &params).unwrap();
        let add_action = actions
            .into_iter()
            .find_map(|entry| match entry {
                CodeActionOrCommand::CodeAction(action) if action.title.contains("MathHelpers") => {
                    Some(action)
                }
                _ => None,
            })
            .expect("expected Add MathHelpers to uses quickfix");
        let resolved = resolve_code_action(fixture.workspace(), add_action).unwrap();
        let Some(DocumentChanges::Edits(edits)) = resolved.edit.and_then(|e| e.document_changes)
        else {
            panic!("expected resolved workspace edit");
        };
        let inserted = edits
            .iter()
            .flat_map(|doc| &doc.edits)
            .any(|edit| matches!(edit, Edit::Plain(e) if e.new_text.contains("MathHelpers")));
        assert!(inserted, "got {edits:?}");
    }

    #[test]
    fn organize_imports_removes_unused_unit() {
        let unused = "\
unit UnusedHelper;
interface
procedure Nothing;
implementation
procedure Nothing;
begin
end;
end.
";
        let main = "\
unit Main;
interface
uses «cursor»UnusedHelper;
implementation
end.
";
        let fixture = Fixture::new(&[("UnusedHelper.pas", unused), ("Main.pas", main)]);
        let pos = fixture.position("cursor").position;
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier::new(fixture.files.uri("Main.pas")),
            range: Range::new(pos, pos),
            context: CodeActionContext {
                only: Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]),
                ..CodeActionContext::default()
            },
            work_done_progress_params: no_progress(),
            partial_result_params: Default::default(),
        };
        let actions = code_actions(fixture.workspace(), &params).unwrap();
        let remove = actions
            .into_iter()
            .find_map(|entry| match entry {
                CodeActionOrCommand::CodeAction(action) => Some(action),
                _ => None,
            })
            .expect("expected remove unused unit action");
        let resolved = resolve_code_action(fixture.workspace(), remove).unwrap();
        assert!(resolved.edit.is_some());
    }
}
