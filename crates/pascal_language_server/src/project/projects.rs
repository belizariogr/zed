//! Projects of all kinds with the settings for one build mode.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::syntax::{ast::CompilerMode, preprocessor::Dialect};

use super::{
    compiler_options::{CompilerOptions, DebugInformation, DefineChange, ExecutableKind},
    context::{CompilationContext, ContextKey, ContextSettings, Installation},
    delphi::{DelphiProjectFile, read_main_source, unit_name_of_reference},
    delphi_names::{DEFAULT_UNIT_ALIASES, DEFAULT_UNIT_SCOPES, VCL_UNIT_SCOPES, delphi_variables},
    evaluation::{EvaluationContext, Evaluator, OptionsOwner, Variant, push_unique},
    files::{
        extension, file_name, file_stem, parent_directory, read_text, resolve_path,
        unit_name_of_file,
    },
    lazarus::{LazarusPackageFile, LazarusProjectFile, PackageDependency},
    packages::{expand, expand_keeping_missing},
    settings::ServerSettings,
    target::{LATEST_DELPHI, Target, delphi_defines},
};

/// Extensions of the files that describe a project, the preferred ones first when several of them
/// have the same name.
pub const PROJECT_EXTENSIONS: &[&str] = &["lpi", "dproj", "bdsproj", "lpk", "lpr", "dpr", "dpk"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Lazarus,
    LazarusPackage,
    Delphi,
    /// A program without a project file, compiled with Free Pascal.
    Program,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BuildMode {
    pub name: String,
    /// Empty for Delphi, where every configuration can be built for every platform.
    pub target: String,
    pub has_debug_information: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProjectUnit {
    pub name: String,
    pub file: PathBuf,
    pub form: Option<String>,
    pub exists: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RequiredPackage {
    pub name: String,
    /// `None` when the package was not found.
    pub file: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunParameters {
    pub name: String,
    pub arguments: String,
    pub working_directory: Option<PathBuf>,
    pub environment: Vec<(String, String)>,
    /// The program to start for a library.
    pub host_application: Option<PathBuf>,
}

/// What the user chose for one project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectChoice {
    pub build_mode: Option<String>,
    pub target: Option<Target>,
}

#[derive(Debug)]
pub struct Project {
    /// The `.lpi`, `.lpk`, `.dproj`, ... or the main source of a program without a project file.
    pub file: PathBuf,
    pub kind: ProjectKind,
    pub name: String,
    pub main_source: Option<PathBuf>,
    pub build_modes: Vec<BuildMode>,
    /// The active build mode or configuration.
    pub build_mode: String,
    /// Platforms of a Delphi project.
    pub platforms: Vec<String>,
    pub target: Target,
    pub widget_set: Option<String>,
    pub units: Vec<ProjectUnit>,
    pub required_packages: Vec<RequiredPackage>,
    pub executable: Option<PathBuf>,
    pub executable_kind: ExecutableKind,
    pub output_directory: Option<PathBuf>,
    pub debug: DebugInformation,
    /// The first entry is the active one.
    pub run_parameters: Vec<RunParameters>,
    /// Problems to show to the user.
    pub problems: Vec<String>,
    /// Files whose change makes it necessary to load the project again.
    pub source_files: Vec<PathBuf>,
    pub context: Arc<CompilationContext>,
}

impl Project {
    pub fn directory(&self) -> PathBuf {
        parent_directory(&self.file)
    }

    /// Whether `file` is in the unit list or is the main source.
    pub fn lists(&self, file: &Path) -> bool {
        self.main_source.as_deref() == Some(file) || self.units.iter().any(|unit| unit.file == file)
    }
}

/// How a file which belongs to no project is understood.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LooseFileKind {
    Delphi,
    FreePascal,
    /// For Free Pascal, but also compiled by Delphi. Such files rarely select a mode.
    Shared,
}

/// Loads projects with the settings of a workspace.
#[derive(Clone, Copy)]
pub struct ProjectLoader<'a> {
    pub installation: &'a Arc<Installation>,
    pub settings: &'a ServerSettings,
    pub workspace_root: &'a Path,
}

/// The search paths and defines in the settings.
#[derive(Clone, Debug, Default)]
struct AdditionalSettings {
    unit_directories: Vec<PathBuf>,
    include_directories: Vec<PathBuf>,
    problems: Vec<String>,
}

impl ProjectLoader<'_> {
    pub fn load(&self, file: &Path, choice: &ProjectChoice) -> Result<Project> {
        match extension(file).as_str() {
            "lpi" => self.load_lazarus_project(file, choice),
            "lpk" => self.load_package(file, choice),
            "dproj" | "bdsproj" | "dpr" | "dpk" => self.load_delphi_project(file, choice),
            "lpr" | "pas" | "pp" | "p" => self.load_program(file, choice),
            other => bail!("{} files are not projects", other),
        }
    }

    /// The target that overrides the one of the project.
    fn chosen_target(&self, choice: &ProjectChoice) -> Option<Target> {
        choice
            .target
            .clone()
            .or_else(|| Target::parse(self.settings.target.as_deref()?))
    }

    fn evaluation<'a>(&'a self, variant: &'a Variant) -> EvaluationContext<'a> {
        EvaluationContext {
            toolchain: &self.installation.toolchain,
            system: &self.installation.system,
            registry: &self.installation.packages,
            variant,
        }
    }

    fn additional_settings(&self, variant: &Variant) -> AdditionalSettings {
        let settings = self.settings;
        if settings.unit_search_paths.is_empty() && settings.include_search_paths.is_empty() {
            return AdditionalSettings::default();
        }
        let options = CompilerOptions::with_defaults();
        let file = self.workspace_root.join("workspace");
        let evaluator = Evaluator::new(
            self.evaluation(variant),
            OptionsOwner::Project {
                file: &file,
                title: "",
                main_source: None,
                version: None,
            },
            &options,
            &[],
        );
        let mut result = AdditionalSettings::default();
        let cache = &self.installation.directories;
        let mut directories = |setting: &str, paths: &[String]| {
            let mut directories = Vec::new();
            for path in paths {
                let resolved = self
                    .installation
                    .system
                    .resolve(self.workspace_root, &evaluator.expand(path));
                let found = expand(&[resolved], cache);
                if found.is_empty() {
                    result.problems.push(format!(
                        "The folder `{path}` in the setting `{setting}` was not found."
                    ));
                }
                for directory in found {
                    push_unique(&mut directories, directory);
                }
            }
            directories
        };
        let unit_directories = directories("unit_search_paths", &settings.unit_search_paths);
        let include_directories =
            directories("include_search_paths", &settings.include_search_paths);
        AdditionalSettings {
            unit_directories,
            include_directories,
            ..result
        }
    }

    fn additional_defines(&self) -> impl Iterator<Item = DefineChange> {
        self.settings
            .defines
            .iter()
            .filter_map(|define| DefineChange::define(define))
    }

    fn load_lazarus_project(&self, file: &Path, choice: &ProjectChoice) -> Result<Project> {
        let project = LazarusProjectFile::read(file)?;
        let installation = self.installation;
        let toolchain = &installation.toolchain;
        let cache = &installation.directories;
        let directory = project.directory();
        let mut problems = Vec::new();

        let target_of = |options: &CompilerOptions| {
            let name = |name: &str, default: &str| {
                if name.is_empty() || name == "default" {
                    default.to_owned()
                } else {
                    name.to_owned()
                }
            };
            Target::new(
                &name(&options.processor, &toolchain.default_target.processor),
                &name(
                    &options.operating_system,
                    &toolchain.default_target.operating_system,
                ),
            )
        };
        let build_modes: Vec<BuildMode> = project
            .build_modes
            .iter()
            .map(|mode| BuildMode {
                name: mode.name.clone(),
                target: target_of(&mode.options).to_string(),
                has_debug_information: mode.options.debug.enabled,
            })
            .collect();
        let wanted = choice
            .build_mode
            .as_deref()
            .or(self.settings.build_mode.as_deref());
        let find = |name: &str| {
            project
                .build_modes
                .iter()
                .find(|mode| mode.name.eq_ignore_ascii_case(name))
        };
        let host = Target::host().to_string();
        let active = wanted
            .and_then(find)
            .or_else(|| project.active_build_mode.as_deref().and_then(find))
            .or_else(|| {
                let debug = build_modes.iter().find(|mode| {
                    mode.target == host && mode.name.to_lowercase().contains("debug")
                })?;
                find(&debug.name)
            })
            .or_else(|| project.build_modes.first());
        let Some(active) = active else {
            bail!("the project has no build mode");
        };
        if let Some(wanted) = wanted
            && !active.name.eq_ignore_ascii_case(wanted)
        {
            problems.push(format!(
                "{} has no build mode `{wanted}`, using `{}`.",
                file_name(file),
                active.name
            ));
        }
        let options = &active.options;
        let target = self
            .chosen_target(choice)
            .unwrap_or_else(|| target_of(options));

        // Macro values of old files precede the rows of the build matrix.
        let widget_set_macro = active
            .macros
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("LCLWidgetType"))
            .map(|(_, value)| value.as_str());
        let has_matrix_widget_set = project.matrix.iter().any(|option| {
            option.macro_name.eq_ignore_ascii_case("LCLWidgetType")
                && option.is_active_in(&active.name)
        });
        let widget_set = self.settings.widget_set.as_deref().or_else(|| {
            (!has_matrix_widget_set)
                .then(|| widget_set_macro.or(options.widget_set.as_deref()))
                .flatten()
        });
        let variant = Variant::new(
            toolchain,
            target.clone(),
            &active.name,
            &project.matrix,
            widget_set,
        );
        let package_variant = Arc::new(variant.for_packages());
        let mut closure = installation.package_closure(
            &project.required_packages,
            &directory,
            &package_variant,
            !project.uses_design_time_packages,
        );
        closure.packages.reverse();

        let main_source = project.main_unit.as_ref().map(|main_unit| {
            let path = resolve_path(&directory, main_unit);
            cache.find_file(&path).unwrap_or(path)
        });
        let title = project.title();
        let inherited_macros: Vec<(String, String)> = active
            .macros
            .iter()
            .cloned()
            .chain(
                closure
                    .packages
                    .iter()
                    .rev()
                    .flat_map(|package| package.options.exported_macros.iter().cloned()),
            )
            .collect();
        let evaluator = Evaluator::new(
            self.evaluation(&variant),
            OptionsOwner::Project {
                file,
                title: &title,
                main_source: main_source.as_deref(),
                version: project.version,
            },
            options,
            &inherited_macros,
        );
        let evaluated = evaluator.evaluate();
        report_unknown_macros(&mut problems, file, &evaluated.unknown_macros);

        let units: Vec<ProjectUnit> = project
            .units
            .iter()
            .filter(|unit| unit.is_part_of_project)
            .map(|unit| {
                let path = resolve_path(&directory, &unit.file);
                let found = cache.find_file(&path);
                ProjectUnit {
                    name: unit.unit_name.clone(),
                    exists: found.is_some(),
                    file: found.unwrap_or(path),
                    form: unit.form_name.clone(),
                }
            })
            .collect();

        let unit_directories = existing_directories(
            &mut problems,
            &evaluated.own.unit_directories,
            installation,
            // The compiled units of packages are replaced by the sources in the package.
            &|directory| {
                closure
                    .packages
                    .iter()
                    .any(|package| package.options.output_directory == *directory)
            },
        );
        let mut include_directories =
            expand_keeping_missing(&evaluated.own.include_directories, cache);
        for package in &closure.packages {
            for directory in &package.usage_include_directories {
                push_unique(&mut include_directories, directory.clone());
            }
        }

        let (mut defines, mut arguments) = installation.free_pascal_arguments(&target);
        arguments.mode = Some(options.mode);
        if options.ansi_strings {
            arguments.ansi_strings = Some(true);
        }
        options.apply_letter_switches(&mut arguments);
        arguments.extend(closure.usage_arguments());
        arguments.extend(evaluated.own.arguments.clone());
        arguments.defines.extend(self.additional_defines());
        for change in &arguments.defines {
            change.apply(&mut defines);
        }
        let additional = self.additional_settings(&variant);
        let dialect = Dialect::FreePascal {
            version: toolchain.version(),
        };
        let mode = arguments.mode.unwrap_or(options.mode);

        let mut required_packages: Vec<RequiredPackage> = closure
            .packages
            .iter()
            .map(|package| RequiredPackage {
                name: package.name().to_owned(),
                file: Some(package.file.path.clone()),
            })
            .collect();
        for name in &closure.missing {
            // Without Lazarus its own packages are missing in every project.
            if toolchain.lazarus_directory.is_some() {
                problems.push(format!(
                    "The package {name} required by {} was not found.",
                    file_name(file)
                ));
            }
            required_packages.push(RequiredPackage {
                name: name.clone(),
                file: None,
            });
        }

        let mut settings = ContextSettings {
            name: format!("{title} ({})", active.name),
            target: target.clone(),
            dialect,
            mode,
            switches: arguments.switches(dialect, mode),
            letter_switches: arguments.letter_switches.clone(),
            defines: Arc::new(defines),
            base_directory: main_source
                .as_deref()
                .map(parent_directory)
                .unwrap_or_else(|| directory.clone()),
            unit_directories,
            include_directories,
            unit_scopes: arguments.namespaces.clone(),
            missing_packages: closure.missing,
            packages: closure.packages,
            free_pascal: installation.free_pascal(&target),
            searches_workspace: true,
            ..ContextSettings::default()
        };
        settings.add_units(&units);
        settings.add_directories(additional.unit_directories, additional.include_directories);
        // The directories of listed units are searched by the IDE only.
        for unit in units.iter().filter(|unit| unit.exists) {
            if unit_name_of_file(&file_name(&unit.file)).is_some() {
                push_unique(&mut settings.unit_directories, parent_directory(&unit.file));
            }
        }
        let base_directory = settings.base_directory.clone();
        settings
            .unit_directories
            .retain(|directory| *directory != base_directory);

        let run_parameters = project
            .run_parameters
            .iter()
            .map(|parameters| RunParameters {
                name: parameters.mode.clone(),
                arguments: evaluator.expand(&parameters.command_line),
                working_directory: non_empty(&evaluator.expand(&parameters.working_directory))
                    .map(|path| resolve_path(&directory, &path)),
                environment: parameters
                    .environment
                    .iter()
                    .map(|(name, value)| (name.clone(), evaluator.expand(value)))
                    .collect(),
                host_application: non_empty(&evaluator.expand(&parameters.host_application))
                    .map(|path| resolve_path(&directory, &path)),
            })
            .collect();
        let mut source_files = vec![file.to_path_buf(), file.with_extension("lps")];
        source_files.extend(
            settings
                .packages
                .iter()
                .map(|package| package.file.path.clone()),
        );
        Ok(Project {
            file: file.to_path_buf(),
            kind: ProjectKind::Lazarus,
            name: title.clone().into_owned(),
            build_modes,
            build_mode: active.name.clone(),
            platforms: Vec::new(),
            widget_set: Some(variant.widget_set.clone()),
            units,
            required_packages,
            executable: evaluator.executable(),
            executable_kind: options.executable_kind,
            output_directory: evaluated
                .has_output_directory
                .then_some(evaluated.output_directory),
            debug: options.debug.clone(),
            run_parameters,
            problems,
            source_files,
            context: CompilationContext::new(
                installation.clone(),
                ContextKey::Project {
                    file: file.to_path_buf(),
                    build_mode: active.name.clone(),
                    target: target.to_string(),
                },
                settings,
            ),
            target,
            main_source,
        })
    }

    /// Mistakes in the settings, which concern all projects.
    pub fn settings_problems(&self) -> Vec<String> {
        let mut problems = self
            .additional_settings(&self.default_variant(&ProjectChoice::default()))
            .problems;
        if let Some(target) = &self.settings.target
            && Target::parse(target).is_none()
        {
            problems.push(format!(
                "`{target}` in the setting `target` is not a target. Use a name like \
                 `x86_64-linux` or `win64`."
            ));
        }
        problems
    }

    /// The variant of packages that belong to no project.
    pub fn default_variant(&self, choice: &ProjectChoice) -> Arc<Variant> {
        let toolchain = &self.installation.toolchain;
        let target = self
            .chosen_target(choice)
            .unwrap_or_else(|| toolchain.default_target.clone());
        let variant = Variant::new(
            toolchain,
            target,
            "default",
            &[],
            self.settings.widget_set.as_deref(),
        );
        Arc::new(variant.for_packages())
    }

    fn load_package(&self, file: &Path, choice: &ProjectChoice) -> Result<Project> {
        let installation = self.installation;
        let Some(package) = installation.packages.load(file) else {
            // Loading again tells why.
            LazarusPackageFile::read(file)?;
            bail!("{} could not be read", file.display());
        };
        let variant = self.default_variant(choice);
        let context = installation.package_context(&package, &variant);
        let settings = &context.settings;
        let directory = package.directory();
        let cache = &installation.directories;
        let mut required_packages: Vec<RequiredPackage> = settings
            .packages
            .iter()
            .map(|required| RequiredPackage {
                name: required.name().to_owned(),
                file: Some(required.file.path.clone()),
            })
            .collect();
        let mut problems = Vec::new();
        for name in &settings.missing_packages {
            if installation.toolchain.lazarus_directory.is_some() {
                problems.push(format!(
                    "The package {name} required by {} was not found.",
                    package.name
                ));
            }
            required_packages.push(RequiredPackage {
                name: name.clone(),
                file: None,
            });
        }
        let units = package
            .units
            .iter()
            .filter_map(|unit| {
                Some(ProjectUnit {
                    name: unit.unit_name.clone(),
                    file: cache.find_file(&resolve_path(&directory, &unit.file))?,
                    form: None,
                    exists: true,
                })
            })
            .collect();
        Ok(Project {
            file: file.to_path_buf(),
            kind: ProjectKind::LazarusPackage,
            name: package.name.clone(),
            main_source: None,
            build_modes: Vec::new(),
            build_mode: String::new(),
            platforms: Vec::new(),
            target: variant.target.clone(),
            widget_set: Some(variant.widget_set.clone()),
            units,
            required_packages,
            executable: None,
            executable_kind: ExecutableKind::Library,
            output_directory: settings
                .own_package
                .as_ref()
                .map(|package| package.options.output_directory.clone()),
            debug: package.options.debug.clone(),
            run_parameters: Vec::new(),
            problems,
            source_files: std::iter::once(file.to_path_buf())
                .chain(
                    settings
                        .packages
                        .iter()
                        .map(|required| required.file.path.clone()),
                )
                .collect(),
            context,
        })
    }

    fn load_delphi_project(&self, file: &Path, choice: &ProjectChoice) -> Result<Project> {
        let project = DelphiProjectFile::read(file)?;
        let installation = self.installation;
        let toolchain = &installation.toolchain;
        let cache = &installation.directories;
        let directory = project.directory();
        let mut problems = Vec::new();

        let wanted = choice
            .build_mode
            .as_deref()
            .or(self.settings.build_mode.as_deref());
        let find = |name: &str| {
            project
                .configurations
                .iter()
                .find(|configuration| configuration.eq_ignore_ascii_case(name))
                .cloned()
        };
        let configuration = wanted
            .and_then(find)
            .or_else(|| find("Debug"))
            .unwrap_or_else(|| project.default_configuration.clone());
        if let Some(wanted) = wanted
            && !configuration.eq_ignore_ascii_case(wanted)
        {
            problems.push(format!(
                "{} has no build configuration `{wanted}`, using `{configuration}`.",
                file_name(file)
            ));
        }
        let platform = self
            .chosen_target(choice)
            .map(|target| target.delphi_platform().to_owned())
            .unwrap_or_else(|| project.default_platform.clone());
        let target =
            Target::from_delphi_platform(&platform).unwrap_or_else(|| Target::new("i386", "win32"));

        let variables = toolchain
            .delphi
            .as_ref()
            .map(|delphi| delphi_variables(delphi, &installation.system))
            // Without RAD Studio, paths into it must not turn into others.
            .unwrap_or_else(|| {
                [
                    "BDS",
                    "BDSLIB",
                    "BDSBIN",
                    "BDSCOMMONDIR",
                    "BDSUSERDIR",
                    "DELPHI",
                ]
                .map(|name| (name, format!("$({name})")))
                .to_vec()
            });
        let environment: Vec<(&str, &str)> = installation.system.variables().collect();
        let options = project.options(&configuration, &platform, &variables, &environment);
        let expand_variables = |text: &str| {
            let mut text = text.to_owned();
            // Only the oldest project files, which MSBuild has not evaluated, contain any.
            for (name, value) in &variables {
                for reference in [format!("$({name})"), format!("$({})", name.to_lowercase())] {
                    text = text.replace(&reference, value);
                }
            }
            let mut rest = text.clone();
            while let Some(start) = rest.find("$(") {
                let Some(end) = rest.get(start + 2..).and_then(|tail| tail.find(')')) else {
                    break;
                };
                let name = rest.get(start + 2..start + 2 + end).unwrap_or_default();
                if let Some(value) = installation.system.variable_ignoring_case(name) {
                    let reference = format!("$({name})");
                    text = text.replace(&reference, value);
                }
                rest = rest
                    .get(start + 2 + end + 1..)
                    .unwrap_or_default()
                    .to_owned();
            }
            text
        };
        let directories = |paths: &[String]| -> Vec<PathBuf> {
            paths
                .iter()
                .map(|path| expand_variables(path))
                .filter(|path| !path.contains("$("))
                .map(|path| resolve_path(&directory, &path))
                .collect()
        };
        let unit_directories = existing_directories(
            &mut problems,
            &directories(&options.unit_paths),
            installation,
            &|_| false,
        );

        let units: Vec<ProjectUnit> = project
            .references
            .iter()
            .filter_map(|reference| {
                let name = unit_name_of_reference(&reference.file)?;
                let path = resolve_path(&directory, &reference.file);
                let found = cache.find_file(&path);
                Some(ProjectUnit {
                    name: name.to_owned(),
                    exists: found.is_some(),
                    file: found.unwrap_or(path),
                    form: reference.form.clone(),
                })
            })
            .collect();

        let compiler_version = project.compiler_version.unwrap_or_else(|| {
            toolchain
                .delphi
                .as_ref()
                .map_or(LATEST_DELPHI, |delphi| delphi.compiler_version)
        });
        let mut defines = delphi_defines(compiler_version, &platform);
        for define in &options.defines {
            if let Some(change) = DefineChange::define(define) {
                change.apply(&mut defines);
            }
        }
        for change in self.additional_defines() {
            change.apply(&mut defines);
        }
        let dialect = Dialect::Delphi { compiler_version };
        let mode = dialect.default_mode();
        let base_directory = project
            .main_source
            .as_deref()
            .map(parent_directory)
            .unwrap_or_else(|| directory.clone());

        let mut settings = ContextSettings {
            name: format!("{} ({configuration} {platform})", file_stem(file)),
            target: target.clone(),
            dialect,
            mode,
            switches: dialect.switches(mode),
            letter_switches: options.letter_switches(),
            defines: Arc::new(defines),
            base_directory,
            unit_directories,
            include_directories: expand_keeping_missing(
                &directories(&options.include_paths),
                cache,
            ),
            unit_scopes: if options.unit_scopes.is_empty() {
                let framework: &[&str] = if project.uses_firemonkey {
                    &["Fmx"]
                } else {
                    VCL_UNIT_SCOPES
                };
                DEFAULT_UNIT_SCOPES
                    .iter()
                    .chain(framework)
                    .map(|scope| (*scope).to_owned())
                    .collect()
            } else {
                options.unit_scopes.clone()
            },
            delphi_sources: installation.delphi_sources(&target),
            searches_workspace: true,
            ..ContextSettings::default()
        };
        for (alias, unit) in DEFAULT_UNIT_ALIASES
            .iter()
            .map(|(alias, unit)| (alias.to_lowercase(), (*unit).to_owned()))
            .chain(
                options
                    .unit_aliases
                    .iter()
                    .map(|(alias, unit)| (alias.to_lowercase(), unit.clone())),
            )
        {
            settings.unit_aliases.insert(alias, unit);
        }
        settings.add_units(&units);
        let variant = self.add_stand_ins(&mut settings);
        let additional = self.additional_settings(&variant);
        settings.add_directories(additional.unit_directories, additional.include_directories);

        let mut source_files = vec![file.to_path_buf()];
        source_files.extend(project.main_source.clone());
        if extension(file) != "dproj" {
            source_files.extend([file.with_extension("dof"), file.with_extension("cfg")]);
        } else {
            source_files.extend(project.option_sets());
        }
        let executable_kind = if options.is_library || project.is_package {
            ExecutableKind::Library
        } else {
            ExecutableKind::Program
        };
        let executable = {
            let output = if project.is_package {
                &options.package_output_directory
            } else {
                &options.executable_directory
            };
            let output = expand_variables(output);
            let output = if output.is_empty() {
                directory.clone()
            } else {
                resolve_path(&directory, &output)
            };
            let name = if options.output_name.is_empty() {
                file_stem(project.main_source.as_deref().unwrap_or(file))
            } else {
                options.output_name.clone()
            };
            let extension = match executable_kind {
                _ if project.is_package => ".bpl",
                ExecutableKind::Program => target.executable_extension(),
                ExecutableKind::Library => target.library_extension(),
            };
            Some(output.join(format!("{name}{extension}")))
        };
        let run_path = |path: &str| {
            non_empty(&expand_variables(path)).map(|path| resolve_path(&directory, &path))
        };
        Ok(Project {
            file: file.to_path_buf(),
            kind: ProjectKind::Delphi,
            name: file_stem(file),
            build_modes: project
                .configurations
                .iter()
                .map(|configuration| BuildMode {
                    name: configuration.clone(),
                    target: String::new(),
                    has_debug_information: configuration.to_lowercase().contains("debug"),
                })
                .collect(),
            build_mode: configuration.clone(),
            platforms: project.platforms.clone(),
            widget_set: None,
            units,
            required_packages: project
                .required_packages
                .iter()
                .map(|name| RequiredPackage {
                    name: name.clone(),
                    file: None,
                })
                .collect(),
            executable,
            executable_kind,
            output_directory: run_path(&options.unit_output_directory),
            debug: DebugInformation {
                enabled: options.has_debug_information,
                format: String::new(),
                external_file: false,
                strip_symbols: false,
            },
            run_parameters: vec![RunParameters {
                name: String::new(),
                arguments: options.run_parameters.clone(),
                working_directory: run_path(&options.working_directory),
                environment: Vec::new(),
                host_application: run_path(&options.host_application),
            }],
            problems,
            source_files,
            context: CompilationContext::new(
                installation.clone(),
                ContextKey::Project {
                    file: file.to_path_buf(),
                    build_mode: configuration,
                    target: target.to_string(),
                },
                settings,
            ),
            main_source: project.main_source.clone(),
            target,
        })
    }

    /// Without the sources of RAD Studio its units are replaced by those of Free Pascal and the
    /// LCL, for the platform of the project and not the one of this machine: only there units like
    /// `Windows` exist.
    fn add_stand_ins(&self, settings: &mut ContextSettings) -> Variant {
        let installation = self.installation;
        let toolchain = &installation.toolchain;
        let variant = Variant::new(
            toolchain,
            settings.target.clone(),
            "default",
            &[],
            self.settings.widget_set.as_deref(),
        );
        if settings.delphi_sources.is_some() {
            return variant;
        }
        settings.stand_ins = installation.free_pascal_stand_ins(&settings.target);
        let dependencies = ["LCL", "LazControls"].map(|name| PackageDependency {
            name: name.to_owned(),
            default_file: None,
            prefers_default_file: false,
            is_fpmake: false,
        });
        let closure = installation.package_closure(
            &dependencies,
            self.workspace_root,
            &Arc::new(variant.for_packages()),
            true,
        );
        settings.packages = closure.packages;
        settings.packages.reverse();
        variant
    }

    fn load_program(&self, file: &Path, choice: &ProjectChoice) -> Result<Project> {
        let directory = parent_directory(file);
        let source = read_main_source(&read_text(file)?);
        let default_mode = Dialect::default().default_mode();
        let mut settings = self.free_pascal_settings(&directory, default_mode, choice);
        let uses_forms = source.units.iter().any(|unit| {
            ["interfaces", "forms"]
                .iter()
                .any(|name| unit.name.eq_ignore_ascii_case(name))
        });
        if uses_forms {
            self.add_forms_library(&mut settings, choice);
        }
        let cache = &self.installation.directories;
        let mut units = Vec::new();
        for unit in source.units {
            let Some(path) = unit.file else { continue };
            let path = resolve_path(&directory, &path);
            let found = cache.find_file(&path);
            units.push(ProjectUnit {
                name: unit.name,
                exists: found.is_some(),
                file: found.unwrap_or(path),
                form: unit.form,
            });
        }
        settings.add_units(&units);
        settings.name = file_name(file);
        let target = settings.target.clone();
        let executable_kind = if source.keyword == "library" {
            ExecutableKind::Library
        } else {
            ExecutableKind::Program
        };
        let name = file_stem(file);
        let executable = directory.join(match executable_kind {
            ExecutableKind::Program => format!("{name}{}", target.executable_extension()),
            // The compiler adds the prefix, too.
            ExecutableKind::Library if target.is_unix() => {
                format!("lib{name}{}", target.library_extension())
            }
            ExecutableKind::Library => format!("{name}{}", target.library_extension()),
        });
        Ok(Project {
            file: file.to_path_buf(),
            kind: ProjectKind::Program,
            name,
            main_source: Some(file.to_path_buf()),
            build_modes: Vec::new(),
            build_mode: String::new(),
            platforms: Vec::new(),
            widget_set: None,
            units,
            required_packages: Vec::new(),
            executable: Some(executable),
            executable_kind,
            output_directory: None,
            debug: CompilerOptions::with_defaults().debug,
            run_parameters: Vec::new(),
            problems: Vec::new(),
            source_files: vec![file.to_path_buf()],
            context: CompilationContext::new(
                self.installation.clone(),
                ContextKey::Project {
                    file: file.to_path_buf(),
                    build_mode: String::new(),
                    target: target.to_string(),
                },
                settings,
            ),
            target,
        })
    }

    /// Makes the LCL visible.
    fn add_forms_library(&self, settings: &mut ContextSettings, choice: &ProjectChoice) {
        let mut closure = self.installation.package_closure(
            &[PackageDependency {
                name: "LCL".to_owned(),
                default_file: None,
                prefers_default_file: false,
                is_fpmake: false,
            }],
            &settings.base_directory,
            &self.default_variant(choice),
            true,
        );
        for change in &closure.usage_arguments().defines {
            change.apply(Arc::make_mut(&mut settings.defines));
        }
        closure.packages.reverse();
        settings.packages = closure.packages;
    }

    /// What Free Pascal does with a file of `directory` when it is called without options.
    fn free_pascal_settings(
        &self,
        directory: &Path,
        default_mode: CompilerMode,
        choice: &ProjectChoice,
    ) -> ContextSettings {
        let installation = self.installation;
        let toolchain = &installation.toolchain;
        let target = self
            .chosen_target(choice)
            .unwrap_or_else(|| toolchain.default_target.clone());
        let (mut defines, mut arguments) = installation.free_pascal_arguments(&target);
        arguments.defines.extend(self.additional_defines());
        for change in &arguments.defines {
            change.apply(&mut defines);
        }
        let dialect = Dialect::FreePascal {
            version: toolchain.version(),
        };
        let mode = arguments.mode.unwrap_or(default_mode);
        let mut settings = ContextSettings {
            name: "Free Pascal".to_owned(),
            target: target.clone(),
            dialect,
            mode,
            switches: arguments.switches(dialect, mode),
            letter_switches: arguments.letter_switches.clone(),
            defines: Arc::new(defines),
            base_directory: directory.to_path_buf(),
            unit_scopes: arguments.namespaces,
            free_pascal: installation.free_pascal(&target),
            searches_workspace: true,
            ..ContextSettings::default()
        };
        let variant = Variant::new(
            toolchain,
            target,
            "default",
            &[],
            self.settings.widget_set.as_deref(),
        );
        let additional = self.additional_settings(&variant);
        settings.add_directories(additional.unit_directories, additional.include_directories);
        settings
    }

    /// The context of files which belong to no project. Such files are compiled by nothing, so the
    /// LCL is visible as well.
    pub fn loose_file_context(
        &self,
        directory: &Path,
        kind: LooseFileKind,
        choice: &ProjectChoice,
    ) -> Arc<CompilationContext> {
        let installation = self.installation;
        let mut settings = if kind == LooseFileKind::Delphi {
            let target = self
                .chosen_target(choice)
                .filter(Target::is_windows)
                .unwrap_or_else(|| Target::new("i386", "win32"));
            let compiler_version = installation
                .toolchain
                .delphi
                .as_ref()
                .map_or(LATEST_DELPHI, |delphi| delphi.compiler_version);
            let dialect = Dialect::Delphi { compiler_version };
            let mode = dialect.default_mode();
            let mut defines = delphi_defines(compiler_version, target.delphi_platform());
            for change in self.additional_defines() {
                change.apply(&mut defines);
            }
            let mut settings = ContextSettings {
                name: "Delphi".to_owned(),
                dialect,
                mode,
                switches: dialect.switches(mode),
                defines: Arc::new(defines),
                base_directory: directory.to_path_buf(),
                unit_scopes: DEFAULT_UNIT_SCOPES
                    .iter()
                    .chain(VCL_UNIT_SCOPES)
                    .map(|scope| (*scope).to_owned())
                    .collect(),
                unit_aliases: DEFAULT_UNIT_ALIASES
                    .iter()
                    .map(|(alias, unit)| (alias.to_lowercase(), (*unit).to_owned()))
                    .collect(),
                delphi_sources: installation.delphi_sources(&target),
                searches_workspace: true,
                target,
                ..ContextSettings::default()
            };
            let variant = self.add_stand_ins(&mut settings);
            let additional = self.additional_settings(&variant);
            settings.add_directories(additional.unit_directories, additional.include_directories);
            settings
        } else {
            // The mode of new projects in Lazarus. In that of the compiler, classes are unknown.
            let mode = if kind == LooseFileKind::Shared {
                CompilerMode::Delphi
            } else {
                CompilerMode::ObjFpc
            };
            let mut settings = self.free_pascal_settings(directory, mode, choice);
            self.add_forms_library(&mut settings, choice);
            settings
        };
        settings.name = format!("{} files without project", settings.name);
        CompilationContext::new(
            installation.clone(),
            ContextKey::LooseFile {
                directory: directory.to_path_buf(),
                kind,
                target: settings.target.to_string(),
            },
            settings,
        )
    }
}

impl ContextSettings {
    fn add_units(&mut self, units: &[ProjectUnit]) {
        let mut listed: FxHashMap<String, PathBuf> = FxHashMap::default();
        let mut dangling: FxHashSet<String> = FxHashSet::default();
        for unit in units {
            let is_unit = super::files::unit_name_of_file(&file_name(&unit.file)).is_some();
            if !is_unit {
                continue;
            }
            let key = unit.name.to_lowercase();
            if unit.exists {
                listed.entry(key).or_insert_with(|| unit.file.clone());
            } else {
                dangling.insert(key);
            }
        }
        dangling.retain(|name| !listed.contains_key(name));
        self.listed_units = listed;
        self.dangling_units = dangling;
    }

    fn add_directories(
        &mut self,
        unit_directories: Vec<PathBuf>,
        include_directories: Vec<PathBuf>,
    ) {
        for directory in unit_directories {
            push_unique(&mut self.unit_directories, directory);
        }
        for directory in include_directories {
            push_unique(&mut self.include_directories, directory);
        }
    }
}

fn non_empty(text: &str) -> Option<String> {
    Some(text.trim())
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Existing directories of a search path. Those that do not exist are reported.
fn existing_directories(
    problems: &mut Vec<String>,
    patterns: &[PathBuf],
    installation: &Installation,
    is_ignored: &dyn Fn(&PathBuf) -> bool,
) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for pattern in patterns.iter().filter(|pattern| !is_ignored(pattern)) {
        let found = expand(std::slice::from_ref(pattern), &installation.directories);
        if found.is_empty() {
            problems.push(format!(
                "The folder {} in the unit search path does not exist.",
                pattern.display()
            ));
        }
        let missing = found.is_empty();
        for directory in found {
            push_unique(&mut directories, directory);
        }
        // Keep a missing folder so units are found once it appears, without restarting.
        if missing && !pattern.to_string_lossy().contains(['*', '?']) {
            push_unique(&mut directories, pattern.clone());
        }
    }
    directories
}

fn report_unknown_macros(problems: &mut Vec<String>, file: &Path, macros: &[String]) {
    let mut names: Vec<Cow<str>> = Vec::new();
    for name in macros {
        push_unique(&mut names, Cow::Borrowed(name.as_str()));
    }
    if !names.is_empty() {
        problems.push(format!(
            "{} uses unknown macros: {}.",
            file_name(file),
            names.join(", ")
        ));
    }
}
