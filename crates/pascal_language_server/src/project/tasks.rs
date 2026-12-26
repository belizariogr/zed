//! Command lines for building and running projects.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use super::{
    compiler_options::ExecutableKind,
    context::{CompilationContext, ContextSettings},
    files::{extension, file_name, parent_directory},
    projects::{Project, ProjectKind},
    target::Target,
    toolchain::Toolchain,
};
use crate::syntax::ast::CompilerMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildAction {
    Build,
    /// Compiles units which have not changed, too.
    Rebuild,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLine {
    pub program: String,
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
    pub environment: Vec<(String, String)>,
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

/// How to build a project with its active build mode.
pub fn build_command(
    project: &Project,
    toolchain: &Toolchain,
    action: BuildAction,
) -> Result<CommandLine> {
    match project.kind {
        ProjectKind::Lazarus | ProjectKind::LazarusPackage => {
            lazarus_command(project, toolchain, action)
        }
        ProjectKind::Delphi => delphi_command(project, toolchain, action),
        ProjectKind::Program => {
            let mut command = compile_command(&project.context, toolchain, &project.file, action)?;
            command.working_directory = project.directory();
            Ok(command)
        }
    }
}

/// `lazbuild` in the directory of Lazarus.
pub fn find_lazbuild(toolchain: &Toolchain) -> Option<PathBuf> {
    let directory = toolchain.lazarus_directory.as_ref()?;
    ["lazbuild", "lazbuild.exe"]
        .iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
}

fn lazarus_command(
    project: &Project,
    toolchain: &Toolchain,
    action: BuildAction,
) -> Result<CommandLine> {
    let lazbuild = find_lazbuild(toolchain).context(
        "`lazbuild` was not found. Set `lazarus_directory` to the folder of Lazarus which \
         contains it.",
    )?;
    // Leaves out what it tells about the project, but not the messages of the compiler.
    let mut arguments = vec!["--quiet".to_owned()];
    if toolchain.needs_config_argument
        && let Some(directory) = &toolchain.config_directory
    {
        arguments.push(format!("--primary-config-path={}", text(directory)));
    }
    if action == BuildAction::Rebuild {
        arguments.push("--build-all".to_owned());
    }
    let mode = project
        .build_modes
        .iter()
        .find(|mode| mode.name == project.build_mode);
    if project.build_modes.len() > 1 {
        arguments.push(format!("--build-mode={}", project.build_mode));
    }
    let mode_target = mode.and_then(|mode| Target::parse(&mode.target));
    if mode_target.as_ref().unwrap_or(&toolchain.default_target) != &project.target {
        arguments.push(format!(
            "--operating-system={}",
            project.target.operating_system
        ));
        arguments.push(format!("--cpu={}", project.target.processor));
    }
    arguments.push(text(&project.file));
    Ok(CommandLine {
        program: text(&lazbuild),
        arguments,
        working_directory: project.directory(),
        environment: Vec::new(),
    })
}

/// How to compile a single program without a project file.
pub fn compile_command(
    context: &CompilationContext,
    toolchain: &Toolchain,
    file: &Path,
    action: BuildAction,
) -> Result<CommandLine> {
    let compiler = free_pascal_compiler(context, toolchain, file)?;
    let mut arguments = vec![
        "-g".to_owned(),
        "-gl".to_owned(),
        "-gw3".to_owned(),
        "-O1".to_owned(),
        // Prefixes messages with the full path, which makes them clickable.
        "-vbq".to_owned(),
    ];
    if action == BuildAction::Rebuild {
        arguments.push("-B".to_owned());
    }
    add_context_arguments(context, toolchain, &mut arguments);
    arguments.push(file_name(file));
    Ok(CommandLine {
        program: text(compiler),
        arguments,
        working_directory: parent_directory(file),
        environment: Vec::new(),
    })
}

/// How to let the compiler check a single file, which can be a unit of a project. What the
/// compiler writes goes to `output_directory`, so that builds are not affected.
pub fn check_command(
    context: &CompilationContext,
    project: Option<&Project>,
    toolchain: &Toolchain,
    file: &Path,
    output_directory: &Path,
) -> Result<CommandLine> {
    let compiler = free_pascal_compiler(context, toolchain, file)?;
    let mut arguments = vec!["-Cn".to_owned(), "-vewnhibq".to_owned()];
    // A program without a project file is compiled with the defaults of the compiler, but Lazarus
    // passes its own ones.
    if project.is_some_and(|project| project.kind != ProjectKind::Program) {
        arguments.push(format!("-M{}", mode_name(context.settings.mode)));
        arguments.push("-Scghi".to_owned());
    }
    add_context_arguments(context, toolchain, &mut arguments);
    arguments.push(format!("-FE{}", text(output_directory)));
    arguments.push(format!("-FU{}", text(output_directory)));
    arguments.push(text(file));
    Ok(CommandLine {
        program: text(compiler),
        arguments,
        working_directory: project.map_or_else(|| parent_directory(file), Project::directory),
        environment: Vec::new(),
    })
}

fn free_pascal_compiler<'a>(
    context: &CompilationContext,
    toolchain: &'a Toolchain,
    file: &Path,
) -> Result<&'a Path> {
    if context.settings.dialect.is_delphi() {
        bail!("{} is a file for Delphi", file_name(file));
    }
    toolchain
        .compiler
        .as_deref()
        .context("The Free Pascal compiler was not found. Set `fpc_compiler` to the path of `fpc`.")
}

fn add_context_arguments(
    context: &CompilationContext,
    toolchain: &Toolchain,
    arguments: &mut Vec<String>,
) {
    let settings = &context.settings;
    if settings.target != toolchain.default_target {
        arguments.push(format!("-P{}", settings.target.processor));
        arguments.push(format!("-T{}", settings.target.operating_system));
    }
    arguments.append(&mut project_defines(context, settings));
    let packages = settings
        .packages
        .iter()
        .map(|package| &package.options.output_directory);
    add_directories("-Fu", packages.chain(&settings.unit_directories), arguments);
    add_directories("-Fi", &settings.include_directories, arguments);
}

/// The symbols which the compiler does not define on its own.
fn project_defines(context: &CompilationContext, settings: &ContextSettings) -> Vec<String> {
    let known = context.installation().free_pascal_defines(&settings.target);
    let mut defines: Vec<String> = settings
        .defines
        .iter()
        .filter(|(name, _)| !known.is_defined(*name))
        .map(|(name, value)| match value {
            Some(value) => format!("-d{name}:={value}"),
            None => format!("-d{name}"),
        })
        .collect();
    defines.sort();
    defines
}

/// One argument for all directories keeps the command readable, there can be a hundred of them.
fn add_directories<'a>(
    option: &str,
    directories: impl IntoIterator<Item = &'a PathBuf>,
    arguments: &mut Vec<String>,
) {
    let directories: Vec<String> = directories
        .into_iter()
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(|directory| text(directory))
        .collect();
    if !directories.is_empty() {
        arguments.push(format!("{option}{}", directories.join(";")));
    }
}

fn mode_name(mode: CompilerMode) -> &'static str {
    match mode {
        CompilerMode::Fpc => "fpc",
        CompilerMode::ObjFpc => "objfpc",
        CompilerMode::Delphi => "delphi",
        CompilerMode::DelphiUnicode => "delphiunicode",
        CompilerMode::TurboPascal => "tp",
        CompilerMode::MacPascal => "macpas",
        CompilerMode::Iso => "iso",
        CompilerMode::ExtendedPascal => "extendedpascal",
    }
}

fn delphi_command(
    project: &Project,
    toolchain: &Toolchain,
    action: BuildAction,
) -> Result<CommandLine> {
    let delphi = toolchain
        .delphi
        .as_ref()
        .context("Delphi projects are built with RAD Studio, which was not found.")?;
    if !cfg!(windows) {
        bail!("Delphi projects can only be built on Windows.");
    }
    let platform = project.target.delphi_platform();
    if extension(&project.file) == "dproj" {
        let target = match action {
            BuildAction::Build => "Make",
            BuildAction::Rebuild => "Build",
        };
        let variables = delphi.directory.join("bin").join("rsvars.bat");
        // MSBuild finds its rules through variables which only this file sets.
        let script = format!(
            "call \"{}\" && msbuild \"{}\" /nologo /t:{target} \"/p:Config={}\" /p:Platform={platform}",
            text(&variables),
            text(&project.file),
            project.build_mode,
        );
        return Ok(CommandLine {
            program: "cmd.exe".to_owned(),
            arguments: vec!["/D".to_owned(), "/S".to_owned(), "/C".to_owned(), script],
            working_directory: project.directory(),
            environment: Vec::new(),
        });
    }
    let compiler = match platform {
        "Win64" => "dcc64.exe",
        _ => "dcc32.exe",
    };
    let main_source = project
        .main_source
        .as_ref()
        .context("the project has no main source file")?;
    let mut arguments = Vec::new();
    if action == BuildAction::Rebuild {
        arguments.push("-B".to_owned());
    }
    // The compiler reads the other options from the `.cfg` file beside the program.
    let settings = &project.context.settings;
    if !settings.unit_directories.is_empty() {
        let directories: Vec<String> = settings
            .unit_directories
            .iter()
            .map(|directory| text(directory))
            .collect();
        arguments.push(format!("-U{}", directories.join(";")));
    }
    arguments.push(text(main_source));
    Ok(CommandLine {
        program: text(&delphi.directory.join("bin").join(compiler)),
        arguments,
        working_directory: project.directory(),
        environment: Vec::new(),
    })
}

/// How to start what the project builds.
pub fn run_command(project: &Project) -> Result<CommandLine> {
    let executable = project
        .executable
        .as_ref()
        .with_context(|| format!("{} does not build a program", project.name))?;
    let parameters = project.run_parameters.first().cloned().unwrap_or_default();
    let host = Target::host();
    let runs_here = project.target.operating_system == host.operating_system
        || (project.target.is_windows() && host.is_windows());
    if !runs_here {
        bail!(
            "{} is built for {} and can not run on this system.",
            project.name,
            project.target
        );
    }
    let program = match (&parameters.host_application, project.executable_kind) {
        (Some(host_application), _) => host_application,
        (None, ExecutableKind::Program) => executable,
        (None, ExecutableKind::Library) => bail!(
            "{} is a library. Choose a program that loads it in its run parameters.",
            project.name
        ),
    };
    Ok(CommandLine {
        program: text(program),
        arguments: super::compiler_options::split_command_line(&parameters.arguments),
        working_directory: parameters
            .working_directory
            .or_else(|| executable.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| project.directory()),
        environment: parameters.environment,
    })
}
