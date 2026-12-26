//! What the editor lets the user configure, and the parts of the machine that discovery looks at.

use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::files::{normalize_path, resolve_path};

/// Sent by the editor. Everything is optional: without settings the toolchain is searched.
/// Paths may start with `~`, may contain `$(Name)` or `$Env(NAME)` and are relative to the
/// workspace root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSettings {
    /// The folder of Lazarus which contains `lcl` and `lazbuild`, or the folder around it.
    pub lazarus_directory: Option<String>,
    /// The IDE's `--primary-config-path`.
    pub lazarus_config_directory: Option<String>,
    /// The `fpc` executable.
    pub fpc_compiler: Option<String>,
    /// The folder which contains `rtl` and `packages`.
    pub fpc_source_directory: Option<String>,
    /// The folder of RAD Studio which contains `bin` and `source`.
    pub delphi_directory: Option<String>,
    /// The project all files belong to: a .lpi, .lpk, .dproj, .dpr, .lpr or .dpk file.
    pub project_file: Option<String>,
    /// The name of a Lazarus build mode or of a Delphi build configuration.
    pub build_mode: Option<String>,
    /// `x86_64-linux`, `win64`, ... instead of the target of the project.
    pub target: Option<String>,
    /// The LCL widget set (`gtk2`, `qt6`, `win32`, ...) instead of the default of the IDE.
    pub widget_set: Option<String>,
    /// Additional directories, searched after those of the project. `dir/*` includes all direct sub
    /// directories and `dir/**` everything below `dir`.
    pub unit_search_paths: Vec<String>,
    pub include_search_paths: Vec<String>,
    /// `NAME` or `NAME=value`, additionally to those of the project.
    pub defines: Vec<String>,
    /// Directory names which are not searched for projects and units.
    pub excluded_directories: Vec<String>,
    /// Whether the compiler may be run to ask for its version and predefined symbols.
    pub probe_compiler: bool,
    /// The largest number of diagnostics published for one file.
    pub max_diagnostics: usize,
    pub formatting: FormattingSettings,
}

/// How documents are formatted, apart from the indentation, which follows the style of the file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormattingSettings {
    /// Whether blanks around operators, commas and colons are changed.
    pub spacing: Spacing,
    pub keyword_case: KeywordCase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Spacing {
    #[default]
    Preserve,
    /// `a := b + c;`, `x, y: Integer`. Wider gaps remain, as they align something.
    Normalize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeywordCase {
    #[default]
    Preserve,
    Lower,
    Upper,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            lazarus_directory: None,
            lazarus_config_directory: None,
            fpc_compiler: None,
            fpc_source_directory: None,
            delphi_directory: None,
            project_file: None,
            build_mode: None,
            target: None,
            widget_set: None,
            unit_search_paths: Vec::new(),
            include_search_paths: Vec::new(),
            defines: Vec::new(),
            excluded_directories: Vec::new(),
            probe_compiler: true,
            max_diagnostics: 200,
            formatting: FormattingSettings::default(),
        }
    }
}

impl ServerSettings {
    /// Reads the settings key by key, so one wrong value does not disable the others. Returns a
    /// message for every value which could not be used.
    pub fn from_json(settings: &Value) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let mut accepted = Map::new();
        match settings {
            Value::Null => {}
            Value::Object(entries) => {
                for (key, value) in entries.iter().filter(|(_, value)| !value.is_null()) {
                    let entry = Map::from_iter([(key.clone(), value.clone())]);
                    match serde_json::from_value::<Self>(Value::Object(entry)) {
                        Ok(_) => {
                            accepted.insert(key.clone(), value.clone());
                        }
                        Err(error) => {
                            problems
                                .push(format!("The Pascal setting `{key}` is invalid: {error}"));
                        }
                    }
                }
            }
            _ => problems.push("The Pascal settings must be an object.".to_owned()),
        }
        let settings = serde_json::from_value(Value::Object(accepted)).unwrap_or_else(|error| {
            problems.push(format!("The Pascal settings are invalid: {error}"));
            Self::default()
        });
        (settings.without_blank_values(), problems)
    }

    fn without_blank_values(mut self) -> Self {
        for value in [
            &mut self.lazarus_directory,
            &mut self.lazarus_config_directory,
            &mut self.fpc_compiler,
            &mut self.fpc_source_directory,
            &mut self.delphi_directory,
            &mut self.project_file,
            &mut self.build_mode,
            &mut self.target,
            &mut self.widget_set,
        ] {
            if value.as_deref().is_some_and(|text| text.trim().is_empty()) {
                *value = None;
            }
        }
        self
    }
}

/// The environment of the process, replaceable so that tests do not depend on the machine.
#[derive(Clone, Debug, Default)]
pub struct SystemEnvironment {
    variables: FxHashMap<String, String>,
    pub home_directory: Option<PathBuf>,
    /// Put in front of the well-known locations such as `/usr/share/lazarus`.
    pub root: PathBuf,
    /// Whether the well-known locations and the registry are searched at all.
    pub search_system: bool,
}

impl SystemEnvironment {
    pub fn current() -> Self {
        let variables: FxHashMap<String, String> = std::env::vars_os()
            .map(|(name, value)| {
                (
                    variable_key(&name.to_string_lossy()),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let home_directory = ["HOME", "USERPROFILE"]
            .iter()
            .filter_map(|name| variables.get(*name))
            .find(|directory| !directory.is_empty())
            .map(PathBuf::from);
        Self {
            variables,
            home_directory,
            root: PathBuf::from("/"),
            search_system: true,
        }
    }

    /// An environment in which nothing is installed.
    pub fn isolated(home_directory: &Path) -> Self {
        Self {
            variables: FxHashMap::default(),
            home_directory: Some(home_directory.to_path_buf()),
            root: home_directory.to_path_buf(),
            search_system: false,
        }
    }

    pub fn set_variable(&mut self, name: &str, value: impl Into<String>) {
        self.variables.insert(variable_key(name), value.into());
    }

    pub fn variable(&self, name: &str) -> Option<&str> {
        self.variables
            .get(&variable_key(name))
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// The macros of project files name environment variables without caring about case.
    pub fn variable_ignoring_case(&self, name: &str) -> Option<&str> {
        self.variable(name)
            .or_else(|| self.variable(&name.to_uppercase()))
    }

    /// Every environment variable, for expanding `$(Name)` in project files.
    pub fn variables(&self) -> impl Iterator<Item = (&str, &str)> {
        self.variables
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// The directories of `PATH`.
    pub fn executable_directories(&self) -> Vec<PathBuf> {
        self.variable("PATH")
            .map(|path| std::env::split_paths(path).collect())
            .unwrap_or_default()
    }

    /// Resolves a path from the settings or from a configuration file of the user.
    pub fn resolve(&self, base: &Path, path: &str) -> PathBuf {
        let path = path.trim();
        if let Some(rest) = path.strip_prefix('~')
            && (rest.is_empty() || rest.starts_with(['/', '\\']))
            && let Some(home) = &self.home_directory
        {
            return resolve_path(home, rest.trim_start_matches(['/', '\\']));
        }
        resolve_path(base, path)
    }

    /// A location outside of the home directory such as `/usr/share`.
    pub fn system_path(&self, path: &str) -> PathBuf {
        normalize_path(&self.root.join(path.trim_start_matches('/')))
    }

    pub fn home_path(&self, path: &str) -> Option<PathBuf> {
        self.home_directory
            .as_ref()
            .map(|directory| directory.join(path))
    }
}

fn variable_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_uppercase()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn invalid_values_do_not_disable_the_others() {
        let (settings, problems) = ServerSettings::from_json(&json!({
            "lazarus_directory": "/opt/lazarus",
            "defines": "DEBUG",
            "build_mode": null,
            "target": " ",
            "unit_search_paths": ["libs/**"],
            "from_a_newer_version": 1,
        }));
        assert_eq!(settings.lazarus_directory.as_deref(), Some("/opt/lazarus"));
        assert_eq!(settings.unit_search_paths, ["libs/**"]);
        assert_eq!(settings.target, None);
        assert!(settings.defines.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(problems.iter().all(|problem| problem.contains("`defines`")));
        assert_eq!(
            ServerSettings::from_json(&Value::Null),
            (ServerSettings::default(), Vec::new())
        );
    }

    #[cfg(unix)]
    #[test]
    fn home_directories_resolve() {
        let environment = SystemEnvironment::isolated(Path::new("/home/user"));
        let base = Path::new("/work");
        assert_eq!(environment.resolve(base, "~/x"), Path::new("/home/user/x"));
        assert_eq!(environment.resolve(base, "~"), Path::new("/home/user"));
        assert_eq!(environment.resolve(base, "~x"), Path::new("/work/~x"));
        assert_eq!(environment.resolve(base, "../a"), Path::new("/a"));
    }
}
