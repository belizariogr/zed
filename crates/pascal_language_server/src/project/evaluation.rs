//! Replaces the macros in the options of Lazarus projects and packages and turns their texts into
//! directories and compiler arguments.

use std::{
    cell::Cell,
    path::{Path, PathBuf},
};

use super::{
    compiler_options::{
        CompilerArguments, CompilerOptions, ExecutableKind, split_command_line, split_paths,
    },
    files::{file_name, file_stem, parent_directory, resolve_path},
    lazarus::{MatrixOption, MatrixOptionKind, PROJECT_TARGET, UsageOptions},
    macros::{MacroSource, MacroTable, ScriptVariables, expand_macros, run_script, text_function},
    packages::PackageRegistry,
    settings::SystemEnvironment,
    target::{Target, format_compiler_version},
    toolchain::Toolchain,
};

/// Packages can refer to directories of each other, possibly in a circle.
const MAXIMUM_NESTING: usize = 8;

/// The choices of a project which the packages it uses depend on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Variant {
    pub target: Target,
    pub widget_set: String,
    pub build_mode: String,
    /// The rows which are active in the build mode.
    pub matrix: Vec<MatrixOption>,
}

impl Variant {
    /// `matrix` contains the rows of the project, those of the IDE are added.
    pub fn new(
        toolchain: &Toolchain,
        target: Target,
        build_mode: &str,
        matrix: &[MatrixOption],
        widget_set: Option<&str>,
    ) -> Self {
        let mut variant = Self {
            target,
            matrix: toolchain
                .build_matrix
                .iter()
                .chain(matrix)
                .filter(|option| option.is_active_in(build_mode))
                .cloned()
                .collect(),
            build_mode: build_mode.to_owned(),
            widget_set: String::new(),
        };
        variant.set_widget_set(toolchain, widget_set);
        variant
    }

    /// Follows the rules of the LCL package: the widget set of the IDE when compiling for the same
    /// system, otherwise the usual one of the target.
    fn set_widget_set(&mut self, toolchain: &Toolchain, chosen: Option<&str>) {
        let from_matrix = self.matrix.iter().rev().find(|option| {
            option.kind == MatrixOptionKind::Macro
                && option.macro_name.eq_ignore_ascii_case("LCLWidgetType")
                && option.applies_to(PROJECT_TARGET)
        });
        let is_specified = |name: &&str| !name.is_empty() && !name.eq_ignore_ascii_case("default");
        self.widget_set = chosen
            .filter(is_specified)
            .or_else(|| from_matrix.map(|option| option.value.as_str()))
            .filter(is_specified)
            .or_else(|| {
                let of_ide = toolchain.widget_set.as_deref()?;
                (toolchain.default_target.operating_system == self.target.operating_system
                    && of_ide != "nogui")
                    .then_some(of_ide)
            })
            .unwrap_or_else(|| self.target.default_widget_set())
            .to_ascii_lowercase();
    }

    /// Without what can only matter to the project itself, so that packages are analyzed once for
    /// all build modes which do not differ for them.
    pub fn for_packages(&self) -> Self {
        Self {
            build_mode: String::new(),
            matrix: self
                .matrix
                .iter()
                .filter(|option| !option.is_for_project_only())
                .cloned()
                .collect(),
            ..self.clone()
        }
    }
}

/// Whose options are evaluated.
#[derive(Clone, Copy, Debug)]
pub enum OptionsOwner<'a> {
    Project {
        file: &'a Path,
        title: &'a str,
        main_source: Option<&'a Path>,
        version: Option<[i64; 4]>,
    },
    Package {
        file: &'a Path,
        name: &'a str,
        version: [i64; 4],
        usage: &'a UsageOptions,
    },
}

impl OptionsOwner<'_> {
    fn file(&self) -> &Path {
        match self {
            Self::Project { file, .. } | Self::Package { file, .. } => file,
        }
    }

    fn matrix_target(&self) -> &str {
        match self {
            Self::Project { .. } => PROJECT_TARGET,
            Self::Package { name, .. } => name,
        }
    }
}

#[derive(Clone, Copy)]
pub struct EvaluationContext<'a> {
    pub toolchain: &'a Toolchain,
    pub system: &'a SystemEnvironment,
    pub registry: &'a PackageRegistry,
    pub variant: &'a Variant,
}

#[derive(Clone, Debug, Default)]
pub struct EvaluatedPaths {
    pub unit_directories: Vec<PathBuf>,
    pub include_directories: Vec<PathBuf>,
    /// Directories the IDE searches for sources only.
    pub source_directories: Vec<PathBuf>,
    pub arguments: CompilerArguments,
}

#[derive(Clone, Debug, Default)]
pub struct EvaluatedOptions {
    /// Search paths may still contain `*` and `**`.
    pub own: EvaluatedPaths,
    /// What a package adds to the options of its users.
    pub usage: EvaluatedPaths,
    pub output_directory: PathBuf,
    pub has_output_directory: bool,
    /// Values of the macros which a package declares, visible to its users.
    pub exported_macros: Vec<(String, String)>,
    /// Macros without a value.
    pub unknown_macros: Vec<String>,
}

pub struct Evaluator<'a> {
    context: EvaluationContext<'a>,
    owner: OptionsOwner<'a>,
    options: &'a CompilerOptions,
    base_directory: PathBuf,
    macros: MacroTable,
    script: ScriptVariables,
    nesting: Cell<usize>,
}

impl<'a> Evaluator<'a> {
    /// `inherited_macros` are those exported by the required packages.
    pub fn new(
        context: EvaluationContext<'a>,
        owner: OptionsOwner<'a>,
        options: &'a CompilerOptions,
        inherited_macros: &[(String, String)],
    ) -> Self {
        let mut macros = MacroTable::default();
        for build_macro in &options.build_macros {
            if let Some(value) = &build_macro.default_value {
                macros.set(&build_macro.name, value.as_str());
            }
        }
        for (name, value) in inherited_macros {
            macros.set(name, value.as_str());
        }
        for option in &context.variant.matrix {
            if option.kind == MatrixOptionKind::Macro && option.applies_to(owner.matrix_target()) {
                macros.set(&option.macro_name, option.value.as_str());
            }
        }
        macros.set("LCLWidgetType", context.variant.widget_set.as_str());
        let mut evaluator = Self {
            context,
            owner,
            options,
            base_directory: parent_directory(owner.file()),
            macros,
            script: ScriptVariables::default(),
            nesting: Cell::new(0),
        };
        evaluator.run_conditionals();
        evaluator
    }

    fn run_conditionals(&mut self) {
        let script = self.options.conditionals.trim();
        if script.is_empty() {
            return;
        }
        let EvaluationContext {
            toolchain,
            system,
            variant,
            ..
        } = self.context;
        let mut variables = ScriptVariables::default();
        for (name, value) in self.macros.iter() {
            variables.set(name, value);
        }
        let target = &variant.target;
        for (name, value) in [
            ("TargetOS", target.operating_system.as_str()),
            ("TargetCPU", target.processor.as_str()),
            ("SrcOS", target.source_system()),
            ("SrcOS2", target.second_source_system().unwrap_or_default()),
        ] {
            variables.set(name, value);
        }
        if !self.options.sub_target.is_empty() {
            variables.set("SubTarget", self.options.sub_target.as_str());
        }
        variables.set("Laz_FullVersion", lazarus_full_version(toolchain));
        let result = run_script(script, &mut variables, &|function, argument| {
            let ide = &toolchain.default_target;
            match (function, argument.to_ascii_lowercase().as_str()) {
                ("getidevalue", "os") => Some(ide.operating_system.clone()),
                ("getidevalue", "cpu") => Some(ide.processor.clone()),
                ("getidevalue", "srcos") => Some(ide.source_system().to_owned()),
                ("getidevalue", "srcos2") => ide.second_source_system().map(str::to_owned),
                ("getidevalue", "lclwidgettype") => toolchain.widget_set.clone(),
                ("getidevalue", "laz_fullversion") => Some(lazarus_full_version(toolchain)),
                ("getenv", _) => system.variable_ignoring_case(argument).map(str::to_owned),
                ("getprojvalue", "fpc_fullversion") => Some(toolchain.version().to_string()),
                _ => None,
            }
        });
        match result {
            Ok(()) => {
                for build_macro in &self.options.build_macros {
                    let value = variables.text(&build_macro.name);
                    if !value.is_empty() {
                        self.macros.set(&build_macro.name, value);
                    }
                }
                self.script = variables;
            }
            // The IDE ignores a script with errors as a whole.
            Err(error) => log::warn!(
                "conditionals of {} are ignored: {error:#}",
                self.owner.file().display()
            ),
        }
    }

    pub fn evaluate(&self) -> EvaluatedOptions {
        let mut result = EvaluatedOptions::default();
        let unknown = &mut result.unknown_macros;
        let options = self.options;
        let mut custom_options = vec![
            options.custom_options.as_str().to_owned(),
            self.script.text("CustomOptions"),
        ];
        let mut output_directory = options.unit_output_directory.clone();
        for option in &self.context.variant.matrix {
            if !option.applies_to(self.owner.matrix_target()) {
                continue;
            }
            match option.kind {
                MatrixOptionKind::CustomOptions => custom_options.push(option.value.clone()),
                MatrixOptionKind::OutputDirectory => output_directory = option.value.clone(),
                MatrixOptionKind::Macro => {}
            }
        }
        result.own = self.paths(
            [
                &with_script(&options.unit_paths, &self.script.text("UnitPath")),
                &with_script(&options.include_paths, &self.script.text("IncPath")),
                &with_script(&options.source_paths, &self.script.text("SrcPath")),
                &with_script(&options.namespaces, &self.script.text("Namespaces")),
            ],
            &custom_options.join(" "),
            unknown,
        );
        if let OptionsOwner::Package { usage, .. } = self.owner {
            let custom_options = [
                usage.custom_options.clone(),
                self.script.text("UsageCustomOptions"),
            ];
            result.usage = self.paths(
                [
                    &with_script(&usage.unit_paths, &self.script.text("UsageUnitPath")),
                    &with_script(&usage.include_paths, &self.script.text("UsageIncPath")),
                    &with_script(&usage.source_paths, &self.script.text("UsageSrcPath")),
                    &with_script(&usage.namespaces, &self.script.text("UsageNamespaces")),
                ],
                &custom_options.join(" "),
                unknown,
            );
        }
        let output = self.expand(&output_directory);
        result.has_output_directory = !output.trim().is_empty();
        result.output_directory = resolve_path(&self.base_directory, &output);
        result.exported_macros = options
            .build_macros
            .iter()
            .filter_map(|build_macro| {
                let value = self.macros.get(&build_macro.name)?;
                Some((build_macro.name.clone(), value.to_owned()))
            })
            .collect();
        result
    }

    fn paths(
        &self,
        [units, includes, sources, namespaces]: [&str; 4],
        custom_options: &str,
        unknown: &mut Vec<String>,
    ) -> EvaluatedPaths {
        // Expanded after splitting, since values may contain blanks.
        let mut arguments = CompilerArguments::default();
        for argument in split_command_line(custom_options) {
            let expansion = expand_macros(&argument, self);
            if argument.starts_with('$') {
                for argument in split_command_line(&expansion.text) {
                    arguments.add(&argument);
                }
            } else {
                arguments.add(&expansion.text);
            }
            unknown.extend(expansion.unknown);
        }
        let mut result = EvaluatedPaths {
            unit_directories: self.directories(units, unknown),
            include_directories: self.directories(includes, unknown),
            source_directories: self.directories(sources, unknown),
            arguments,
        };
        for (paths, directories) in [
            (
                &mut result.arguments.unit_paths,
                &mut result.unit_directories,
            ),
            (
                &mut result.arguments.include_paths,
                &mut result.include_directories,
            ),
        ] {
            for path in paths.drain(..) {
                push_unique(directories, resolve_path(&self.base_directory, &path));
            }
        }
        let mut scopes = split_paths(&self.expand(namespaces));
        scopes.append(&mut result.arguments.namespaces);
        result.arguments.namespaces = scopes;
        result
    }

    /// Entries with an unknown macro are left out: with nothing in its place they often become the
    /// root directory.
    pub fn directories(&self, text: &str, unknown: &mut Vec<String>) -> Vec<PathBuf> {
        let mut directories = Vec::new();
        for entry in text.split(';') {
            let expansion = expand_macros(entry, self);
            if !expansion.unknown.is_empty() {
                unknown.extend(expansion.unknown);
                continue;
            }
            for path in split_paths(&expansion.text) {
                push_unique(&mut directories, resolve_path(&self.base_directory, &path));
            }
        }
        directories
    }

    pub fn expand(&self, text: &str) -> String {
        expand_macros(text, self).text
    }

    /// The program or library the project produces.
    pub fn executable(&self) -> Option<PathBuf> {
        let options = self.options;
        let target = &self.context.variant.target;
        let written = self.expand(&options.executable);
        let output_override = self
            .context
            .variant
            .matrix
            .iter()
            .rev()
            .find(|option| {
                option.kind == MatrixOptionKind::OutputDirectory
                    && option.applies_to(self.owner.matrix_target())
            })
            .map(|option| resolve_path(&self.base_directory, &self.expand(&option.value)));
        let mut path = if written.trim().is_empty() {
            let OptionsOwner::Project { main_source, .. } = self.owner else {
                return None;
            };
            let output = self.expand(&options.unit_output_directory);
            output_override
                .unwrap_or_else(|| resolve_path(&self.base_directory, &output))
                .join(file_stem(main_source?))
        } else {
            let path = resolve_path(&self.base_directory, &written);
            match output_override {
                Some(directory) if !is_absolute_text(&written) => directory.join(file_name(&path)),
                _ => path,
            }
        };
        if !options.apply_conventions {
            return Some(path);
        }
        match options.executable_kind {
            ExecutableKind::Program => {
                append_extension(&mut path, target.executable_extension());
            }
            ExecutableKind::Library => {
                append_extension(&mut path, target.library_extension());
                if target.is_unix() {
                    let name = file_name(&path).to_lowercase();
                    let name = if name.starts_with("lib") {
                        name
                    } else {
                        format!("lib{name}")
                    };
                    path.set_file_name(name);
                }
            }
        }
        Some(path)
    }

    fn package_value(&self, name: &str, package_name: &str) -> Option<String> {
        if package_name.is_empty() {
            let OptionsOwner::Package {
                file,
                name: own_name,
                version,
                usage,
            } = self.owner
            else {
                return None;
            };
            return Some(match name {
                "pkgdir" => parent_directory(file).display().to_string(),
                "pkgname" => own_name.to_owned(),
                "pkgversion" => format_version(version),
                "pkgoutdir" => self.output_directory_text(),
                "pkgunitpath" => usage.unit_paths.clone(),
                "pkgincpath" => usage.include_paths.clone(),
                "pkgsrcpath" => self.options.unit_paths.clone(),
                _ => return None,
            });
        }
        let nesting = self.nesting.get();
        if nesting >= MAXIMUM_NESTING {
            return None;
        }
        let package = self.context.registry.find_by_name(package_name)?;
        let evaluator = Evaluator::new(self.context, package.owner(), &package.options, &[]);
        evaluator.nesting.set(nesting + 1);
        let value = evaluator.package_value(name, "")?;
        Some(match name {
            "pkgunitpath" | "pkgincpath" | "pkgsrcpath" => evaluator
                .directories(&value, &mut Vec::new())
                .iter()
                .map(|directory| directory.display().to_string())
                .collect::<Vec<_>>()
                .join(";"),
            _ => evaluator.expand(&value),
        })
    }

    fn output_directory_text(&self) -> String {
        let nesting = self.nesting.get();
        if nesting >= MAXIMUM_NESTING {
            return String::new();
        }
        self.nesting.set(nesting + 1);
        let output = self.expand(&self.options.unit_output_directory);
        self.nesting.set(nesting);
        resolve_path(&self.base_directory, &output)
            .display()
            .to_string()
    }

    fn project_value(&self, name: &str, parameter: &str) -> Option<String> {
        let OptionsOwner::Project {
            file,
            title,
            main_source,
            version,
        } = self.owner
        else {
            return None;
        };
        let options = self.options;
        let absolute = |paths: &str| {
            self.directories(paths, &mut Vec::new())
                .iter()
                .map(|directory| directory.display().to_string())
                .collect::<Vec<_>>()
                .join(";")
        };
        Some(match (name, parameter) {
            ("projpath", _) | ("project", "infodir") => self.base_directory.display().to_string(),
            ("projfile", _) => main_source?.display().to_string(),
            ("projoutdir", _) | ("project", "outputdir") => self.output_directory_text(),
            ("projunitpath", _) | ("project", "unitpath") => absolute(&options.unit_paths),
            ("projincpath", _) | ("project", "incpath") => absolute(&options.include_paths),
            ("projsrcpath", _) | ("project", "srcpath") => absolute(&options.source_paths),
            ("projnamespaces", _) | ("project", "namespaces") => options.namespaces.clone(),
            ("project", "infofile") => file.display().to_string(),
            ("project", "title") => title.to_owned(),
            ("projver", part) => {
                let version = version.unwrap_or_default();
                let index = match part {
                    "major" => 0,
                    "minor" => 1,
                    "rev" | "release" => 2,
                    "build" => 3,
                    _ => return Some(format_version(version)),
                };
                version.get(index)?.to_string()
            }
            _ => return None,
        })
    }
}

impl MacroSource for Evaluator<'_> {
    fn macro_value(&self, name: &str, parameter: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let EvaluationContext {
            toolchain,
            system,
            variant,
            ..
        } = self.context;
        let text = |path: &Option<PathBuf>| Some(path.as_ref()?.display().to_string());
        if name.starts_with("pkg") {
            return self.package_value(&name, parameter);
        }
        if name.starts_with("proj")
            && let Some(value) = self.project_value(&name, &parameter.to_ascii_lowercase())
        {
            return Some(value);
        }
        if name == "env" {
            return Some(
                system
                    .variable_ignoring_case(parameter)
                    .unwrap_or_default()
                    .to_owned(),
            );
        }
        let target = if parameter.eq_ignore_ascii_case("ide") {
            &toolchain.default_target
        } else {
            &variant.target
        };
        let value = match name.as_str() {
            "targetos" => target.operating_system.clone(),
            "targetcpu" => target.processor.clone(),
            "srcos" => target.source_system().to_owned(),
            "srcos2" => target.second_source_system().unwrap_or_default().to_owned(),
            "fpctarget" => match self.options.sub_target.as_str() {
                "" => target.to_string(),
                sub_target => format!("{target}-{sub_target}"),
            },
            "makeexe" => format!("{parameter}{}", target.executable_extension()),
            "makelib" => format!("{parameter}{}", target.library_extension()),
            "lazver" => toolchain.lazarus_version.clone().unwrap_or_default(),
            _ if !parameter.is_empty() => return text_function(&name, parameter),
            "subtarget" => self.options.sub_target.clone(),
            "buildmode" | "buildmodecaption" => variant.build_mode.clone(),
            "lazarusdir" => text(&toolchain.lazarus_directory)?,
            "fpcsrcdir" => text(&toolchain.fpc_source_directory)?,
            "comppath" => text(&toolchain.compiler)?,
            "confdir" | "primaryconfigpath" => text(&toolchain.config_directory)?,
            "fallbackoutputroot" => toolchain
                .config_directory
                .as_ref()?
                .join("lib")
                .display()
                .to_string(),
            "fpcver" => format_compiler_version(toolchain.version()),
            "fpc_fullversion" => toolchain.version().to_string(),
            "home" => text(&system.home_directory)?,
            "exeext" => target.executable_extension().to_owned(),
            "idebuildoptions" | "fpcmsgfile" | "languageid" | "languagename" => String::new(),
            _ => {
                return self
                    .macros
                    .get(&name)
                    .map(str::to_owned)
                    .or_else(|| system.variable_ignoring_case(&name).map(str::to_owned));
            }
        };
        Some(value)
    }
}

fn with_script(paths: &str, from_script: &str) -> String {
    if from_script.is_empty() {
        paths.to_owned()
    } else {
        format!("{paths};{from_script}")
    }
}

fn is_absolute_text(path: &str) -> bool {
    let path = path.trim();
    path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':')
}

fn append_extension(path: &mut PathBuf, extension: &str) {
    let name = file_name(path);
    if !extension.is_empty() && !name.to_ascii_lowercase().ends_with(extension) {
        path.set_file_name(format!("{name}{extension}"));
    }
}

fn format_version(version: [i64; 4]) -> String {
    let mut parts = version.as_slice();
    while let [rest @ .., 0] = parts
        && rest.len() >= 2
    {
        parts = rest;
    }
    parts
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// `4.99` -> `4990000`
fn lazarus_full_version(toolchain: &Toolchain) -> String {
    let mut parts = toolchain
        .lazarus_version
        .as_deref()
        .unwrap_or_default()
        .split(|character: char| !character.is_ascii_digit())
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let mut result = 0u32;
    for _ in 0..4 {
        result = result
            .saturating_mul(100)
            .saturating_add(parts.next().unwrap_or(0));
    }
    result.to_string()
}

pub fn push_unique<T: PartialEq>(items: &mut Vec<T>, item: T) {
    if !items.contains(&item) {
        items.push(item);
    }
}
