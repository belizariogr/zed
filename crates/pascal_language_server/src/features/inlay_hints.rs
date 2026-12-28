//! Types and parameter names shown between the words of the source.

use std::path::PathBuf;

use lsp_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintLabelPart, InlayHintLabelPartTooltip,
    InlayHintParams, InlayHintTooltip, MarkupContent, MarkupKind,
};
use serde::{Deserialize, Serialize};

use super::{FeatureResult, FileView, documentation::markdown, location};
use crate::{
    semantics::{DeclarationRef, Definition, Part, Semantics, Signature, Type},
    syntax::{
        ast::{DeclarationId, DeclarationKind, ExpressionId, ExpressionKind, ParseDepth},
        token::TokenSpan,
    },
    workspace::Workspace,
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HintData {
    Parameter {
        unit_path: PathBuf,
        declaration_index: u32,
    },
    Type {
        unit_path: PathBuf,
        declaration_index: u32,
    },
}

pub fn inlay_hints(
    workspace: &Workspace,
    parameters: &InlayHintParams,
) -> FeatureResult<Vec<InlayHint>> {
    let Some(view) = FileView::new(workspace, &parameters.text_document.uri)? else {
        return Ok(Vec::new());
    };
    let start_offset = view.offset(parameters.range.start);
    let end_offset = view.offset(parameters.range.end);
    let wanted = start_offset..end_offset;

    let semantics = Semantics::new(workspace);
    let tree = &*view.parsed;
    let mut hints = Vec::new();

    for part in semantics.parts(view.unit) {
        workspace.check_cancelled()?;
        if !part_overlaps(&view, part, &wanted) {
            continue;
        }
        let resolution = semantics.resolution(view.unit, part)?;

        // 1. Inferred types for inline variables (`var X := expr;`, `for var X in ...`).
        for (&decl_id, ty) in &resolution.inferred_types {
            if ty.is_unknown() {
                continue;
            }
            let Some(decl) = tree.declarations.get(decl_id) else {
                continue;
            };
            let has_written_type = match &decl.kind {
                DeclarationKind::Variable(variable) => variable.ty.is_some(),
                DeclarationKind::Constant(constant) => constant.ty.is_some(),
                _ => false,
            };
            if has_written_type {
                continue;
            }
            let Some(name_token) = tree.token(decl.name_token) else {
                continue;
            };
            if name_token.file != view.file
                || name_token.end < wanted.start
                || name_token.start > wanted.end
            {
                continue;
            }
            let rendered = semantics.render_type(ty);
            if rendered.is_empty() {
                continue;
            }
            let data = ty.declaration().and_then(|type_decl| {
                serde_json::to_value(HintData::Type {
                    unit_path: workspace.unit_path(type_decl.unit).to_path_buf(),
                    declaration_index: type_decl.id.0,
                })
                .ok()
            });
            hints.push(InlayHint {
                position: view.source.position(name_token.end as usize),
                label: InlayHintLabel::String(format!(": {rendered}")),
                kind: Some(InlayHintKind::TYPE),
                text_edits: None,
                tooltip: None,
                padding_left: Some(false),
                padding_right: Some(false),
                data,
            });
        }

        // 2. Parameter name hints on calls inside this part's expressions.
        for (&expr_id, _) in &resolution.expressions {
            let Some(expr) = tree.expressions.get(expr_id) else {
                continue;
            };
            let ExpressionKind::Call { base, arguments } = &expr.kind else {
                continue;
            };
            if arguments.is_empty() {
                continue;
            }
            let Some(call_range) = view.span_range(expr.span) else {
                continue;
            };
            if call_range.end < wanted.start || call_range.start > wanted.end {
                continue;
            }
            let Some(signature) = callee_signature(&semantics, tree, &resolution, *base) else {
                continue;
            };
            if signature.parameters.is_empty() {
                continue;
            }
            for (index, argument) in arguments.iter().enumerate() {
                let Some(parameter) = signature.parameters.get(index) else {
                    break;
                };
                let param_name = semantics.spelled_name(parameter.declaration);
                if param_name.is_empty() {
                    continue;
                }
                let Some(arg_expr) = tree.expressions.get(argument.value) else {
                    continue;
                };
                let Some(arg_token) = tree.token(arg_expr.span.start) else {
                    continue;
                };
                if arg_token.file != view.file
                    || arg_token.end < wanted.start
                    || arg_token.start > wanted.end
                {
                    continue;
                }
                // Skip redundant hints when the argument is already an identifier matching the
                // parameter name (e.g. `Foo(Count)` for `Count: Integer` or `ACount: Integer`).
                if matches!(arg_expr.kind, ExpressionKind::Name(_)) {
                    let arg_text = tree.token_text(arg_expr.span.start).trim_start_matches('&');
                    let normalized_param = param_name
                        .strip_prefix('A')
                        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
                        .unwrap_or(&param_name);
                    if arg_text.eq_ignore_ascii_case(&param_name)
                        || arg_text.eq_ignore_ascii_case(normalized_param)
                    {
                        continue;
                    }
                }
                let data = serde_json::to_value(HintData::Parameter {
                    unit_path: workspace
                        .unit_path(parameter.declaration.unit)
                        .to_path_buf(),
                    declaration_index: parameter.declaration.id.0,
                })
                .ok();
                hints.push(InlayHint {
                    position: view.source.position(arg_token.start as usize),
                    label: InlayHintLabel::String(format!("{param_name}:")),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: Some(false),
                    padding_right: Some(true),
                    data,
                });
            }
        }
    }

    hints.sort_by_key(|hint| (hint.position.line, hint.position.character));
    hints.dedup_by_key(|hint| (hint.position, hint.kind));
    Ok(hints)
}

/// Adds the tooltip and the location of the declaration.
pub fn resolve_inlay_hint(workspace: &Workspace, mut hint: InlayHint) -> FeatureResult<InlayHint> {
    let Some(data) = hint.data.clone() else {
        return Ok(hint);
    };
    let Ok(parsed) = serde_json::from_value::<HintData>(data) else {
        return Ok(hint);
    };
    let (unit_path, declaration_index) = match parsed {
        HintData::Parameter {
            unit_path,
            declaration_index,
        }
        | HintData::Type {
            unit_path,
            declaration_index,
        } => (unit_path, declaration_index),
    };
    let Some((unit, _)) = workspace.unit_for_file(&unit_path).first().copied() else {
        return Ok(hint);
    };
    let semantics = Semantics::new(workspace);
    let reference = DeclarationRef::new(unit, DeclarationId(declaration_index));
    let rendered = semantics.render_declaration(reference);
    let mut parts = Vec::new();
    if !rendered.is_empty() {
        parts.push(format!("```pascal\n{rendered}\n```"));
    }
    if let Some(doc) = semantics.documentation(reference) {
        let md = markdown(&doc);
        if !md.is_empty() {
            parts.push(md);
        }
    }
    if !parts.is_empty() {
        hint.tooltip = Some(InlayHintTooltip::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: parts.join("\n\n"),
        }));
    }
    if let Some(found) = semantics.declaration(reference) {
        let tree = workspace.parsed(unit, ParseDepth::Full);
        if let Some(token) = tree.token(found.name_token)
            && let Some(target_location) = location(workspace, &tree, token.range())
            && let InlayHintLabel::String(text) = &hint.label
        {
            let part_tooltip = hint.tooltip.as_ref().map(|tooltip| match tooltip {
                InlayHintTooltip::String(s) => InlayHintLabelPartTooltip::String(s.clone()),
                InlayHintTooltip::MarkupContent(m) => {
                    InlayHintLabelPartTooltip::MarkupContent(m.clone())
                }
            });
            hint.label = InlayHintLabel::LabelParts(vec![InlayHintLabelPart {
                value: text.clone(),
                tooltip: part_tooltip,
                location: Some(target_location),
                command: None,
            }]);
        }
    }
    Ok(hint)
}

fn callee_signature(
    semantics: &Semantics<'_>,
    tree: &crate::syntax::ParsedUnit,
    resolution: &crate::semantics::Resolution,
    base: ExpressionId,
) -> Option<std::sync::Arc<Signature>> {
    let expr = tree.expressions.get(base)?;
    let token = match expr.kind {
        ExpressionKind::Name(_) => expr.span.start,
        ExpressionKind::Member { name_token, .. } => name_token,
        _ => {
            if let Some(info) = resolution.expression(base)
                && let Type::Procedure(signature) = semantics.resolve_alias(&info.ty)
            {
                return Some(signature);
            }
            return None;
        }
    };
    let reference = resolution.reference(token)?;
    match reference.definition {
        Definition::Declaration(declaration) => {
            let found = semantics.declaration(declaration)?;
            match &found.kind {
                DeclarationKind::Procedure(_) => Some(semantics.signature(declaration)),
                _ => {
                    let ty = semantics.declared_type(declaration);
                    match semantics.resolve_alias(&ty) {
                        Type::Procedure(signature) => Some(signature),
                        _ => None,
                    }
                }
            }
        }
        _ => None,
    }
}

fn part_overlaps(view: &FileView, part: Part, wanted: &std::ops::Range<u32>) -> bool {
    let tree = &*view.parsed;
    let span = match part {
        Part::Interface => tree.interface.as_ref().map(|section| section.span),
        Part::Implementation => tree.implementation.as_ref().map(|section| section.span),
        Part::Body(id) => tree
            .declarations
            .get(id)
            .map(|declaration| declaration.span),
        Part::Initialization => {
            let start = tree
                .initialization
                .and_then(|id| tree.statements.get(id))
                .map(|statement| statement.span.start);
            let end = tree
                .finalization
                .or(tree.initialization)
                .and_then(|id| tree.statements.get(id))
                .map(|statement| statement.span.end);
            match (start, end) {
                (Some(start), Some(end)) => Some(TokenSpan::new(start, end)),
                _ => return true,
            }
        }
    };
    let Some(span) = span else {
        return false;
    };
    let Some(range) = view.span_range(span) else {
        return false;
    };
    range.end >= wanted.start && range.start <= wanted.end
}

#[cfg(test)]
mod tests {
    use lsp_types::{Position, Range, TextDocumentIdentifier, WorkDoneProgressParams};

    use super::*;
    use crate::features::test_support::Fixture;

    #[test]
    fn parameter_hints_and_resolve() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
procedure Draw(Width, Height: Integer);
implementation
procedure Draw(Width, Height: Integer);
begin
end;
procedure Run;
var
  Width: Integer;
begin
  Draw(Width, 200);
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let params = InlayHintParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            text_document: TextDocumentIdentifier::new(fixture.files.uri("Demo.pas")),
            range: Range::new(Position::new(0, 0), Position::new(20, 0)),
        };
        let hints = inlay_hints(fixture.workspace(), &params).unwrap();
        // `Width` matches the parameter name so only `Height:` is shown.
        assert_eq!(hints.len(), 1, "got {hints:?}");
        assert!(matches!(&hints[0].label, InlayHintLabel::String(text) if text == "Height:"));

        let resolved = resolve_inlay_hint(fixture.workspace(), hints[0].clone()).unwrap();
        assert!(resolved.tooltip.is_some());
    }

    #[test]
    fn type_hints_only_for_inferred_types() {
        let source = "\
unit Demo;
{$mode delphi}
interface
type
  EFailure = class
  end;
implementation
procedure Run;
begin
  var Written: EFailure := nil;
  var Inferred := Written;
  try
  except
    on E: EFailure do
      raise;
  end;
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let params = InlayHintParams {
            work_done_progress_params: WorkDoneProgressParams::default(),
            text_document: TextDocumentIdentifier::new(fixture.files.uri("Demo.pas")),
            range: Range::new(Position::new(0, 0), Position::new(20, 0)),
        };
        let hints = inlay_hints(fixture.workspace(), &params).unwrap();
        assert_eq!(hints.len(), 1, "got {hints:?}");
        assert_eq!(hints[0].position, Position::new(10, 14));
        assert!(matches!(&hints[0].label, InlayHintLabel::String(text) if text == ": EFailure"));
    }
}
