use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Context as _, Result};
use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::*;
use crate::{
    project::{
        files::path_key,
        projects::ProjectChoice,
        settings::{ServerSettings, SystemEnvironment},
    },
    syntax::{Name, ast::UnitKind},
};

struct Fixture {
    directory: TempDir,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Result<Self> {
        let fixture = Self {
            directory: tempfile::tempdir()?,
        };
        for (path, text) in files {
            fixture.write(path, text)?;
        }
        Ok(fixture)
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("workspace")
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    fn write(&self, path: &str, text: &str) -> Result<()> {
        let path = self.path(path);
        fs::create_dir_all(path.parent().context("no parent")?)?;
        Ok(fs::write(path, text)?)
    }

    fn model(&self) -> ProjectModel {
        ProjectModel::load(
            ServerSettings {
                probe_compiler: false,
                ..ServerSettings::default()
            },
            vec![self.root()],
            SystemEnvironment::isolated(&self.directory.path().join("home")),
        )
    }

    fn workspace(&self) -> Workspace {
        Workspace::new(self.model())
    }

    fn unit(&self, workspace: &Workspace, path: &str) -> UnitKey {
        workspace.root_unit(&self.path(path))
    }

    fn paths(&self, workspace: &Workspace, units: &[UnitKey]) -> Vec<String> {
        units
            .iter()
            .map(|unit| {
                let path = workspace.unit_path(*unit);
                path.strip_prefix(self.root())
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn open(&self, workspace: &mut Workspace, path: &str) -> Result<()> {
        let path = self.path(path);
        let text = fs::read_to_string(&path)?;
        workspace.open_document(&path, 1, text);
        Ok(())
    }

    fn set_text(&self, workspace: &mut Workspace, path: &str, text: &str) {
        let path = self.path(path);
        let version = workspace
            .document(&path)
            .map_or(0, |document| document.version);
        workspace.open_document(&path, version + 1, text);
    }

    fn change_on_disk(
        &self,
        workspace: &mut Workspace,
        path: &str,
        text: Option<&str>,
        change: FileChange,
    ) -> Result<ModelChanges> {
        match text {
            Some(text) => self.write(path, text)?,
            None => fs::remove_file(self.path(path))?,
        }
        Ok(workspace.files_changed(&[(self.path(path), change)]))
    }
}

fn unit(name: &str, uses: &str, interface: &str, implementation: &str) -> String {
    let uses = if uses.is_empty() {
        String::new()
    } else {
        format!("uses {uses};\n")
    };
    format!(
        "unit {name}; {{$mode objfpc}}\ninterface\n{uses}{interface}\nimplementation\n\
         {implementation}\nend.\n"
    )
}

#[test]
fn units_resolve_in_directories_and_in_clauses() -> Result<()> {
    let fixture = Fixture::new(&[
        (
            "app.lpr",
            "program app; uses Main, Other in 'lib/other.pas'; begin end.",
        ),
        (
            "main.pas",
            &unit("Main", "Missing, helper", "", "uses Main;"),
        ),
        ("HELPER.PAS", &unit("Helper", "", "", "")),
        ("lib/other.pas", &unit("Other", "", "", "")),
    ])?;
    let workspace = fixture.workspace();
    let app = fixture.unit(&workspace, "app.lpr");
    let uses = workspace.used_units(app, ParseDepth::Full);
    let names: Vec<_> = uses
        .implementation
        .iter()
        .map(|used| (used.name.to_string(), used.index, used.unit.is_some()))
        .collect();
    assert_eq!(
        names,
        [("Main".to_owned(), 0, true), ("Other".to_owned(), 1, true)]
    );
    let closure = workspace.closure(app)?;
    assert_eq!(
        fixture.paths(&workspace, &closure),
        ["app.lpr", "main.pas", "lib/other.pas", "HELPER.PAS"]
    );
    let main = fixture.unit(&workspace, "main.pas");
    let uses = workspace.used_units(main, ParseDepth::Interface);
    assert_eq!(uses.interface.first().and_then(|used| used.unit), None);
    assert_eq!(uses.implementation.len(), 0);
    assert_eq!(&*workspace.unit_name(main), "Main");
    assert_eq!(
        workspace.unit_key(&fixture.path("main.pas"), &workspace.context(app)),
        main
    );
    Ok(())
}

#[test]
fn open_documents_win_over_files() -> Result<()> {
    let fixture = Fixture::new(&[("a.pas", &unit("a", "", "const OnDisk = 1;", ""))])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    let names = |workspace: &Workspace| -> Vec<String> {
        let parsed = workspace.parsed(a, ParseDepth::Interface);
        parsed
            .declarations
            .iter()
            .map(|(_, declaration)| declaration.name.to_string())
            .collect()
    };
    assert_eq!(names(&workspace), ["ondisk"]);

    let before = workspace.parsed(a, ParseDepth::Full);
    fixture.open(&mut workspace, "a.pas")?;
    assert!(Arc::ptr_eq(&before, &workspace.parsed(a, ParseDepth::Full)));

    let changed = workspace.change_document(
        &fixture.path("a.pas"),
        2,
        &[
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(2, 6), Position::new(2, 12))),
                range_length: None,
                text: "Edited".to_owned(),
            },
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(2, 12), Position::new(2, 12))),
                range_length: None,
                text: "ção".to_owned(),
            },
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(2, 15), Position::new(2, 15))),
                range_length: None,
                text: "X".to_owned(),
            },
        ],
    );
    assert!(changed);
    assert_eq!(names(&workspace), ["editedçãox"]);
    assert_eq!(
        workspace
            .document(&fixture.path("a.pas"))
            .map(|document| document.version),
        Some(2)
    );

    // The file changes while the document is open.
    let revision = workspace.interface_revision();
    let text = unit("a", "", "const Saved = 1;", "");
    fixture.change_on_disk(&mut workspace, "a.pas", Some(&text), FileChange::Changed)?;
    assert_eq!(names(&workspace), ["editedçãox"]);
    assert_eq!(workspace.interface_revision(), revision);
    workspace.close_document(&fixture.path("a.pas"));
    assert_eq!(names(&workspace), ["saved"]);
    assert_ne!(workspace.interface_revision(), revision);
    assert!(!workspace.change_document(&fixture.path("a.pas"), 3, &[]));
    Ok(())
}

#[test]
fn typing_in_a_body_keeps_the_caches_of_other_units() -> Result<()> {
    let body = "procedure Run; begin end;";
    let fixture = Fixture::new(&[
        ("a.pas", &unit("a", "b", "", "")),
        ("b.pas", &unit("b", "", "procedure Run;", body)),
    ])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    let b = fixture.unit(&workspace, "b.pas");
    let calls = AtomicUsize::new(0);
    let all = [
        Dependencies::OwnInterface,
        Dependencies::OwnContent,
        Dependencies::Interfaces,
        Dependencies::OwnContentAndInterfaces,
    ];
    let recomputed = |workspace: &Workspace, unit: UnitKey| -> Result<Vec<Dependencies>> {
        struct Value<const DEPENDENCIES: usize>;
        let mut result = Vec::new();
        for dependencies in all {
            calls.store(0, Ordering::SeqCst);
            let compute = || {
                workspace.parsed(unit, ParseDepth::Interface);
                calls.fetch_add(1, Ordering::SeqCst);
            };
            match dependencies {
                Dependencies::OwnInterface => {
                    drop(workspace.memoize(unit, dependencies, || {
                        compute();
                        Ok(Value::<0>)
                    })?)
                }
                Dependencies::OwnContent => drop(workspace.memoize(unit, dependencies, || {
                    compute();
                    Ok(Value::<1>)
                })?),
                Dependencies::Interfaces => drop(workspace.memoize(unit, dependencies, || {
                    compute();
                    Ok(Value::<2>)
                })?),
                Dependencies::OwnContentAndInterfaces => {
                    drop(workspace.memoize(unit, dependencies, || {
                        compute();
                        Ok(Value::<3>)
                    })?)
                }
            }
            if calls.load(Ordering::SeqCst) > 0 {
                result.push(dependencies);
            }
        }
        Ok(result)
    };
    assert_eq!(recomputed(&workspace, a)?, all);
    assert_eq!(recomputed(&workspace, b)?, all);
    assert_eq!(recomputed(&workspace, a)?, []);

    fixture.set_text(
        &mut workspace,
        "b.pas",
        &unit(
            "b",
            "",
            "{ Runs }  procedure run;",
            "procedure Run; begin Run; end;",
        ),
    );
    assert_eq!(recomputed(&workspace, a)?, []);
    assert_eq!(
        recomputed(&workspace, b)?,
        [
            Dependencies::OwnContent,
            Dependencies::OwnContentAndInterfaces
        ]
    );

    fixture.set_text(
        &mut workspace,
        "b.pas",
        &unit("b", "", "procedure Run(Count: Integer);", body),
    );
    assert_eq!(
        recomputed(&workspace, a)?,
        [
            Dependencies::Interfaces,
            Dependencies::OwnContentAndInterfaces
        ]
    );
    assert_eq!(recomputed(&workspace, b)?, all);
    Ok(())
}

#[test]
fn interface_fingerprints_cover_what_others_see() -> Result<()> {
    let fixture = Fixture::new(&[
        ("a.pas", ""),
        ("types.inc", "type TNumber = Integer;"),
        ("body.inc", "const Hidden = 1;"),
    ])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    fixture.set_text(
        &mut workspace,
        "a.pas",
        "unit a; {$macro on} {$define Size := 5} interface {$I types.inc} const c = 'x'; n = Size;
         implementation {$define Size := 7} {$I body.inc} end.",
    );
    // Both depths have to agree.
    workspace.parsed(a, ParseDepth::Interface);
    let mut revision = workspace.interface_revision();
    workspace.parsed(a, ParseDepth::Full);
    assert_eq!(workspace.interface_revision(), revision);

    let mut changes = |workspace: &mut Workspace, path: &str, text: &str| {
        fixture.set_text(workspace, path, text);
        let current = workspace.interface_revision();
        std::mem::replace(&mut revision, current) != current
    };
    let text = |define: &str, directives: &str, value: &str, end: &str| {
        format!(
            "unit a; {{$macro on}} {{$define Size := {define}}} interface {{$I types.inc}} \
             const {directives} c = '{value}'; n = Size; implementation {{$define Size := 7}} \
             {{$I body.inc}} {end} end."
        )
    };
    assert!(!changes(&mut workspace, "a.pas", &text("5", "", "x", "")));
    assert!(!changes(
        &mut workspace,
        "a.pas",
        &text("5", "", "x", "var X: Integer;")
    ));
    assert!(changes(&mut workspace, "a.pas", &text("5", "", "y", "")));
    assert!(changes(&mut workspace, "a.pas", &text("6", "", "y", "")));
    assert!(changes(
        &mut workspace,
        "a.pas",
        &text("6", "{$SCOPEDENUMS ON}", "y", "")
    ));
    assert!(!changes(&mut workspace, "body.inc", "const Hidden = 2;"));
    assert!(changes(&mut workspace, "types.inc", "type TNumber = Byte;"));
    Ok(())
}

#[test]
fn include_files_belong_to_their_units() -> Result<()> {
    let fixture = Fixture::new(&[
        ("app.lpr", "program app; uses one, two; begin end."),
        (
            "one.pas",
            "unit one; {$I inc/config} interface implementation {$I inc/part.inc} end.",
        ),
        (
            "two.pas",
            "unit two; {$I inc/config.inc} interface implementation end.",
        ),
        (
            "three.pas",
            "unit three; interface implementation {$IFDEF X} {$I inc/part.inc} {$ENDIF} end.",
        ),
        ("inc/config.inc", "{$DEFINE CONFIG}"),
        ("inc/part.inc", "{$I nested.inc} procedure Part; begin end;"),
        ("inc/nested.inc", "const Nested = 1;"),
        ("inc/alone.inc", "const Alone = 1;"),
    ])?;
    let mut workspace = fixture.workspace();
    let owners = |workspace: &Workspace, path: &str| -> Vec<(String, u16)> {
        workspace
            .unit_for_file(&fixture.path(path))
            .into_iter()
            .map(|(unit, index)| {
                let path = fixture.paths(workspace, &[unit]).concat();
                (path, index.0)
            })
            .collect()
    };
    let owned = |path: &str, index| (path.to_owned(), index);
    assert_eq!(owners(&workspace, "one.pas"), [owned("one.pas", 0)]);
    assert_eq!(
        owners(&workspace, "inc/config.inc"),
        [owned("one.pas", 1), owned("two.pas", 1)]
    );
    assert_eq!(owners(&workspace, "inc/part.inc"), [owned("one.pas", 2)]);
    assert_eq!(owners(&workspace, "inc/nested.inc"), [owned("one.pas", 3)]);
    assert_eq!(
        owners(&workspace, "inc/alone.inc"),
        [owned("inc/alone.inc", 0)]
    );
    let alone = fixture.unit(&workspace, "inc/alone.inc");
    assert_eq!(
        workspace.parsed(alone, ParseDepth::Full).kind,
        UnitKind::Fragment
    );
    let including = workspace.units_including(&fixture.path("inc/part.inc"))?;
    assert_eq!(
        fixture.paths(&workspace, &including),
        ["one.pas", "three.pas"]
    );

    // An open unit is the one the user thinks of.
    fixture.open(&mut workspace, "two.pas")?;
    assert_eq!(
        owners(&workspace, "inc/config.inc"),
        [owned("two.pas", 1), owned("one.pas", 1)]
    );
    fixture.set_text(
        &mut workspace,
        "two.pas",
        "unit two; {$I inc/config.inc} interface {$I inc/alone.inc} implementation end.",
    );
    assert_eq!(owners(&workspace, "inc/alone.inc"), [owned("two.pas", 2)]);
    assert_eq!(
        owners(&workspace, "inc/config.inc"),
        [owned("two.pas", 1), owned("one.pas", 1)]
    );
    Ok(())
}

#[test]
fn edits_of_include_files_reach_their_units() -> Result<()> {
    let fixture = Fixture::new(&[
        (
            "one.pas",
            "unit one; interface {$I types.inc} implementation end.",
        ),
        ("types.inc", "type TOne = class end;"),
    ])?;
    let mut workspace = fixture.workspace();
    let one = fixture.unit(&workspace, "one.pas");
    let names = |workspace: &Workspace| -> Vec<String> {
        workspace
            .parsed(one, ParseDepth::Full)
            .declarations
            .iter()
            .map(|(_, declaration)| declaration.name.to_string())
            .collect()
    };
    assert_eq!(names(&workspace), ["tone"]);
    let content = workspace.content_revision(one);
    fixture.set_text(&mut workspace, "types.inc", "type TTwo = class end;");
    assert_eq!(names(&workspace), ["ttwo"]);
    assert_ne!(workspace.content_revision(one), content);
    workspace.close_document(&fixture.path("types.inc"));
    assert_eq!(names(&workspace), ["tone"]);
    fixture.change_on_disk(&mut workspace, "types.inc", None, FileChange::Deleted)?;
    assert_eq!(names(&workspace), [""; 0]);
    fixture.change_on_disk(
        &mut workspace,
        "types.inc",
        Some("type TNew = class end;"),
        FileChange::Created,
    )?;
    assert_eq!(names(&workspace), ["tnew"]);
    Ok(())
}

#[test]
fn created_and_deleted_units_are_noticed() -> Result<()> {
    let fixture = Fixture::new(&[("a.pas", &unit("a", "b, c", "", ""))])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    let found = |workspace: &Workspace| -> Vec<bool> {
        workspace
            .used_units(a, ParseDepth::Interface)
            .interface
            .iter()
            .map(|used| used.unit.is_some())
            .collect()
    };
    assert_eq!(found(&workspace), [false, false]);
    let text = unit("b", "", "", "");
    let revision = workspace.interface_revision();
    // Some systems report every new file as changed.
    fixture.change_on_disk(&mut workspace, "b.pas", Some(&text), FileChange::Changed)?;
    assert_eq!(found(&workspace), [true, false]);
    assert_ne!(workspace.interface_revision(), revision);
    assert_eq!(workspace.workspace_units()?.len(), 2);

    // Saving by replacing the file.
    let revision = workspace.interface_revision();
    fixture.change_on_disk(&mut workspace, "b.pas", Some(&text), FileChange::Created)?;
    assert_eq!(workspace.interface_revision(), revision);

    fs::rename(fixture.path("b.pas"), fixture.path("c.pas"))?;
    workspace.files_changed(&[
        (fixture.path("b.pas"), FileChange::Deleted),
        (fixture.path("c.pas"), FileChange::Created),
    ]);
    assert_eq!(found(&workspace), [false, true]);
    assert_eq!(
        fixture.paths(&workspace, &workspace.workspace_units()?),
        ["a.pas", "c.pas"]
    );
    Ok(())
}

#[test]
fn whole_directories_appear_and_disappear() -> Result<()> {
    let fixture = Fixture::new(&[(
        "app.lpr",
        "program app; {$I lib/x.inc} uses b in 'lib/sub/b.pas'; begin end.",
    )])?;
    let mut workspace = fixture.workspace();
    let app = fixture.unit(&workspace, "app.lpr");
    let count = |workspace: &Workspace| -> Result<(usize, usize, usize)> {
        Ok((
            workspace.closure(app)?.len(),
            workspace.parsed(app, ParseDepth::Full).files.len(),
            workspace.workspace_units()?.len(),
        ))
    };
    assert_eq!(count(&workspace)?, (1, 1, 1));
    fixture.write("lib/sub/b.pas", &unit("b", "", "", ""))?;
    fixture.write("lib/x.inc", "")?;
    workspace.files_changed(&[(fixture.path("lib"), FileChange::Created)]);
    assert_eq!(count(&workspace)?, (2, 2, 2));
    fs::remove_dir_all(fixture.path("lib"))?;
    workspace.files_changed(&[(fixture.path("lib"), FileChange::Deleted)]);
    assert_eq!(count(&workspace)?, (1, 1, 1));
    Ok(())
}

const PROJECT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<CONFIG><ProjectOptions><Version Value="12"/>
<General><MainUnit Value="0"/><Title Value="NAME"/></General>
<BuildModes><Item Name="Default" Default="True"/></BuildModes>
<Units><Unit><Filename Value="NAME.lpr"/><IsPartOfProject Value="True"/></Unit></Units>
</ProjectOptions><CompilerOptions><Version Value="11"/>
<SearchPaths><OtherUnitFiles Value="PATHS"/></SearchPaths>
<Other><CustomOptions Value="OPTIONS"/></Other>
</CompilerOptions></CONFIG>"#;

fn project(name: &str, paths: &str, options: &str) -> String {
    PROJECT
        .replace("NAME", name)
        .replace("PATHS", paths)
        .replace("OPTIONS", options)
}

fn declared_names(workspace: &Workspace, unit: UnitKey) -> Vec<String> {
    workspace
        .parsed(unit, ParseDepth::Interface)
        .declarations
        .iter()
        .map(|(_, declaration)| declaration.name.to_string())
        .collect()
}

#[test]
fn projects_are_switched_and_changed() -> Result<()> {
    let shared = "unit shared; interface const {$IFDEF ONE} One = 1; {$ELSE} Two = 2; {$ENDIF} \
                  implementation end.";
    let fixture = Fixture::new(&[
        ("one/one.lpi", &project("one", "../common", "-dONE")),
        ("one/one.lpr", "program one; uses shared; begin end."),
        ("two/two.lpi", &project("two", "../common", "")),
        ("two/two.lpr", "program two; uses shared, extra; begin end."),
        ("common/shared.pas", shared),
        ("more/extra.pas", &unit("extra", "", "", "")),
    ])?;
    let mut workspace = fixture.workspace();
    let path = fixture.path("common/shared.pas");
    let shared_names = |workspace: &Workspace| {
        let units = workspace.unit_for_file(&path);
        units
            .iter()
            .flat_map(|(unit, _)| declared_names(workspace, *unit))
            .collect::<Vec<_>>()
    };
    let used_by = |workspace: &Workspace, program: &str| {
        let program = fixture.unit(workspace, program);
        let uses = workspace.used_units(program, ParseDepth::Full);
        uses.implementation
            .iter()
            .map(|used| used.unit)
            .collect::<Vec<_>>()
    };
    for (project, name) in [("one/one.lpi", "one"), ("two/two.lpi", "two")] {
        let file = fixture.path(project);
        workspace.update_model(|model| model.select_project(Some(&file)));
        assert_eq!(shared_names(&workspace), [name]);
        let program = project.replace(".lpi", ".lpr");
        assert_eq!(
            used_by(&workspace, &program).first().copied().flatten(),
            Some(fixture.unit(&workspace, "common/shared.pas"))
        );
    }

    // A change of the project file.
    let origin_of_extra = |workspace: &Workspace| {
        let program = fixture.unit(workspace, "two/two.lpr");
        workspace
            .resolve_unit_with_origin(program, "extra", None)
            .map(|(_, origin)| origin)
    };
    assert_eq!(origin_of_extra(&workspace), Some(UnitOrigin::Workspace));
    let changes = fixture.change_on_disk(
        &mut workspace,
        "two/two.lpi",
        Some(&project("two", "../common;../more", "-dONE")),
        FileChange::Changed,
    )?;
    assert!(changes.contexts_changed);
    assert_eq!(shared_names(&workspace), ["one"]);
    assert_eq!(origin_of_extra(&workspace), Some(UnitOrigin::SearchPath));

    // New settings with an equal project keep the keys.
    let before = fixture.unit(&workspace, "common/shared.pas");
    let mut model = fixture.model();
    model.select_project(Some(&fixture.path("two/two.lpi")));
    model.choose(&fixture.path("two/two.lpi"), ProjectChoice::default());
    workspace.replace_model(model);
    assert_eq!(fixture.unit(&workspace, "common/shared.pas"), before);
    assert_eq!(shared_names(&workspace), ["one"]);
    assert_eq!(
        used_by(&workspace, "two/two.lpr").first(),
        Some(&Some(before))
    );
    Ok(())
}

#[test]
fn conditionals_know_declarations_of_used_units() -> Result<()> {
    let fixture = Fixture::new(&[
        (
            "version.pas",
            "unit version; interface uses numbers; const Full = (Major * 100 + 2) * $10; \
             implementation end.",
        ),
        (
            "numbers.pas",
            "unit numbers; interface const Major = 3; implementation end.",
        ),
        (
            "a.pas",
            "unit a; interface uses version, b; const \
             {$IF Full >= 4832} New = 1; {$ELSE} Old = 1; {$ENDIF} \
             {$IF Declared(TThing)} Thing = 1; {$ENDIF} \
             {$IF Declared(numbers.Major)} Wrong = 1; {$ENDIF} \
             {$IF Declared(version.Full)} Right = 1; {$ENDIF} implementation end.",
        ),
        // Uses `a` in turn.
        (
            "b.pas",
            "unit b; interface uses a; {$IF Declared(New) or Declared(Old)} {$ENDIF} \
             type TThing = Byte; implementation end.",
        ),
    ])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    assert_eq!(declared_names(&workspace, a), ["new", "thing", "right"]);
    fixture.set_text(
        &mut workspace,
        "numbers.pas",
        "unit numbers; interface const Major = 2; implementation end.",
    );
    assert_eq!(declared_names(&workspace, a), ["old", "thing", "right"]);
    Ok(())
}

#[test]
fn searches_find_units_and_symbols() -> Result<()> {
    let fixture = Fixture::new(&[
        ("app.lpr", "program app; uses one; begin Print(Value); end."),
        (
            "one.pas",
            &unit(
                "one",
                "",
                "type TPrinter = class procedure Print; end; TKind = (kOne);",
                "uses My.Two;",
            ),
        ),
        (
            "my.two.pas",
            &unit(
                "My.Two",
                "",
                "var Value: Integer; procedure PrintAll;",
                "{$I two.inc}",
            ),
        ),
        ("two.inc", "procedure OnlyInInclude; begin end;"),
        ("unused.pas", &unit("unused", "", "const Print = 1;", "")),
    ])?;
    let mut workspace = fixture.workspace();
    let containing = |workspace: &Workspace, name: &str, scope| -> Result<Vec<String>> {
        let units = workspace.units_containing(&[Name::new(name)], scope)?;
        Ok(fixture.paths(workspace, &units))
    };
    let everywhere = SearchScope::Workspace;
    assert_eq!(
        containing(&workspace, "PRINT", everywhere)?,
        ["app.lpr", "one.pas", "unused.pas"]
    );
    let app = fixture.unit(&workspace, "app.lpr");
    assert_eq!(
        containing(&workspace, "print", SearchScope::Program(app))?,
        ["app.lpr", "one.pas"]
    );
    assert_eq!(
        containing(&workspace, "Value", everywhere)?,
        ["app.lpr", "my.two.pas"]
    );
    assert_eq!(
        containing(&workspace, "OnlyInInclude", everywhere)?,
        ["my.two.pas"]
    );
    fixture.set_text(&mut workspace, "two.inc", "procedure Renamed; begin end;");
    assert_eq!(
        containing(&workspace, "OnlyInInclude", everywhere)?,
        [""; 0]
    );
    assert_eq!(
        containing(&workspace, "Renamed", everywhere)?,
        ["my.two.pas"]
    );

    let two = fixture.unit(&workspace, "my.two.pas");
    let users = workspace.units_using(two, everywhere)?;
    assert_eq!(fixture.paths(&workspace, &users), ["one.pas"]);
    assert_eq!(workspace.closure(app)?.len(), 2);
    assert_eq!(workspace.program_units(app)?.len(), 3);

    let found: Vec<String> = workspace
        .search_symbols("print", 10)?
        .into_iter()
        .map(|symbol| symbol.spelling.to_string())
        .collect();
    assert_eq!(found, ["Print", "Print", "PrintAll", "TPrinter"]);
    let found = workspace.search_symbols("printer.pr", 10)?;
    assert_eq!(found.len(), 1);
    assert_eq!(
        found.first().map(|symbol| symbol.kind),
        Some(UnitSymbolKind::Method)
    );

    let visible = workspace.visible_symbols(app, Name::new("print"))?;
    let units: Vec<_> = visible.iter().map(|found| &*found.unit_name).collect();
    assert_eq!(units, ["unused"]);
    let mut visible: Vec<String> = workspace
        .visible_symbols_with_prefix(app, "K")?
        .iter()
        .chain(&workspace.visible_symbols_with_prefix(app, "Pri")?)
        .map(|found| format!("{}.{}", found.unit_name, found.symbol.spelling))
        .collect();
    visible.sort();
    assert_eq!(visible, ["my.two.PrintAll", "one.kOne", "unused.Print"]);
    Ok(())
}

#[test]
fn values_are_computed_once_and_circles_end() -> Result<()> {
    struct Value(usize);
    let fixture = Fixture::new(&[
        ("a.pas", &unit("a", "b", "", "")),
        ("b.pas", &unit("b", "a", "", "")),
    ])?;
    let workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    let b = fixture.unit(&workspace, "b.pas");
    let calls = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let value = workspace.memoize(a, Dependencies::Interfaces, || {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    Ok(Value(calls.fetch_add(1, Ordering::SeqCst)))
                });
                assert!(value.is_ok_and(|value| value.0 == 0));
            });
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    struct Reachable(Vec<UnitKey>);
    fn reachable(workspace: &Workspace, unit: UnitKey) -> Cancellable<Arc<Reachable>> {
        workspace.memoize(unit, Dependencies::Interfaces, || {
            let mut units = vec![unit];
            let uses = workspace.used_units(unit, ParseDepth::Interface);
            for used in uses.interface.iter().filter_map(|used| used.unit) {
                if !workspace.is_computing::<Reachable>(used) {
                    units.extend(&reachable(workspace, used)?.0);
                }
            }
            Ok(Reachable(units))
        })
    }
    std::thread::scope(|scope| {
        for unit in [a, b, a, b] {
            let workspace = &workspace;
            scope.spawn(move || assert!(reachable(workspace, unit).is_ok()));
        }
    });
    Ok(())
}

#[test]
fn trees_of_whole_units_are_dropped_when_there_are_too_many() -> Result<()> {
    struct Value;
    let body = "procedure Run; begin Run; end;".to_owned();
    let names = ["open", "a", "b", "c", "d", "e", "f"];
    let files: Vec<(String, String)> = names
        .iter()
        .map(|name| {
            (
                format!("{name}.pas"),
                unit(name, "", "procedure Run;", &body),
            )
        })
        .collect();
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&files)?;
    let mut workspace = fixture.workspace();
    fixture.open(&mut workspace, "open.pas")?;
    let units = names.map(|name| fixture.unit(&workspace, &format!("{name}.pas")));
    let [open, first, .., last] = units;

    let open_tree = workspace.parsed(open, ParseDepth::Full);
    let size = workspace.full_tree_size();
    // The open unit does not count, so four of the others fit.
    workspace.parses.full_tree_budget = size * 4 + size / 2;
    let calls = AtomicUsize::new(0);
    let compute = |unit: UnitKey, dependencies: Dependencies| {
        workspace.memoize(unit, dependencies, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Value)
        })
    };
    let first_tree = workspace.parsed(first, ParseDepth::Full);
    compute(first, Dependencies::OwnContent)?;
    for unit in units {
        workspace.parsed(unit, ParseDepth::Full);
    }

    assert!(workspace.full_tree_size() <= size * 6);
    assert!(Arc::ptr_eq(
        &open_tree,
        &workspace.parsed(open, ParseDepth::Full)
    ));
    let last_tree = workspace.parsed(last, ParseDepth::Full);
    assert!(Arc::ptr_eq(
        &last_tree,
        &workspace.parsed(last, ParseDepth::Full)
    ));
    compute(first, Dependencies::OwnContent)?;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let again = workspace.parsed(first, ParseDepth::Full);
    assert!(!Arc::ptr_eq(&first_tree, &again));
    assert_eq!(again.tokens.len(), first_tree.tokens.len());

    // Nothing has changed for other units.
    let revision = workspace.interface_revision();
    for unit in units {
        workspace.parsed(unit, ParseDepth::Full);
    }
    assert_eq!(workspace.interface_revision(), revision);
    Ok(())
}

#[test]
fn edits_cancel_requests() -> Result<()> {
    let fixture = Fixture::new(&[("a.pas", &unit("a", "", "", ""))])?;
    let host = WorkspaceHost::new(fixture.workspace());
    let path = fixture.path("a.pas");
    let is_reading = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let workspace = host.read();
            is_reading.store(true, Ordering::SeqCst);
            while workspace.check_cancelled().is_ok() {
                std::thread::yield_now();
            }
            let items: Vec<usize> = (0..100).collect();
            workspace.parallel_map(&items, |item| Ok(*item)).is_err()
        });
        while !is_reading.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        host.update(|workspace| workspace.open_document(&path, 1, "unit a;"));
        assert!(reader.join().is_ok_and(|was_cancelled| was_cancelled));
    });
    let workspace = host.read();
    assert_eq!(workspace.check_cancelled(), Ok(()));

    let request = RequestToken::default();
    with_request(&request, || {
        assert_eq!(workspace.check_cancelled(), Ok(()));
        request.cancel();
        assert_eq!(workspace.check_cancelled(), Err(Cancelled));
        assert_eq!(
            workspace.parallel_map(&[1], |item| Ok(*item)),
            Err(Cancelled)
        );
    });
    assert_eq!(workspace.check_cancelled(), Ok(()));
    Ok(())
}

#[test]
fn insisting_requests_let_edits_wait_for_a_while() -> Result<()> {
    let fixture = Fixture::new(&[("a.pas", &unit("a", "", "", ""))])?;
    let host = WorkspaceHost::new(fixture.workspace());
    let path = fixture.path("a.pas");
    let patience = std::time::Duration::from_millis(50);
    std::thread::scope(|scope| {
        let workspace = host.read();
        let edit = scope.spawn(|| {
            host.update(|workspace| workspace.open_document(&path, 1, "unit a;"));
        });
        while workspace.check_cancelled().is_ok() {
            std::thread::yield_now();
        }
        let request = RequestToken::default();
        with_request(&request, || {
            assert_eq!(workspace.check_cancelled(), Err(Cancelled));
            let start = std::time::Instant::now();
            request.insist_for(patience);
            while workspace.check_cancelled().is_ok() {
                std::thread::yield_now();
            }
            assert!(start.elapsed() >= patience);

            request.insist_for(patience * 1000);
            assert_eq!(workspace.check_cancelled(), Ok(()));
            request.cancel();
            assert_eq!(workspace.check_cancelled(), Err(Cancelled));
        });
        drop(workspace);
        assert!(edit.join().is_ok());
    });
    assert!(host.read().document(&path).is_some());
    Ok(())
}

#[test]
fn disk_changes_are_found_without_notifications() -> Result<()> {
    let fixture = Fixture::new(&[
        ("a.pas", &unit("a", "", "const A = 1;", "")),
        ("b.pas", &unit("b", "", "const B = 1;", "")),
        ("c.pas", &unit("c", "", "const C = 1;", "")),
    ])?;
    let mut workspace = fixture.workspace();
    let a = fixture.unit(&workspace, "a.pas");
    assert_eq!(declared_names(&workspace, a), ["a"]);
    // Reads `b` and `c` without keeping them.
    workspace.units_containing(&[Name::new("x")], SearchScope::Workspace)?;
    assert_eq!(workspace.outdated_files(), []);
    fixture.write("a.pas", &unit("a", "", "const Longer = 1;", ""))?;
    fixture.write("b.pas", &unit("b", "", "const Longer = 1;", ""))?;
    let mut outdated = workspace.outdated_files();
    outdated.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        outdated,
        [
            (path_key(&fixture.path("a.pas")), FileChange::Changed),
            (path_key(&fixture.path("b.pas")), FileChange::Changed)
        ]
    );
    workspace.files_changed(&outdated);
    assert_eq!(workspace.outdated_files(), []);
    assert_eq!(declared_names(&workspace, a), ["longer"]);
    let found = workspace.units_containing(&[Name::new("longer")], SearchScope::Workspace)?;
    assert_eq!(found.len(), 2);
    Ok(())
}

/// Many threads read what others change. Every reader has to see a consistent state: the units use
/// each other in a circle and all declare the number of the edit.
#[test]
fn concurrent_edits_and_requests() -> Result<()> {
    const UNITS: usize = 12;
    const EDITS: usize = 150;
    const READERS: usize = 6;

    let text = |index: usize, number: usize| {
        unit(
            &format!("u{index}"),
            &format!("u{}, u{}", (index + 1) % UNITS, (index + 5) % UNITS),
            &format!("{{$I common.inc}} const N{index} = {number};"),
            &format!("procedure P{number}; begin end;"),
        )
    };
    let mut files = vec![("common.inc".to_owned(), "type TCommon0 = Byte;".to_owned())];
    files.extend((0..UNITS).map(|index| (format!("u{index}.pas"), text(index, 0))));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&files)?;
    let host = WorkspaceHost::new(fixture.workspace());
    let is_done = AtomicBool::new(false);
    let finished_requests = AtomicUsize::new(0);

    struct Numbers(Vec<String>);
    let numbers = |workspace: &Workspace, unit: UnitKey| -> Cancellable<Arc<Numbers>> {
        workspace.memoize(unit, Dependencies::Interfaces, || {
            let closure = workspace.closure(unit)?;
            let texts = workspace.parallel_map(&closure, |unit| {
                let parsed = workspace.parsed(*unit, ParseDepth::Interface);
                Ok(parsed
                    .declarations
                    .iter()
                    .filter_map(|(_, declaration)| match &declaration.kind {
                        crate::syntax::ast::DeclarationKind::Constant(constant) => {
                            let value = parsed.expressions.get(constant.value?)?;
                            Some(parsed.token_text(value.span.start).to_owned())
                        }
                        _ => None,
                    })
                    .collect::<String>())
            })?;
            Ok(Numbers(texts))
        })
    };
    let request = |workspace: &Workspace, index: usize| -> Cancellable<()> {
        let unit = fixture.unit(workspace, &format!("u{}.pas", index % UNITS));
        let memoized = numbers(workspace, unit)?;
        let revision = workspace.interface_revision();
        let fresh: Vec<String> = workspace
            .closure(unit)?
            .iter()
            .map(|unit| {
                let parsed = workspace.parsed(*unit, ParseDepth::Interface);
                let source = workspace.source(&workspace.unit_path(*unit));
                let is_current = source
                    .zip(parsed.files.first())
                    .is_some_and(|(source, file)| Arc::ptr_eq(&source.text, &file.text));
                assert!(is_current, "the tree belongs to another text");
                let common = parsed.files.get(1).map(|file| file.text.to_string());
                let expected = workspace
                    .source(&fixture.path("common.inc"))
                    .map(|source| source.text.to_string());
                assert_eq!(common, expected);
                let start = parsed.text(FileRange {
                    file: FileIndex::ROOT,
                    start: 0,
                    end: parsed
                        .files
                        .first()
                        .map_or(0, |file| file.text.len() as u32),
                });
                start
                    .split(" = ")
                    .nth(1)
                    .and_then(|rest| rest.split(';').next())
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(memoized.0, fresh);
        assert_eq!(fresh.len(), UNITS);
        assert_eq!(workspace.interface_revision(), revision);
        workspace.units_containing(&[Name::new("P1")], SearchScope::Workspace)?;
        workspace.search_symbols("n", 5)?;
        workspace.unit_for_file(&fixture.path("common.inc"));
        Ok(())
    };
    std::thread::scope(|scope| {
        for reader in 0..READERS {
            let (host, is_done, finished_requests, request) =
                (&host, &is_done, &finished_requests, &request);
            scope.spawn(move || {
                let mut index = reader;
                while !is_done.load(Ordering::SeqCst) {
                    if request(&host.read(), index).is_ok() {
                        finished_requests.fetch_add(1, Ordering::SeqCst);
                        index += 1;
                    }
                }
            });
        }
        for edit in 1..=EDITS {
            let index = edit * 7 % UNITS;
            host.update(|workspace| match edit % 10 {
                0 => fixture.set_text(
                    workspace,
                    "common.inc",
                    &format!("type TCommon{edit} = Byte;"),
                ),
                5 => workspace.close_document(&fixture.path(&format!("u{index}.pas"))),
                _ => fixture.set_text(workspace, &format!("u{index}.pas"), &text(index, edit)),
            });
            if edit % 3 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        is_done.store(true, Ordering::SeqCst);
    });
    assert!(finished_requests.load(Ordering::SeqCst) >= READERS);
    Ok(())
}

#[test]
fn adding_a_folder_reparses_open_units() -> Result<()> {
    let fixture = Fixture::new(&[
        (
            "folder_a/main.pas",
            "unit main; interface uses tools; {$I conf.inc} implementation end.",
        ),
        (
            "folder_b/tools.pas",
            "unit tools; interface const ToolValue = 1; implementation end.",
        ),
        ("folder_b/conf.inc", "const Seen = 1;"),
    ])?;
    let mut workspace = Workspace::new(ProjectModel::load(
        ServerSettings {
            probe_compiler: false,
            ..ServerSettings::default()
        },
        vec![fixture.path("folder_a")],
        SystemEnvironment::isolated(&fixture.directory.path().join("home")),
    ));
    fixture.open(&mut workspace, "folder_a/main.pas")?;
    let main = fixture.unit(&workspace, "folder_a/main.pas");
    assert_eq!(workspace.parsed(main, ParseDepth::Full).files.len(), 1);
    workspace.replace_model(ProjectModel::load(
        ServerSettings {
            probe_compiler: false,
            ..ServerSettings::default()
        },
        vec![fixture.path("folder_a"), fixture.path("folder_b")],
        SystemEnvironment::isolated(&fixture.directory.path().join("home")),
    ));
    let main = fixture.unit(&workspace, "folder_a/main.pas");
    assert!(
        workspace.parsed(main, ParseDepth::Full).files.len() > 1,
        "the include stays missing after the folder is added"
    );
    Ok(())
}

#[test]
fn a_new_file_reported_as_changed_is_found() -> Result<()> {
    let fixture = Fixture::new(&[(
        "src/unit1.pas",
        "unit unit1; interface {$I extra.inc} implementation end.",
    )])?;
    let mut workspace = fixture.workspace();
    fixture.open(&mut workspace, "src/unit1.pas")?;
    let unit = fixture.unit(&workspace, "src/unit1.pas");
    assert_eq!(workspace.parsed(unit, ParseDepth::Full).files.len(), 1);
    fixture.write("include/extra.inc", "const Extra = 1;")?;
    workspace.files_changed(&[(fixture.path("include/extra.inc"), FileChange::Changed)]);
    let unit = fixture.unit(&workspace, "src/unit1.pas");
    assert!(
        workspace.parsed(unit, ParseDepth::Full).files.len() > 1,
        "the new include is ignored when it is reported as changed"
    );
    Ok(())
}
