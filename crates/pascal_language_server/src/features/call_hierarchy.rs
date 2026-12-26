//! Who calls a routine, and what it calls.

use std::path::PathBuf;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Range, SymbolKind,
    TextDocumentPositionParams,
};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::{FeatureResult, cursor::Cursor, span_in_file, uri_of_path};
use crate::{
    semantics::{Access, DeclarationRef, Definition, Part, Semantics},
    syntax::ast::{DeclarationId, DeclarationKind, ParseDepth, ProcedureKind},
    workspace::{SearchScope, Workspace},
};

const MAX_INCOMING_CALLERS: usize = 200;

#[derive(Serialize, Deserialize)]
struct ItemData {
    unit_path: PathBuf,
    declaration_index: u32,
}

pub fn prepare_call_hierarchy(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<CallHierarchyItem>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    let Some(named) = cursor.named()? else {
        return Ok(Vec::new());
    };
    let Definition::Declaration(declaration) = named.definition else {
        return Ok(Vec::new());
    };
    let main = cursor.semantics.main_declaration(declaration);
    if cursor.semantics.routine(main).is_none() {
        return Ok(Vec::new());
    }
    Ok(make_item(workspace, &cursor.semantics, main)
        .into_iter()
        .collect())
}

pub fn incoming_calls(
    workspace: &Workspace,
    item: &CallHierarchyItem,
) -> FeatureResult<Vec<CallHierarchyIncomingCall>> {
    let Some(target) = resolve_item(workspace, item) else {
        return Ok(Vec::new());
    };
    let semantics = Semantics::new(workspace);
    let main = semantics.main_declaration(target);
    let Some(found) = semantics.declaration(main) else {
        return Ok(Vec::new());
    };
    let mut target_defs = vec![Definition::Declaration(main)];
    if let Some(counterpart) = semantics.counterpart(main) {
        target_defs.push(Definition::Declaration(counterpart));
    }

    let units = if semantics.is_confined_to_unit(main) {
        vec![main.unit]
    } else {
        let mut units = workspace.units_containing(&[found.name], SearchScope::Workspace)?;
        if !units.contains(&main.unit) {
            units.push(main.unit);
        }
        units
    };

    const CHUNK_SIZE: usize = 48;
    let mut calls: Vec<CallHierarchyIncomingCall> = Vec::new();
    for chunk in units.chunks(CHUNK_SIZE) {
        workspace.check_cancelled()?;
        let per_unit = workspace.parallel_map(chunk, |&unit| {
            let semantics = Semantics::new(workspace);
            let parsed = workspace.parsed(unit, ParseDepth::Full);
            if !parsed.tokens.iter().any(|token| token.name == found.name) {
                return Ok(Vec::new());
            }
            let mut grouped: FxHashMap<DeclarationRef, Vec<Range>> = FxHashMap::default();

            for part in semantics.parts(unit) {
                workspace.check_cancelled()?;
                let Part::Body(body_id) = part else {
                    continue;
                };
                let contains_name = parsed.declarations.get(body_id).is_some_and(|decl| {
                    let start = decl.span.start.0 as usize;
                    let end = (decl.span.end.0 as usize).min(parsed.tokens.len());
                    parsed
                        .tokens
                        .get(start..end)
                        .is_some_and(|tokens| tokens.iter().any(|token| token.name == found.name))
                });
                if !contains_name {
                    continue;
                }
                let resolution = semantics.resolution(unit, part)?;
                for &(token_index, reference) in &resolution.references {
                    if !matches!(reference.access, Access::Call | Access::Address) {
                        continue;
                    }
                    if !target_defs.contains(&reference.definition) {
                        continue;
                    }
                    let Some(token) = parsed.token(token_index) else {
                        continue;
                    };
                    let Some((_, lsp_range)) = workspace.locate(&parsed, token.range()) else {
                        continue;
                    };
                    let caller = semantics.main_declaration(DeclarationRef::new(unit, body_id));
                    grouped.entry(caller).or_default().push(lsp_range);
                }
            }
            Ok(grouped.into_iter().collect::<Vec<_>>())
        })?;

        for unit_entries in per_unit {
            for (caller, mut ranges) in unit_entries {
                if calls.len() >= MAX_INCOMING_CALLERS {
                    calls.sort_by(|left, right| left.from.name.cmp(&right.from.name));
                    return Ok(calls);
                }
                ranges.sort_by_key(|range| (range.start, range.end));
                ranges.dedup();
                if let Some(from) = make_item(workspace, &semantics, caller) {
                    calls.push(CallHierarchyIncomingCall {
                        from,
                        from_ranges: ranges,
                    });
                }
            }
        }
    }
    calls.sort_by(|left, right| left.from.name.cmp(&right.from.name));
    Ok(calls)
}

pub fn outgoing_calls(
    workspace: &Workspace,
    item: &CallHierarchyItem,
) -> FeatureResult<Vec<CallHierarchyOutgoingCall>> {
    let Some(target) = resolve_item(workspace, item) else {
        return Ok(Vec::new());
    };
    let semantics = Semantics::new(workspace);
    let body = semantics.body_of(target).unwrap_or(target);
    let parsed = workspace.parsed(body.unit, ParseDepth::Full);
    let Some(DeclarationKind::Procedure(routine)) =
        parsed.declarations.get(body.id).map(|decl| &decl.kind)
    else {
        return Ok(Vec::new());
    };
    if routine.body.is_none() {
        return Ok(Vec::new());
    }
    let resolution = semantics.resolution(body.unit, Part::Body(body.id))?;
    let mut grouped: FxHashMap<DeclarationRef, Vec<Range>> = FxHashMap::default();
    for &(token_index, reference) in &resolution.references {
        if !matches!(reference.access, Access::Call | Access::Address) {
            continue;
        }
        let Definition::Declaration(callee) = reference.definition else {
            continue;
        };
        let main_callee = semantics.main_declaration(callee);
        if semantics.routine(main_callee).is_none() {
            continue;
        }
        let Some(token) = parsed.token(token_index) else {
            continue;
        };
        let Some((_, lsp_range)) = workspace.locate(&parsed, token.range()) else {
            continue;
        };
        grouped.entry(main_callee).or_default().push(lsp_range);
    }

    let mut calls = Vec::with_capacity(grouped.len());
    for (callee, mut ranges) in grouped {
        workspace.check_cancelled()?;
        ranges.sort_by_key(|range| (range.start, range.end));
        ranges.dedup();
        if let Some(to) = make_item(workspace, &semantics, callee) {
            calls.push(CallHierarchyOutgoingCall {
                to,
                from_ranges: ranges,
            });
        }
    }
    calls.sort_by(|left, right| left.to.name.cmp(&right.to.name));
    Ok(calls)
}

fn resolve_item(workspace: &Workspace, item: &CallHierarchyItem) -> Option<DeclarationRef> {
    let data = item.data.clone()?;
    let parsed: ItemData = serde_json::from_value(data).ok()?;
    let (unit, _) = workspace
        .unit_for_file(&parsed.unit_path)
        .first()
        .copied()?;
    Some(DeclarationRef::new(
        unit,
        DeclarationId(parsed.declaration_index),
    ))
}

fn make_item(
    workspace: &Workspace,
    semantics: &Semantics<'_>,
    declaration: DeclarationRef,
) -> Option<CallHierarchyItem> {
    let parsed = workspace.parsed(declaration.unit, ParseDepth::Full);
    let found = parsed.declarations.get(declaration.id)?;
    let DeclarationKind::Procedure(routine) = &found.kind else {
        return None;
    };
    let name_token = parsed.token(found.name_token)?;
    let (path, selection_range) = workspace.locate(&parsed, name_token.range())?;
    let uri = uri_of_path(&path)?;
    let range = span_in_file(&parsed, found.span, name_token.file)
        .and_then(|file_range| {
            workspace
                .locate(&parsed, file_range)
                .map(|(_, range)| range)
        })
        .unwrap_or(selection_range);
    let kind = match routine.kind {
        ProcedureKind::Constructor => SymbolKind::CONSTRUCTOR,
        _ if semantics.owner_of_routine(declaration).is_some() => SymbolKind::METHOD,
        _ => SymbolKind::FUNCTION,
    };
    let data = serde_json::to_value(ItemData {
        unit_path: workspace.unit_path(declaration.unit).to_path_buf(),
        declaration_index: declaration.id.0,
    })
    .ok();
    Some(CallHierarchyItem {
        name: semantics.qualified_name(declaration),
        kind,
        tags: None,
        detail: Some(workspace.unit_name(declaration.unit).to_string()),
        uri,
        range,
        selection_range,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    #[test]
    fn finds_incoming_and_outgoing_calls() {
        let source = "\
unit Demo;
interface
procedure Leaf;
procedure Middle«cursor»;
procedure Root;
implementation
procedure Leaf;
begin
end;
procedure Middle;
begin
  Leaf;
end;
procedure Root;
begin
  Middle;
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let prepared =
            prepare_call_hierarchy(fixture.workspace(), &fixture.position("cursor")).unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].name, "Middle");

        let incoming = incoming_calls(fixture.workspace(), &prepared[0]).unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].from.name, "Root");

        let outgoing = outgoing_calls(fixture.workspace(), &prepared[0]).unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].to.name, "Leaf");
    }
}
