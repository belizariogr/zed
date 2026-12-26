//! Links to the files which are named in the source: include files, resources and
//! `uses Name in 'file'`.

use std::path::{Path, PathBuf};

use lsp_types::{DocumentLink, Uri};

use super::{FeatureResult, FileView, uri_of_path};
use crate::{
    syntax::token::{FileRange, TokenIndex},
    workspace::Workspace,
};

pub fn document_links(workspace: &Workspace, uri: &Uri) -> FeatureResult<Vec<DocumentLink>> {
    let Some(view) = FileView::new(workspace, uri)? else {
        return Ok(Vec::new());
    };
    let mut links: Vec<(FileRange, PathBuf)> = Vec::new();
    let parsed = &view.parsed;
    for directive in &parsed.directives {
        if directive.range.file != view.file {
            continue;
        }
        let included_file = directive
            .included_file
            .and_then(|file| parsed.files.get(file.0 as usize))
            .map(|file| &file.path);
        if let Some(path) = included_file.or(directive.resolved_path.as_ref()) {
            let text = parsed.text(directive.argument);
            links.push((first_file(directive.argument, text), path.clone()));
        }
    }
    let sections = [&parsed.interface, &parsed.implementation];
    let units = sections
        .into_iter()
        .flatten()
        .flat_map(|section| &section.uses)
        .flat_map(|clause| &clause.units);
    for unit in units {
        workspace.check_cancelled()?;
        let Some((index, token)) = unit
            .in_file
            .and_then(|index| Some((index, parsed.token(index)?)))
            .filter(|(_, token)| token.file == view.file)
        else {
            continue;
        };
        let name = parsed.token_text(index).trim_matches('\'');
        let range = FileRange {
            file: token.file,
            start: token.start + 1,
            end: token.end.saturating_sub(1).max(token.start + 1),
        };
        if let Some(path) = path_in_clause(workspace, &view, &unit.name.parts, name) {
            links.push((range, path));
        }
    }
    links.sort_by_key(|(range, _)| range.start);
    Ok(links
        .into_iter()
        .filter_map(|(range, path)| {
            Some(DocumentLink {
                range: view.range(range),
                target: Some(uri_of_path(&path)?),
                tooltip: None,
                data: None,
            })
        })
        .collect())
}

/// `{$R 'a.res' 'a.rc'}` names the source of the resource too.
fn first_file(argument: FileRange, text: &str) -> FileRange {
    let quote = text
        .chars()
        .next()
        .filter(|character| matches!(character, '\'' | '"'));
    let (start, length) = match quote {
        Some(quote) => {
            let content = text.get(1..).unwrap_or_default();
            (1, content.find(quote).unwrap_or(content.len()))
        }
        None => {
            let is_list = text.contains([' ', '\t']) && text.contains('.');
            let end = is_list
                .then(|| text.find([' ', '\t']))
                .flatten()
                .unwrap_or(text.len());
            (0, end)
        }
    };
    FileRange {
        file: argument.file,
        start: argument.start + start,
        end: argument.start + start + length as u32,
    }
}

fn path_in_clause(
    workspace: &Workspace,
    view: &FileView,
    parts: &[TokenIndex],
    file: &str,
) -> Option<PathBuf> {
    let name: Vec<&str> = parts
        .iter()
        .map(|part| view.parsed.token_text(*part).trim_start_matches('&'))
        .collect();
    let unit = workspace.resolve_unit(view.unit, &name.join("."), Some(file))?;
    let path = workspace.unit_path(unit);
    // Without the file, the unit can still be found somewhere else.
    let file_name = file.rsplit(['/', '\\']).next()?;
    path.file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case(file_name)
        .then(|| <Path as AsRef<Path>>::as_ref(&path).to_path_buf())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::test_support::TestWorkspace;

    #[test]
    fn files_are_linked() {
        let workspace = TestWorkspace::new(&[
            (
                "main.lpr",
                "program main;\n{$i 'sub/a.inc'}\nuses b in 'sub/b.pas', c in 'missing.pas', d;\n\
                 {$R *.lfm}{$I missing.inc}{$R main.res main.rc}\nbegin end.",
            ),
            ("sub/a.inc", ""),
            ("sub/b.pas", "unit b;"),
            ("c.pas", "unit c;"),
            ("d.pas", "unit d;"),
            ("main.lfm", ""),
            ("main.res", ""),
        ]);
        let links = document_links(&workspace.workspace, &workspace.uri("main.lpr")).unwrap();
        let source = workspace.view("main.lpr").source;
        let links: Vec<(String, PathBuf)> = links
            .into_iter()
            .map(|link| {
                let range = source.offset(link.range.start)..source.offset(link.range.end);
                let path = link.target.unwrap().to_file_path().unwrap();
                let path = path.strip_prefix(workspace.root()).unwrap().to_path_buf();
                (source.text[range].to_owned(), path)
            })
            .collect();
        let expected = [
            ("sub/a.inc", "sub/a.inc"),
            ("sub/b.pas", "sub/b.pas"),
            ("*.lfm", "main.lfm"),
            ("main.res", "main.res"),
        ];
        assert_eq!(
            links,
            expected.map(|(text, path)| (text.to_owned(), PathBuf::from(path)))
        );
    }
}
