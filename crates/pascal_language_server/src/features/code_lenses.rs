//! Lines with links above declarations. The editor only asks for them when the user has turned them
//! on.

use std::path::PathBuf;

use lsp_types::{
    CodeLens, Command, Position, ReferenceContext, ReferenceParams, TextDocumentIdentifier,
    TextDocumentPositionParams, Uri, WorkDoneProgressParams,
};
use serde::{Deserialize, Serialize};

use super::{FeatureResult, FileView, references};
use crate::{syntax::ast::DeclarationKind, workspace::Workspace};

#[derive(Serialize, Deserialize)]
struct LensData {
    uri: Uri,
    position: Position,
    unit_path: PathBuf,
}

pub fn code_lenses(workspace: &Workspace, uri: &Uri) -> FeatureResult<Vec<CodeLens>> {
    let Some(view) = FileView::new(workspace, uri)? else {
        return Ok(Vec::new());
    };
    let tree = &*view.parsed;
    let mut lenses = Vec::new();
    for (_, declaration) in tree.declarations.iter() {
        let is_lens_target = match &declaration.kind {
            DeclarationKind::Type(_) => declaration.parent.is_none(),
            DeclarationKind::Procedure(routine) => {
                // Avoid duplicate lenses on both interface declaration and implementation body.
                routine.body.is_none() || declaration.parent.is_none()
            }
            _ => false,
        };
        if !is_lens_target {
            continue;
        }
        let Some(token) = tree.token(declaration.name_token) else {
            continue;
        };
        if token.file != view.file {
            continue;
        }
        let range = view.range(token.range());
        let data = serde_json::to_value(LensData {
            uri: uri.clone(),
            position: range.start,
            unit_path: view.path.clone(),
        })
        .ok();
        lenses.push(CodeLens {
            range,
            command: None,
            data,
        });
    }
    Ok(lenses)
}

/// Counts the references, which is too slow to do for all lenses at once.
pub fn resolve_code_lens(workspace: &Workspace, mut lens: CodeLens) -> FeatureResult<CodeLens> {
    let Some(data) = lens.data.clone() else {
        return Ok(lens);
    };
    let Ok(parsed) = serde_json::from_value::<LensData>(data) else {
        return Ok(lens);
    };
    let params = ReferenceParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier::new(parsed.uri),
            position: parsed.position,
        },
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: Default::default(),
        context: ReferenceContext {
            include_declaration: false,
        },
    };
    let found = references::references(workspace, &params)?;
    let count = found.len();
    let title = if count == 1 {
        "1 reference".to_owned()
    } else {
        format!("{count} references")
    };
    lens.command = Some(Command {
        title,
        command: String::new(),
        arguments: None,
    });
    Ok(lens)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    #[test]
    fn resolves_reference_counts_lazily() {
        let source = "\
unit Demo;
interface
procedure Ping;
implementation
procedure Ping;
begin
end;
procedure Run;
begin
  Ping;
  Ping;
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let lenses = code_lenses(fixture.workspace(), &fixture.files.uri("Demo.pas")).unwrap();
        assert!(!lenses.is_empty());
        let resolved = resolve_code_lens(fixture.workspace(), lenses[0].clone()).unwrap();
        assert_eq!(
            resolved.command.as_ref().map(|c| c.title.as_str()),
            Some("2 references")
        );
    }
}
