//! Command line options of Free Pascal and the `CompilerOptions` element of Lazarus projects and
//! packages.

use roxmltree::Node;
use serde::Serialize;

use crate::syntax::{
    ast::{CompilerMode, ModeSwitches},
    preprocessor::{Defines, Dialect, mode_from_name, set_mode_switch},
};

use super::xml::{
    attribute, boolean_value, child, descend, list_items, number_value, text_value, value,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefineChange {
    Define(String, Option<String>),
    Undefine(String),
}

impl DefineChange {
    /// `NAME`, `NAME:=value` or `NAME=value`.
    pub fn define(text: &str) -> Option<Self> {
        let text = text.trim();
        let (name, value) = match text.split_once(":=").or_else(|| text.split_once('=')) {
            Some((name, value)) => (name.trim(), Some(value.trim().to_owned())),
            None => (text, None),
        };
        (!name.is_empty()).then(|| Self::Define(name.to_owned(), value))
    }

    pub fn apply(&self, defines: &mut Defines) {
        match self {
            Self::Define(name, Some(value)) => defines.define_value(name, value.as_str()),
            Self::Define(name, None) => defines.define(name),
            Self::Undefine(name) => defines.undefine(name),
        }
    }
}

/// The options of a Free Pascal command line which influence what the source code means.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompilerArguments {
    pub unit_paths: Vec<String>,
    pub include_paths: Vec<String>,
    pub namespaces: Vec<String>,
    /// In the order given, a later one wins.
    pub defines: Vec<DefineChange>,
    pub mode: Option<CompilerMode>,
    pub mode_switches: Vec<(String, bool)>,
    /// `-Sh`: `string` is `AnsiString` where the mode does not say so.
    pub ansi_strings: Option<bool>,
    /// `-Cr`, `-Sa`, `-g`, ... in the order given.
    pub letter_switches: Vec<(char, bool)>,
    pub operating_system: Option<String>,
    pub processor: Option<String>,
    pub executable_directory: Option<String>,
    pub unit_output_directory: Option<String>,
    pub executable: Option<String>,
    pub config_files: Vec<String>,
}

impl CompilerArguments {
    pub fn parse<'a>(arguments: impl IntoIterator<Item = &'a str>) -> Self {
        let mut result = Self::default();
        for argument in arguments {
            result.add(argument);
        }
        result
    }

    pub fn add(&mut self, argument: &str) {
        let argument = argument.trim();
        if let Some(file) = argument.strip_prefix('@') {
            self.config_files.push(unquote(file));
            return;
        }
        let Some(option) = argument.strip_prefix('-') else {
            return;
        };
        let mut characters = option.chars();
        let Some(letter) = characters.next() else {
            return;
        };
        let rest = characters.as_str();
        match letter {
            'd' => self.defines.extend(DefineChange::define(rest)),
            'u' if !rest.trim().is_empty() => self
                .defines
                .push(DefineChange::Undefine(rest.trim().to_owned())),
            'F' => {
                let mut characters = rest.chars();
                let kind = characters.next();
                let path = unquote(characters.as_str());
                match kind {
                    Some('u') => self.unit_paths.extend(split_paths(&path)),
                    Some('i') => self.include_paths.extend(split_paths(&path)),
                    Some('N') => self.namespaces.extend(split_paths(&path)),
                    Some('E') => self.executable_directory = Some(path),
                    Some('U') => self.unit_output_directory = Some(path),
                    _ => {}
                }
            }
            'M' => {
                if let Some(mode) = mode_from_name(rest, CompilerMode::Fpc) {
                    self.mode = Some(mode);
                } else {
                    let (name, enabled) = match rest.strip_suffix('-') {
                        Some(name) => (name, false),
                        None => (rest.trim_end_matches('+'), true),
                    };
                    self.mode_switches
                        .push((name.to_ascii_lowercase(), enabled));
                }
            }
            'S' => self.add_syntax_options(rest),
            'C' => self.add_code_options(rest),
            'g' => self.letter_switches.push(('D', rest != "-")),
            'T' if !rest.is_empty() => self.operating_system = Some(rest.to_ascii_lowercase()),
            'P' if !rest.is_empty() => self.processor = Some(rest.to_ascii_lowercase()),
            'o' if !rest.is_empty() => self.executable = Some(unquote(rest)),
            _ => {}
        }
    }

    fn add_syntax_options(&mut self, options: &str) {
        let mut characters = options.chars().peekable();
        while let Some(letter) = characters.next() {
            let enabled = characters.next_if_eq(&'-').is_none();
            match letter {
                '2' => self.mode = Some(CompilerMode::ObjFpc),
                'd' => self.mode = Some(CompilerMode::Delphi),
                'o' => self.mode = Some(CompilerMode::TurboPascal),
                'h' => self.ansi_strings = Some(enabled),
                'a' => self.letter_switches.push(('C', enabled)),
                'm' => self.mode_switches.push(("macros".to_owned(), enabled)),
                // `-Se<number>`, `-Sf<feature>` and `-SI<name>` take the rest as their argument.
                'e' | 'f' | 'I' => return,
                _ => {}
            }
        }
    }

    fn add_code_options(&mut self, options: &str) {
        let mut characters = options.chars().peekable();
        while let Some(letter) = characters.next() {
            let enabled = characters.next_if_eq(&'-').is_none();
            match letter {
                'i' => self.letter_switches.push(('I', enabled)),
                'r' => self.letter_switches.push(('R', enabled)),
                'o' | 'O' => self.letter_switches.push(('Q', enabled)),
                't' => self.letter_switches.push(('S', enabled)),
                // Other `-C` options take an argument or do not affect `{$IFOPT}`.
                'a' | 'c' | 'f' | 'F' | 'h' | 'p' | 'P' | 's' | 'T' => return,
                _ => {}
            }
        }
    }

    pub fn extend(&mut self, other: CompilerArguments) {
        let Self {
            unit_paths,
            include_paths,
            namespaces,
            defines,
            mode,
            mode_switches,
            ansi_strings,
            letter_switches,
            operating_system,
            processor,
            executable_directory,
            unit_output_directory,
            executable,
            config_files,
        } = other;
        self.unit_paths.extend(unit_paths);
        self.include_paths.extend(include_paths);
        self.namespaces.extend(namespaces);
        self.defines.extend(defines);
        self.mode_switches.extend(mode_switches);
        self.letter_switches.extend(letter_switches);
        self.config_files.extend(config_files);
        self.mode = mode.or(self.mode);
        self.ansi_strings = ansi_strings.or(self.ansi_strings);
        for (target, source) in [
            (&mut self.operating_system, operating_system),
            (&mut self.processor, processor),
            (&mut self.executable_directory, executable_directory),
            (&mut self.unit_output_directory, unit_output_directory),
            (&mut self.executable, executable),
        ] {
            if source.is_some() {
                *target = source;
            }
        }
    }

    pub fn switches(&self, dialect: Dialect, mode: CompilerMode) -> ModeSwitches {
        let mut switches = dialect.switches(mode);
        for (name, enabled) in &self.mode_switches {
            set_mode_switch(&mut switches, name, *enabled);
        }
        if let Some(ansi_strings) = self.ansi_strings {
            switches.set(ModeSwitches::ANSI_STRINGS, ansi_strings);
        }
        switches
    }
}

/// `;` separated, `,` is accepted by Free Pascal too but occurs in directory names.
pub fn split_paths(text: &str) -> Vec<String> {
    text.split(';')
        .map(|path| unquote(path.trim()))
        .filter(|path| !path.is_empty())
        .collect()
}

pub fn unquote(text: &str) -> String {
    let text = text.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|text| text.strip_suffix(quote))
        {
            return inner.to_owned();
        }
    }
    text.to_owned()
}

/// Splits a command line at blanks and line breaks outside of quotes. Quotes are removed.
pub fn split_command_line(text: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current: Option<String> = None;
    let mut open_quote = None;
    for character in text.chars() {
        match open_quote {
            Some(quote) if character == quote => open_quote = None,
            Some(_) => current.get_or_insert_default().push(character),
            None if character == '"' || character == '\'' => {
                open_quote = Some(character);
                current.get_or_insert_default();
            }
            None if character.is_whitespace() => arguments.extend(current.take()),
            None => current.get_or_insert_default().push(character),
        }
    }
    arguments.extend(current);
    arguments
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutableKind {
    Program,
    Library,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DebugInformation {
    pub enabled: bool,
    /// `dsAuto`, `dsStabs`, `dsDwarf2`, `dsDwarf2Set`, `dsDwarf3`.
    pub format: String,
    pub external_file: bool,
    pub strip_symbols: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildMacro {
    pub name: String,
    pub default_value: Option<String>,
}

/// One set of options of a project or package, with macros still in place. Projects have a
/// complete set for every build mode, nothing is inherited between modes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompilerOptions {
    pub executable: String,
    /// Whether the usual prefix and extension of the target system are added to `executable`.
    pub apply_conventions: bool,
    pub executable_kind: ExecutableKind,
    pub is_graphical: bool,
    pub include_paths: String,
    pub unit_paths: String,
    /// Directories the IDE searches for sources only.
    pub source_paths: String,
    pub unit_output_directory: String,
    pub namespaces: String,
    pub conditionals: String,
    pub build_macros: Vec<BuildMacro>,
    pub mode: CompilerMode,
    pub ansi_strings: bool,
    pub assertions: bool,
    pub io_checks: bool,
    pub range_checks: bool,
    pub overflow_checks: bool,
    pub stack_checks: bool,
    pub operating_system: String,
    pub processor: String,
    pub sub_target: String,
    pub debug: DebugInformation,
    pub custom_options: String,
    pub custom_config_file: Option<String>,
    /// The LCL's widget set, stored here by projects older than macros.
    pub widget_set: Option<String>,
}

impl CompilerOptions {
    /// `node` is the `CompilerOptions` element; a missing one means that every option has its
    /// default.
    pub fn read(node: Option<Node>) -> Self {
        let Some(node) = node else {
            return Self::with_defaults();
        };
        let version = number_value(node, "Version").unwrap_or(0);
        let syntax = if version >= 5 || child(node, "Parsing").is_some() {
            descend(node, "Parsing/SyntaxOptions")
        } else {
            descend(node, "SymantecChecking/SyntaxOptions")
        };
        let defaults = Self::with_defaults();
        let text = |path: &str| text_value(node, path);
        Self {
            executable: text("Target/Filename"),
            apply_conventions: descend(node, "Target/Filename")
                .and_then(|node| attribute(node, "ApplyConventions"))
                .is_none_or(|value| !value.eq_ignore_ascii_case("false")),
            executable_kind: if text("Linking/Options/ExecutableType")
                .eq_ignore_ascii_case("library")
            {
                ExecutableKind::Library
            } else {
                ExecutableKind::Program
            },
            is_graphical: boolean_value(
                node,
                "Linking/Options/Win32/GraphicApplication",
                defaults.is_graphical,
            ),
            include_paths: text("SearchPaths/IncludeFiles"),
            unit_paths: text("SearchPaths/OtherUnitFiles"),
            source_paths: text("SearchPaths/SrcPath"),
            unit_output_directory: text("SearchPaths/UnitOutputDirectory"),
            namespaces: text("SearchPaths/Namespaces"),
            conditionals: text("Conditionals"),
            build_macros: list_items(child(node, "BuildMacros"), "Item")
                .map(|item| BuildMacro {
                    name: text_value(item, "Identifier"),
                    default_value: value(item, "DefaultValue"),
                })
                .filter(|build_macro| !build_macro.name.is_empty())
                .collect(),
            mode: syntax.map_or(defaults.mode, |syntax| read_mode(syntax, version)),
            ansi_strings: syntax.map_or(version >= 9, |syntax| {
                boolean_value(syntax, "UseAnsiStrings", version >= 9)
            }),
            assertions: syntax
                .is_some_and(|syntax| boolean_value(syntax, "IncludeAssertionCode", false)),
            io_checks: boolean_value(node, "CodeGeneration/Checks/IOChecks", true),
            range_checks: boolean_value(node, "CodeGeneration/Checks/RangeChecks", false),
            overflow_checks: boolean_value(node, "CodeGeneration/Checks/OverflowChecks", false),
            stack_checks: boolean_value(node, "CodeGeneration/Checks/StackChecks", false),
            operating_system: text("CodeGeneration/TargetOS").to_ascii_lowercase(),
            processor: text("CodeGeneration/TargetCPU").to_ascii_lowercase(),
            sub_target: text("CodeGeneration/Subtarget"),
            debug: DebugInformation {
                enabled: boolean_value(node, "Linking/Debugging/GenerateDebugInfo", version >= 11),
                format: value(node, "Linking/Debugging/DebugInfoType")
                    .unwrap_or(defaults.debug.format),
                external_file: boolean_value(node, "Linking/Debugging/UseExternalDbgSyms", false),
                strip_symbols: boolean_value(node, "Linking/Debugging/StripSymbols", false),
            },
            custom_options: text("Other/CustomOptions"),
            custom_config_file: boolean_value(node, "Other/ConfigFile/CustomConfigFile", false)
                .then(|| {
                    value(node, "Other/ConfigFile/ConfigFilePath")
                        .unwrap_or_else(|| "extrafpc.cfg".to_owned())
                }),
            // Later versions still contain the value, but it is a macro of the build modes then.
            widget_set: value(node, "LCLWidgetType").filter(|name| {
                version < 10 && !name.is_empty() && !name.eq_ignore_ascii_case("default")
            }),
        }
    }

    pub fn with_defaults() -> Self {
        Self {
            executable: String::new(),
            apply_conventions: true,
            executable_kind: ExecutableKind::Program,
            is_graphical: false,
            include_paths: String::new(),
            unit_paths: String::new(),
            source_paths: String::new(),
            unit_output_directory: String::new(),
            namespaces: String::new(),
            conditionals: String::new(),
            build_macros: Vec::new(),
            mode: CompilerMode::ObjFpc,
            ansi_strings: true,
            assertions: false,
            io_checks: true,
            range_checks: false,
            overflow_checks: false,
            stack_checks: false,
            operating_system: String::new(),
            processor: String::new(),
            sub_target: String::new(),
            debug: DebugInformation {
                enabled: true,
                format: "dsAuto".to_owned(),
                external_file: false,
                strip_symbols: false,
            },
            custom_options: String::new(),
            custom_config_file: None,
            widget_set: None,
        }
    }

    /// The letter switches the IDE passes to the compiler for this set of options.
    pub fn apply_letter_switches(&self, arguments: &mut CompilerArguments) {
        arguments.letter_switches.extend([
            ('C', self.assertions),
            ('I', self.io_checks),
            ('R', self.range_checks),
            ('Q', self.overflow_checks),
            ('S', self.stack_checks),
            ('D', self.debug.enabled),
        ]);
    }
}

fn read_mode(syntax: Node, version: i64) -> CompilerMode {
    if let Some(mode) = value(syntax, "SyntaxMode") {
        return mode_from_name(&mode, CompilerMode::Fpc).unwrap_or(CompilerMode::ObjFpc);
    }
    if version < 6 {
        for (name, mode) in [
            ("DelphiCompat", CompilerMode::Delphi),
            ("TPCompatible", CompilerMode::TurboPascal),
        ] {
            if boolean_value(syntax, name, false) {
                return mode;
            }
        }
    }
    CompilerMode::ObjFpc
}

#[cfg(test)]
mod tests {
    use super::{super::xml::XmlFile, *};

    #[test]
    fn command_lines_split_outside_quotes() {
        assert_eq!(
            split_command_line("-dA -Fu\"/a b/c\"\n-dB:='x y'\r\n  ''"),
            ["-dA", "-Fu/a b/c", "-dB:=x y", ""]
        );
        assert!(split_command_line("  \n").is_empty());
    }

    #[test]
    fn arguments_collect_options() {
        let arguments = CompilerArguments::parse([
            "-dDEBUG",
            "-dLEVEL:=3",
            "-uDEBUG",
            "-MDelphi",
            "-Madvancedrecords",
            "-S2cgh-",
            "-Fu/a;/b/*",
            "-Fi/c",
            "-FNSystem;Vcl",
            "-Twin64",
            "-Px86_64",
            "@extra.cfg",
            "-O2",
            "-",
            "name.pas",
        ]);
        assert_eq!(arguments.unit_paths, ["/a", "/b/*"]);
        assert_eq!(arguments.include_paths, ["/c"]);
        assert_eq!(arguments.namespaces, ["System", "Vcl"]);
        assert_eq!(arguments.mode, Some(CompilerMode::ObjFpc));
        assert_eq!(arguments.ansi_strings, Some(false));
        assert_eq!(arguments.operating_system.as_deref(), Some("win64"));
        assert_eq!(arguments.config_files, ["extra.cfg"]);
        let mut defines = Defines::default();
        for change in &arguments.defines {
            change.apply(&mut defines);
        }
        assert_eq!(defines.iter().count(), 1);
        let switches = arguments.switches(Dialect::default(), CompilerMode::ObjFpc);
        assert!(switches.contains(ModeSwitches::ADVANCED_RECORDS));
        assert!(!switches.contains(ModeSwitches::ANSI_STRINGS));
    }

    #[test]
    fn options_have_the_defaults_of_lazarus() -> anyhow::Result<()> {
        let file = XmlFile::from_text(
            r#"<CompilerOptions><Version Value="11"/>
               <Target><Filename Value="bin\app" ApplyConventions="False"/></Target>
               <SearchPaths><OtherUnitFiles Value="a;b"/></SearchPaths>
               <Parsing><SyntaxOptions><SyntaxMode Value="delphi"/></SyntaxOptions></Parsing>
               <Linking><Options><ExecutableType Value="Library"/></Options></Linking>
               </CompilerOptions>"#,
        );
        let document = file.parse()?;
        let options = CompilerOptions::read(Some(document.root_element()));
        assert_eq!(options.executable, r"bin\app");
        assert!(!options.apply_conventions);
        assert_eq!(options.executable_kind, ExecutableKind::Library);
        assert_eq!(options.mode, CompilerMode::Delphi);
        assert_eq!(options.unit_paths, "a;b");
        assert!(options.ansi_strings && options.debug.enabled);
        assert_eq!(
            CompilerOptions::read(None),
            CompilerOptions::with_defaults()
        );
        Ok(())
    }
}
