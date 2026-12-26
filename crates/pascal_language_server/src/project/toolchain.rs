//! Finds Lazarus, Free Pascal, its sources and RAD Studio.

use std::{
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::syntax::preprocessor::Defines;

use crate::text::decode;

use super::{
    files::{
        DirectoryCache, extension, file_name, file_stem, normalize_path, parent_directory,
        read_text, resolve_path,
    },
    fpc_config::{
        CompilerConfig, ConfigContext, InstalledUnits, default_unit_directories, find_config_file,
        read_compiled_unit_header, target_from_compiler_path, version_from_path,
    },
    lazarus::MatrixOption,
    macros::{MacroSource, expand_macros, text_function},
    settings::{ServerSettings, SystemEnvironment},
    target::{LATEST_DELPHI, Target, format_compiler_version, parse_compiler_version},
    xml::{XmlFile, attribute, child, descend, list_items, value},
};

/// Assumed when a compiler or its sources exist but do not tell their version.
pub const DEFAULT_FPC_VERSION: u32 = 30202;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemKind {
    /// A path in the settings is wrong. The search continued without it.
    InvalidSetting,
    LazarusNotFound,
    CompilerNotFound,
    FpcSourcesNotFound,
    DelphiNotFound,
}

/// Something the user should know, in words to show as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolchainProblem {
    pub kind: ProblemKind,
    /// The key in [`ServerSettings`] that solves the problem.
    pub setting: &'static str,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelphiInstallation {
    /// `$(BDS)`
    pub directory: PathBuf,
    /// The directory containing `rtl/sys/System.pas`. The Community and trial editions have none.
    pub source_directory: Option<PathBuf>,
    /// Ten times `CompilerVersion`.
    pub compiler_version: u32,
    /// `23.0`, the name of the registry key and of the directories with the user's settings.
    pub product_version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Toolchain {
    pub lazarus_directory: Option<PathBuf>,
    pub lazarus_version: Option<String>,
    /// The IDE's primary config path. It has to be passed to `lazbuild`, see
    /// [`Self::needs_config_argument`].
    pub config_directory: Option<PathBuf>,
    /// Whether `lazbuild` would use another configuration without `--primary-config-path`.
    pub needs_config_argument: bool,
    pub compiler: Option<PathBuf>,
    pub fpc_config_file: Option<PathBuf>,
    pub fpc_source_directory: Option<PathBuf>,
    /// `FPC_FULLVERSION`
    pub fpc_version: Option<u32>,
    pub default_target: Target,
    /// The widget set the IDE itself was built with, the default for projects.
    pub widget_set: Option<String>,
    /// Build matrix rows of the IDE's options, which apply to all projects.
    #[serde(skip)]
    pub build_matrix: Vec<MatrixOption>,
    pub delphi: Option<DelphiInstallation>,
    pub problems: Vec<ToolchainProblem>,
}

impl Toolchain {
    pub fn version(&self) -> u32 {
        self.fpc_version.unwrap_or(DEFAULT_FPC_VERSION)
    }

    pub fn discover(
        settings: &ServerSettings,
        workspace_root: &Path,
        environment: &SystemEnvironment,
    ) -> Self {
        let mut discovery = Discovery {
            settings,
            workspace_root,
            environment,
            desktop_entries: read_desktop_entries(environment),
            result: Self::default(),
        };
        discovery.find_lazarus();
        discovery.find_compiler();
        discovery.find_target_and_version();
        discovery.find_sources();
        discovery.find_delphi();
        discovery.report_missing_parts();
        discovery.result
    }

    /// Evaluates the compiler's configuration for a target.
    pub fn compiler_config(
        &self,
        target: &Target,
        environment: &SystemEnvironment,
    ) -> CompilerConfig {
        let (Some(file), Some(compiler)) = (&self.fpc_config_file, &self.compiler) else {
            return CompilerConfig::default();
        };
        CompilerConfig::read(
            file,
            &ConfigContext {
                version: self.version(),
                target,
                compiler_directory: &parent_directory(compiler),
                environment,
            },
        )
    }

    pub fn installed_units(
        &self,
        target: &Target,
        config: &CompilerConfig,
        cache: &DirectoryCache,
    ) -> InstalledUnits {
        let mut directories: Vec<PathBuf> = config
            .arguments
            .unit_paths
            .iter()
            .map(PathBuf::from)
            .collect();
        if directories.is_empty()
            && let Some(compiler) = &self.compiler
        {
            directories = default_unit_directories(compiler, target, self.fpc_version);
        }
        InstalledUnits::read(&directories, cache)
    }
}

/// Options of the environment dialog of the IDE.
#[derive(Clone, Debug, Default)]
struct EnvironmentOptions {
    lazarus_directory: Option<String>,
    compiler: Option<String>,
    fpc_source_directory: Option<String>,
    build_matrix: Vec<MatrixOption>,
}

impl EnvironmentOptions {
    fn read(config_directory: &Path) -> Option<Self> {
        let path = config_directory.join("environmentoptions.xml");
        if !path.is_file() {
            return None;
        }
        match Self::parse(&path) {
            Ok(options) => Some(options),
            Err(error) => {
                log::warn!("failed to read {}: {error:#}", path.display());
                None
            }
        }
    }

    fn parse(path: &Path) -> Result<Self> {
        let file = XmlFile::read(path)?;
        let document = file.parse()?;
        let options = child(document.root_element(), "EnvironmentOptions")
            .context("the element EnvironmentOptions is missing")?;
        let text = |name| value(options, name).filter(|text| !text.trim().is_empty());
        Ok(Self {
            lazarus_directory: text("LazarusDirectory"),
            compiler: text("CompilerFilename"),
            fpc_source_directory: text("FPCSourceDirectory"),
            build_matrix: list_items(child(options, "BuildMatrix"), "Item")
                .map(MatrixOption::read)
                .collect(),
        })
    }
}

struct ToolchainMacros<'a> {
    toolchain: &'a Toolchain,
    environment: &'a SystemEnvironment,
}

impl MacroSource for ToolchainMacros<'_> {
    fn macro_value(&self, name: &str, parameter: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("env") {
            return self
                .environment
                .variable_ignoring_case(parameter)
                .map(str::to_owned);
        }
        if !parameter.is_empty() {
            return text_function(name, parameter);
        }
        let toolchain = self.toolchain;
        match name.to_ascii_lowercase().as_str() {
            "lazarusdir" => Some(toolchain.lazarus_directory.as_ref()?.display().to_string()),
            "fpcver" => Some(format_compiler_version(toolchain.version())),
            "targetos" => Some(toolchain.default_target.operating_system.clone()),
            "targetcpu" => Some(toolchain.default_target.processor.clone()),
            "home" => Some(
                self.environment
                    .home_directory
                    .as_ref()?
                    .display()
                    .to_string(),
            ),
            _ => self
                .environment
                .variable_ignoring_case(name)
                .map(str::to_owned),
        }
    }
}

/// `Exec=` line of a menu entry of Lazarus. fpcupdeluxe installs anywhere and leaves its traces
/// only there.
struct DesktopEntry {
    program: PathBuf,
    config_directory: Option<PathBuf>,
}

fn read_desktop_entries(environment: &SystemEnvironment) -> Vec<DesktopEntry> {
    let mut directories: Vec<PathBuf> = Vec::new();
    directories.extend(environment.home_path(".local/share/applications"));
    directories.extend(environment.home_path("Desktop"));
    if environment.search_system {
        directories.push(environment.system_path("/usr/local/share/applications"));
        directories.push(environment.system_path("/usr/share/applications"));
    }
    let mut entries = Vec::new();
    for directory in directories {
        let Ok(files) = fs::read_dir(&directory) else {
            continue;
        };
        let mut files: Vec<PathBuf> = files
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                extension(path) == "desktop"
                    && file_name(path).to_ascii_lowercase().contains("lazarus")
            })
            .collect();
        files.sort();
        for file in files {
            let Ok(text) = read_text(&file) else { continue };
            let Some(command) = text.lines().find_map(|line| line.strip_prefix("Exec=")) else {
                continue;
            };
            let mut arguments = super::compiler_options::split_command_line(command).into_iter();
            if let Some(program) = arguments.next() {
                entries.push(DesktopEntry {
                    config_directory: arguments
                        .filter_map(|argument| config_argument(&argument).map(PathBuf::from))
                        .next_back(),
                    program: PathBuf::from(program),
                });
            }
        }
    }
    entries
}

/// `--pcp=...` as accepted by the IDE and `lazarus.cfg`.
fn config_argument(argument: &str) -> Option<String> {
    ["--primary-config-path=", "--pcp="]
        .iter()
        .find_map(|name| argument.strip_prefix(name))
        .map(super::compiler_options::unquote)
}

/// Options which are always passed to the IDE and `lazbuild` of an installation.
fn config_directory_from_lazarus_cfg(lazarus_directory: &Path) -> Option<PathBuf> {
    let text = read_text(&lazarus_directory.join("lazarus.cfg")).ok()?;
    text.lines()
        .filter_map(|line| config_argument(line.trim()))
        .next_back()
        .map(|path| resolve_path(lazarus_directory, &path))
}

fn is_lazarus_directory(directory: &Path) -> bool {
    directory.join("lcl").is_dir()
        && (directory.join("components").is_dir() || directory.join("packager").is_dir())
}

/// Accepts everything a user may consider "the Lazarus folder": the folder itself, the one around
/// it, the program, an application bundle of macOS or a folder with one sub folder per version.
fn locate_lazarus(path: &Path) -> Option<PathBuf> {
    let mut candidates = vec![path.to_path_buf()];
    if extension(path) == "app" {
        candidates.extend(
            [
                "Contents/Resources",
                "Contents/Resources/lazarus",
                "Contents/SharedSupport",
                "Contents/SharedSupport/lazarus",
                "Contents/MacOS",
                "Contents/MacOS/lazarus",
            ]
            .map(|sub_directory| path.join(sub_directory)),
        );
    }
    if path.is_file() || extension(path) == "app" {
        candidates.push(parent_directory(path));
        if let Ok(real_path) = fs::canonicalize(path) {
            candidates.extend(real_path.ancestors().skip(1).take(4).map(Path::to_path_buf));
        }
    }
    candidates.extend(
        ["lazarus", "share/lazarus", "lib/lazarus", "lib64/lazarus"]
            .map(|sub_directory| path.join(sub_directory)),
    );
    for candidate in &candidates {
        if is_lazarus_directory(candidate) {
            return Some(normalize_path(candidate));
        }
    }
    candidates
        .iter()
        .find_map(|candidate| newest_sub_directory(candidate, is_lazarus_directory))
}

/// `/usr/lib/lazarus/3.0`: the sub directory named by the highest version.
fn newest_sub_directory(directory: &Path, accept: fn(&Path) -> bool) -> Option<PathBuf> {
    let mut versions: Vec<(Option<u32>, PathBuf)> = fs::read_dir(directory)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter_map(|path| {
            let name = file_name(&path);
            let version = parse_compiler_version(&name);
            (version.is_some() || name.eq_ignore_ascii_case("default")).then_some((version, path))
        })
        .filter(|(_, path)| accept(path))
        .collect();
    versions.sort();
    versions.pop().map(|(_, path)| path)
}

fn is_fpc_source_directory(directory: &Path) -> bool {
    directory.join("rtl/inc/systemh.inc").is_file() && directory.join("packages").is_dir()
}

fn locate_fpc_sources(path: &Path) -> Option<PathBuf> {
    [
        path.to_path_buf(),
        path.join("fpcsrc"),
        path.join("source"),
        path.join("src"),
    ]
    .into_iter()
    .find(|candidate| is_fpc_source_directory(candidate))
    .or_else(|| newest_sub_directory(path, is_fpc_source_directory))
    .map(|path| normalize_path(&path))
}

const COMPILER_NAMES: &[&str] = &[
    "fpc.sh",
    "fpc.exe",
    "fpc",
    "ppcx64",
    "ppca64",
    "ppc386",
    "ppcx64.exe",
    "ppc386.exe",
];

/// Accepts the executable, the folder containing it and the folder of a Free Pascal installation.
fn locate_compiler(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(prefer_script(path));
    }
    let in_directory = |directory: &Path| {
        COMPILER_NAMES
            .iter()
            .map(|name| directory.join(name))
            .find(|candidate| candidate.is_file())
    };
    let host = Target::host().to_string();
    let roots = [path.to_path_buf(), path.join("fpc")];
    for root in &roots {
        for directory in [root.clone(), root.join("bin").join(&host), root.join("bin")] {
            if let Some(compiler) = in_directory(&directory) {
                return Some(compiler);
            }
        }
        // `bin/i386-win32` on a 64 bit Windows.
        let mut directories: Vec<PathBuf> = fs::read_dir(root.join("bin"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        directories.sort();
        if let Some(compiler) = directories.iter().find_map(|path| in_directory(path)) {
            return Some(compiler);
        }
    }
    // The Windows installer of Lazarus puts Free Pascal into `fpc/<version>`.
    roots.iter().find_map(|root| {
        newest_sub_directory(root, |directory| directory.join("bin").is_dir())
            .and_then(|directory| locate_compiler(&directory))
    })
}

/// The compiler of fpcupdeluxe does not find its configuration unless called through `fpc.sh`.
fn prefer_script(compiler: &Path) -> PathBuf {
    let script = compiler.with_file_name("fpc.sh");
    if file_stem(compiler) == "fpc" && script.is_file() {
        script
    } else {
        compiler.to_path_buf()
    }
}

struct Discovery<'a> {
    settings: &'a ServerSettings,
    workspace_root: &'a Path,
    environment: &'a SystemEnvironment,
    desktop_entries: Vec<DesktopEntry>,
    result: Toolchain,
}

impl Discovery<'_> {
    /// Resolves a path from the settings. `locate` finds the wanted folder at or near the path.
    fn setting(
        &mut self,
        name: &'static str,
        value: Option<&str>,
        locate: impl Fn(&Path) -> Option<PathBuf>,
        expected: &str,
    ) -> Option<PathBuf> {
        let value = value?;
        let text = expand_macros(
            value,
            &ToolchainMacros {
                toolchain: &self.result,
                environment: self.environment,
            },
        )
        .text;
        let path = self.environment.resolve(self.workspace_root, &text);
        let found = locate(&path);
        if found.is_none() {
            let message = if path.exists() {
                format!(
                    "The Pascal setting `{name}` points to \"{}\", but {expected}.",
                    path.display()
                )
            } else {
                format!(
                    "The Pascal setting `{name}` points to \"{}\", which does not exist.",
                    path.display()
                )
            };
            self.result.problems.push(ToolchainProblem {
                kind: ProblemKind::InvalidSetting,
                setting: name,
                message,
            });
        }
        found
    }

    fn find_lazarus(&mut self) {
        let settings = self.settings;
        let configured_directory = self.setting(
            "lazarus_directory",
            settings.lazarus_directory.as_deref(),
            locate_lazarus,
            "this is not a Lazarus installation: there is no folder `lcl` with `components` in it",
        );
        let configured_config = self.setting(
            "lazarus_config_directory",
            settings.lazarus_config_directory.as_deref(),
            |path| path.is_dir().then(|| path.to_path_buf()),
            "this is not a folder",
        );
        let default_config = self.default_config_directory();

        let from_config = |config: &Path| -> Option<PathBuf> {
            let directory = EnvironmentOptions::read(config)?.lazarus_directory?;
            locate_lazarus(&self.environment.resolve(config, &directory))
        };
        let directory = configured_directory
            .or_else(|| configured_config.as_deref().and_then(from_config))
            .or_else(|| {
                ["LAZARUS_DIR", "LAZARUSDIR"]
                    .iter()
                    .filter_map(|name| self.environment.variable(name))
                    .find_map(|directory| locate_lazarus(Path::new(directory)))
            })
            .or_else(|| {
                let names = ["lazbuild", "lazarus-ide", "startlazarus", "lazarus"];
                self.find_executables(&names)
                    .iter()
                    .find_map(|program| locate_lazarus(program))
            })
            .or_else(|| default_config.as_deref().and_then(from_config))
            .or_else(|| {
                self.desktop_entries.iter().find_map(|entry| {
                    locate_lazarus(&entry.program)
                        .or_else(|| entry.config_directory.as_deref().and_then(from_config))
                })
            })
            .or_else(|| self.find_well_known_lazarus());

        let config_from_cfg = directory
            .as_deref()
            .and_then(config_directory_from_lazarus_cfg)
            .filter(|config| config.is_dir());
        let used_by_lazbuild = config_from_cfg.clone().or_else(|| default_config.clone());
        let config = configured_config
            .or(config_from_cfg)
            .or_else(|| {
                let directory = directory.as_deref()?;
                self.desktop_entries
                    .iter()
                    .filter(|entry| locate_lazarus(&entry.program).as_deref() == Some(directory))
                    .find_map(|entry| entry.config_directory.clone())
                    .filter(|config| config.is_dir())
            })
            .or_else(|| {
                // fpcupdeluxe
                Some(directory.as_deref()?.parent()?.join("config_lazarus"))
                    .filter(|config| config.is_dir())
            })
            .or_else(|| default_config.filter(|config| config.is_dir()));

        self.result.needs_config_argument = config.is_some() && config != used_by_lazbuild;
        self.result.lazarus_version = directory.as_deref().and_then(read_lazarus_version);
        self.result.lazarus_directory = directory;
        if let Some(config) = &config {
            self.result.build_matrix = EnvironmentOptions::read(config)
                .map(|options| options.build_matrix)
                .unwrap_or_default();
            self.result.widget_set = read_widget_set(config);
        }
        self.result.config_directory = config;
    }

    fn default_config_directory(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            self.environment
                .variable("LOCALAPPDATA")
                .map(|directory| Path::new(directory).join("lazarus"))
        } else {
            self.environment.home_path(".lazarus")
        }
    }

    fn find_executables(&self, names: &[&str]) -> Vec<PathBuf> {
        let directories = self.environment.executable_directories();
        let mut result = Vec::new();
        for name in names {
            for directory in &directories {
                let path = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
                if path.is_file() {
                    result.push(path);
                }
            }
        }
        result
    }

    fn find_well_known_lazarus(&self) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = [
            "lazarus",
            "fpcupdeluxe/lazarus",
            "pascal/lazarus",
            "development/lazarus",
            "Applications/Lazarus",
        ]
        .iter()
        .filter_map(|path| self.environment.home_path(path))
        .collect();
        if self.environment.search_system {
            let paths: &[&str] = if cfg!(windows) {
                &["C:\\lazarus", "D:\\lazarus", "C:\\fpcupdeluxe\\lazarus"]
            } else if cfg!(target_os = "macos") {
                &[
                    "/Applications/Lazarus",
                    "/Applications/Lazarus.app",
                    "/Library/Lazarus",
                    "/usr/local/share/lazarus",
                    "/opt/homebrew/share/lazarus",
                    "/Developer/lazarus",
                ]
            } else {
                &[
                    "/usr/share/lazarus",
                    "/usr/lib/lazarus",
                    "/usr/lib64/lazarus",
                    "/usr/local/share/lazarus",
                    "/usr/local/lib/lazarus",
                    "/usr/local/lazarus",
                    "/opt/lazarus",
                    "/opt/fpcupdeluxe/lazarus",
                ]
            };
            candidates.extend(registry::lazarus_directories());
            candidates.extend(paths.iter().map(|path| self.environment.system_path(path)));
        }
        candidates.iter().find_map(|path| locate_lazarus(path))
    }

    fn environment_options(&self) -> EnvironmentOptions {
        self.result
            .config_directory
            .as_deref()
            .and_then(EnvironmentOptions::read)
            .unwrap_or_default()
    }

    /// A path in the options of the IDE, which are relative to the Lazarus folder.
    fn resolve_ide_path(&self, path: &str) -> PathBuf {
        let text = expand_macros(
            path,
            &ToolchainMacros {
                toolchain: &self.result,
                environment: self.environment,
            },
        )
        .text;
        let base = self.result.lazarus_directory.clone().unwrap_or_default();
        self.environment.resolve(&base, &text)
    }

    fn find_compiler(&mut self) {
        let settings = self.settings;
        let configured = self.setting(
            "fpc_compiler",
            settings.fpc_compiler.as_deref(),
            locate_compiler,
            "there is no Free Pascal compiler in this folder",
        );
        let lazarus_directory = self.result.lazarus_directory.clone();
        let compiler = configured
            .or_else(|| {
                let path = self.environment.variable("PP")?;
                locate_compiler(Path::new(path)).filter(|path| {
                    let name = file_stem(path).to_ascii_lowercase();
                    name.starts_with("fpc") || name.starts_with("ppc")
                })
            })
            .or_else(|| {
                let path = self.environment_options().compiler?;
                let is_bare_name = !path.contains(['/', '\\']);
                let path = self.resolve_ide_path(&path);
                locate_compiler(&path).filter(|_| !is_bare_name || path.is_file())
            })
            .or_else(|| {
                let lazarus = lazarus_directory.as_deref()?;
                locate_compiler(&lazarus.join("fpc")).or_else(|| {
                    // fpcupdeluxe
                    locate_compiler(&lazarus.parent()?.join("fpc"))
                })
            })
            .or_else(|| {
                self.find_executables(&["fpc", "ppcx64", "ppca64", "ppc386"])
                    .first()
                    .map(|path| prefer_script(path))
            })
            .or_else(|| {
                if !self.environment.search_system {
                    return None;
                }
                let paths: &[&str] = if cfg!(windows) {
                    &["C:\\FPC", "C:\\fpcupdeluxe\\fpc", "C:\\pp"]
                } else {
                    &[
                        "/usr/bin/fpc",
                        "/usr/local/bin/fpc",
                        "/opt/homebrew/bin/fpc",
                        "/opt/fpc",
                        "/opt/fpcupdeluxe/fpc",
                    ]
                };
                paths
                    .iter()
                    .find_map(|path| locate_compiler(&self.environment.system_path(path)))
            });
        self.result.fpc_config_file = compiler
            .as_deref()
            .and_then(|compiler| find_config_file(compiler, self.environment));
        self.result.compiler = compiler;
    }

    fn find_target_and_version(&mut self) {
        let Some(compiler) = self.result.compiler.clone() else {
            return;
        };
        let host = Target::host();
        let real_path = fs::canonicalize(&compiler).unwrap_or_else(|_| compiler.clone());
        let path_version = version_from_path(&real_path);
        self.result.fpc_version = path_version;
        self.result.default_target = target_from_compiler_path(&compiler)
            .or_else(|| target_from_compiler_path(&real_path))
            .unwrap_or(host);

        // The units have been written by this very compiler, so their version is exact.
        let target = self.result.default_target.clone();
        let config = self.result.compiler_config(&target, self.environment);
        let cache = DirectoryCache::default();
        let units = self.result.installed_units(&target, &config, &cache);
        self.result.fpc_version = units
            .units
            .get("system")
            .and_then(|directory| read_compiled_unit_header(&directory.join("system.ppu")))
            .map(|header| header.version)
            .or(path_version);
    }

    fn find_sources(&mut self) {
        let settings = self.settings;
        let configured = self.setting(
            "fpc_source_directory",
            settings.fpc_source_directory.as_deref(),
            locate_fpc_sources,
            "these are not the sources of Free Pascal: `rtl/inc/systemh.inc` was not found",
        );
        let directory = configured
            .or_else(|| locate_fpc_sources(Path::new(self.environment.variable("FPCDIR")?)))
            .or_else(|| {
                let path = self.environment_options().fpc_source_directory?;
                locate_fpc_sources(&self.resolve_ide_path(&path))
            })
            .or_else(|| {
                self.source_candidates()
                    .iter()
                    .find_map(|path| locate_fpc_sources(path))
            });
        if self.result.fpc_version.is_none() {
            self.result.fpc_version = directory.as_deref().and_then(read_source_version);
        }
        self.result.fpc_source_directory = directory;
    }

    fn source_candidates(&self) -> Vec<PathBuf> {
        let version = self.result.fpc_version.map(format_compiler_version);
        let mut candidates = Vec::new();
        if let Some(lazarus) = &self.result.lazarus_directory {
            candidates.push(lazarus.join("fpc"));
            candidates.push(lazarus.join("../fpcsrc"));
            if let Some(version) = &version {
                candidates.insert(0, lazarus.join("fpc").join(version).join("source"));
            }
        }
        if let Some(compiler) = &self.result.compiler {
            let real_path = fs::canonicalize(compiler).unwrap_or_else(|_| compiler.clone());
            for path in [compiler, &real_path] {
                for directory in path.ancestors().skip(1).take(4) {
                    candidates.push(directory.join("fpcsrc"));
                    candidates.push(directory.join("source"));
                    candidates.push(directory.join("src"));
                }
            }
        }
        if self.environment.search_system {
            for directory in [
                "/usr/share/fpcsrc",
                "/usr/local/share/fpcsrc",
                "/usr/lib/fpc/src",
                "/usr/lib/fpc",
                "/usr/fpcsrc",
                "/usr/share/fpc/src",
                "/usr/share/fpc",
                "/usr/local/lib/fpc/src",
                "/usr/local/lib/fpc",
                "/usr/src/fpc",
                "/usr/local/src/fpc",
                "/opt/homebrew/share/fpcsrc",
            ] {
                let directory = self.environment.system_path(directory);
                if let Some(version) = &version {
                    candidates.push(directory.join(version));
                }
                candidates.push(directory);
            }
        }
        candidates
    }

    fn find_delphi(&mut self) {
        let settings = self.settings;
        let configured = self.setting(
            "delphi_directory",
            settings.delphi_directory.as_deref(),
            |path| locate_delphi(path).map(|_| path.to_path_buf()),
            "this is not a RAD Studio installation: neither `source` nor `bin/dcc32.exe` was found",
        );
        let mut candidates: Vec<PathBuf> = configured.into_iter().collect();
        candidates.extend(
            ["BDS", "DELPHI"]
                .iter()
                .filter_map(|name| self.environment.variable(name))
                .map(PathBuf::from),
        );
        if self.environment.search_system {
            candidates.extend(registry::delphi_directories());
            for root in ["ProgramFiles(x86)", "ProgramFiles"] {
                let Some(root) = self.environment.variable(root) else {
                    continue;
                };
                for studio in ["Embarcadero/Studio", "Embarcadero/RAD Studio"] {
                    let mut versions: Vec<PathBuf> = fs::read_dir(Path::new(root).join(studio))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|entry| entry.path())
                        .collect();
                    versions.sort_by_key(|path| {
                        std::cmp::Reverse(product_version_number(&file_name(path)))
                    });
                    candidates.extend(versions);
                }
                candidates.push(Path::new(root).join("Borland/Delphi7"));
            }
        }
        self.result.delphi = candidates.iter().find_map(|path| locate_delphi(path));
    }

    fn report_missing_parts(&mut self) {
        let mut report = |kind, setting, message: &str| {
            let already_reported = self
                .result
                .problems
                .iter()
                .any(|problem| problem.setting == setting);
            if !already_reported {
                self.result.problems.push(ToolchainProblem {
                    kind,
                    setting,
                    message: message.to_owned(),
                });
            }
        };
        if self.result.lazarus_directory.is_none() {
            report(
                ProblemKind::LazarusNotFound,
                "lazarus_directory",
                "Lazarus was not found, so the units of the LCL are unknown. Set \
                 `lazarus_directory` to the folder which contains `lcl` and `lazbuild`.",
            );
        }
        if self.result.compiler.is_none() {
            report(
                ProblemKind::CompilerNotFound,
                "fpc_compiler",
                "The Free Pascal compiler was not found. Set `fpc_compiler` to the path of `fpc`.",
            );
        }
        if self.result.fpc_source_directory.is_none() {
            report(
                ProblemKind::FpcSourcesNotFound,
                "fpc_source_directory",
                "The sources of Free Pascal were not found, so units such as SysUtils and Classes \
                 are unknown. Set `fpc_source_directory` to the folder which contains `rtl` and \
                 `packages`.",
            );
        }
        if self.result.delphi.is_none() {
            report(
                ProblemKind::DelphiNotFound,
                "delphi_directory",
                "RAD Studio was not found. The units of Delphi projects are resolved with those of \
                 Free Pascal and Lazarus where they match. Set `delphi_directory` to use the \
                 sources of RAD Studio.",
            );
        }
    }
}

fn read_lazarus_version(directory: &Path) -> Option<String> {
    ["ide/packages/ideconfig/version.inc", "ide/version.inc"]
        .iter()
        .find_map(|file| read_text(&directory.join(file)).ok())
        .map(|text| super::compiler_options::unquote(&text))
        .filter(|version| !version.is_empty())
}

/// The version in `compiler/version.pas`.
fn read_source_version(directory: &Path) -> Option<u32> {
    let text = read_text(&directory.join("compiler/version.pas")).ok()?;
    let part = |name: &str| -> Option<u32> {
        let position = text.find(name)?;
        let value = text.get(position + name.len()..)?;
        value
            .trim_start_matches([' ', '=', '\''])
            .chars()
            .next()?
            .to_digit(10)
    };
    Some(part("version_nr")? * 10_000 + part("release_nr")? * 100 + part("patch_nr")?)
}

/// The widget set used for building the IDE.
fn read_widget_set(config_directory: &Path) -> Option<String> {
    let from_options = || -> Result<Option<String>> {
        let path = config_directory.join("miscellaneousoptions.xml");
        if !path.is_file() {
            return Ok(None);
        }
        let file = XmlFile::read(&path)?;
        let document = file.parse()?;
        let profiles = descend(
            document.root_element(),
            "MiscellaneousOptions/BuildLazarusOptions/Profiles",
        );
        let active = profiles
            .and_then(|profiles| attribute(profiles, "Active"))
            .and_then(|active| active.parse::<usize>().ok())
            .unwrap_or(0);
        Ok(list_items(profiles, "Profile")
            .nth(active)
            .and_then(|profile| value(profile, "LCLPlatform")))
    };
    let from_make_options = || {
        let text = read_text(&config_directory.join("idemake.cfg")).ok()?;
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("-dLCL"))
            .find(|name| !name.is_empty())
            .map(str::to_owned)
    };
    match from_options() {
        Ok(name) => name,
        Err(error) => {
            log::warn!("failed to read the IDE's build options: {error:#}");
            None
        }
    }
    .or_else(from_make_options)
    .map(|name| name.to_ascii_lowercase())
    .filter(|name| !name.is_empty())
}

fn product_version_number(version: &str) -> u32 {
    version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .unwrap_or(0)
}

/// The compiler of a RAD Studio directory or registry version.
fn compiler_of_product(version: &str) -> Option<u32> {
    Some(match product_version_number(version) {
        3 => 170,
        4 => 180,
        5 => 185,
        6 => 200,
        7 => 210,
        major @ 8..=12 => 220 + (major - 8) * 10,
        major @ 14..=23 => 270 + (major - 14) * 10,
        37 => 370,
        _ => return None,
    })
}

fn locate_delphi(path: &Path) -> Option<DelphiInstallation> {
    let cache = DirectoryCache::default();
    let candidates = [
        path.to_path_buf(),
        // The `source` or `bin` folder itself.
        parent_directory(path),
    ];
    for directory in candidates {
        let source_directory = ["source", "src", ""]
            .iter()
            .map(|name| {
                if name.is_empty() {
                    directory.clone()
                } else {
                    directory.join(name)
                }
            })
            .find_map(|directory| {
                let system = cache
                    .find_file(&directory.join("rtl/sys/System.pas"))
                    .or_else(|| cache.find_file(&directory.join("Rtl/Sys/System.pas")))?;
                system.ancestors().nth(3).map(Path::to_path_buf)
            });
        let has_compiler = ["bin/dcc32.exe", "bin/dcc64.exe"]
            .iter()
            .any(|file| cache.find_file(&directory.join(file)).is_some());
        if source_directory.is_none() && !has_compiler {
            continue;
        }
        let name = file_name(&directory);
        let product_version = compiler_of_product(&name).map(|_| name.clone());
        let compiler_version = source_directory
            .as_deref()
            .and_then(|source| read_delphi_version(source, &cache))
            .or_else(|| compiler_of_product(&name))
            .or_else(|| {
                name.to_ascii_lowercase()
                    .strip_prefix("delphi")
                    .and_then(|number| number.parse::<u32>().ok())
                    .filter(|number| (4..=7).contains(number))
                    .map(|number| 80 + number * 10)
            })
            .unwrap_or(LATEST_DELPHI);
        return Some(DelphiInstallation {
            directory,
            source_directory,
            compiler_version,
            product_version,
        });
    }
    None
}

/// The constant `RTLVersion` equals `CompilerVersion`.
fn read_delphi_version(source_directory: &Path, cache: &DirectoryCache) -> Option<u32> {
    let file = cache.find_file(&source_directory.join("rtl/sys/System.pas"))?;
    let text = read_text(&file).ok()?;
    let start = text.find("RTLVersion")?;
    let number: String = text
        .get(start + "RTLVersion".len()..)?
        .trim_start_matches([' ', '=', '\t'])
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '.')
        .collect();
    let version: f64 = number.parse().ok()?;
    (14.0..100.0)
        .contains(&version)
        .then_some((version * 10.0).round() as u32)
}

#[cfg(windows)]
mod registry {
    use std::path::PathBuf;

    use windows_registry::{CURRENT_USER, Key, LOCAL_MACHINE};

    pub fn lazarus_directories() -> Vec<PathBuf> {
        let mut result = Vec::new();
        for root in [CURRENT_USER, LOCAL_MACHINE] {
            for prefix in ["SOFTWARE", "SOFTWARE\\WOW6432Node"] {
                let path =
                    format!("{prefix}\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Lazarus_is1");
                if let Ok(key) = root.open(path)
                    && let Ok(directory) = key.get_string("InstallLocation")
                {
                    result.push(PathBuf::from(directory));
                }
            }
        }
        result
    }

    /// Newest version first.
    pub fn delphi_directories() -> Vec<PathBuf> {
        let mut result = Vec::new();
        let roots: [(&Key, &str); 3] = [
            (CURRENT_USER, "Software"),
            (LOCAL_MACHINE, "SOFTWARE\\WOW6432Node"),
            (LOCAL_MACHINE, "SOFTWARE"),
        ];
        for product in [
            "Embarcadero\\BDS",
            "CodeGear\\BDS",
            "Borland\\BDS",
            "Borland\\Delphi",
        ] {
            for (root, prefix) in roots {
                let Ok(key) = root.open(format!("{prefix}\\{product}")) else {
                    continue;
                };
                let Ok(versions) = key.keys() else { continue };
                let mut versions: Vec<String> = versions.collect();
                versions.sort_by_key(|version| {
                    std::cmp::Reverse(super::product_version_number(version))
                });
                for version in versions {
                    if let Ok(key) = key.open(version)
                        && let Ok(directory) = key.get_string("RootDir")
                    {
                        result.push(PathBuf::from(directory));
                    }
                }
            }
        }
        result
    }
}

#[cfg(not(windows))]
mod registry {
    use std::path::PathBuf;

    pub fn lazarus_directories() -> Vec<PathBuf> {
        Vec::new()
    }

    pub fn delphi_directories() -> Vec<PathBuf> {
        Vec::new()
    }
}

/// What a compiler tells about itself. The answer only changes when the compiler or one of its
/// configuration files does.
#[derive(Clone, Debug)]
pub struct CompilerProbe {
    pub version: Option<u32>,
    pub target: Option<Target>,
    pub defines: Defines,
    pub unit_directories: Vec<PathBuf>,
    pub include_directories: Vec<PathBuf>,
    pub config_files: Vec<PathBuf>,
}

/// Compiles an empty file with all messages enabled.
pub fn probe_compiler(
    compiler: &Path,
    target: Option<&Target>,
    options: &[String],
    timeout: Duration,
) -> Result<CompilerProbe> {
    let directory = TemporaryDirectory::create()?;
    fs::write(directory.path.join("probe.pas"), "")?;
    let mut arguments: Vec<String> = Vec::new();
    if let Some(target) = target {
        arguments.push(format!("-P{}", target.processor));
        arguments.push(format!("-T{}", target.operating_system));
    }
    arguments.extend_from_slice(options);
    let mut information = arguments.clone();
    information.push("-iTOTPV".to_owned());
    let information = run(compiler, &information, &directory.path, timeout)?;
    let mut words = information.split_whitespace();
    let operating_system = words.next().unwrap_or_default();
    let processor = words.next().unwrap_or_default();
    let version = words.next().and_then(parse_compiler_version);
    if version.is_none() {
        bail!(
            "{} did not report its version: {}",
            compiler.display(),
            information.lines().next().unwrap_or("no output")
        );
    }

    arguments.push("-va".to_owned());
    arguments.push("probe.pas".to_owned());
    let output = run(compiler, &arguments, &directory.path, timeout)?;
    let mut probe = parse_probe_output(&output, &directory.path);
    if probe.defines.iter().next().is_none() {
        bail!("{} did not list its symbols", compiler.display());
    }
    probe.version = version;
    probe.target = Target::parse(&format!("{processor}-{operating_system}"));
    Ok(probe)
}

fn parse_probe_output(output: &str, directory: &Path) -> CompilerProbe {
    let mut probe = CompilerProbe {
        version: None,
        target: None,
        defines: Defines::default(),
        unit_directories: Vec::new(),
        include_directories: Vec::new(),
        config_files: Vec::new(),
    };
    for line in output.lines() {
        // The order matters: symbols are defined and undefined repeatedly.
        if let Some((_, name)) = line.split_once("Macro defined: ") {
            probe.defines.define(name.trim());
        } else if let Some((_, name)) = line.split_once("Macro undefined: ") {
            probe.defines.undefine(name.trim());
        } else if let Some((_, assignment)) = line.split_once("Macro ")
            && let Some((name, value)) = assignment.split_once(" set to ")
        {
            probe.defines.define_value(name.trim(), value.trim());
        } else if let Some((_, path)) = line.split_once("Using unit path: ") {
            probe.unit_directories.push(resolve_path(directory, path));
        } else if let Some((_, path)) = line.split_once("Using include path: ") {
            probe
                .include_directories
                .push(resolve_path(directory, path));
        } else if let Some((_, path)) = line.split_once("Reading options from file ") {
            probe.config_files.push(resolve_path(directory, path));
        }
    }
    probe
}

struct TemporaryDirectory {
    path: PathBuf,
}

impl TemporaryDirectory {
    fn create() -> Result<Self> {
        let name = format!(
            "pascal-language-server-{}-{:?}",
            std::process::id(),
            Instant::now()
        );
        let name: String = name
            .chars()
            .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
            .collect();
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).with_context(|| format!("failed to create {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            log::warn!("failed to delete {}: {error}", self.path.display());
        }
    }
}

/// Runs a program and returns its standard output. The exit code is ignored: probing with an empty
/// file always ends with a syntax error.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on a background thread of a process without an async executor"
)]
pub(super) fn run(
    program: &Path,
    arguments: &[impl AsRef<OsStr>],
    directory: &Path,
    timeout: Duration,
) -> Result<String> {
    let mut child = Command::new(program)
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to run {}", program.display()))?;
    let mut output = child.stdout.take().context("the output is not available")?;
    // A full pipe would block the program, so the output is read while waiting.
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!("{} did not answer within {timeout:?}", program.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("failed to read the output of {}", program.display()))??;
    Ok(decode(&bytes).0.to_string())
}

#[cfg(test)]
mod tests {
    use crate::syntax::name::Name;

    use super::*;

    fn create(root: &Path, files: &[(&str, &str)]) -> std::io::Result<()> {
        for (path, content) in files {
            let path = root.join(path);
            fs::create_dir_all(parent_directory(&path))?;
            fs::write(path, content)?;
        }
        Ok(())
    }

    /// The layout which fpcupdeluxe creates.
    fn create_installation(root: &Path) -> std::io::Result<()> {
        create(
            root,
            &[
                ("up/lazarus/lcl/forms.pp", ""),
                ("up/lazarus/components/x", ""),
                ("up/lazarus/ide/version.inc", "'4.0'"),
                (
                    "up/config_lazarus/environmentoptions.xml",
                    r#"<CONFIG><EnvironmentOptions>
                       <LazarusDirectory Value="../lazarus"/>
                       <CompilerFilename Value="$(LazarusDir)/../fpc/bin/x86_64-linux/fpc"/>
                       <FPCSourceDirectory Value="../fpcsrc"/>
                       </EnvironmentOptions></CONFIG>"#,
                ),
                ("up/config_lazarus/idemake.cfg", "-dLCL\n-dLCLqt6\n"),
                ("up/fpc/bin/x86_64-linux/fpc", ""),
                (
                    "up/fpc/units/x86_64-linux/rtl/system.ppu",
                    "PPU207\u{2}\u{0}\u{0}\u{0}",
                ),
                ("up/fpcsrc/rtl/inc/systemh.inc", ""),
                ("up/fpcsrc/packages/x", ""),
                (
                    "up/fpcsrc/compiler/version.pas",
                    "version_nr = '3'; release_nr = '3';\npatch_nr   = '1';",
                ),
            ],
        )?;
        let base = root.join("up/fpc");
        create(
            root,
            &[
                (
                    "up/fpc/bin/x86_64-linux/fpc.cfg",
                    &format!("-Fu{}/units/$fpctarget/*\n", base.display()),
                ),
                (
                    "up/fpc/bin/x86_64-linux/fpc.sh",
                    &format!(
                        "{0}/bin/x86_64-linux/fpc -n @{0}/bin/x86_64-linux/fpc.cfg \"$@\"",
                        base.display()
                    ),
                ),
            ],
        )
    }

    fn check_installation(toolchain: &Toolchain, root: &Path) {
        let base = root.join("up");
        assert_eq!(
            toolchain.lazarus_directory,
            Some(base.join("lazarus")),
            "{toolchain:#?}"
        );
        assert_eq!(toolchain.lazarus_version.as_deref(), Some("4.0"));
        assert_eq!(
            toolchain.config_directory,
            Some(base.join("config_lazarus"))
        );
        assert_eq!(
            toolchain.compiler,
            Some(base.join("fpc/bin/x86_64-linux/fpc.sh"))
        );
        assert_eq!(toolchain.fpc_source_directory, Some(base.join("fpcsrc")));
        assert_eq!(toolchain.fpc_version, Some(30301));
        assert_eq!(toolchain.default_target, Target::new("x86_64", "linux"));
        assert_eq!(toolchain.widget_set.as_deref(), Some("qt6"));
        assert!(toolchain.needs_config_argument);
    }

    #[test]
    fn everything_is_found_from_one_setting() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        create_installation(root)?;
        let environment = SystemEnvironment::isolated(root);
        for path in ["up", "up/lazarus", "~/up/lazarus/", "$(HOME)/up"] {
            let settings = ServerSettings {
                lazarus_directory: Some(path.to_owned()),
                ..ServerSettings::default()
            };
            let toolchain = Toolchain::discover(&settings, root, &environment);
            check_installation(&toolchain, root);
        }
        let settings = ServerSettings {
            lazarus_config_directory: Some("up/config_lazarus".to_owned()),
            ..ServerSettings::default()
        };
        check_installation(&Toolchain::discover(&settings, root, &environment), root);
        Ok(())
    }

    #[test]
    fn everything_is_found_through_a_menu_entry() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        create_installation(root)?;
        create(
            root,
            &[(
                ".local/share/applications/Lazarus_fpcupdeluxe.desktop",
                &format!(
                    "[Desktop Entry]\nExec={0}/up/lazarus/lazarus --pcp=\"{0}/up/config_lazarus\" %f\n",
                    root.display()
                ),
            )],
        )?;
        create(root, &[("up/lazarus/lazarus", "")])?;
        let toolchain = Toolchain::discover(
            &ServerSettings::default(),
            root,
            &SystemEnvironment::isolated(root),
        );
        check_installation(&toolchain, root);
        Ok(())
    }

    #[test]
    fn wrong_settings_are_reported() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        create(root, &[("some/file", "")])?;
        let settings = ServerSettings {
            lazarus_directory: Some("missing".to_owned()),
            fpc_source_directory: Some("some".to_owned()),
            ..ServerSettings::default()
        };
        let toolchain = Toolchain::discover(&settings, root, &SystemEnvironment::isolated(root));
        let messages: Vec<&str> = toolchain
            .problems
            .iter()
            .map(|problem| problem.message.as_str())
            .collect();
        assert_eq!(messages.len(), 4, "{messages:#?}");
        assert!(messages.iter().any(|message| {
            message.contains("`lazarus_directory`") && message.contains("does not exist")
        }));
        assert!(messages.iter().any(|message| {
            message.contains("`fpc_source_directory`") && message.contains("systemh.inc")
        }));
        assert!(toolchain.lazarus_directory.is_none());
        Ok(())
    }

    #[test]
    fn versioned_and_bundled_layouts() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        create(
            root,
            &[
                ("deb/lazarus/2.2/lcl/x", ""),
                ("deb/lazarus/2.2/components/x", ""),
                ("deb/lazarus/3.0/lcl/x", ""),
                ("deb/lazarus/3.0/components/x", ""),
                ("mac/Lazarus.app/Contents/Resources/lazarus/lcl/x", ""),
                ("mac/Lazarus.app/Contents/Resources/lazarus/packager/x", ""),
                ("win/fpc/3.2.2/bin/x86_64-win64/fpc.exe", ""),
                ("win/fpc/3.2.2/source/rtl/inc/systemh.inc", ""),
                ("win/fpc/3.2.2/source/packages/x", ""),
            ],
        )?;
        assert_eq!(
            locate_lazarus(&root.join("deb/lazarus")),
            Some(root.join("deb/lazarus/3.0"))
        );
        assert_eq!(
            locate_lazarus(&root.join("mac/Lazarus.app")),
            Some(root.join("mac/Lazarus.app/Contents/Resources/lazarus"))
        );
        assert_eq!(
            locate_compiler(&root.join("win")),
            Some(root.join("win/fpc/3.2.2/bin/x86_64-win64/fpc.exe"))
        );
        assert_eq!(
            locate_fpc_sources(&root.join("win/fpc/3.2.2")),
            Some(root.join("win/fpc/3.2.2/source"))
        );
        Ok(())
    }

    #[test]
    fn delphi_versions() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        create(
            root,
            &[
                ("Studio/23.0/bin/dcc32.exe", ""),
                (
                    "copy/Source/RTL/Sys/System.pas",
                    "const\n  RTLVersion = 35.00;\n",
                ),
            ],
        )?;
        let installation = locate_delphi(&root.join("Studio/23.0"));
        assert_eq!(
            installation.map(|found| (found.compiler_version, found.product_version)),
            Some((360, Some("23.0".to_owned())))
        );
        let installation = locate_delphi(&root.join("copy"));
        assert_eq!(
            installation.map(|found| (found.compiler_version, found.source_directory)),
            Some((350, Some(root.join("copy/Source"))))
        );
        assert_eq!(locate_delphi(root), None);
        assert_eq!(compiler_of_product("22.0"), Some(350));
        assert_eq!(compiler_of_product("12.0"), Some(260));
        assert_eq!(compiler_of_product("37.0"), Some(370));
        Ok(())
    }

    #[test]
    fn probe_output_is_replayed_in_order() {
        let output = "[0.000] Macro defined: UNIX\nMacro undefined: UNIX\n\
            t.pas(1,1) Macro defined: PIC\nMacro FPC_VERSION set to 3\n\
            Using unit path: /units/rtl/\nUsing unit path: lib\nReading options from file /etc/fpc.cfg";
        let probe = parse_probe_output(output, Path::new("/tmp/x"));
        assert!(!probe.defines.is_defined(Name::new("unix")));
        assert!(probe.defines.is_defined(Name::new("pic")));
        assert_eq!(
            probe.unit_directories,
            [Path::new("/units/rtl"), Path::new("/tmp/x/lib")]
        );
        assert_eq!(probe.config_files, [Path::new("/etc/fpc.cfg")]);
    }

    #[cfg(unix)]
    #[test]
    fn programs_which_hang_are_stopped() {
        let result = run(
            Path::new("/bin/sleep"),
            &["10"],
            Path::new("/"),
            Duration::from_millis(50),
        );
        assert!(result.is_err());
    }
}
