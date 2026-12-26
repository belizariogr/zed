//! Free Pascal's configuration file `fpc.cfg` and the compiled units it leads to.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use rustc_hash::FxHashMap;

use crate::syntax::{name::Name, preprocessor::Defines};

use super::{
    compiler_options::CompilerArguments,
    files::{
        DirectoryCache, extension, file_name, file_stem, parent_directory, read_text, resolve_path,
    },
    settings::SystemEnvironment,
    target::{Target, format_compiler_version, free_pascal_defines},
};

const MAXIMUM_INCLUDE_DEPTH: usize = 16;

pub struct ConfigContext<'a> {
    pub version: u32,
    pub target: &'a Target,
    pub compiler_directory: &'a Path,
    pub environment: &'a SystemEnvironment,
}

/// The result of reading the configuration for one target.
#[derive(Clone, Debug, Default)]
pub struct CompilerConfig {
    /// Search paths come in the order in which the compiler uses them.
    pub arguments: CompilerArguments,
    /// Every file read, for watching them.
    pub files: Vec<PathBuf>,
}

impl CompilerConfig {
    pub fn read(file: &Path, context: &ConfigContext) -> Self {
        let mut reader = ConfigReader {
            context,
            defines: free_pascal_defines(context.version, context.target),
            result: Self::default(),
        };
        reader.read_file(file, 0);
        reader.result
    }
}

struct ConfigReader<'a> {
    context: &'a ConfigContext<'a>,
    defines: Defines,
    result: CompilerConfig,
}

impl ConfigReader<'_> {
    fn read_file(&mut self, file: &Path, depth: usize) {
        if depth > MAXIMUM_INCLUDE_DEPTH || self.result.files.iter().any(|read| read == file) {
            return;
        }
        let text = match read_text(file) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("failed to read {}: {error}", file.display());
                return;
            }
        };
        self.result.files.push(file.to_path_buf());
        let mut directory = parent_directory(file);
        // One entry per open `#IFDEF`: whether its current branch is active.
        let mut conditions: Vec<bool> = Vec::new();
        let mut section_is_active = true;
        for line in text.lines() {
            let line = line.trim_matches([' ', '\t', ',', '\r']);
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            let is_active = section_is_active && conditions.iter().all(|condition| *condition);
            if let Some(directive) = line.strip_prefix('#') {
                let (word, argument) = directive
                    .split_once(|character: char| character.is_whitespace())
                    .unwrap_or((directive, ""));
                let argument = argument.trim();
                match word.to_ascii_uppercase().as_str() {
                    "IFDEF" => {
                        let condition = self.is_defined(argument);
                        conditions.push(condition);
                    }
                    "IFNDEF" => {
                        let condition = !self.is_defined(argument);
                        conditions.push(condition);
                    }
                    "ELSE" => {
                        if let Some(condition) = conditions.last_mut() {
                            *condition = !*condition;
                        }
                    }
                    "ENDIF" => {
                        conditions.pop();
                    }
                    "SECTION" => {
                        conditions.clear();
                        section_is_active =
                            argument.eq_ignore_ascii_case("COMMON") || self.is_defined(argument);
                    }
                    "DEFINE" if is_active => self.defines.define(first_word(argument)),
                    "UNDEF" if is_active => self.defines.undefine(first_word(argument)),
                    "CFGDIR" if is_active => {
                        directory = resolve_path(&directory, &self.replace(argument));
                    }
                    "INCLUDE" if is_active => {
                        let included = resolve_path(&directory, &self.replace(argument));
                        self.read_file(&included, depth + 1);
                    }
                    _ => {}
                }
            } else if is_active {
                self.option(&self.replace(line), &directory, depth);
            }
        }
    }

    fn option(&mut self, option: &str, directory: &Path, depth: usize) {
        let arguments = CompilerArguments::parse([option]);
        for change in &arguments.defines {
            change.apply(&mut self.defines);
        }
        for file in &arguments.config_files {
            self.read_file(&resolve_path(directory, file), depth + 1);
        }
        let result = &mut self.result.arguments;
        // Each line of a configuration file goes in front of the paths known so far.
        let CompilerArguments {
            unit_paths,
            include_paths,
            ..
        } = &arguments;
        result.unit_paths.splice(0..0, unit_paths.iter().cloned());
        result
            .include_paths
            .splice(0..0, include_paths.iter().cloned());
        result.extend(CompilerArguments {
            unit_paths: Vec::new(),
            include_paths: Vec::new(),
            config_files: Vec::new(),
            ..arguments
        });
    }

    fn is_defined(&self, argument: &str) -> bool {
        let word = first_word(argument);
        if let Some(variable) = word.strip_prefix('$') {
            let variable = variable.trim_end_matches('$');
            return self.context.environment.variable(variable).is_some();
        }
        self.defines.is_defined(Name::new(word))
    }

    fn replace(&self, text: &str) -> String {
        if !text.contains('$') {
            return text.to_owned();
        }
        let ConfigContext {
            version,
            target,
            compiler_directory,
            environment,
        } = self.context;
        let version = format_compiler_version(*version);
        let mut result = text.to_owned();
        for (variable, value) in [
            ("$fpcversion", version.as_str()),
            ("$fpcfullversion", version.as_str()),
            ("$fpctarget", &target.to_string()),
            ("$fpccpu", &target.processor),
            ("$fpcos", &target.operating_system),
            ("$fpcbindir", &compiler_directory.to_string_lossy()),
            ("$fpcsubarch", ""),
            ("$fpcabi", ""),
            ("$fpcmemorymodel", ""),
        ] {
            result = replace_ignoring_case(&result, variable, value);
        }
        // `$NAME$` stands for an environment variable.
        while let Some(start) = result.find('$') {
            let Some(length) = result.get(start + 1..).and_then(|rest| rest.find('$')) else {
                break;
            };
            let end = start + 1 + length;
            let value = result
                .get(start + 1..end)
                .and_then(|name| environment.variable_ignoring_case(name))
                .unwrap_or_default()
                .replace('$', "");
            result.replace_range(start..=end, &value);
        }
        result
    }
}

fn first_word(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or_default()
}

fn replace_ignoring_case(text: &str, pattern: &str, replacement: &str) -> String {
    let lowercase = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut position = 0;
    while let Some(found) = lowercase
        .get(position..)
        .and_then(|rest| rest.find(pattern))
    {
        result.push_str(text.get(position..position + found).unwrap_or_default());
        result.push_str(replacement);
        position += found + pattern.len();
    }
    result.push_str(text.get(position..).unwrap_or_default());
    result
}

/// The places in which the compiler looks for its configuration.
pub fn find_config_file(compiler: &Path, environment: &SystemEnvironment) -> Option<PathBuf> {
    // fpcupdeluxe calls the compiler through a script which names a configuration file that the
    // compiler would not find by itself.
    if matches!(extension(compiler).as_str(), "sh" | "bat" | "cmd")
        && let Ok(script) = read_text(compiler)
        && let Some(file) = script
            .split_whitespace()
            .filter_map(|word| word.trim_matches(['"', '\'']).strip_prefix('@'))
            .map(PathBuf::from)
            .find(|file| file.is_file())
    {
        return Some(file);
    }
    let compiler_directory = parent_directory(compiler);
    let real_directory = std::fs::canonicalize(compiler)
        .map(|path| parent_directory(&path))
        .unwrap_or_else(|_| compiler_directory.clone());
    let mut candidates = Vec::new();
    candidates.extend(environment.home_path(".fpc.cfg"));
    candidates.extend(
        environment
            .variable("PPC_CONFIG_PATH")
            .map(|directory| Path::new(directory).join("fpc.cfg")),
    );
    for directory in [&compiler_directory, &real_directory] {
        candidates.push(directory.join("fpc.cfg"));
        candidates.push(directory.join("../etc/fpc.cfg"));
    }
    if environment.search_system {
        for variable in ["USERPROFILE", "ALLUSERSPROFILE"] {
            if let Some(directory) = environment.variable(variable) {
                candidates.push(Path::new(directory).join("fpc.cfg"));
            }
        }
        candidates.push(environment.system_path("/etc/fpc.cfg"));
        candidates.push(environment.system_path("/usr/local/etc/fpc.cfg"));
        candidates.push(environment.system_path("/opt/homebrew/etc/fpc.cfg"));
    }
    candidates.into_iter().find(|file| file.is_file())
}

/// The compiled units found through the compiler's search path for one target.
#[derive(Clone, Debug, Default)]
pub struct InstalledUnits {
    /// Lowercase unit name -> the directory of the `.ppu`, whose name is the package.
    pub units: FxHashMap<String, PathBuf>,
    /// Directories of the search path which hold source files.
    pub source_directories: Vec<PathBuf>,
}

impl InstalledUnits {
    pub fn read(unit_directories: &[PathBuf], cache: &DirectoryCache) -> Self {
        let mut result = Self::default();
        for pattern in unit_directories {
            for directory in cache.expand_directories(pattern) {
                let listing = cache.listing(&directory);
                for entry in listing.entries().filter(|entry| !entry.is_directory) {
                    if let Some((stem, "ppu")) = entry.name.rsplit_once('.') {
                        result
                            .units
                            .entry(stem.to_lowercase())
                            .or_insert_with(|| directory.clone());
                    }
                }
                if listing.unit_files().next().is_some()
                    && !result.source_directories.contains(&directory)
                {
                    result.source_directories.push(directory);
                }
            }
        }
        result
    }

    pub fn package_of(&self, unit: &str) -> Option<String> {
        self.units.get(unit).map(|directory| file_name(directory))
    }
}

/// Where compiled units are when there is no configuration file, relative to the compiler.
pub fn default_unit_directories(
    compiler: &Path,
    target: &Target,
    version: Option<u32>,
) -> Vec<PathBuf> {
    let target = target.to_string();
    let mut directories = Vec::new();
    let real_path = std::fs::canonicalize(compiler).unwrap_or_else(|_| compiler.to_path_buf());
    let mut roots = Vec::new();
    for path in [compiler, &real_path] {
        // `<root>/bin/<target>/fpc`, `<root>/ppcx64` and `/usr/bin/fpc` for `/usr/lib/fpc/<version>`.
        roots.extend(path.ancestors().skip(1).take(3).map(Path::to_path_buf));
        if let Some(version) = version {
            let version = format_compiler_version(version);
            let prefix = path.ancestors().nth(2).unwrap_or(path);
            roots.push(prefix.join("lib/fpc").join(&version));
            roots.push(prefix.join("lib64/fpc").join(&version));
        }
    }
    for root in roots {
        let units = root.join("units").join(&target);
        if units.is_dir() && !directories.contains(&units) {
            directories.push(units.join("*"));
            directories.push(units);
        }
    }
    directories
}

/// Which compiler produced a compiled unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledUnitHeader {
    pub version: u32,
}

/// Reads the compiler's version from a compiled unit, which works without running the compiler.
pub fn read_compiled_unit_header(file: &Path) -> Option<CompiledUnitHeader> {
    let mut header = [0u8; 8];
    File::open(file).ok()?.read_exact(&mut header).ok()?;
    let [b'P', b'P', b'U', _, _, _, low, high] = header else {
        return None;
    };
    // Units for big endian targets are written by a compiler running there, in its byte order.
    [
        u16::from_le_bytes([low, high]),
        u16::from_be_bytes([low, high]),
    ]
    .into_iter()
    .map(|word| {
        let word = u32::from(word);
        (word >> 14, word >> 7 & 0x7f, word & 0x7f)
    })
    .find(|(major, minor, patch)| (2..=3).contains(major) && *minor < 10 && *patch < 10)
    .map(|(major, minor, patch)| CompiledUnitHeader {
        version: major * 10_000 + minor * 100 + patch,
    })
}

/// The first directory name along the path which is a version, as in `/usr/lib/fpc/3.2.2/ppcx64`.
pub fn version_from_path(path: &Path) -> Option<u32> {
    path.components().rev().find_map(|component| {
        let text = component.as_os_str().to_string_lossy();
        let text = text.strip_prefix("fpc-").unwrap_or(&text);
        let is_version = text.split('.').count() == 3
            && text
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
        is_version
            .then(|| super::target::parse_compiler_version(text))
            .flatten()
    })
}

/// The target a compiler was installed for, from `bin/x86_64-linux/fpc` or its name `ppcx64`.
pub fn target_from_compiler_path(compiler: &Path) -> Option<Target> {
    let directory = parent_directory(compiler);
    if let Some(target) = file_name(&directory)
        .contains('-')
        .then(|| Target::parse(&file_name(&directory)))
        .flatten()
    {
        return Some(target);
    }
    let processor = match file_stem(compiler).to_ascii_lowercase().as_str() {
        "ppcx64" => "x86_64",
        "ppc386" => "i386",
        "ppca64" => "aarch64",
        _ => return None,
    };
    let host = Target::host();
    let operating_system = match (host.operating_system.as_str(), processor) {
        ("win64", "i386") => "win32",
        ("win32", "x86_64") => "win64",
        (system, _) => system,
    };
    Some(Target::new(processor, operating_system))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn configuration_is_read_for_a_target() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(
            root.join("fpc.cfg"),
            "# a comment\n#\n\
             #IFDEF WINDOWS\n-dONWINDOWS\n#ELSE\n-dELSEWHERE\n#ENDIF WINDOWS\n\
             #DEFINE LOCAL\n#ifndef LOCAL\n-Fu/never\n#endif\n\
             -Fu/first/$FPCTARGET/*\n -Fu/second/$fpcversion;/third/$fpctarget_legacy\n\
             -Fi$MYDIR$/include\n#INCLUDE more.cfg\n#INCLUDE fpc.cfg\n-Sgic\n",
        )?;
        fs::write(root.join("more.cfg"), "-MObjFPC\n-Sh\n-Twin64\n")?;
        let mut environment = SystemEnvironment::isolated(root);
        environment.set_variable("MYDIR", "/mine");
        let read = |target: &str| {
            let target = Target::parse(target).unwrap_or_default();
            CompilerConfig::read(
                &root.join("fpc.cfg"),
                &ConfigContext {
                    version: 30202,
                    target: &target,
                    compiler_directory: root,
                    environment: &environment,
                },
            )
        };
        let config = read("x86_64-linux");
        assert_eq!(
            config.arguments.unit_paths,
            [
                "/second/3.2.2",
                "/third/x86_64-linux_legacy",
                "/first/x86_64-linux/*"
            ]
        );
        assert_eq!(config.arguments.include_paths, ["/mine/include"]);
        assert_eq!(config.arguments.ansi_strings, Some(true));
        assert_eq!(config.files.len(), 2);
        assert!(format!("{:?}", config.arguments.defines).contains("ELSEWHERE"));
        assert!(format!("{:?}", read("win64").arguments.defines).contains("ONWINDOWS"));
        Ok(())
    }

    #[test]
    fn versions_are_found_without_running_the_compiler() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let unit = directory.path().join("system.ppu");
        fs::write(&unit, b"PPU208\x81\xc1\x08\x00\x1a\x00")?;
        let version = |file: &Path| read_compiled_unit_header(file).map(|header| header.version);
        assert_eq!(version(&unit), Some(30301));
        fs::write(&unit, b"PPU207\x02\xc1\x08\x00\x1a\x00")?;
        assert_eq!(version(&unit), Some(30202));
        fs::write(&unit, b"unit")?;
        assert_eq!(version(&unit), None);
        assert_eq!(
            version_from_path(Path::new("/usr/lib/fpc/3.2.2/ppcx64")),
            Some(30202)
        );
        assert_eq!(version_from_path(Path::new("/opt/3.2/fpc")), None);
        assert_eq!(
            target_from_compiler_path(Path::new("/x/bin/i386-win32/fpc.exe")),
            Some(Target::new("i386", "win32"))
        );
        Ok(())
    }
}
