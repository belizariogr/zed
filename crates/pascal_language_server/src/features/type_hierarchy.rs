//! Ancestors and descendants of classes and interfaces.

use std::path::PathBuf;

use lsp_types::{SymbolKind, TextDocumentPositionParams, TypeHierarchyItem};
use serde::{Deserialize, Serialize};

use super::{FeatureResult, cursor::Cursor, span_in_file, uri_of_path};
use crate::{
    semantics::{DeclarationRef, Definition, Semantics},
    syntax::ast::{DeclarationId, DeclarationKind, ParseDepth, StructureKind},
    workspace::{SearchScope, Workspace},
};

#[derive(Serialize, Deserialize)]
struct ItemData {
    unit_path: PathBuf,
    declaration_index: u32,
}

pub fn prepare_type_hierarchy(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Vec<TypeHierarchyItem>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(Vec::new());
    };
    let Some(named) = cursor.named()? else {
        return Ok(Vec::new());
    };
    let declaration = match named.definition {
        Definition::Declaration(decl) | Definition::SelfInstance(decl) => {
            cursor.semantics.main_declaration(decl)
        }
        _ => return Ok(Vec::new()),
    };
    let Some(found) = cursor.semantics.declaration(declaration) else {
        return Ok(Vec::new());
    };
    if !matches!(found.kind, DeclarationKind::Type(_)) {
        return Ok(Vec::new());
    }
    let ty = cursor.semantics.type_of_declaration(declaration);
    if cursor.semantics.structure_kind(&ty).is_none() {
        return Ok(Vec::new());
    }
    Ok(make_item(workspace, &cursor.semantics, declaration)
        .into_iter()
        .collect())
}

pub fn supertypes(
    workspace: &Workspace,
    item: &TypeHierarchyItem,
) -> FeatureResult<Vec<TypeHierarchyItem>> {
    let Some(declaration) = resolve_item(workspace, item) else {
        return Ok(Vec::new());
    };
    let semantics = Semantics::new(workspace);
    let mut results = Vec::new();
    for ancestor in semantics.direct_ancestors(declaration) {
        workspace.check_cancelled()?;
        let resolved = semantics.resolve_alias(&ancestor);
        if let Some(ancestor_decl) = resolved.declaration()
            && let Some(entry) = make_item(
                workspace,
                &semantics,
                semantics.main_declaration(ancestor_decl),
            )
        {
            results.push(entry);
        }
    }
    Ok(results)
}

pub fn subtypes(
    workspace: &Workspace,
    item: &TypeHierarchyItem,
) -> FeatureResult<Vec<TypeHierarchyItem>> {
    let Some(declaration) = resolve_item(workspace, item) else {
        return Ok(Vec::new());
    };
    let semantics = Semantics::new(workspace);
    let descendants = semantics.direct_descendants(&[declaration], SearchScope::Workspace)?;
    let mut results = Vec::with_capacity(descendants.len());
    for descendant in descendants {
        workspace.check_cancelled()?;
        if let Some(entry) = make_item(
            workspace,
            &semantics,
            semantics.main_declaration(descendant),
        ) {
            results.push(entry);
        }
    }
    results.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(results)
}

fn resolve_item(workspace: &Workspace, item: &TypeHierarchyItem) -> Option<DeclarationRef> {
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
) -> Option<TypeHierarchyItem> {
    let parsed = workspace.parsed(declaration.unit, ParseDepth::Full);
    let found = parsed.declarations.get(declaration.id)?;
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

    let ty = semantics.type_of_declaration(declaration);
    let kind = match semantics.structure_kind(&ty) {
        Some(StructureKind::Interface | StructureKind::DispInterface) => SymbolKind::INTERFACE,
        Some(StructureKind::Record) => SymbolKind::STRUCT,
        _ => SymbolKind::CLASS,
    };
    let data = serde_json::to_value(ItemData {
        unit_path: workspace.unit_path(declaration.unit).to_path_buf(),
        declaration_index: declaration.id.0,
    })
    .ok();
    Some(TypeHierarchyItem {
        name: semantics.spelled_name(declaration),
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
    fn supertypes_and_subtypes_walk_inheritance() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
type
  TAnimal = class
  end;
  TDog«cursor» = class(TAnimal)
  end;
  TPuppy = class(TDog)
  end;
implementation
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let prepared =
            prepare_type_hierarchy(fixture.workspace(), &fixture.position("cursor")).unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].name, "TDog");

        let parents = supertypes(fixture.workspace(), &prepared[0]).unwrap();
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].name, "TAnimal");

        let children = subtypes(fixture.workspace(), &prepared[0]).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "TPuppy");
    }
}
