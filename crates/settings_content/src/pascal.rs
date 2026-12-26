use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

/// Where the tools for Pascal (Free Pascal, Lazarus and Delphi) are, and how projects are
/// understood and built. Paths may start with `~`, may contain Lazarus macros such as
/// `$Env(NAME)`, and are relative to the root of the project.
#[with_fallible_options]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct PascalSettingsContent {
    /// The directory of Lazarus which contains `lcl` and `lazbuild`. Empty to find it through the
    /// configuration of the IDE, fpcupdeluxe, PATH and the usual directories.
    ///
    /// Default: ""
    pub lazarus_directory: Option<String>,
    /// The configuration directory of the Lazarus IDE, like its `--primary-config-path` option.
    ///
    /// Default: ""
    pub lazarus_config_directory: Option<String>,
    /// The path of the Free Pascal compiler `fpc`. Empty to use the one chosen in Lazarus or the
    /// one in PATH.
    ///
    /// Default: ""
    pub fpc_compiler: Option<String>,
    /// The directory of the Free Pascal sources, which contains `rtl` and `packages`.
    ///
    /// Default: ""
    pub fpc_source_directory: Option<String>,
    /// The directory of RAD Studio, which contains `bin` and `source`. A copy of `source` is enough
    /// to navigate in Delphi projects on systems other than Windows.
    ///
    /// Default: ""
    pub delphi_directory: Option<String>,
    /// The project all files belong to: a `.lpi`, `.lpk`, `.dproj`, `.dpr`, `.lpr` or `.dpk` file.
    /// Empty to use the project selected in the editor, or else the one each file belongs to.
    ///
    /// Default: ""
    pub project_file: Option<String>,
    /// The name of a Lazarus build mode or of a Delphi build configuration, for projects whose build
    /// mode was not selected in the editor. Empty for the active one of the project.
    ///
    /// Default: ""
    pub build_mode: Option<String>,
    /// The target system, for example `x86_64-linux` or `win64`, unless one was selected in the
    /// editor. Empty for the target of the project.
    ///
    /// Default: ""
    pub target: Option<String>,
    /// The widget set of the LCL, for example `gtk2`, `qt6`, `win32` or `cocoa`. Empty for the
    /// default of Lazarus.
    ///
    /// Default: ""
    pub widget_set: Option<String>,
    /// Directories which are searched for units after those of the project. `dir/*` includes the
    /// direct subdirectories, and `dir/**` everything below `dir`.
    ///
    /// Default: []
    pub unit_search_paths: Option<Vec<String>>,
    /// Directories which are searched for include files after those of the project.
    ///
    /// Default: []
    pub include_search_paths: Option<Vec<String>>,
    /// Conditional symbols in addition to those of the project: `NAME` or `NAME=value`.
    ///
    /// Default: []
    pub defines: Option<Vec<String>>,
    /// Names of directories which are not searched for projects and units.
    ///
    /// Default: []
    pub excluded_directories: Option<Vec<String>>,
    /// Whether the compiler may be run to ask for its version and predefined symbols.
    ///
    /// Default: true
    pub probe_compiler: Option<bool>,
    /// The maximum number of problems which are reported per file.
    ///
    /// Default: 200
    pub max_diagnostics: Option<usize>,
    /// How documents are formatted, apart from the indentation, which follows the style of the file.
    pub formatting: Option<PascalFormattingContent>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct PascalFormattingContent {
    /// What happens to the spaces around operators, commas and colons.
    ///
    /// Default: preserve
    pub spacing: Option<PascalSpacing>,
    /// How keywords are written.
    ///
    /// Default: preserve
    pub keyword_case: Option<PascalKeywordCase>,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum PascalSpacing {
    /// Leaves spaces as they are.
    #[default]
    Preserve,
    /// Writes `a := b + c;` and `x, y: Integer`. Wider gaps remain, as they align something.
    Normalize,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum PascalKeywordCase {
    /// Leaves keywords as they are.
    #[default]
    Preserve,
    /// `begin`
    Lower,
    /// `BEGIN`
    Upper,
}
