//! All places where an identifier is used, and renaming it.

use std::path::PathBuf;
use std::sync::Mutex;

use lsp_types::{
    DocumentChanges, DocumentHighlight, DocumentHighlightKind, Edit, Location,
    OptionalVersionedTextDocumentIdentifier, PrepareRenameResponse, ReferenceParams, RenameParams,
    TextDocumentEdit, TextDocumentPositionParams, TextEdit, WorkspaceEdit,
};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{FeatureError, FeatureResult, cursor::Cursor, uri_of_path};
use crate::{
    semantics::{Access, DeclarationRef, Definition, Part, Semantics},
    syntax::{
        Name,
        ast::{DeclarationKind, ParseDepth, ProcedureKind},
        token::{FileRange, TokenKind},
    },
    workspace::{SearchScope, UnitKey, Workspace},
};

/// Upper bound so searching a ubiquitous name like `Create` or `Integer` stays responsive.
const MAX_REFERENCES: usize = 2_000;

/// What a search is looking for: one or more equivalent declarations (e.g. header + body,
/// parameter in header + parameter in body, overridden methods) or a unit / builtin / special name.
#[derive(Clone, Debug)]
struct Target {
    definitions: Vec<Definition>,
    name: Name,
    /// When `Some`, references can only appear inside this single unit.
    confined_unit: Option<UnitKey>,
    /// When `Some`, references can only appear inside this single part of `confined_unit`.
    confined_part: Option<Part>,
}

impl Target {
    fn matches(&self, definition: Definition) -> bool {
        self.definitions.contains(&definition)
    }
}

pub fn references(
    workspace: &Workspace,
    parameters: &ReferenceParams,
) -> FeatureResult<Vec<Location>> {
    let Some(cursor) = Cursor::new(workspace, &parameters.text_document_position)? else {
        return Ok(Vec::new());
    };
    let Some(target) = target_at(&cursor, true)? else {
        return Ok(Vec::new());
    };
    let include_declaration = parameters.context.include_declaration;
    let hits = collect_hits(workspace, &target, include_declaration)?;
    let mut locations: Vec<Location> = hits
        .into_iter()
        .filter_map(|hit| {
            let uri = uri_of_path(&hit.path)?;
            Some(Location::new(uri, hit.range))
        })
        .collect();
    locations.sort_by(|left, right| {
        left.uri
            .as_str()
            .cmp(right.uri.as_str())
            .then_with(|| left.range.start.cmp(&right.range.start))
            .then_with(|| left.range.end.cmp(&right.range.end))
    });
    locations.dedup();
    Ok(locations)
}

/// The uses of the identifier in the same document.
pub fn document_highlights(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<DocumentHighlight>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    let Some(target) = target_at(&cursor, false)? else {
        return Ok(Vec::new());
    };
    let semantics = &cursor.semantics;
    let view = &cursor.view;
    let parts = match target.confined_part {
        Some(part) => vec![part],
        None => semantics.parts(view.unit),
    };
    let mut highlights = Vec::new();
    for part in parts {
        workspace.check_cancelled()?;
        if !part_contains_name(&view.parsed, part, target.name) {
            continue;
        }
        let resolution = semantics.resolution(view.unit, part)?;
        for &(token_index, reference) in &resolution.references {
            if !target.matches(reference.definition) {
                continue;
            }
            let Some(token) = view.parsed.token(token_index) else {
                continue;
            };
            if token.file != view.file || token.start >= token.end || token.from_macro {
                continue;
            }
            if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword(_)) {
                continue;
            }
            let kind = match reference.access {
                Access::Write | Access::ReadWrite => DocumentHighlightKind::WRITE,
                Access::Read | Access::Call | Access::Address | Access::Name => {
                    DocumentHighlightKind::READ
                }
                Access::Declaration | Access::Implementation => DocumentHighlightKind::TEXT,
            };
            highlights.push(DocumentHighlight {
                range: view.range(token.range()),
                kind: Some(kind),
            });
        }
    }
    highlights.sort_by_key(|highlight| (highlight.range.start, highlight.range.end));
    highlights.dedup_by_key(|highlight| highlight.range);
    Ok(highlights)
}

/// `None` when there is nothing to rename at the position.
pub fn prepare_rename(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Option<PrepareRenameResponse>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(None);
    };
    let Some(named) = cursor.named()? else {
        return Ok(None);
    };
    let Definition::Declaration(declaration) = named.definition else {
        return Ok(None);
    };
    if !is_renameable(&cursor.semantics, declaration) {
        return Ok(None);
    }
    let placeholder = cursor.semantics.spelled_name(declaration);
    if placeholder.is_empty() {
        return Ok(None);
    }
    Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
        range: cursor.view.range(named.range),
        placeholder,
    }))
}

pub fn rename(
    workspace: &Workspace,
    parameters: &RenameParams,
) -> FeatureResult<Option<WorkspaceEdit>> {
    let new_name = parameters.new_name.trim();
    let bare_name = new_name.strip_prefix('&').unwrap_or(new_name);
    if !is_valid_identifier(bare_name) {
        return Err(FeatureError::Failed(format!(
            "'{new_name}' is not a valid Pascal identifier"
        )));
    }
    let Some(cursor) = Cursor::new(workspace, &parameters.text_document_position)? else {
        return Ok(None);
    };
    let Some(named) = cursor.named()? else {
        return Ok(None);
    };
    let Definition::Declaration(declaration) = named.definition else {
        return Err(FeatureError::Failed(
            "This symbol cannot be renamed".to_owned(),
        ));
    };
    if !is_renameable(&cursor.semantics, declaration) {
        return Err(FeatureError::Failed(
            "This symbol cannot be renamed".to_owned(),
        ));
    }
    let Some(target) = target_at(&cursor, true)? else {
        return Ok(None);
    };
    let hits = collect_hits(workspace, &target, true)?;
    if hits.is_empty() {
        return Ok(None);
    }
    let needs_escape = Name::new(bare_name).keyword().is_some();
    let replacement = if needs_escape && !new_name.starts_with('&') {
        format!("&{bare_name}")
    } else {
        new_name.to_owned()
    };

    let mut by_file: FxHashMap<PathBuf, Vec<TextEdit>> = FxHashMap::default();
    for hit in hits {
        let entry = by_file.entry(hit.path).or_default();
        entry.push(TextEdit {
            range: hit.range,
            new_text: replacement.clone(),
        });
    }

    let mut paths: Vec<PathBuf> = by_file.keys().cloned().collect();
    paths.sort();

    let mut document_edits = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(uri) = uri_of_path(&path) else {
            continue;
        };
        let Some(mut edits) = by_file.remove(&path) else {
            continue;
        };
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        edits.dedup_by_key(|edit| edit.range);
        let version = workspace.document(&path).map(|document| document.version);
        document_edits.push(TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version },
            edits: edits.into_iter().map(Edit::Plain).collect(),
        });
    }

    Ok(Some(WorkspaceEdit {
        document_changes: Some(DocumentChanges::Edits(document_edits)),
        ..WorkspaceEdit::default()
    }))
}

#[derive(Clone, Debug)]
struct Hit {
    path: PathBuf,
    range: lsp_types::Range,
}

#[derive(Clone, PartialEq, Eq)]
struct CacheKey {
    workspace_id: u64,
    revision: u64,
    definitions: Vec<Definition>,
    include_declaration: bool,
}

const REFERENCE_CACHE_CAPACITY: usize = 8;
static REFERENCE_CACHE: Mutex<Vec<(CacheKey, Vec<Hit>)>> = Mutex::new(Vec::new());

fn target_at(cursor: &Cursor<'_>, include_hierarchy: bool) -> FeatureResult<Option<Target>> {
    let Some(named) = cursor.named()? else {
        return Ok(None);
    };
    let semantics = &cursor.semantics;
    match named.definition {
        Definition::Declaration(declaration) => {
            let main = semantics.main_declaration(declaration);
            let Some(found) = semantics.declaration(main) else {
                return Ok(None);
            };
            let mut definitions = Vec::new();
            let mut push = |reference: DeclarationRef| {
                let def = Definition::Declaration(reference);
                if !definitions.contains(&def) {
                    definitions.push(def);
                }
            };
            push(main);
            if main != declaration {
                push(declaration);
            }
            if let Some(counterpart) = semantics.counterpart(main) {
                push(counterpart);
            }
            if let Some(parameter) = semantics.counterpart_parameter(main) {
                push(parameter);
            }
            if include_hierarchy
                && matches!(found.kind, DeclarationKind::Procedure(_))
                && semantics.owner_of_routine(main).is_some()
            {
                let mut root = main;
                for _ in 0..32 {
                    match semantics.inherited_method(root) {
                        Some(parent) => {
                            push(parent);
                            if let Some(body) = semantics.counterpart(parent) {
                                push(body);
                            }
                            root = parent;
                        }
                        None => break,
                    }
                }
                for implemented in semantics.implemented_methods(main) {
                    push(implemented);
                }
                for overridden in semantics.overriding_methods(root, SearchScope::Workspace)? {
                    push(overridden);
                    if let Some(body) = semantics.counterpart(overridden) {
                        push(body);
                    }
                }
            }

            let is_confined = definitions.iter().all(|definition| {
                definition
                    .declaration()
                    .is_some_and(|decl| semantics.is_confined_to_unit(decl))
            });
            let confined_unit = is_confined.then_some(main.unit);
            let confined_part =
                if confined_unit == Some(cursor.unit()) && is_routine_local(semantics, main) {
                    semantics.part_at(cursor.unit(), found.name_token)
                } else {
                    None
                };

            Ok(Some(Target {
                definitions,
                name: found.name,
                confined_unit,
                confined_part,
            }))
        }
        Definition::Unit(unit) => {
            let full_name = cursor.workspace.unit_name(unit);
            let short = full_name.rsplit('.').next().unwrap_or(&full_name);
            Ok(Some(Target {
                definitions: vec![Definition::Unit(unit)],
                name: Name::new(short),
                confined_unit: None,
                confined_part: None,
            }))
        }
        Definition::Builtin(builtin) => Ok(Some(Target {
            definitions: vec![Definition::Builtin(builtin)],
            name: Name::new(builtin.name),
            confined_unit: Some(cursor.unit()),
            confined_part: None,
        })),
        Definition::Result(routine) => Ok(Some(Target {
            definitions: vec![Definition::Result(routine)],
            name: crate::syntax::names::RESULT,
            confined_unit: Some(routine.unit),
            confined_part: semantics
                .declaration(routine)
                .and_then(|decl| semantics.part_at(routine.unit, decl.name_token)),
        })),
        Definition::SelfInstance(ty) => Ok(Some(Target {
            definitions: vec![Definition::SelfInstance(ty)],
            name: crate::syntax::names::SELF,
            confined_unit: Some(cursor.unit()),
            confined_part: None,
        })),
    }
}

fn is_routine_local(semantics: &Semantics<'_>, declaration: DeclarationRef) -> bool {
    let Some(found) = semantics.declaration(declaration) else {
        return false;
    };
    let Some(parent) = found.parent else {
        return false;
    };
    let tree = semantics.tree_of(declaration);
    matches!(
        tree.declarations.get(parent).map(|decl| &decl.kind),
        Some(DeclarationKind::Procedure(routine)) if routine.body.is_some()
    ) && !matches!(found.kind, DeclarationKind::Parameter(_))
}

fn collect_hits(
    workspace: &Workspace,
    target: &Target,
    include_declaration: bool,
) -> FeatureResult<Vec<Hit>> {
    let cache_key = CacheKey {
        workspace_id: workspace.id(),
        revision: workspace.revision(),
        definitions: target.definitions.clone(),
        include_declaration,
    };
    if let Ok(cache) = REFERENCE_CACHE.lock()
        && let Some((_, cached)) = cache.iter().find(|(key, _)| *key == cache_key)
    {
        return Ok(cached.clone());
    }

    let mut candidate_units = if let Some(unit) = target.confined_unit {
        vec![unit]
    } else if target.name.is_empty() {
        Vec::new()
    } else {
        let mut units = workspace.units_containing(&[target.name], SearchScope::Workspace)?;
        // Always include the defining units themselves even if open/unsaved.
        for definition in &target.definitions {
            let unit = match definition {
                Definition::Declaration(decl) => Some(decl.unit),
                Definition::Unit(unit) => Some(*unit),
                _ => None,
            };
            if let Some(unit) = unit
                && !units.contains(&unit)
            {
                units.push(unit);
            }
        }
        units
    };

    if candidate_units.len() > 1 {
        let project_roots: Vec<PathBuf> = workspace
            .model()
            .projects()
            .filter_map(|project| project.file.parent().map(PathBuf::from))
            .collect();
        candidate_units.sort_by_key(|&unit| {
            let path = workspace.unit_path(unit);
            if workspace.document(&path).is_some() {
                0u8
            } else if project_roots.iter().any(|root| path.starts_with(root)) {
                1u8
            } else {
                2u8
            }
        });
    }

    const CHUNK_SIZE: usize = 48;
    let mut all_hits = Vec::new();
    for chunk in candidate_units.chunks(CHUNK_SIZE) {
        workspace.check_cancelled()?;
        let per_unit = workspace.parallel_map(chunk, |&unit| {
            let semantics = Semantics::new(workspace);
            let parsed = workspace.parsed(unit, ParseDepth::Full);
            if !parsed.tokens.iter().any(|token| token.name == target.name) {
                return Ok(Vec::new());
            }
            let parts = match target.confined_part {
                Some(part) if target.confined_unit == Some(unit) => vec![part],
                _ => semantics.parts(unit),
            };
            let mut hits = Vec::new();
            let mut seen_ranges: FxHashSet<FileRange> = FxHashSet::default();
            for part in parts {
                workspace.check_cancelled()?;
                if !part_contains_name(&parsed, part, target.name) {
                    continue;
                }
                let resolution = semantics.resolution(unit, part)?;
                for &(token_index, reference) in &resolution.references {
                    if !target.matches(reference.definition) {
                        continue;
                    }
                    if !include_declaration
                        && matches!(
                            reference.access,
                            Access::Declaration | Access::Implementation
                        )
                    {
                        continue;
                    }
                    let Some(token) = parsed.token(token_index) else {
                        continue;
                    };
                    if token.from_macro || token.start >= token.end {
                        continue;
                    }
                    if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword(_)) {
                        continue;
                    }
                    let range = token.range();
                    if !seen_ranges.insert(range) {
                        continue;
                    }
                    if let Some((path, lsp_range)) = workspace.locate(&parsed, range) {
                        hits.push(Hit {
                            path,
                            range: lsp_range,
                        });
                    }
                }
            }
            Ok(hits)
        })?;

        for unit_hits in per_unit {
            for hit in unit_hits {
                all_hits.push(hit);
                if all_hits.len() >= MAX_REFERENCES {
                    break;
                }
            }
            if all_hits.len() >= MAX_REFERENCES {
                break;
            }
        }
        if all_hits.len() >= MAX_REFERENCES {
            break;
        }
    }
    if let Ok(mut cache) = REFERENCE_CACHE.lock() {
        cache.retain(|(key, _)| {
            key.workspace_id != cache_key.workspace_id || key.revision == cache_key.revision
        });
        if cache.len() >= REFERENCE_CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push((cache_key, all_hits.clone()));
    }
    Ok(all_hits)
}

fn span_contains_name(
    parsed: &crate::syntax::ParsedUnit,
    span: crate::syntax::token::TokenSpan,
    name: Name,
) -> bool {
    let start = span.start.0 as usize;
    let end = (span.end.0 as usize).min(parsed.tokens.len());
    parsed
        .tokens
        .get(start..end)
        .is_some_and(|tokens| tokens.iter().any(|token| token.name == name))
}

fn part_contains_name(parsed: &crate::syntax::ParsedUnit, part: Part, name: Name) -> bool {
    match part {
        Part::Interface => {
            if let Some(unit_name) = &parsed.name
                && unit_name
                    .parts
                    .iter()
                    .filter_map(|&token| parsed.token(token))
                    .any(|token| token.name == name)
            {
                return true;
            }
            parsed
                .interface
                .as_ref()
                .is_some_and(|section| span_contains_name(parsed, section.span, name))
        }
        Part::Body(id) => parsed
            .declarations
            .get(id)
            .is_some_and(|declaration| span_contains_name(parsed, declaration.span, name)),
        Part::Initialization => [parsed.initialization, parsed.finalization]
            .into_iter()
            .flatten()
            .filter_map(|id| parsed.statements.get(id))
            .any(|statement| span_contains_name(parsed, statement.span, name)),
        Part::Implementation => {
            let Some(section) = &parsed.implementation else {
                return false;
            };
            if section
                .uses
                .iter()
                .any(|clause| span_contains_name(parsed, clause.span, name))
            {
                return true;
            }
            if section.declarations.iter().any(|&id| {
                parsed.declarations.get(id).is_some_and(|declaration| {
                    let has_body = matches!(
                        &declaration.kind,
                        DeclarationKind::Procedure(routine) if routine.body.is_some()
                    );
                    !has_body && span_contains_name(parsed, declaration.span, name)
                })
            }) {
                return true;
            }
            if parsed.interface.is_none()
                && let Some(unit_name) = &parsed.name
                && unit_name
                    .parts
                    .iter()
                    .filter_map(|&token| parsed.token(token))
                    .any(|token| token.name == name)
            {
                return true;
            }
            false
        }
    }
}

fn is_renameable(semantics: &Semantics<'_>, declaration: DeclarationRef) -> bool {
    let Some(found) = semantics.declaration(declaration) else {
        return false;
    };
    if found.name.is_empty() {
        return false;
    }
    if let DeclarationKind::Procedure(routine) = &found.kind
        && routine.kind == ProcedureKind::Operator
    {
        return false;
    }
    true
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use lsp_types::{ReferenceContext, WorkDoneProgressParams};

    use super::*;
    use crate::features::test_support::{Fixture, no_progress};

    #[test]
    fn document_highlights_distinguish_reads_and_writes() {
        let source = "\
unit Demo;
interface
implementation
procedure Work;
var
  Count: Integer;
begin
  Count«cursor» := 1;
  Count := Count + 2;
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let highlights =
            document_highlights(fixture.workspace(), &fixture.position("cursor")).unwrap();
        assert_eq!(highlights.len(), 4, "got {highlights:?}");
        assert!(
            highlights
                .iter()
                .any(|item| item.kind == Some(DocumentHighlightKind::WRITE))
        );
        assert!(
            highlights
                .iter()
                .any(|item| item.kind == Some(DocumentHighlightKind::READ))
        );
    }

    #[test]
    fn cross_unit_references_and_rename() {
        let unit_a = "\
unit UnitA;
interface
procedure Greet«cursor»(const Name: string);
implementation
procedure Greet(const Name: string);
begin
end;
end.
";
        let unit_b = "\
unit UnitB;
interface
uses UnitA;
implementation
procedure Run;
begin
  Greet('world');
end;
end.
";
        let fixture = Fixture::new(&[("UnitA.pas", unit_a), ("UnitB.pas", unit_b)]);
        let params = ReferenceParams {
            text_document_position: fixture.position("cursor"),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        };
        let refs = references(fixture.workspace(), &params).unwrap();
        assert_eq!(refs.len(), 3, "expected decl + body + call, got {refs:?}");

        let prepared = prepare_rename(fixture.workspace(), &fixture.position("cursor")).unwrap();
        assert!(prepared.is_some());

        let rename_params = RenameParams {
            text_document_position: fixture.position("cursor"),
            new_name: "SayHello".to_owned(),
            work_done_progress_params: no_progress(),
        };
        let edit = rename(fixture.workspace(), &rename_params)
            .unwrap()
            .expect("expected rename edit");
        let Some(DocumentChanges::Edits(doc_edits)) = edit.document_changes else {
            panic!("expected DocumentChanges::Edits");
        };
        assert_eq!(doc_edits.len(), 2, "expected edits in both units");
        let total_edits: usize = doc_edits.iter().map(|doc| doc.edits.len()).sum();
        assert_eq!(total_edits, 3);
    }
}
