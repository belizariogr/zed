//! Readers for Lazarus projects (`.lpi`), their sessions (`.lps`) and packages (`.lpk`). They keep
//! the values as written; `evaluate.rs` replaces the macros.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use roxmltree::Node;

use super::{
    compiler_options::CompilerOptions,
    files::{file_stem, parent_directory, unit_name_of_file},
    xml::{
        XmlFile, attribute, boolean_value, child, descend, list_items, number_value, text_value,
        value,
    },
};

/// The name of the project itself in the targets of a build matrix.
pub const PROJECT_TARGET: &str = "#project";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MatrixOptionKind {
    /// Options appended to the command line of the matching targets.
    CustomOptions,
    OutputDirectory,
    Macro,
}

/// "Additions and Overrides" in the options of a project or of the IDE.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MatrixOption {
    pub kind: MatrixOptionKind,
    targets: String,
    /// Without any mode the row is switched off.
    modes: Vec<String>,
    pub macro_name: String,
    pub value: String,
}

impl MatrixOption {
    pub fn read(node: Node) -> Self {
        let text = |name| attribute(node, name).unwrap_or_default();
        Self {
            kind: match text("Type").to_ascii_lowercase().as_str() {
                "outdir" => MatrixOptionKind::OutputDirectory,
                "idemacro" => MatrixOptionKind::Macro,
                _ => MatrixOptionKind::CustomOptions,
            },
            targets: attribute(node, "Targets").unwrap_or_else(|| "*".to_owned()),
            modes: split_modes(&text("Modes")),
            macro_name: text("MacroName"),
            value: text("Value"),
        }
    }

    pub fn is_active_in(&self, build_mode: &str) -> bool {
        self.modes
            .iter()
            .any(|mode| mode.eq_ignore_ascii_case(build_mode))
    }

    /// `target` is a package name or [`PROJECT_TARGET`].
    pub fn applies_to(&self, target: &str) -> bool {
        let mut applies = false;
        for pattern in self.targets.split(',') {
            if let Some(excluded) = pattern.strip_prefix('-') {
                if matches_wildcards(target, excluded) {
                    return false;
                }
            } else if matches_wildcards(target, pattern) {
                applies = true;
            }
        }
        applies
    }

    /// Whether no package can match the targets.
    pub fn is_for_project_only(&self) -> bool {
        self.targets
            .split(',')
            .filter(|pattern| !pattern.starts_with('-'))
            .all(|pattern| pattern.eq_ignore_ascii_case(PROJECT_TARGET))
    }
}

/// Modes are separated by commas; a doubled one belongs to the name.
fn split_modes(text: &str) -> Vec<String> {
    let mut modes = vec![String::new()];
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character == ',' && characters.next_if_eq(&',').is_none() {
            modes.push(String::new());
        } else if let Some(mode) = modes.last_mut() {
            mode.push(character);
        }
    }
    modes.retain(|mode| !mode.is_empty());
    modes
}

fn matches_wildcards(text: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let (mut text_position, mut pattern_position) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    while text_position < text.len() {
        match pattern.get(pattern_position) {
            Some('*') => {
                retry = Some((text_position, pattern_position));
                pattern_position += 1;
            }
            Some(expected) if *expected == '?' || text.get(text_position) == Some(expected) => {
                text_position += 1;
                pattern_position += 1;
            }
            _ => {
                let Some((start, star)) = retry else {
                    return false;
                };
                retry = Some((start + 1, star));
                text_position = start + 1;
                pattern_position = star + 1;
            }
        }
    }
    pattern
        .get(pattern_position..)
        .is_none_or(|rest| rest.iter().all(|character| *character == '*'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageDependency {
    pub name: String,
    /// Relative to the file containing the dependency.
    pub default_file: Option<String>,
    pub prefers_default_file: bool,
    /// A package of Free Pascal, not of Lazarus.
    pub is_fpmake: bool,
}

fn read_dependencies(list: Option<Node>) -> Vec<PackageDependency> {
    list_items(list, "Item")
        .filter_map(|item| {
            let default_file = child(item, "DefaultFilename");
            Some(PackageDependency {
                name: value(item, "PackageName").filter(|name| !name.is_empty())?,
                default_file: default_file
                    .and_then(|node| attribute(node, "Value"))
                    .filter(|path| !path.is_empty()),
                prefers_default_file: default_file
                    .and_then(|node| attribute(node, "Prefer"))
                    .is_some_and(|value| value.eq_ignore_ascii_case("true")),
                is_fpmake: text_value(item, "DependencyType").eq_ignore_ascii_case("FPMake"),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LazarusUnit {
    /// Relative to the project or package file, with the separators of the author's system.
    pub file: String,
    pub unit_name: String,
    pub is_part_of_project: bool,
    pub form_name: Option<String>,
}

/// The unit name defaults to the file name.
fn unit_name(node: Node, file: &str) -> String {
    value(node, "UnitName")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
            unit_name_of_file(name)
                .or_else(|| name.strip_suffix(".lpr"))
                .unwrap_or(name)
                .to_owned()
        })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LazarusRunParameters {
    pub mode: String,
    pub host_application: String,
    pub command_line: String,
    pub working_directory: String,
    pub environment: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct LazarusBuildMode {
    pub name: String,
    pub options: CompilerOptions,
    /// Macros of files older than the build matrix.
    pub macros: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct LazarusProjectFile {
    pub path: PathBuf,
    pub title: String,
    pub main_unit: Option<String>,
    pub units: Vec<LazarusUnit>,
    /// Never empty; the first is the default.
    pub build_modes: Vec<LazarusBuildMode>,
    pub matrix: Vec<MatrixOption>,
    pub required_packages: Vec<PackageDependency>,
    pub uses_design_time_packages: bool,
    pub run_parameters: Vec<LazarusRunParameters>,
    /// `major.minor.release.build`
    pub version: Option<[i64; 4]>,
    /// The mode the user selected in the IDE, from the session file.
    pub active_build_mode: Option<String>,
}

impl LazarusProjectFile {
    pub fn directory(&self) -> PathBuf {
        parent_directory(&self.path)
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut project = Self::parse(path, &XmlFile::read(path)?)
            .with_context(|| format!("{} is not a valid project", path.display()))?;
        let session = path.with_extension("lps");
        if session.is_file() {
            match read_active_build_mode(&session) {
                Ok(Some(mode)) => project.active_build_mode = Some(mode),
                Ok(None) => {}
                // The session belongs to the IDE and is only a hint.
                Err(error) => log::debug!("failed to read {}: {error:#}", session.display()),
            }
        }
        Ok(project)
    }

    fn parse(path: &Path, file: &XmlFile) -> Result<Self> {
        let document = file.parse()?;
        let root = document.root_element();
        let options = child(root, "ProjectOptions").context("ProjectOptions is missing")?;
        let general = child(options, "General");
        let units: Vec<LazarusUnit> = list_items(child(options, "Units"), "Unit")
            .filter_map(|node| {
                let file = value(node, "Filename").filter(|file| !file.is_empty())?;
                Some(LazarusUnit {
                    unit_name: unit_name(node, &file),
                    file,
                    is_part_of_project: boolean_value(node, "IsPartOfProject", false),
                    form_name: value(node, "ComponentName"),
                })
            })
            .collect();
        let main_unit_index = general
            .and_then(|general| number_value(general, "MainUnit"))
            .unwrap_or(0);
        let main_unit = usize::try_from(main_unit_index)
            .ok()
            .and_then(|index| units.get(index))
            .map(|unit| unit.file.clone());

        let build_modes_node = child(options, "BuildModes");
        // The options of the default mode are those of a project without modes.
        let mut default_options = child(root, "CompilerOptions");
        let mut build_modes: Vec<LazarusBuildMode> = Vec::new();
        for item in list_items(build_modes_node, "Item") {
            let own_options = child(item, "CompilerOptions").or_else(|| default_options.take());
            build_modes.push(LazarusBuildMode {
                name: attribute(item, "Name")
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "Default".to_owned()),
                options: CompilerOptions::read(own_options),
                macros: read_macros(child(item, "MacroValues")),
            });
        }
        if build_modes.is_empty() {
            build_modes.push(LazarusBuildMode {
                name: "Default".to_owned(),
                options: CompilerOptions::read(default_options),
                macros: read_macros(child(options, "MacroValues")),
            });
        } else if let Some(mode) = build_modes.first_mut() {
            mode.macros
                .splice(0..0, read_macros(child(options, "MacroValues")));
        }

        let version = child(options, "VersionInfo").map(|node| {
            ["MajorVersionNr", "MinorVersionNr", "RevisionNr", "BuildNr"]
                .map(|name| number_value(node, name).unwrap_or(0))
        });
        Ok(Self {
            path: path.to_path_buf(),
            title: general
                .map(|general| text_value(general, "Title"))
                .unwrap_or_default(),
            main_unit,
            units,
            build_modes,
            matrix: list_items(
                build_modes_node.and_then(|node| child(node, "SharedMatrixOptions")),
                "Item",
            )
            .map(MatrixOption::read)
            .collect(),
            required_packages: read_dependencies(child(options, "RequiredPackages")),
            uses_design_time_packages: general.is_some_and(|general| {
                boolean_value(general, "Flags/UseDesignTimePackages", false)
            }),
            run_parameters: read_run_parameters(child(options, "RunParams")),
            version,
            active_build_mode: value(options, "BuildModes/Active"),
        })
    }

    pub fn title(&self) -> Cow<'_, str> {
        if self.title.is_empty() {
            Cow::Owned(file_stem(&self.path))
        } else {
            Cow::Borrowed(&self.title)
        }
    }
}

fn read_macros(list: Option<Node>) -> Vec<(String, String)> {
    list_items(list, "Macro")
        .filter_map(|node| Some((attribute(node, "Name")?, attribute(node, "Value")?)))
        .collect()
}

fn read_run_parameters(node: Option<Node>) -> Vec<LazarusRunParameters> {
    let Some(node) = node else {
        return Vec::new();
    };
    let read = |name: String, node: Node| {
        let text = |name: &str| text_value(node, &format!("local/{name}"));
        LazarusRunParameters {
            mode: name,
            host_application: text("HostApplicationFilename"),
            command_line: text("CommandLineParams"),
            working_directory: text("WorkingDirectory"),
            environment: list_items(descend(node, "environment/UserOverrides"), "Variable")
                .filter_map(|variable| {
                    Some((
                        attribute(variable, "Name").filter(|name| !name.is_empty())?,
                        attribute(variable, "Value").unwrap_or_default(),
                    ))
                })
                .collect(),
        }
    };
    let modes = child(node, "Modes");
    let active = modes.and_then(|modes| attribute(modes, "ActiveMode"));
    let mut result: Vec<LazarusRunParameters> = list_items(modes, "Mode")
        .map(|mode| read(attribute(mode, "Name").unwrap_or_default(), mode))
        .collect();
    if let Some(active) = active {
        result.sort_by_key(|parameters| !parameters.mode.eq_ignore_ascii_case(&active));
    }
    if result.is_empty() && child(node, "local").is_some() {
        result.push(read(String::new(), node));
    }
    result
}

fn read_active_build_mode(session: &Path) -> Result<Option<String>> {
    let file = XmlFile::read(session)?;
    let document = file.parse()?;
    let root = document.root_element();
    let Some(modes) = descend(root, "ProjectSession/BuildModes") else {
        return Ok(None);
    };
    // Lazarus writes the mode as an attribute of `BuildModes`. Older files used a child element.
    Ok(attribute(modes, "Active").or_else(|| value(modes, "Active")))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageOptions {
    pub unit_paths: String,
    pub include_paths: String,
    pub source_paths: String,
    pub namespaces: String,
    pub custom_options: String,
}

#[derive(Clone, Debug)]
pub struct LazarusPackageFile {
    pub path: PathBuf,
    pub name: String,
    pub version: [i64; 4],
    pub is_design_time_only: bool,
    pub options: CompilerOptions,
    pub units: Vec<LazarusUnit>,
    /// Names of the include files, forms and other files.
    pub other_files: Vec<String>,
    pub required_packages: Vec<PackageDependency>,
    pub usage: UsageOptions,
    /// Names of other packages this one can stand in for.
    pub provides: Vec<String>,
}

impl LazarusPackageFile {
    pub fn directory(&self) -> PathBuf {
        parent_directory(&self.path)
    }

    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(path, &XmlFile::read(path)?)
            .with_context(|| format!("{} is not a valid package", path.display()))
    }

    fn parse(path: &Path, file: &XmlFile) -> Result<Self> {
        let document = file.parse()?;
        let package =
            child(document.root_element(), "Package").context("the element Package is missing")?;
        let mut units = Vec::new();
        let mut other_files = Vec::new();
        for item in list_items(child(package, "Files"), "Item") {
            let Some(file) = value(item, "Filename").filter(|file| !file.is_empty()) else {
                continue;
            };
            let kind = value(item, "Type").unwrap_or_else(|| "Unit".to_owned());
            if kind.to_ascii_lowercase().ends_with("unit") {
                units.push(LazarusUnit {
                    unit_name: unit_name(item, &file),
                    file,
                    is_part_of_project: true,
                    form_name: None,
                });
            } else {
                other_files.push(file);
            }
        }
        let usage = child(package, "UsageOptions")
            .map(|node| UsageOptions {
                unit_paths: text_value(node, "UnitPath"),
                include_paths: text_value(node, "IncludePath"),
                source_paths: text_value(node, "SrcPath"),
                namespaces: text_value(node, "Namespaces"),
                custom_options: text_value(node, "CustomOptions"),
            })
            .unwrap_or_default();
        let version = child(package, "Version");
        Ok(Self {
            path: path.to_path_buf(),
            name: value(package, "Name")
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| file_stem(path)),
            version: ["Major", "Minor", "Release", "Build"].map(|part| {
                version
                    .and_then(|node| attribute(node, part))
                    .and_then(|number| number.parse().ok())
                    .unwrap_or(0)
            }),
            is_design_time_only: text_value(package, "Type").eq_ignore_ascii_case("DesignTime"),
            options: CompilerOptions::read(child(package, "CompilerOptions")),
            units,
            other_files,
            required_packages: read_dependencies(child(package, "RequiredPkgs")),
            usage,
            provides: list_items(child(package, "Provides"), "Item")
                .filter_map(|item| value(item, "PackageName"))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::syntax::ast::CompilerMode;

    use super::*;

    #[test]
    fn projects_have_independent_build_modes() -> Result<()> {
        let file = XmlFile::from_text(
            r##"<?xml version="1.0"?><CONFIG><ProjectOptions>
            <General><Title Value="My App"/></General>
            <VersionInfo><MajorVersionNr Value="2"/><BuildNr Value="7"/></VersionInfo>
            <BuildModes Count="2">
              <Item1 Name="Debug" Default="True"/>
              <Item2 Name="Release"><CompilerOptions><Version Value="11"/>
                <Other><CustomOptions Value="-dA
-dB"/></Other></CompilerOptions></Item2>
              <SharedMatrixOptions Count="2">
                <Item1 ID="1" Targets="#project" Modes="Debug" Type="IDEMacro" MacroName="LCLWidgetType" Value="qt6"/>
                <Item2 ID="2" Value="-dNever"/>
              </SharedMatrixOptions>
            </BuildModes>
            <RunParams><FormatVersion Value="2"/><Modes Count="1" ActiveMode="default">
              <Mode0 Name="default"><local><CommandLineParams Value="--x"/></local>
              <environment><UserOverrides Count="1"><Variable0 Name="A" Value="b"/></UserOverrides></environment>
              </Mode0></Modes></RunParams>
            <RequiredPackages Count="1"><Item1><PackageName Value="LCL"/></Item1></RequiredPackages>
            <Units Count="2">
              <Unit0><Filename Value="app.lpr"/><IsPartOfProject Value="True"/></Unit0>
              <Unit1><Filename Value="src\main.pas"/><IsPartOfProject Value="True"/><UnitName Value="Main"/></Unit1>
            </Units></ProjectOptions>
            <CompilerOptions><Version Value="11"/><Parsing><SyntaxOptions><SyntaxMode Value="Delphi"/></SyntaxOptions></Parsing></CompilerOptions>
            </CONFIG>"##,
        );
        let project = LazarusProjectFile::parse(Path::new("/p/app.lpi"), &file)?;
        assert_eq!(project.title(), "My App");
        assert_eq!(project.main_unit.as_deref(), Some("app.lpr"));
        assert_eq!(project.version, Some([2, 0, 0, 7]));
        let modes: Vec<_> = project
            .build_modes
            .iter()
            .map(|mode| (mode.name.as_str(), mode.options.mode))
            .collect();
        assert_eq!(
            modes,
            [
                ("Debug", CompilerMode::Delphi),
                ("Release", CompilerMode::ObjFpc)
            ]
        );
        assert_eq!(
            project
                .build_modes
                .get(1)
                .map(|mode| mode.options.custom_options.as_str()),
            Some("-dA\n-dB")
        );
        let active: Vec<bool> = project
            .matrix
            .iter()
            .map(|option| option.is_active_in("debug"))
            .collect();
        assert_eq!(active, [true, false]);
        assert_eq!(
            project.units.get(1).map(|unit| unit.unit_name.as_str()),
            Some("Main")
        );
        let parameters = project.run_parameters.first();
        assert_eq!(
            parameters.map(|parameters| parameters.command_line.as_str()),
            Some("--x")
        );
        assert_eq!(
            parameters.map(|parameters| parameters.environment.len()),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn matrix_targets_match_patterns() {
        for (targets, target, expected) in [
            ("*", PROJECT_TARGET, true),
            ("#project", "LCL", false),
            ("lcl*", "LCLBase", true),
            ("l?l", "LCL", true),
            ("-lclbase,lcl*", "LCLBase", false),
            ("lcl*,-lcl", "LCLBase", true),
            ("*utils", "LazUtils", true),
            ("*a*b", "xxaxxbxx", false),
            ("", "LCL", false),
        ] {
            let option = MatrixOption {
                kind: MatrixOptionKind::Macro,
                targets: targets.to_owned(),
                modes: Vec::new(),
                macro_name: String::new(),
                value: String::new(),
            };
            assert_eq!(option.applies_to(target), expected, "{targets} {target}");
        }
        assert_eq!(split_modes("a,b,,c"), ["a", "b,c"]);
    }

    #[test]
    fn packages_list_units_and_dependencies() -> Result<()> {
        let file = XmlFile::from_text(
            r#"<CONFIG><Package Version="5"><Name Value="Demo"/><Type Value="DesignTime"/>
            <Version Major="1" Release="3"/>
            <Files><Item><Filename Value="a.pas"/><UnitName Value="A"/></Item>
              <Item><Filename Value="a.inc"/><Type Value="Include"/></Item>
              <Item><Filename Value="v.pas"/><Type Value="Virtual Unit"/></Item></Files>
            <RequiredPkgs><Item><PackageName Value="LCL"/><DefaultFilename Value="..\lcl.lpk" Prefer="True"/></Item>
              <Item><PackageName Value="chm"/><DependencyType Value="FPMake"/></Item></RequiredPkgs>
            <UsageOptions><UnitPath Value="$(PkgOutDir)"/></UsageOptions>
            </Package></CONFIG>"#,
        );
        let package = LazarusPackageFile::parse(Path::new("/p/demo.lpk"), &file)?;
        assert_eq!(package.version, [1, 0, 3, 0]);
        assert!(package.is_design_time_only);
        let units: Vec<&str> = package
            .units
            .iter()
            .map(|unit| unit.unit_name.as_str())
            .collect();
        assert_eq!(units, ["A", "v"]);
        assert_eq!(package.other_files, ["a.inc"]);
        let flags: Vec<_> = package
            .required_packages
            .iter()
            .map(|dependency| (dependency.prefers_default_file, dependency.is_fpmake))
            .collect();
        assert_eq!(flags, [(true, false), (false, true)]);
        assert_eq!(package.usage.unit_paths, "$(PkgOutDir)");
        assert!(
            LazarusPackageFile::parse(Path::new("x.lpk"), &XmlFile::from_text("<CONFIG/>"))
                .is_err()
        );
        Ok(())
    }
}
