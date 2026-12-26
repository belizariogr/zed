//! What is wrong in a document. The compiler knows more, so this only reports what is certain.

use std::path::Path;

use lsp_types::{Diagnostic, DiagnosticMessage, DiagnosticSeverity, DiagnosticTag, NumberOrString};
use rustc_hash::FxHashSet;

use super::{FeatureResult, FileView, span_in_file};
use crate::{
    project::{
        context::{CompilationContext, UnitOrigin},
        model::AssociationReason,
    },
    syntax::{
        ast::{ParseDepth, SyntaxErrorKind, UnitKind, UsesKind},
        token::{FileRange, TokenIndex, TokenSpan},
    },
    workspace::{ResolvedUse, Workspace},
};

pub const SOURCE: &str = "pascal";

/// Values of [`Diagnostic::code`], which code actions can rely on.
pub const SYNTAX: &str = "syntax";
pub const DIRECTIVE: &str = "directive";
pub const INCLUDE_NOT_FOUND: &str = "include-not-found";
pub const UNIT_NOT_FOUND: &str = "unit-not-found";
/// The server knows the file of the unit, but the compiler does not find it.
pub const UNIT_NOT_IN_SEARCH_PATH: &str = "unit-not-in-search-path";
pub const INACTIVE_CODE: &str = "inactive-code";

/// The diagnostics of one file, without those in its include files.
pub fn diagnostics(workspace: &Workspace, path: &Path) -> FeatureResult<Vec<Diagnostic>> {
    let Some(view) = FileView::of_path(workspace, path)? else {
        return Ok(Vec::new());
    };
    let mut collector = Collector {
        workspace,
        view: &view,
        diagnostics: Vec::new(),
    };
    if !is_library(workspace, path) {
        collector.syntax_errors();
        collector.used_units()?;
    }
    collector.inactive_code();
    workspace.check_cancelled()?;
    Ok(collector.finish(workspace.model().settings.max_diagnostics))
}

/// Nobody wants to see errors in the sources of the installation. Often they come from the options
/// these were compiled with, which are not known.
fn is_library(workspace: &Workspace, path: &Path) -> bool {
    let model = workspace.model();
    if model.roots.iter().any(|root| path.starts_with(root)) {
        return false;
    }
    matches!(
        model.associate(path).reason,
        AssociationReason::FreePascalSources
            | AssociationReason::DelphiSources
            | AssociationReason::Package
    )
}

struct Collector<'a> {
    workspace: &'a Workspace,
    view: &'a FileView,
    diagnostics: Vec<Diagnostic>,
}

impl Collector<'_> {
    fn push(
        &mut self,
        range: FileRange,
        severity: DiagnosticSeverity,
        code: &str,
        message: impl Into<String>,
    ) {
        if range.file != self.view.file {
            return;
        }
        self.diagnostics.push(Diagnostic {
            range: self.view.range(range),
            severity: Some(severity),
            code: Some(NumberOrString::String(code.to_owned())),
            source: Some(SOURCE.to_owned()),
            message: DiagnosticMessage::String(message.into()),
            ..Diagnostic::default()
        });
    }

    /// The worst come first in case there are too many.
    fn finish(self, limit: usize) -> Vec<Diagnostic> {
        let mut diagnostics = self.diagnostics;
        diagnostics.sort_by(|left, right| {
            let key = |diagnostic: &Diagnostic| {
                let is_inactive = diagnostic.tags.is_some();
                (is_inactive, diagnostic.severity, diagnostic.range.start)
            };
            key(left).cmp(&key(right))
        });
        // One mistake can lead to several errors at the same place.
        let mut known = FxHashSet::default();
        diagnostics.retain(|diagnostic| {
            let start = diagnostic.range.start;
            diagnostic.severity != Some(DiagnosticSeverity::ERROR)
                || known.insert((start.line, start.character))
        });
        diagnostics.truncate(limit);
        diagnostics
    }

    fn syntax_errors(&mut self) {
        let parsed = &self.view.parsed;
        let is_incomplete = parsed
            .errors
            .iter()
            .any(|error| error.kind == SyntaxErrorKind::MissingInclude);
        for error in &parsed.errors {
            match error.kind {
                // An include file on its own makes no sense, so its errors do not either.
                SyntaxErrorKind::Syntax if parsed.kind == UnitKind::Fragment => {}
                SyntaxErrorKind::Syntax => {
                    // What is in the missing file may explain the error.
                    let severity = if is_incomplete {
                        DiagnosticSeverity::WARNING
                    } else {
                        DiagnosticSeverity::ERROR
                    };
                    self.push(error.range, severity, SYNTAX, &*error.message);
                }
                SyntaxErrorKind::Directive => self.push(
                    error.range,
                    DiagnosticSeverity::WARNING,
                    DIRECTIVE,
                    &*error.message,
                ),
                SyntaxErrorKind::MissingInclude => self.push(
                    error.range,
                    DiagnosticSeverity::WARNING,
                    INCLUDE_NOT_FOUND,
                    format!(
                        "{}. Add its folder to the include paths of the project or to the setting \
                         `pascal.include_search_paths`.",
                        error.message
                    ),
                ),
            }
        }
    }

    fn used_units(&mut self) -> FeatureResult<()> {
        let view = self.view;
        let uses = self.workspace.used_units(view.unit, ParseDepth::Full);
        self.workspace.check_cancelled()?;
        let context = self.workspace.context(view.unit);
        let sections = [
            (&view.parsed.interface, &uses.interface),
            (&view.parsed.implementation, &uses.implementation),
        ];
        for (section, uses) in sections {
            let Some(section) = section else {
                continue;
            };
            for entry in uses {
                let Some(clause) = section.uses.get(entry.clause) else {
                    continue;
                };
                // Packages, not units.
                if clause.kind == UsesKind::Requires {
                    continue;
                }
                let Some(range) = clause
                    .units
                    .get(entry.index)
                    .and_then(|unit| {
                        let (first, last) = (unit.name.parts.first()?, unit.name.parts.last()?);
                        Some(TokenSpan::new(*first, TokenIndex(last.0 + 1)))
                    })
                    .and_then(|span| span_in_file(&view.parsed, span, view.file))
                else {
                    continue;
                };
                self.used_unit(entry, range, &context);
            }
        }
        Ok(())
    }

    fn used_unit(&mut self, entry: &ResolvedUse, range: FileRange, context: &CompilationContext) {
        let Some(unit) = entry.unit else {
            let (severity, hint) = self.missing_unit_hint(context);
            let message = format!("Cannot find unit {}. {hint}", entry.name);
            self.push(range, severity, UNIT_NOT_FOUND, message);
            return;
        };
        let has_project = self
            .workspace
            .model()
            .associate(&self.workspace.unit_path(self.view.unit))
            .project
            .is_some();
        if entry.origin == Some(UnitOrigin::Workspace) && has_project {
            let path = self.workspace.unit_path(unit);
            let directory = path.parent().unwrap_or(&path).display();
            self.push(
                range,
                DiagnosticSeverity::INFORMATION,
                UNIT_NOT_IN_SEARCH_PATH,
                format!(
                    "The compiler does not find unit {}. Its folder {directory} is not in the \
                     search paths of the project.",
                    entry.name
                ),
            );
        }
    }

    /// Without the libraries, half of the used units is unknown for the same reason.
    fn missing_unit_hint(&self, context: &CompilationContext) -> (DiagnosticSeverity, String) {
        let settings = &context.settings;
        let search_paths = "Add its folder to the search paths of the project or to the setting \
                            `pascal.unit_search_paths`.";
        if settings.dialect.is_delphi() {
            if settings.delphi_sources.is_none() {
                return (
                    DiagnosticSeverity::INFORMATION,
                    format!(
                        "The sources of Delphi are not installed, see the setting \
                         `pascal.delphi_directory`. {search_paths}"
                    ),
                );
            }
        } else if settings.free_pascal.is_none() {
            return (
                DiagnosticSeverity::INFORMATION,
                "The sources of Free Pascal were not found, see the settings \
                 `pascal.lazarus_directory` and `pascal.fpc_source_directory`."
                    .to_owned(),
            );
        } else if !settings.missing_packages.is_empty() {
            return (
                DiagnosticSeverity::WARNING,
                format!(
                    "The project requires packages which were not found: {}.",
                    settings.missing_packages.join(", ")
                ),
            );
        }
        (DiagnosticSeverity::WARNING, search_paths.to_owned())
    }

    /// The editor shows code with this tag faded.
    fn inactive_code(&mut self) {
        for range in &self.view.parsed.inactive_ranges {
            let text = self.view.parsed.text(*range);
            let content = text.trim();
            if content.is_empty() || range.file != self.view.file {
                continue;
            }
            let start = range.start + (text.len() - text.trim_start().len()) as u32;
            self.push(
                FileRange {
                    file: range.file,
                    start,
                    end: start + content.len() as u32,
                },
                DiagnosticSeverity::HINT,
                INACTIVE_CODE,
                "This code is not compiled with the current defines.",
            );
            if let Some(diagnostic) = self.diagnostics.last_mut() {
                diagnostic.tags = Some(vec![DiagnosticTag::UNNECESSARY]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::{features::test_support::TestWorkspace, project::settings::ServerSettings};

    fn found(workspace: &TestWorkspace, name: &str) -> Vec<(String, String, DiagnosticSeverity)> {
        let source = workspace.view(name).source;
        diagnostics(&workspace.workspace, &workspace.path(name))
            .unwrap()
            .into_iter()
            .map(|diagnostic| {
                let range =
                    source.offset(diagnostic.range.start)..source.offset(diagnostic.range.end);
                let Some(NumberOrString::String(code)) = diagnostic.code else {
                    panic!("no code");
                };
                (
                    code,
                    source.text[range].to_owned(),
                    diagnostic.severity.unwrap(),
                )
            })
            .collect()
    }

    fn entry(
        code: &str,
        text: &str,
        severity: DiagnosticSeverity,
    ) -> (String, String, DiagnosticSeverity) {
        (code.to_owned(), text.to_owned(), severity)
    }

    #[test]
    fn problems_of_a_unit() {
        let workspace = TestWorkspace::new(&[
            (
                "a.pas",
                "unit a;\ninterface\nuses b, Missing.Unit1, far;\n{$ifdef NOPE}\n x y \n{$endif}\n\
                 {$I missing.inc}\n{$I part.inc}\nimplementation\nprocedure c; begin x := ; end;\nend.",
            ),
            ("b.pas", "unit b;"),
            ("far/far.pas", "unit far;"),
            ("part.inc", "const = 5;"),
        ]);
        assert_eq!(
            found(&workspace, "a.pas"),
            [
                entry(
                    INCLUDE_NOT_FOUND,
                    "missing.inc",
                    DiagnosticSeverity::WARNING
                ),
                entry(SYNTAX, ";", DiagnosticSeverity::WARNING),
                entry(
                    UNIT_NOT_FOUND,
                    "Missing.Unit1",
                    DiagnosticSeverity::INFORMATION
                ),
                entry(INACTIVE_CODE, "x y", DiagnosticSeverity::HINT),
            ]
        );
        assert_eq!(
            found(&workspace, "part.inc"),
            [entry(SYNTAX, "=", DiagnosticSeverity::WARNING)]
        );
    }

    #[test]
    fn units_outside_of_the_search_path() {
        let workspace = TestWorkspace::new(&[
            (
                "p/main.lpi",
                "<CONFIG><ProjectOptions><Units Count=\"1\"><Unit0><Filename Value=\"main.lpr\"/><IsPartOfProject Value=\"True\"/></Unit0></Units></ProjectOptions></CONFIG>",
            ),
            ("p/main.lpr", "program main; uses far; begin x( end."),
            ("far/far.pas", "unit far;"),
        ]);
        assert_eq!(
            found(&workspace, "p/main.lpr"),
            [
                entry(SYNTAX, "end", DiagnosticSeverity::ERROR),
                entry(
                    UNIT_NOT_IN_SEARCH_PATH,
                    "far",
                    DiagnosticSeverity::INFORMATION
                ),
            ]
        );
    }

    #[test]
    fn the_number_is_limited() {
        let settings = ServerSettings {
            max_diagnostics: 3,
            ..ServerSettings::default()
        };
        let text = format!("program a; begin {} end.", "x := ;\n".repeat(20));
        let workspace = TestWorkspace::with_settings(&[("a.pas", &text)], settings);
        assert_eq!(found(&workspace, "a.pas").len(), 3);
        let workspace = TestWorkspace::new(&[("a.pas", &text)]);
        assert_eq!(found(&workspace, "a.pas").len(), 20);
    }
}
