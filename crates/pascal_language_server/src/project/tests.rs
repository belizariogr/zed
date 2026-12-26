use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use indoc::indoc;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::{
    context::{CompilationContext, ContextKey, ResolvedUnit, UnitOrigin},
    files::{file_name, map_in_parallel, parent_directory, resolve_path},
    model::{AssociationReason, FileChange, ProjectModel},
    projects::{ProjectChoice, ProjectKind},
    settings::{ServerSettings, SystemEnvironment},
    target::Target,
    tasks::{BuildAction, build_command, check_command, run_command},
    toolchain::{ProblemKind, ToolchainProblem},
};
use crate::syntax::{
    Name,
    ast::{CompilerMode, ModeSwitches},
};

/// The tools, without anything which is not needed to find a unit.
const TOOLS: &[(&str, &str)] = &[
    ("tools/lazarus/lazbuild", ""),
    ("tools/lazarus/ide/version.inc", "'4.0'"),
    (
        "tools/config_lazarus/environmentoptions.xml",
        r#"<CONFIG><EnvironmentOptions>
           <LazarusDirectory Value="../lazarus"/>
           <CompilerFilename Value="../fpc/bin/x86_64-linux/fpc"/>
           <FPCSourceDirectory Value="../fpcsrc"/>
           </EnvironmentOptions></CONFIG>"#,
    ),
    ("tools/config_lazarus/idemake.cfg", "-dLCL\n-dLCLgtk2\n"),
    ("tools/fpc/bin/x86_64-linux/fpc", ""),
    ("tools/fpc/bin/x86_64-linux/fpc.cfg", "-dFROM_CONFIG\n"),
    (
        "tools/fpcsrc/compiler/version.pas",
        "version_nr = '3'; release_nr = '3'; patch_nr = '1';",
    ),
    ("tools/fpcsrc/rtl/inc/systemh.inc", ""),
    ("tools/fpcsrc/rtl/linux/system.pp", "unit system;"),
    ("tools/fpcsrc/rtl/win64/system.pp", "unit system;"),
    ("tools/fpcsrc/rtl/win64/windows.pp", "unit windows;"),
    ("tools/fpcsrc/rtl/unix/sysutils.pp", "unit sysutils;"),
    ("tools/fpcsrc/rtl/win/sysutils.pp", "unit sysutils;"),
    ("tools/fpcsrc/rtl/objpas/objpas.pp", "unit objpas;"),
    ("tools/fpcsrc/rtl/unix/classes.pp", "unit classes;"),
    ("tools/fpcsrc/rtl/win/classes.pp", "unit classes;"),
    ("tools/fpcsrc/packages/fcl-json/fpmake.pp", ""),
    (
        "tools/fpcsrc/packages/fcl-json/src/fpjson.pp",
        "unit fpjson;",
    ),
    ("tools/fpcsrc/packages/fcl-json/src/jsonconf.inc", ""),
    (
        "tools/lazarus/packager/globallinks/lcl-4.0.lpl",
        "$(LazarusDir)/lcl/interfaces/lcl.lpk",
    ),
    (
        "tools/lazarus/packager/globallinks/lclbase-4.0.lpl",
        "$(LazarusDir)/lcl/lclbase.lpk",
    ),
    (
        "tools/lazarus/packager/globallinks/lazutils-1.0.lpl",
        "$(LazarusDir)/components/lazutils/lazutils.lpk",
    ),
    ("tools/lazarus/lcl/forms.pp", "unit Forms;"),
    ("tools/lazarus/lcl/include/form.inc", ""),
    (
        "tools/lazarus/lcl/interfaces/gtk2/interfaces.pas",
        "unit interfaces;",
    ),
    (
        "tools/lazarus/lcl/interfaces/win32/interfaces.pas",
        "unit interfaces;",
    ),
    (
        "tools/lazarus/components/lazutils/lazutf8.pas",
        "unit LazUTF8;",
    ),
    (
        "tools/lazarus/components/lazutils/lazutils.lpk",
        r#"<CONFIG><Package Version="5"><Name Value="LazUtils"/>
           <CompilerOptions><Version Value="11"/><SearchPaths>
           <UnitOutputDirectory Value="lib/$(TargetCPU)-$(TargetOS)"/>
           </SearchPaths></CompilerOptions>
           <Files><Item><Filename Value="lazutf8.pas"/><UnitName Value="LazUTF8"/></Item></Files>
           <UsageOptions><UnitPath Value="$(PkgOutDir)"/></UsageOptions>
           </Package></CONFIG>"#,
    ),
    (
        "tools/lazarus/lcl/lclbase.lpk",
        r#"<CONFIG><Package Version="5"><Name Value="LCLBase"/>
           <CompilerOptions><Version Value="11"/><SearchPaths>
           <IncludeFiles Value="include"/>
           <UnitOutputDirectory Value="units/$(TargetCPU)-$(TargetOS)"/>
           </SearchPaths></CompilerOptions>
           <Files><Item><Filename Value="forms.pp"/><UnitName Value="Forms"/></Item></Files>
           <RequiredPkgs><Item><PackageName Value="LazUtils"/></Item></RequiredPkgs>
           <UsageOptions><UnitPath Value="$(PkgOutDir)"/></UsageOptions>
           </Package></CONFIG>"#,
    ),
    (
        "tools/lazarus/lcl/interfaces/lcl.lpk",
        r#"<CONFIG><Package Version="5"><Name Value="LCL"/>
           <CompilerOptions><Version Value="11"/><SearchPaths>
           <OtherUnitFiles Value="$(LCLWidgetType)"/>
           <UnitOutputDirectory Value="../units/$(TargetCPU)-$(TargetOS)/$(LCLWidgetType)"/>
           </SearchPaths></CompilerOptions>
           <Files>
           <Item><Filename Value="win32/interfaces.pas"/><UnitName Value="Interfaces"/></Item>
           <Item><Filename Value="gtk2/interfaces.pas"/><UnitName Value="Interfaces"/></Item>
           </Files>
           <RequiredPkgs><Item><PackageName Value="LCLBase"/></Item></RequiredPkgs>
           <UsageOptions>
           <CustomOptions Value="-dLCL -dLCL$(LCLWidgetType)"/><UnitPath Value="$(PkgOutDir)"/>
           </UsageOptions>
           </Package></CONFIG>"#,
    ),
];

/// Two build modes for two systems, a listed unit, a search path and a library in a package which
/// only the workspace knows.
const APPLICATION: &[(&str, &str)] = &[
    (
        "work/app/app.lpr",
        "program app; uses Interfaces, Forms, Main;",
    ),
    ("work/app/src/Main.pas", "unit Main;"),
    ("work/app/src/helper.pas", "unit helper;"),
    ("work/app/include/app.inc", ""),
    ("work/shared/Tools.pas", "unit Tools;"),
    ("work/shared/helper.pas", "unit helper;"),
    ("work/libs/charts/charts.pas", "unit charts;"),
    ("work/libs/charts/unix/driver.pas", "unit driver;"),
    ("work/libs/charts/win/driver.pas", "unit driver;"),
    (
        "work/libs/charts/charts.lpk",
        r#"<CONFIG><Package Version="5"><Name Value="Charts"/>
           <CompilerOptions><Version Value="11"/>
           <Conditionals Value="if SrcOS='win' then
  UnitPath := 'win'
else
  UnitPath := 'unix';"/>
           </CompilerOptions>
           <Files><Item><Filename Value="charts.pas"/><UnitName Value="charts"/></Item></Files>
           <UsageOptions><CustomOptions Value="-dWITH_CHARTS"/></UsageOptions>
           </Package></CONFIG>"#,
    ),
    (
        "work/app/app.lpi",
        r#"<CONFIG><ProjectOptions><Version Value="12"/>
           <General><Title Value="Application"/></General>
           <BuildModes>
           <Item Name="Debug" Default="True"/>
           <Item Name="Windows"><CompilerOptions><Version Value="11"/>
           <Target><Filename Value="bin/app"/></Target>
           <SearchPaths><OtherUnitFiles Value="..\shared"/></SearchPaths>
           <CodeGeneration><TargetCPU Value="x86_64"/><TargetOS Value="win64"/></CodeGeneration>
           </CompilerOptions></Item>
           </BuildModes>
           <RunParams><FormatVersion Value="2"/><Modes><Mode Name="default">
           <local><CommandLineParams Value="--name &quot;two words&quot;"/></local>
           </Mode></Modes></RunParams>
           <RequiredPackages>
           <Item><PackageName Value="Charts"/></Item><Item><PackageName Value="LCL"/></Item>
           </RequiredPackages>
           <Units>
           <Unit><Filename Value="app.lpr"/><IsPartOfProject Value="True"/></Unit>
           <Unit><Filename Value="src\main.pas"/><IsPartOfProject Value="True"/>
           <UnitName Value="Main"/></Unit>
           </Units></ProjectOptions>
           <CompilerOptions><Version Value="11"/>
           <Target><Filename Value="bin/debug/app"/></Target>
           <SearchPaths><IncludeFiles Value="include"/>
           <OtherUnitFiles Value="..\Shared;missing"/>
           <UnitOutputDirectory Value="lib/$(TargetCPU)-$(TargetOS)"/></SearchPaths>
           <Other><CustomOptions Value="-dDEBUG_BUILD"/></Other>
           </CompilerOptions></CONFIG>"#,
    ),
];

struct Fixture {
    directory: TempDir,
    settings: ServerSettings,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> io::Result<Self> {
        let fixture = Self {
            directory: tempfile::tempdir()?,
            settings: ServerSettings {
                lazarus_directory: Some("../tools/lazarus".to_owned()),
                lazarus_config_directory: Some("../tools/config_lazarus".to_owned()),
                probe_compiler: false,
                ..ServerSettings::default()
            },
        };
        fs::create_dir_all(fixture.path("work"))?;
        fixture.write(TOOLS)?;
        fixture.write(files)?;
        Ok(fixture)
    }

    fn write(&self, files: &[(&str, &str)]) -> io::Result<()> {
        for (path, content) in files {
            let path = self.path(path);
            fs::create_dir_all(parent_directory(&path))?;
            fs::write(path, content)?;
        }
        Ok(())
    }

    fn path(&self, path: &str) -> PathBuf {
        resolve_path(self.directory.path(), path)
    }

    /// The inverse of [`Self::path`].
    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(self.directory.path())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn model(&self) -> ProjectModel {
        self.model_with(SystemEnvironment::isolated(self.directory.path()))
    }

    fn model_with(&self, environment: SystemEnvironment) -> ProjectModel {
        ProjectModel::load(self.settings.clone(), vec![self.path("work")], environment)
    }

    fn context(&self, model: &ProjectModel, file: &str) -> Arc<CompilationContext> {
        model.associate(&self.path(file)).context
    }

    fn resolve(
        &self,
        context: &Arc<CompilationContext>,
        using_file: &str,
        name: &str,
    ) -> Option<(String, UnitOrigin)> {
        let ResolvedUnit { file, origin, .. } =
            context.resolve_unit(&self.path(using_file), name, None)?;
        Some((self.relative(&file), origin))
    }

    fn directories(&self, directories: &[PathBuf]) -> Vec<String> {
        directories
            .iter()
            .map(|directory| self.relative(directory))
            .collect()
    }
}

fn has_define(context: &CompilationContext, name: &str) -> bool {
    context.settings.defines.is_defined(Name::new(name))
}

fn found(file: &str, origin: UnitOrigin) -> Option<(String, UnitOrigin)> {
    Some((file.to_owned(), origin))
}

#[test]
fn units_are_found_in_the_order_of_the_compiler() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let model = fixture.model();
    assert_eq!(model.toolchain_problems(), Vec::<&ToolchainProblem>::new());
    let context = fixture.context(&model, "work/app/app.lpr");
    let resolve = |using_file: &str, name: &str| fixture.resolve(&context, using_file, name);

    let program = "work/app/app.lpr";
    assert_eq!(
        resolve(program, "MAIN"),
        found("work/app/src/Main.pas", UnitOrigin::ProjectUnit)
    );
    assert_eq!(
        resolve(program, "Tools"),
        found("work/shared/Tools.pas", UnitOrigin::SearchPath)
    );
    // The search path comes before the directory of a listed unit, but a unit prefers its own.
    assert_eq!(
        resolve(program, "helper"),
        found("work/shared/helper.pas", UnitOrigin::SearchPath)
    );
    assert_eq!(
        resolve("work/app/src/Main.pas", "helper"),
        found("work/app/src/helper.pas", UnitOrigin::SameDirectory)
    );
    assert_eq!(
        resolve(program, "Interfaces"),
        found(
            "tools/lazarus/lcl/interfaces/gtk2/interfaces.pas",
            UnitOrigin::Package
        )
    );
    assert_eq!(
        resolve(program, "SysUtils"),
        found("tools/fpcsrc/rtl/unix/sysutils.pp", UnitOrigin::FreePascal)
    );
    assert_eq!(
        resolve(program, "fpJson"),
        found(
            "tools/fpcsrc/packages/fcl-json/src/fpjson.pp",
            UnitOrigin::FreePascal
        )
    );
    assert_eq!(
        resolve(program, "Windows"),
        found("tools/fpcsrc/rtl/win64/windows.pp", UnitOrigin::OtherSystem)
    );
    assert_eq!(resolve(program, "Unknown"), None);

    let in_clause = context.resolve_unit(
        &fixture.path("work/app/app.lpr"),
        "helper",
        Some(r"src\Helper.pas"),
    );
    assert_eq!(
        in_clause.map(|unit| (fixture.relative(&unit.file), unit.origin)),
        found("work/app/src/helper.pas", UnitOrigin::InClause)
    );
    Ok(())
}

#[test]
fn library_units_have_their_own_context() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let model = fixture.model();
    let context = fixture.context(&model, "work/app/app.lpr");
    assert!(has_define(&context, "debug_build"));
    assert!(has_define(&context, "lclgtk2"));
    assert!(has_define(&context, "with_charts"));
    assert!(has_define(&context, "from_config"));

    let program = fixture.path("work/app/app.lpr");
    let forms = context.resolve_unit(&program, "Forms", None);
    let forms = forms.as_ref().map(|unit| &unit.context);
    assert_eq!(
        forms.map(|context| context.settings.name.as_str()),
        Some("LCLBase")
    );
    if let Some(forms) = forms {
        let file = fixture.path("tools/lazarus/lcl/forms.pp");
        assert!(!has_define(&forms, "debug_build"));
        assert_eq!(
            forms.find_include(&file, &file, "Form.inc"),
            Some(fixture.path("tools/lazarus/lcl/include/form.inc"))
        );
        // LCLBase does not require the LCL.
        assert!(forms.resolve_unit(&file, "Interfaces", None).is_none());
        assert_eq!(
            fixture.resolve(forms, "tools/lazarus/lcl/forms.pp", "LazUTF8"),
            found(
                "tools/lazarus/components/lazutils/lazutf8.pas",
                UnitOrigin::Package
            )
        );
        assert_eq!(
            fixture.resolve(forms, "tools/lazarus/lcl/forms.pp", "Classes"),
            found("tools/fpcsrc/rtl/unix/classes.pp", UnitOrigin::FreePascal)
        );
    }

    let json = context.resolve_unit(&program, "fpjson", None);
    let json = json.map(|unit| unit.context);
    assert!(matches!(
        json.as_ref().map(|context| &context.key),
        Some(ContextKey::FreePascal { target, .. }) if target == "x86_64-linux"
    ));
    // Opening the file finds the same context as following a reference to it.
    let associated = fixture.context(&model, "tools/fpcsrc/packages/fcl-json/src/fpjson.pp");
    assert!(json.is_some_and(|context| Arc::ptr_eq(&context, &associated)));
    Ok(())
}

#[test]
fn packages_without_requirements_come_first() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let model = fixture.model();
    let context = fixture.context(&model, "work/app/app.lpr");
    let names: Vec<&str> = context
        .settings
        .packages
        .iter()
        .map(|package| package.name())
        .collect();
    // The search order is the opposite of the build order.
    assert_eq!(names, ["LCL", "LCLBase", "LazUtils", "Charts"]);
    let charts = fixture.context(&model, "work/libs/charts/charts.pas");
    assert_eq!(charts.settings.name, "Charts");
    assert_eq!(
        fixture.resolve(&charts, "work/libs/charts/charts.pas", "Driver"),
        found("work/libs/charts/unix/driver.pas", UnitOrigin::ProjectUnit)
    );
    Ok(())
}

#[test]
fn package_cycles_and_missing_packages_are_tolerated() -> io::Result<()> {
    let package = |name: &str, required: &str| {
        format!(
            r#"<CONFIG><Package Version="5"><Name Value="{name}"/><Files>
               <Item><Filename Value="{name}.pas"/><UnitName Value="{name}"/></Item></Files>
               <RequiredPkgs><Item><PackageName Value="{required}"/></Item></RequiredPkgs>
               </Package></CONFIG>"#
        )
    };
    let fixture = Fixture::new(&[
        ("work/one/one.lpk", &package("one", "two")),
        ("work/one/one.pas", "unit one;"),
        ("work/two/two.lpk", &package("two", "one")),
        ("work/two/two.pas", "unit two;"),
        ("work/three/three.lpk", &package("three", "nowhere")),
        ("work/broken/broken.lpk", "<CONFIG><Package>"),
        ("work/broken/app.lpi", "no xml"),
    ])?;
    let model = fixture.model();
    for (file, other) in [("one", "two"), ("two", "one")] {
        let using_file = format!("work/{file}/{file}.pas");
        let context = fixture.context(&model, &using_file);
        assert_eq!(context.settings.name, file);
        assert_eq!(
            fixture.resolve(&context, &using_file, other),
            found(&format!("work/{other}/{other}.pas"), UnitOrigin::Package)
        );
    }
    let problems: Vec<(String, Option<ProjectKind>, usize)> = model
        .summaries()
        .into_iter()
        .map(|project| {
            (
                file_name(&project.file),
                project.kind,
                project.problems.len(),
            )
        })
        .collect();
    let package = Some(ProjectKind::LazarusPackage);
    assert_eq!(
        problems,
        [
            ("app.lpi".to_owned(), None, 1),
            ("broken.lpk".to_owned(), None, 1),
            ("one.lpk".to_owned(), package, 0),
            ("three.lpk".to_owned(), package, 1),
            ("two.lpk".to_owned(), package, 0),
        ]
    );
    Ok(())
}

#[test]
fn build_modes_select_the_target() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let mut model = fixture.model();
    let file = fixture.path("work/app/app.lpi");
    let program = "work/app/app.lpr";
    let choice = ProjectChoice {
        build_mode: Some("windows".to_owned()),
        target: None,
    };
    assert!(model.choose(&file, choice.clone()));
    assert!(!model.choose(&file, choice));

    let context = fixture.context(&model, program);
    assert_eq!(context.settings.target, Target::new("x86_64", "win64"));
    assert!(!has_define(&context, "debug_build"));
    assert!(has_define(&context, "lclwin32"));
    assert_eq!(
        fixture.resolve(&context, program, "Interfaces"),
        found(
            "tools/lazarus/lcl/interfaces/win32/interfaces.pas",
            UnitOrigin::Package
        )
    );
    assert_eq!(
        fixture.resolve(&context, program, "Windows"),
        found("tools/fpcsrc/rtl/win64/windows.pp", UnitOrigin::FreePascal)
    );
    let driver = context
        .resolve_unit(&fixture.path(program), "charts", None)
        .and_then(|charts| charts.context.resolve_unit(&charts.file, "driver", None));
    assert_eq!(
        driver.map(|unit| fixture.relative(&unit.file)).as_deref(),
        Some("work/libs/charts/win/driver.pas")
    );
    let project = model.project(&file);
    assert_eq!(
        project
            .and_then(|project| project.executable.as_deref())
            .map(|executable| fixture.relative(executable))
            .as_deref(),
        Some("work/app/bin/app.exe")
    );
    Ok(())
}

#[test]
fn commands_build_and_run_projects() -> anyhow::Result<()> {
    let mut fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[
        ("work/tool/tool.pas", "program tool; begin end."),
        (
            "work/tool/tool.lpr",
            "program tool; uses tool2 in 'src/tool2.pas'; begin end.",
        ),
    ])?;
    fixture.settings.project_file = Some("app/app.lpi".to_owned());
    fixture.settings.defines = vec!["FROM_SETTINGS".to_owned()];
    let model = fixture.model();
    let project = model
        .selected_project()
        .ok_or_else(|| anyhow::anyhow!("the project in the settings is not selected"))?;
    let command = build_command(project, model.toolchain(), BuildAction::Rebuild)?;
    assert_eq!(
        fixture.relative(Path::new(&command.program)),
        "tools/lazarus/lazbuild"
    );
    let arguments: Vec<String> = command
        .arguments
        .iter()
        .map(|argument| {
            argument
                .replace(&fixture.directory.path().display().to_string(), "")
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(
        arguments,
        [
            "--quiet",
            "--primary-config-path=/tools/config_lazarus",
            "--build-all",
            "--build-mode=Debug",
            "/work/app/app.lpi",
        ]
    );
    if cfg!(target_os = "linux") {
        let command = run_command(project)?;
        assert_eq!(
            fixture.relative(Path::new(&command.program)),
            "work/app/bin/debug/app"
        );
        assert_eq!(command.arguments, ["--name", "two words"]);
    }

    let unit = fixture.path("work/app/src/helper.pas");
    let command = check_command(
        &model.associate(&unit).context,
        Some(project),
        model.toolchain(),
        &unit,
        Path::new("/output"),
    )?;
    for argument in [
        "-Mobjfpc",
        "-dfrom_settings",
        "-FU/output",
        &unit.display().to_string(),
    ] {
        assert!(command.arguments.iter().any(|other| other == argument));
    }
    let unit_directories: Vec<&String> = command
        .arguments
        .iter()
        .filter(|argument| argument.starts_with("-Fu"))
        .collect();
    assert_eq!(unit_directories.len(), 1);
    assert!(
        unit_directories[0]
            .split(';')
            .any(|directory| Path::new(directory) == fixture.path("work/app/src"))
    );

    let program = model
        .project(&fixture.path("work/tool/tool.lpr"))
        .ok_or_else(|| anyhow::anyhow!("the program was not found"))?;
    assert_eq!(program.kind, ProjectKind::Program);
    let command = build_command(program, model.toolchain(), BuildAction::Build)?;
    assert!(command.arguments.contains(&"-dfrom_settings".to_owned()));
    assert!(!command.arguments.contains(&"-dfrom_config".to_owned()));
    assert_eq!(
        fixture.relative(Path::new(&command.program)),
        "tools/fpc/bin/x86_64-linux/fpc"
    );
    assert_eq!(command.working_directory, fixture.path("work/tool"));
    assert_eq!(
        command.arguments.last().map(String::as_str),
        Some("tool.lpr")
    );
    Ok(())
}

#[test]
fn files_belong_to_projects_and_packages() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[
        (
            "work/other/other.lpr",
            "program other; uses Tools in '../shared/Tools.pas';",
        ),
        ("work/other/deep/down/some.pas", "unit some;"),
        ("work/single/loose.pas", "unit loose;"),
        ("elsewhere/outside.lpr", "program outside;"),
        ("elsewhere/sub/unit1.pas", "unit unit1;"),
        ("nowhere/unit1.pas", "unit unit1;"),
    ])?;
    let mut model = fixture.model();
    let associate = |model: &ProjectModel, file: &str| {
        let association = model.associate(&fixture.path(file));
        (
            association.project.map(|project| file_name(&project.file)),
            association.reason,
        )
    };
    let expected = |project: &str, reason| (Some(project.to_owned()), reason);

    for (file, project, reason) in [
        ("work/app/app.lpr", "app.lpi", AssociationReason::MainSource),
        (
            "work/app/src/Main.pas",
            "app.lpi",
            AssociationReason::Listed,
        ),
        (
            "work/app/src/helper.pas",
            "app.lpi",
            AssociationReason::SearchPath,
        ),
        (
            "work/shared/helper.pas",
            "app.lpi",
            AssociationReason::SearchPath,
        ),
        (
            "work/shared/Tools.pas",
            "other.lpr",
            AssociationReason::Listed,
        ),
        (
            "work/libs/charts/charts.pas",
            "charts.lpk",
            AssociationReason::Package,
        ),
        (
            "work/other/deep/down/some.pas",
            "other.lpr",
            AssociationReason::NearestProject,
        ),
        (
            "elsewhere/sub/unit1.pas",
            "outside.lpr",
            AssociationReason::NearestProject,
        ),
    ] {
        assert_eq!(associate(&model, file), expected(project, reason), "{file}");
    }
    for (file, reason) in [
        ("work/single/loose.pas", AssociationReason::None),
        ("nowhere/unit1.pas", AssociationReason::None),
        (
            "tools/fpcsrc/rtl/unix/sysutils.pp",
            AssociationReason::FreePascalSources,
        ),
    ] {
        assert_eq!(associate(&model, file), (None, reason), "{file}");
    }
    let forms = model.associate(&fixture.path("tools/lazarus/lcl/forms.pp"));
    assert_eq!(forms.reason, AssociationReason::Package);
    assert_eq!(forms.context.settings.name, "LCLBase");

    let candidates: Vec<String> = model
        .associate(&fixture.path("work/shared/Tools.pas"))
        .candidates
        .iter()
        .map(|candidate| file_name(&candidate.project.file))
        .collect();
    assert_eq!(candidates, ["other.lpr", "app.lpi"]);
    assert!(model.select_project(Some(&fixture.path("work/app/app.lpi"))));
    assert_eq!(
        associate(&model, "work/shared/Tools.pas"),
        expected("app.lpi", AssociationReason::Selected)
    );
    // A selection does not capture the files of others.
    assert_eq!(
        associate(&model, "work/other/other.lpr"),
        expected("other.lpr", AssociationReason::MainSource)
    );
    assert_eq!(
        associate(&model, "work/single/loose.pas"),
        expected("app.lpi", AssociationReason::OnlyProject)
    );
    Ok(())
}

#[test]
fn changes_on_disk_replace_only_what_they_affect() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[("work/other/other.lpr", "program other;")])?;
    let mut model = fixture.model();
    let program = "work/app/app.lpr";
    let old = fixture.context(&model, program);
    let other = fixture.context(&model, "work/other/other.lpr");
    assert_eq!(fixture.resolve(&old, program, "Added"), None);

    fixture.write(&[("work/shared/added.pas", "unit added;")])?;
    let changes =
        model.files_changed(&[(fixture.path("work/shared/added.pas"), FileChange::Created)]);
    assert!(!changes.contexts_changed && !changes.requires_reload);
    assert_eq!(
        fixture.resolve(&old, program, "Added"),
        found("work/shared/added.pas", UnitOrigin::SearchPath)
    );

    // Saving a project without a relevant change keeps its context.
    let project_file = fixture.path("work/app/app.lpi");
    let text = fs::read_to_string(&project_file)?;
    fs::write(&project_file, text.replace("two words", "three words"))?;
    let changes = model.files_changed(&[(project_file.clone(), FileChange::Changed)]);
    assert!(!changes.contexts_changed);
    assert!(Arc::ptr_eq(&old, &fixture.context(&model, program)));

    fs::write(&project_file, text.replace("DEBUG_BUILD", "OTHER_BUILD"))?;
    let changes = model.files_changed(&[(project_file, FileChange::Changed)]);
    assert!(changes.contexts_changed);
    let new = fixture.context(&model, program);
    assert!(has_define(&new, "other_build"));
    assert!(Arc::ptr_eq(
        &other,
        &fixture.context(&model, "work/other/other.lpr")
    ));

    let package = fixture.path("work/libs/charts/charts.lpk");
    let text = fs::read_to_string(&package)?;
    fs::write(&package, text.replace("WITH_CHARTS", "WITH_NEW_CHARTS"))?;
    let changes = model.files_changed(&[(package.clone(), FileChange::Changed)]);
    assert!(changes.contexts_changed);
    let new = fixture.context(&model, program);
    assert!(has_define(&new, "with_new_charts"));

    fs::remove_file(&package)?;
    model.files_changed(&[(package, FileChange::Deleted)]);
    let new = fixture.context(&model, program);
    assert_eq!(new.settings.missing_packages, ["Charts"]);

    let config = fixture.path("tools/config_lazarus/environmentoptions.xml");
    let changes = model.files_changed(&[(config, FileChange::Changed)]);
    assert!(changes.requires_reload);
    Ok(())
}

#[test]
fn delphi_projects_are_understood_without_delphi() -> io::Result<()> {
    let fixture = Fixture::new(&[
        (
            "work/desk/Desk.dproj",
            indoc! {r#"
                <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
                  <PropertyGroup>
                    <MainSource>Desk.dpr</MainSource>
                    <ProjectVersion>18.8</ProjectVersion>
                    <Config Condition="'$(Config)'==''">Debug</Config>
                    <Platform Condition="'$(Platform)'==''">Win32</Platform>
                    <Base>True</Base>
                  </PropertyGroup>
                  <PropertyGroup Condition="'$(Base)'!=''">
                    <DCC_UnitSearchPath>..\common;$(DCC_UnitSearchPath)</DCC_UnitSearchPath>
                    <DCC_Define>DESKTOP;$(DCC_Define)</DCC_Define>
                    <DCC_Namespace>System;Vcl;Winapi;$(DCC_Namespace)</DCC_Namespace>
                  </PropertyGroup>
                  <ItemGroup>
                    <DelphiCompile Include="$(MainSource)"><MainSource>MainSource</MainSource></DelphiCompile>
                    <DCCReference Include="uMain.pas"><Form>MainForm</Form></DCCReference>
                    <DCCReference Include="..\moved\uMoved.pas"/>
                    <BuildConfiguration Include="Base"><Key>Base</Key></BuildConfiguration>
                    <BuildConfiguration Include="Debug"><Key>Cfg_1</Key><CfgParent>Base</CfgParent></BuildConfiguration>
                  </ItemGroup>
                </Project>
            "#},
        ),
        (
            "work/desk/Desk.dpr",
            "program Desk; uses Vcl.Forms, uMain in 'uMain.pas';",
        ),
        ("work/desk/uMain.pas", "unit uMain;"),
        ("work/desk/near.pas", "unit near;"),
        ("work/common/uCommon.pas", "unit uCommon;"),
        ("work/new place/uMoved.pas", "unit uMoved;"),
    ])?;
    let model = fixture.model();
    let problems: Vec<ProblemKind> = model
        .toolchain_problems()
        .iter()
        .map(|problem| problem.kind)
        .collect();
    assert_eq!(problems, [ProblemKind::DelphiNotFound]);
    let program = "work/desk/Desk.dpr";
    let association = model.associate(&fixture.path(program));
    assert_eq!(association.reason, AssociationReason::MainSource);
    let context = association.context;
    let settings = &context.settings;
    assert!(settings.dialect.is_delphi());
    assert_eq!(settings.mode, CompilerMode::DelphiUnicode);
    assert!(settings.switches.contains(ModeSwitches::UNICODE_STRINGS));
    assert_eq!(settings.target, Target::new("i386", "win32"));
    assert!(has_define(&context, "DESKTOP"));
    assert!(has_define(&context, "MSWINDOWS"));
    assert!(!has_define(&context, "FPC"));
    assert_eq!(
        fixture.directories(&settings.unit_directories),
        ["work/common"]
    );

    for (name, file, origin) in [
        ("uMain", "work/desk/uMain.pas", UnitOrigin::ProjectUnit),
        ("near", "work/desk/near.pas", UnitOrigin::SearchPath),
        ("uCommon", "work/common/uCommon.pas", UnitOrigin::SearchPath),
        ("uMoved", "work/new place/uMoved.pas", UnitOrigin::Workspace),
        (
            "System.SysUtils",
            "tools/fpcsrc/rtl/win/sysutils.pp",
            UnitOrigin::StandIn,
        ),
        (
            "SysUtils",
            "tools/fpcsrc/rtl/win/sysutils.pp",
            UnitOrigin::StandIn,
        ),
        (
            "Vcl.Forms",
            "tools/lazarus/lcl/forms.pp",
            UnitOrigin::StandIn,
        ),
        ("Forms", "tools/lazarus/lcl/forms.pp", UnitOrigin::StandIn),
    ] {
        assert_eq!(
            fixture.resolve(&context, program, name),
            found(file, origin),
            "{name}"
        );
    }
    let forms = context.resolve_unit(&fixture.path(program), "Vcl.Forms", None);
    // The stand-in is still code for Free Pascal.
    assert!(forms.is_some_and(|unit| has_define(&unit.context, "FPC")));

    let project = model.project(&fixture.path("work/desk/Desk.dproj"));
    let missing: Vec<&str> = project
        .iter()
        .flat_map(|project| &project.units)
        .filter(|unit| !unit.exists)
        .map(|unit| unit.name.as_str())
        .collect();
    assert_eq!(missing, ["uMoved"]);
    Ok(())
}

#[test]
fn visible_units_are_what_resolution_finds() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let model = fixture.model();
    let program = "work/app/app.lpr";
    let context = fixture.context(&model, program);
    let units = context.visible_units();
    for unit in &units {
        assert_eq!(
            fixture.resolve(&context, program, &unit.name),
            found(&fixture.relative(&unit.file), unit.origin),
            "{}",
            unit.name
        );
    }
    let mut names: Vec<&str> = units.iter().map(|unit| unit.name.as_str()).collect();
    names.sort_by_key(|name| name.to_lowercase());
    assert_eq!(
        names,
        [
            "charts",
            "classes",
            "driver",
            "Forms",
            "fpjson",
            "helper",
            "Interfaces",
            "LazUTF8",
            "Main",
            "objpas",
            "system",
            "sysutils",
            "Tools",
        ]
    );
    Ok(())
}

#[test]
fn files_without_project_are_classified() -> io::Result<()> {
    let fixture = Fixture::new(&[
        ("work/a/shared.pas", "unit shared; {$IFDEF FPC}{$ENDIF}"),
        ("work/a/lazarus.pas", "{$mode objfpc} unit lazarus;"),
        ("work/a/old.pas", "unit old;"),
        ("work/a/old.dfm", ""),
        ("work/a/plain.pas", "unit plain; {$I config.inc}"),
        ("work/b/config.inc", ""),
    ])?;
    let model = fixture.model();
    let mode = |file: &str| {
        let settings = &fixture.context(&model, file).settings;
        (settings.dialect.is_delphi(), settings.mode)
    };
    assert_eq!(mode("work/a/shared.pas"), (false, CompilerMode::Delphi));
    assert_eq!(mode("work/a/lazarus.pas"), (false, CompilerMode::ObjFpc));
    assert_eq!(mode("work/a/plain.pas"), (false, CompilerMode::ObjFpc));
    assert!(mode("work/a/old.pas").0);

    let context = fixture.context(&model, "work/a/plain.pas");
    assert!(has_define(&context, "LCLgtk2"));
    let file = fixture.path("work/a/plain.pas");
    assert_eq!(
        context.find_include(&file, &file, "config.inc"),
        Some(fixture.path("work/b/config.inc"))
    );
    assert_eq!(
        fixture.resolve(&context, "work/a/plain.pas", "Forms"),
        found("tools/lazarus/lcl/forms.pp", UnitOrigin::Package)
    );
    Ok(())
}

#[test]
fn settings_extend_all_projects() -> io::Result<()> {
    let mut fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[
        ("work/vendor/deep/er/vendor.pas", "unit vendor;"),
        ("work/generated/skipped.lpr", "program skipped;"),
    ])?;
    fixture.settings.unit_search_paths = vec!["vendor/**".to_owned(), "absent".to_owned()];
    fixture.settings.defines = vec!["FROM_SETTINGS".to_owned()];
    fixture.settings.build_mode = Some("Windows".to_owned());
    fixture.settings.project_file = Some("absent.lpi".to_owned());
    fixture.settings.excluded_directories = vec!["generated".to_owned()];
    let model = fixture.model();
    let context = fixture.context(&model, "work/app/app.lpr");
    assert!(has_define(&context, "from_settings"));
    assert_eq!(context.settings.target.to_string(), "x86_64-win64");
    assert_eq!(
        fixture.resolve(&context, "work/app/app.lpr", "vendor"),
        found("work/vendor/deep/er/vendor.pas", UnitOrigin::SearchPath)
    );
    let problems = model.problems();
    assert_eq!(problems.len(), 2, "{problems:#?}");
    assert!(
        model
            .project(&fixture.path("work/generated/skipped.lpr"))
            .is_none()
    );
    Ok(())
}

#[test]
fn damaged_project_files_do_no_harm() -> io::Result<()> {
    let desktop = r#"<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
        <PropertyGroup Condition="'$(Config)'=='Debug' or '$(Base)'!=''">
        <DCC_UnitSearchPath>..\a;$(DCC_UnitSearchPath)</DCC_UnitSearchPath><MainSource>é.dpr</MainSource>
        </PropertyGroup><Import Project="x.optset" Condition="Exists('x.optset')"/>
        <ItemGroup><DCCReference Include="..\é\b.pas"/></ItemGroup></Project>"#;
    let fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[("work/desk/desk.dproj", desktop)])?;
    let program = "work/app/app.lpr";
    for file in [
        "work/app/app.lpi",
        "work/libs/charts/charts.lpk",
        "work/desk/desk.dproj",
        "tools/lazarus/lcl/interfaces/lcl.lpk",
        "tools/config_lazarus/environmentoptions.xml",
        "tools/fpc/bin/x86_64-linux/fpc.cfg",
    ] {
        let path = fixture.path(file);
        let content = fs::read(&path)?;
        for start in (0..content.len()).step_by(41) {
            let (before, after) = content.split_at(start);
            for damaged in [
                before.to_vec(),
                [before, after.get(7..).unwrap_or_default()].concat(),
                [before, b"</\xff<&#0;$(", after].concat(),
            ] {
                fs::write(&path, damaged)?;
                let model = fixture.model();
                let context = fixture.context(&model, program);
                assert!(
                    context
                        .resolve_unit(&fixture.path(program), "charts", None)
                        .is_some(),
                    "{file} damaged at {start}"
                );
            }
        }
        fs::write(&path, content)?;
    }
    Ok(())
}

/// Every unit that was installed in compiled form has a source.
/// `PASCAL_LAZARUS_DIRECTORY` is the folder of a Lazarus with configured Free Pascal sources.
#[test]
#[ignore = "needs an installation of Lazarus"]
fn installed_units_have_sources() -> anyhow::Result<()> {
    let settings = ServerSettings {
        lazarus_directory: Some(std::env::var("PASCAL_LAZARUS_DIRECTORY")?),
        ..ServerSettings::default()
    };
    let workspace = tempfile::tempdir()?;
    let model = ProjectModel::load(
        settings,
        vec![workspace.path().to_path_buf()],
        SystemEnvironment::current(),
    );
    let installation = model.installation();
    let target = &installation.toolchain.default_target;
    let sources = installation
        .free_pascal(target)
        .ok_or_else(|| anyhow::anyhow!("the sources of Free Pascal were not found"))?;
    let names: Vec<&String> = sources.installed.units.keys().collect();
    assert!(names.len() > 100, "{} installed units", names.len());
    let missing: Vec<&String> = map_in_parallel(&names, |name| {
        sources
            .unit(name, &installation.directories)
            .is_none_or(|unit| !unit.is_available)
    })
    .into_iter()
    .zip(names)
    .filter_map(|(is_missing, name)| is_missing.then_some(name))
    .collect();
    assert_eq!(missing, Vec::<&String>::new());
    Ok(())
}

#[test]
fn project_compiler_checks_reach_ifopt() -> io::Result<()> {
    let fixture = Fixture::new(&[
        (
            "work/checked/checked.lpr",
            "program checked;\n{$IFOPT R+}uses SysUtils;{$ENDIF}\nbegin end.",
        ),
        (
            "work/checked/checked.lpi",
            r#"<CONFIG><ProjectOptions><Version Value="12"/>
           <Units><Unit><Filename Value="checked.lpr"/><IsPartOfProject Value="True"/></Unit></Units>
           </ProjectOptions>
           <CompilerOptions><Version Value="11"/>
           <CodeGeneration><Checks><RangeChecks Value="True"/></Checks></CodeGeneration>
           </CompilerOptions></CONFIG>"#,
        ),
    ])?;
    let model = fixture.model();
    let context = fixture.context(&model, "work/checked/checked.lpr");
    assert!(
        context
            .settings
            .letter_switches
            .iter()
            .any(|&(letter, enabled)| letter == 'R' && enabled)
    );
    Ok(())
}

#[test]
fn lazarus_session_selects_the_active_build_mode() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    fixture.write(&[(
        "work/app/app.lps",
        r#"<CONFIG><ProjectSession><BuildModes Active="Windows"/></ProjectSession></CONFIG>"#,
    )])?;
    let model = fixture.model();
    let project = model
        .project(&fixture.path("work/app/app.lpi"))
        .expect("the Lazarus project");
    assert_eq!(project.build_mode, "Windows");
    assert_eq!(project.target, Target::new("x86_64", "win64"));
    Ok(())
}

#[test]
fn delphi_anycpu_keeps_its_search_path_and_defines() -> io::Result<()> {
    let fixture = Fixture::new(&[
        (
            "work/desk/Desk.dproj",
            indoc! {r#"
                <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
                  <PropertyGroup>
                    <MainSource>Desk.dpr</MainSource>
                    <ProjectVersion>18.4</ProjectVersion>
                    <Config Condition="'$(Config)'==''">Debug</Config>
                    <Platform Condition="'$(Platform)'==''">AnyCPU</Platform>
                  </PropertyGroup>
                  <PropertyGroup Condition="'$(Platform)'=='AnyCPU'">
                    <DCC_UnitSearchPath>..\anycpu;$(DCC_UnitSearchPath)</DCC_UnitSearchPath>
                    <DCC_Define>ANYCPU;$(DCC_Define)</DCC_Define>
                  </PropertyGroup>
                  <ItemGroup>
                    <DelphiCompile Include="$(MainSource)"><MainSource>MainSource</MainSource></DelphiCompile>
                    <BuildConfiguration Include="Debug"><Key>Cfg_1</Key></BuildConfiguration>
                  </ItemGroup>
                </Project>
            "#},
        ),
        ("work/desk/Desk.dpr", "program Desk;"),
        ("work/anycpu/uAny.pas", "unit uAny;"),
    ])?;
    let model = fixture.model();
    let context = fixture.context(&model, "work/desk/Desk.dpr");
    assert!(has_define(&context, "ANYCPU"));
    assert_eq!(
        fixture.resolve(&context, "work/desk/Desk.dpr", "uAny"),
        found("work/anycpu/uAny.pas", UnitOrigin::SearchPath)
    );
    Ok(())
}

#[test]
fn delphi_search_paths_expand_environment_variables() -> io::Result<()> {
    let fixture = Fixture::new(&[
        (
            "work/desk/Desk.dproj",
            indoc! {r#"
                <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
                  <PropertyGroup>
                    <MainSource>Desk.dpr</MainSource>
                    <Config Condition="'$(Config)'==''">Debug</Config>
                    <Platform Condition="'$(Platform)'==''">Win32</Platform>
                    <DCC_UnitSearchPath>$(MYLIB);$(DCC_UnitSearchPath)</DCC_UnitSearchPath>
                  </PropertyGroup>
                  <ItemGroup>
                    <DelphiCompile Include="$(MainSource)"><MainSource>MainSource</MainSource></DelphiCompile>
                    <BuildConfiguration Include="Debug"><Key>Cfg_1</Key></BuildConfiguration>
                  </ItemGroup>
                </Project>
            "#},
        ),
        ("work/desk/Desk.dpr", "program Desk;"),
        ("work/mylib/uLib.pas", "unit uLib;"),
    ])?;
    let mut environment = SystemEnvironment::isolated(fixture.directory.path());
    environment.set_variable("MYLIB", fixture.path("work/mylib").to_string_lossy());
    let model = fixture.model_with(environment);
    let context = fixture.context(&model, "work/desk/Desk.dpr");
    assert_eq!(
        fixture.resolve(&context, "work/desk/Desk.dpr", "uLib"),
        found("work/mylib/uLib.pas", UnitOrigin::SearchPath)
    );
    Ok(())
}

#[test]
fn a_search_path_folder_is_used_once_it_appears() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let mut model = fixture.model();
    let program = "work/app/app.lpr";
    let old = fixture.context(&model, program);
    assert_eq!(fixture.resolve(&old, program, "Later"), None);

    fixture.write(&[("work/app/missing/later.pas", "unit Later;")])?;
    let changes = model.files_changed(&[(fixture.path("work/app/missing"), FileChange::Created)]);
    assert!(changes.contexts_changed);
    let new = fixture.context(&model, program);
    assert_eq!(
        fixture.resolve(&new, program, "Later"),
        found("work/app/missing/later.pas", UnitOrigin::SearchPath)
    );
    Ok(())
}

#[test]
fn a_unit_created_in_a_search_path_is_found() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let mut model = fixture.model();
    let program = "work/app/app.lpr";
    let old = fixture.context(&model, program);
    assert_eq!(fixture.resolve(&old, program, "Later"), None);

    fixture.write(&[("work/app/missing/later.pas", "unit Later;")])?;
    model.files_changed(&[(
        fixture.path("work/app/missing/later.pas"),
        FileChange::Created,
    )]);
    let new = fixture.context(&model, program);
    assert_eq!(
        fixture.resolve(&new, program, "Later"),
        found("work/app/missing/later.pas", UnitOrigin::SearchPath)
    );
    Ok(())
}

#[test]
fn package_unit_lists_are_part_of_the_context() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let mut model = fixture.model();
    let program = "work/app/app.lpr";
    let old = fixture.context(&model, program);
    assert_eq!(fixture.resolve(&old, program, "Extra"), None);

    fixture.write(&[
        ("work/libs/charts/extra.pas", "unit Extra;"),
        (
            "work/libs/charts/charts.lpk",
            r#"<CONFIG><Package Version="5"><Name Value="Charts"/>
           <CompilerOptions><Version Value="11"/>
           <Conditionals Value="if SrcOS='win' then
  UnitPath := 'win'
else
  UnitPath := 'unix';"/>
           </CompilerOptions>
           <Files>
           <Item><Filename Value="charts.pas"/><UnitName Value="charts"/></Item>
           <Item><Filename Value="extra.pas"/><UnitName Value="Extra"/></Item>
           </Files>
           <UsageOptions><CustomOptions Value="-dWITH_CHARTS"/></UsageOptions>
           </Package></CONFIG>"#,
        ),
    ])?;
    let changes = model.files_changed(&[
        (
            fixture.path("work/libs/charts/extra.pas"),
            FileChange::Created,
        ),
        (
            fixture.path("work/libs/charts/charts.lpk"),
            FileChange::Changed,
        ),
    ]);
    assert!(changes.contexts_changed);
    let new = fixture.context(&model, program);
    assert_eq!(
        fixture.resolve(&new, program, "Extra"),
        found("work/libs/charts/extra.pas", UnitOrigin::Package)
    );
    Ok(())
}

#[test]
fn option_set_changes_reload_the_delphi_project() -> io::Result<()> {
    let fixture = Fixture::new(&[
        (
            "work/desk/Desk.dproj",
            indoc! {r#"
                <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
                  <PropertyGroup>
                    <MainSource>Desk.dpr</MainSource>
                    <Config Condition="'$(Config)'==''">Debug</Config>
                    <Platform Condition="'$(Platform)'==''">Win32</Platform>
                  </PropertyGroup>
                  <Import Project="Desk.optset"/>
                  <ItemGroup>
                    <DelphiCompile Include="$(MainSource)"><MainSource>MainSource</MainSource></DelphiCompile>
                    <BuildConfiguration Include="Debug"><Key>Cfg_1</Key></BuildConfiguration>
                  </ItemGroup>
                </Project>
            "#},
        ),
        (
            "work/desk/Desk.optset",
            indoc! {r#"
                <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
                  <PropertyGroup>
                    <DCC_Define>FROM_OPTSET;$(DCC_Define)</DCC_Define>
                  </PropertyGroup>
                </Project>
            "#},
        ),
        ("work/desk/Desk.dpr", "program Desk;"),
    ])?;
    let mut model = fixture.model();
    let context = fixture.context(&model, "work/desk/Desk.dpr");
    assert!(has_define(&context, "FROM_OPTSET"));

    fixture.write(&[(
        "work/desk/Desk.optset",
        indoc! {r#"
            <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
              <PropertyGroup>
                <DCC_Define>CHANGED_OPTSET;$(DCC_Define)</DCC_Define>
              </PropertyGroup>
            </Project>
        "#},
    )])?;
    let changes =
        model.files_changed(&[(fixture.path("work/desk/Desk.optset"), FileChange::Changed)]);
    assert!(changes.contexts_changed);
    let context = fixture.context(&model, "work/desk/Desk.dpr");
    assert!(has_define(&context, "CHANGED_OPTSET"));
    assert!(!has_define(&context, "FROM_OPTSET"));
    Ok(())
}

#[test]
fn deleting_the_project_file_restores_the_program() -> io::Result<()> {
    let fixture = Fixture::new(APPLICATION)?;
    let mut model = fixture.model();
    let program = fixture.path("work/app/app.lpr");
    assert_eq!(
        model.associate(&program).reason,
        AssociationReason::MainSource
    );

    fs::remove_file(fixture.path("work/app/app.lpi"))?;
    model.files_changed(&[(fixture.path("work/app/app.lpi"), FileChange::Deleted)]);
    assert!(model.project(&fixture.path("work/app/app.lpr")).is_some());
    assert_eq!(
        model.associate(&program).reason,
        AssociationReason::MainSource
    );
    Ok(())
}
