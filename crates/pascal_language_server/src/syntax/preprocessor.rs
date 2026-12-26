//! Turns the files of a unit into one token stream: evaluates conditional compilation, expands
//! include files and macros and keeps track of the compiler mode and its switches.

use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use rustc_hash::FxHashMap;

use super::{
    ast::{
        Comment, CommentKind, CompilerMode, Directive, ModeSwitches, ParseDepth, SourceFile,
        SwitchChange, SyntaxError, SyntaxErrorKind,
    },
    expression_evaluator::{EvaluationContext, evaluate},
    lexer::{FailedSearches, LexContext, LexError, LexErrorKind, LexItem, NameCache, Scanner},
    name::{Name, names},
    token::{FileIndex, FileRange, Keyword, Token, TokenIndex, TokenKind},
};

/// Which compiler the code is written for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    /// `version` is the compiler's `FPC_FULLVERSION`, e.g. 30301.
    FreePascal { version: u32 },
    /// `compiler_version` is ten times the `CompilerVersion` constant: 185 for Delphi 2007, 360
    /// for Delphi 12.
    Delphi { compiler_version: u32 },
}

impl Default for Dialect {
    fn default() -> Self {
        Self::FreePascal { version: 30301 }
    }
}

impl Dialect {
    pub fn is_delphi(self) -> bool {
        matches!(self, Dialect::Delphi { .. })
    }

    /// The mode in which the compiler starts without any option or directive.
    pub fn default_mode(self) -> CompilerMode {
        match self {
            Dialect::FreePascal { .. } => CompilerMode::Fpc,
            Dialect::Delphi { compiler_version } if compiler_version >= 200 => {
                CompilerMode::DelphiUnicode
            }
            Dialect::Delphi { .. } => CompilerMode::Delphi,
        }
    }

    /// The switches a mode turns on when it is used with this compiler.
    pub fn switches(self, mode: CompilerMode) -> ModeSwitches {
        let mut switches = switches_for_mode(mode);
        if let Dialect::Delphi { compiler_version } = self {
            switches.remove(ModeSwitches::MULTI_HELPERS);
            switches.set(ModeSwitches::INLINE_VARIABLES, compiler_version >= 330);
            switches.set(
                ModeSwitches::IMPLICIT_FUNCTION_SPECIALIZATION,
                compiler_version >= 220,
            );
        }
        switches
    }
}

/// What `{$MODE ...}` turns on in Free Pascal.
pub fn switches_for_mode(mode: CompilerMode) -> ModeSwitches {
    let object_pascal = ModeSwitches::CLASS
        | ModeSwitches::OBJPAS
        | ModeSwitches::RESULT
        | ModeSwitches::DEFAULT_PARAMETERS;
    let delphi = object_pascal
        | ModeSwitches::ADVANCED_RECORDS
        | ModeSwitches::ANONYMOUS_FUNCTIONS
        | ModeSwitches::FUNCTION_REFERENCES
        | ModeSwitches::PREFIXED_ATTRIBUTES
        | ModeSwitches::ANSI_STRINGS
        | ModeSwitches::AUTO_DEREFERENCE
        | ModeSwitches::PROCEDURE_VARIABLES_CALL;
    match mode {
        CompilerMode::Fpc => ModeSwitches::NESTED_COMMENTS | ModeSwitches::POINTER_MATH,
        CompilerMode::ObjFpc => {
            object_pascal | ModeSwitches::NESTED_COMMENTS | ModeSwitches::POINTER_MATH
        }
        CompilerMode::Delphi => delphi,
        CompilerMode::DelphiUnicode => delphi | ModeSwitches::UNICODE_STRINGS,
        CompilerMode::TurboPascal => ModeSwitches::PROCEDURE_VARIABLES_CALL,
        CompilerMode::MacPascal => ModeSwitches::NESTED_PROCEDURE_VARIABLES,
        CompilerMode::Iso | CompilerMode::ExtendedPascal => {
            ModeSwitches::NESTED_PROCEDURE_VARIABLES | ModeSwitches::PROCEDURE_VARIABLES_CALL
        }
    }
}

/// The names `{$MODE ...}` accepts.
pub fn mode_from_name(name: &str, default: CompilerMode) -> Option<CompilerMode> {
    Some(match name.to_ascii_lowercase().as_str() {
        "default" => default,
        "fpc" => CompilerMode::Fpc,
        "objfpc" => CompilerMode::ObjFpc,
        "delphi" => CompilerMode::Delphi,
        "delphiunicode" => CompilerMode::DelphiUnicode,
        "tp" => CompilerMode::TurboPascal,
        "macpas" => CompilerMode::MacPascal,
        "iso" => CompilerMode::Iso,
        "extendedpascal" => CompilerMode::ExtendedPascal,
        _ => return None,
    })
}

/// Applies `{$MODESWITCH name+}`. Returns false when the name is not known. Switches which have no
/// influence on parsing and name resolution are accepted and ignored.
pub fn set_mode_switch(switches: &mut ModeSwitches, name: &str, enabled: bool) -> bool {
    let flags = match name.to_ascii_lowercase().as_str() {
        "class" => ModeSwitches::CLASS,
        "objpas" => ModeSwitches::OBJPAS,
        "result" => ModeSwitches::RESULT,
        "nestedcomments" => ModeSwitches::NESTED_COMMENTS,
        "classicprocvars" => ModeSwitches::PROCEDURE_VARIABLES_CALL,
        "autoderef" => ModeSwitches::AUTO_DEREFERENCE,
        "ansistrings" => {
            if enabled {
                switches.remove(ModeSwitches::UNICODE_STRINGS);
            }
            ModeSwitches::ANSI_STRINGS
        }
        "unicodestrings" => {
            if enabled {
                ModeSwitches::UNICODE_STRINGS | ModeSwitches::ANSI_STRINGS
            } else {
                ModeSwitches::UNICODE_STRINGS
            }
        }
        "defaultparameters" => ModeSwitches::DEFAULT_PARAMETERS,
        "objectivec1" | "objectivec2" => {
            if enabled {
                switches.insert(ModeSwitches::CLASS);
            }
            ModeSwitches::OBJECTIVE_C
        }
        "nestedprocvars" => ModeSwitches::NESTED_PROCEDURE_VARIABLES,
        "advancedrecords" => ModeSwitches::ADVANCED_RECORDS,
        "macros" => ModeSwitches::MACROS,
        "typehelpers" => ModeSwitches::TYPE_HELPERS,
        "multihelpers" => ModeSwitches::MULTI_HELPERS,
        "prefixedattributes" => ModeSwitches::PREFIXED_ATTRIBUTES,
        "implicitfunctionspecialization" => ModeSwitches::IMPLICIT_FUNCTION_SPECIALIZATION,
        "functionreferences" => ModeSwitches::FUNCTION_REFERENCES,
        "anonymousfunctions" => ModeSwitches::ANONYMOUS_FUNCTIONS,
        "pchartostring"
        | "cvar"
        | "macprocvars"
        | "repeatforward"
        | "pointertoprocvar"
        | "initfinal"
        | "out"
        | "hintdirective"
        | "duplicatelocals"
        | "properties"
        | "allowinline"
        | "exceptions"
        | "nonlocalgoto"
        | "isounaryminus"
        | "systemcodepage"
        | "finalfields"
        | "cblocks"
        | "isoio"
        | "isoprogramparas"
        | "isomod"
        | "arrayoperators"
        | "arraytodynarray"
        | "underscoreisseparator"
        | "multilinestrings" => return true,
        _ => return false,
    };
    switches.set(flags, enabled);
    true
}

/// The symbols given on the compiler's command line and the ones predefined by the compiler.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Defines {
    // Ordered, so that equal sets hash equally: compilation contexts are interned by value.
    values: BTreeMap<Name, Option<Arc<str>>>,
}

impl Defines {
    pub fn define(&mut self, name: &str) {
        self.values.insert(Name::new(name), None);
    }

    /// `-dNAME:=value`
    pub fn define_value(&mut self, name: &str, value: impl Into<Arc<str>>) {
        self.values.insert(Name::new(name), Some(value.into()));
    }

    pub fn undefine(&mut self, name: &str) {
        self.values.remove(&Name::new(name));
    }

    pub fn is_defined(&self, name: Name) -> bool {
        self.values.contains_key(&name)
    }

    /// `None` when the symbol is not defined, `Some(None)` when it has no value.
    pub fn get(&self, name: Name) -> Option<Option<&Arc<str>>> {
        self.values.get(&name).map(Option::as_ref)
    }

    pub fn iter(&self) -> impl Iterator<Item = (Name, Option<&Arc<str>>)> {
        self.values
            .iter()
            .map(|(name, value)| (*name, value.as_ref()))
    }

    /// The symbols Free Pascal predefines, for `target` names as in `-Px86_64 -Tlinux`. The mode's
    /// own symbols such as `FPC_OBJFPC` are added while parsing.
    pub fn free_pascal(version: u32, operating_system: &str, processor: &str) -> Self {
        let mut defines = Self::default();
        let (major, minor, patch) = (version / 10_000, version / 100 % 100, version % 100);
        for name in [
            "FPC",
            "FPC_HAS_OPERATOR_ENUMERATOR",
            "FPC_HAS_CONSTREF",
            "FPC_STATICRIPFIXED",
            "FPC_VARIANTCOPY_FIXED",
            "FPC_DYNARRAYCOPY_FIXED",
            "FPC_HAS_MEMBAR",
            "FPC_SETBASE_USED",
            "FPC_ALIGNED_THREADVARTABLES",
            "FPC_HAS_FEATURE_SUPPORT",
            "FPC_HAS_INTERNAL_ABS_LONG",
            "FPC_HAS_INTERNAL_ABS_INT64",
            "FPC_HAS_UNICODESTRING",
            "FPC_RTTI_PACKSET1",
            "FPC_HAS_CPSTRING",
            "FPC_HAS_CEXTENDED",
            "FPC_HAS_RESSTRINITS",
            "FPC_HAS_INTERNAL_ROX",
            "FPC_HAS_ANSICHAR_CHAR",
            "FPC_HAS_INTERNAL_SAR",
            "FPC_HAS_INTERNAL_BSF",
            "FPC_HAS_INTERNAL_BSR",
            "FPC_HAS_TYPE_SINGLE",
            "FPC_HAS_TYPE_DOUBLE",
            "FPC_HAS_INDIRECT_ENTRY_INFORMATION",
            "INTERNAL_BACKTRACE",
            "STR_CONCAT_PROCS",
        ] {
            defines.define(name);
        }
        defines.define(&format!("VER{major}"));
        defines.define(&format!("VER{major}_{minor}"));
        defines.define(&format!("VER{major}_{minor}_{patch}"));
        for (name, value) in [
            ("FPC_VERSION", major),
            ("FPC_RELEASE", minor),
            ("FPC_PATCH", patch),
            ("FPC_FULLVERSION", version),
        ] {
            defines.define_value(name, value.to_string());
        }
        for feature in [
            "HEAP",
            "INITFINAL",
            "RTTI",
            "CLASSES",
            "EXCEPTIONS",
            "EXITCODE",
            "ANSISTRINGS",
            "WIDESTRINGS",
            "TEXTIO",
            "CONSOLEIO",
            "FILEIO",
            "RANDOM",
            "VARIANTS",
            "OBJECTS",
            "DYNARRAYS",
            "THREADING",
            "COMMANDARGS",
            "PROCESSES",
            "STACKCHECK",
            "DYNLIBS",
            "SOFTFPU",
            "OBJECTIVEC1",
            "RESOURCES",
            "UNICODESTRINGS",
        ] {
            defines.define(&format!("FPC_HAS_FEATURE_{feature}"));
        }

        let system = operating_system.to_ascii_uppercase();
        defines.define(&system);
        match system.as_str() {
            "WIN32" | "WIN64" | "WINCE" => {
                defines.define("WINDOWS");
                defines.define("MSWINDOWS");
            }
            "LINUX" | "ANDROID" | "FREEBSD" | "OPENBSD" | "NETBSD" | "DRAGONFLY" | "SOLARIS"
            | "AIX" | "HAIKU" | "BEOS" => {
                defines.define("UNIX");
                defines.define("HASUNIX");
                if system.ends_with("BSD") || system == "DRAGONFLY" {
                    defines.define("BSD");
                }
            }
            "DARWIN" | "MACOS" | "IOS" | "IPHONESIM" => {
                for name in ["DARWIN", "UNIX", "HASUNIX", "BSD"] {
                    defines.define(name);
                }
            }
            _ => {}
        }
        if system != "WINCE" {
            defines.define("CONSOLE");
        }

        let processor = processor.to_ascii_lowercase();
        let (names, is_64_bit, is_big_endian): (&[&str], bool, bool) = match processor.as_str() {
            "x86_64" => (
                &[
                    "CPUX86_64",
                    "CPUAMD64",
                    "CPUX64",
                    "FPUSSE64",
                    "FPC_HAS_RIP_RELATIVE",
                    "CPUX86_HAS_BTX",
                    "CPUX86_HAS_CMOV",
                    "CPUX86_HAS_SSEUNIT",
                    "CPUX86_HAS_SSE2",
                    "CPUX86_HAS_BSWAP",
                    "REGCALL",
                ],
                true,
                false,
            ),
            "i386" => (
                &[
                    "CPUI386", "CPUX86", "CPU86", "CPU386", "CPU387", "FPUX87", "REGCALL",
                ],
                false,
                false,
            ),
            "aarch64" => (&["CPUAARCH64"], true, false),
            "arm" => (&["CPUARM", "CPUARMEL"], false, false),
            "powerpc64" => (&["CPUPOWERPC64", "CPUPOWERPC"], true, true),
            "powerpc" => (&["CPUPOWERPC32", "CPUPOWERPC"], false, true),
            "riscv64" => (&["CPURISCV64", "CPURISCV"], true, false),
            "wasm32" => (&["CPUWASM32", "CPUWASM"], false, false),
            _ => (&[], true, false),
        };
        for name in names {
            defines.define(name);
        }
        if is_64_bit {
            defines.define("CPU64");
            defines.define("CPUINT64");
        } else {
            defines.define("CPU32");
        }
        if is_big_endian {
            defines.define("ENDIAN_BIG");
            defines.define("FPC_BIG_ENDIAN");
        } else {
            defines.define("ENDIAN_LITTLE");
            defines.define("FPC_LITTLE_ENDIAN");
        }
        if matches!(processor.as_str(), "x86_64" | "i386") && system != "WIN64" {
            defines.define("FPC_HAS_TYPE_EXTENDED");
        }
        defines
    }

    /// The symbols Delphi predefines. `platform` is the name used in .dproj files: `Win32`,
    /// `Win64`, `OSX64`, `Android`, `Linux64`, ...
    pub fn delphi(compiler_version: u32, platform: &str) -> Self {
        let mut defines = Self::default();
        defines.define("CONDITIONALEXPRESSIONS");
        defines.define(&format!("VER{compiler_version}"));
        if compiler_version >= 200 {
            defines.define("UNICODE");
        }
        let platform = platform.to_ascii_lowercase();
        let is_64_bit = platform.contains("64");
        if platform.starts_with("win") {
            defines.define("MSWINDOWS");
            defines.define(if is_64_bit { "WIN64" } else { "WIN32" });
        } else {
            defines.define("POSIX");
            let names: &[&str] = if platform.starts_with("osx") {
                &["MACOS"]
            } else if platform.starts_with("ios") {
                &["MACOS", "IOS"]
            } else if platform.starts_with("android") {
                &["ANDROID"]
            } else {
                &["LINUX"]
            };
            for name in names {
                defines.define(name);
            }
        }
        let is_arm = platform.contains("arm")
            || platform.starts_with("android")
            || (platform.starts_with("ios") && !platform.contains("simulator"));
        defines.define(match (is_arm, is_64_bit) {
            (true, true) => "CPUARM64",
            (true, false) => "CPUARM32",
            (false, true) => "CPUX64",
            (false, false) => "CPUX86",
        });
        defines.define(if is_arm { "CPUARM" } else { "ASSEMBLER" });
        if !is_arm && !is_64_bit {
            defines.define("CPU386");
        }
        defines.define(if is_64_bit { "CPU64BITS" } else { "CPU32BITS" });
        defines
    }
}

/// Everything outside of the source text that influences parsing.
#[derive(Clone, Debug)]
pub struct ParseOptions {
    pub mode: CompilerMode,
    /// The switches in effect at the start of the unit: the defaults of the mode (see
    /// [`Dialect::switches`]) and what the command line changes.
    pub switches: ModeSwitches,
    pub defines: Arc<Defines>,
    pub depth: ParseDepth,
    pub dialect: Dialect,
    /// Letter switches set by the project or the command line, applied after the defaults.
    /// Each entry is `(letter, enabled)`, later entries win.
    pub letter_switches: Vec<(char, bool)>,
}

impl ParseOptions {
    pub fn new(dialect: Dialect, mode: CompilerMode, defines: Arc<Defines>) -> Self {
        Self {
            mode,
            switches: dialect.switches(mode),
            defines,
            depth: ParseDepth::Full,
            dialect,
            letter_switches: Vec::new(),
        }
    }
}

/// Access to the other files a unit refers to.
pub trait IncludeResolver {
    /// `name` is the file name as written in the directive, with `*` replaced and without quotes.
    /// The preprocessor asks again with the default extensions when it has none.
    fn resolve_include(&self, including_file: &Path, name: &str) -> Option<(PathBuf, Arc<str>)>;

    /// The file of a `{$R ...}` directive.
    fn resolve_resource(&self, _including_file: &Path, _name: &str) -> Option<PathBuf> {
        None
    }

    /// Whether `{$IF DECLARED(name)}` finds the lowercase, possibly dotted name in the used units.
    /// Declarations of the unit itself are looked up by the preprocessor.
    fn is_declared(&self, _name: &str) -> bool {
        false
    }

    /// The size of a type of the used units, for `{$IF SIZEOF(TFoo) = 8}`.
    fn size_of(&self, _type_name: &str) -> Option<i64> {
        None
    }

    /// The source text of a constant of the used units, for `{$IF LCL_FullVersion >= 2000000}`.
    fn constant_value(&self, _name: &str) -> Option<Arc<str>> {
        None
    }
}

/// Resolves nothing. For units without include files and for tests.
pub struct NoIncludes;

impl IncludeResolver for NoIncludes {
    fn resolve_include(&self, _: &Path, _: &str) -> Option<(PathBuf, Arc<str>)> {
        None
    }
}

/// The result of preprocessing, consumed by the parser.
pub struct TokenStream {
    pub files: Vec<SourceFile>,
    pub tokens: Vec<Token>,
    pub comments: Vec<Comment>,
    pub directives: Vec<Directive>,
    pub inactive_ranges: Vec<FileRange>,
    pub errors: Vec<SyntaxError>,
    /// Starts with an entry for the first token.
    pub switch_changes: Vec<SwitchChange>,
    /// A skipped branch reaches to the end of the file, whose end is missing from the tokens then.
    pub is_truncated: bool,
}

pub fn preprocess(
    path: &Path,
    text: Arc<str>,
    options: &ParseOptions,
    includes: &dyn IncludeResolver,
) -> TokenStream {
    const MAX_ATTEMPTS: usize = 4;
    // While `{$ENDIF}` has not been typed yet, the branch must not hide everything behind it. That
    // there is no `{$ENDIF}` only shows at the end of the file, so start again without the
    // directives concerned.
    let mut ignored_conditionals = Vec::new();
    for _ in 1..MAX_ATTEMPTS {
        let mut preprocessor =
            Preprocessor::new(path, text.clone(), options, includes, ignored_conditionals);
        preprocessor.run();
        let count = preprocessor.ignored_conditionals.len();
        ignored_conditionals = preprocessor.unfinished_conditionals();
        if ignored_conditionals.len() == count {
            return preprocessor.finish();
        }
    }
    let mut preprocessor = Preprocessor::new(path, text, options, includes, ignored_conditionals);
    preprocessor.run();
    preprocessor.finish()
}

struct Frame {
    text: Arc<str>,
    position: usize,
    file: FileIndex,
    /// The use of the macro whose text this frame contains.
    macro_site: Option<FileRange>,
    failed_searches: FailedSearches,
}

struct Conditional {
    /// Range of the opening directive.
    range: FileRange,
    /// The branch around the whole conditional is active.
    is_parent_active: bool,
    is_active: bool,
    /// One of the branches has already been active, so the remaining ones are not.
    was_active: bool,
    has_else: bool,
}

/// Mode dependent features that only decide which words are reserved.
#[derive(Clone, Copy, PartialEq, Eq)]
struct KeywordFeatures {
    exceptions: bool,
    properties: bool,
    initialization: bool,
}

impl KeywordFeatures {
    fn for_mode(mode: CompilerMode) -> Self {
        let is_delphi_like = matches!(
            mode,
            CompilerMode::ObjFpc | CompilerMode::Delphi | CompilerMode::DelphiUnicode
        );
        Self {
            exceptions: is_delphi_like,
            properties: is_delphi_like || mode == CompilerMode::Fpc,
            initialization: is_delphi_like || mode == CompilerMode::Fpc,
        }
    }
}

/// Where the current token is, as far as needed to tell `^M` the character from `^M` the type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Types,
    Constants,
    Declarations,
    Statements,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// The parser needs nothing behind this point.
    Stop,
    /// Behind the final `end.` only comments and directives count.
    IgnoreTokens,
}

struct PushedSwitches {
    switches: ModeSwitches,
    letter_switches: u32,
}

/// The mode switches which `{$PUSH}` and `{$POP}` save.
const LOCAL_SWITCHES: ModeSwitches = ModeSwitches::ANSI_STRINGS
    .union(ModeSwitches::POINTER_MATH)
    .union(ModeSwitches::SCOPED_ENUMS);

const MAX_INCLUDE_DEPTH: usize = 32;
const MAX_MACRO_DEPTH: usize = 16;
/// Limits for files that include themselves several times, and macros that do the same.
const MAX_INCLUDED_FILES: usize = 20_000;
/// Limits the length of all include files and expanded macros together.
const MAX_INCLUDED_BYTES: usize = 64 << 20;
const MAX_MACRO_EXPANSIONS: usize = 200_000;
/// Limits how many tokens are looked at for `{$IF DECLARED(...)}` and `{$IF SIZEOF(...)}`.
const MAX_SEARCHED_TOKENS: usize = 500_000_000;

struct Preprocessor<'a> {
    options: &'a ParseOptions,
    includes: &'a dyn IncludeResolver,
    names: NameCache,
    frames: Vec<Frame>,
    files: Vec<SourceFile>,
    tokens: Vec<Token>,
    comments: Vec<Comment>,
    directives: Vec<Directive>,
    inactive_ranges: Vec<FileRange>,
    errors: Vec<SyntaxError>,
    switch_changes: Vec<SwitchChange>,
    is_truncated: bool,
    /// Changes compared to the options' defines. `None` for `{$UNDEF}`.
    symbols: FxHashMap<Name, Option<Symbol>>,
    has_macros: bool,
    conditionals: Vec<Conditional>,
    /// Opening directives without an `{$ENDIF}`, found by an earlier run.
    ignored_conditionals: Vec<FileRange>,
    mode: CompilerMode,
    switches: ModeSwitches,
    features: KeywordFeatures,
    /// The state of `{$A+}` to `{$Z+}`.
    letter_switches: u32,
    pushed_switches: Vec<PushedSwitches>,
    /// Bit set of keywords which are plain identifiers in the current mode.
    demoted_keywords: u128,
    context: LexContext,
    section: Section,
    /// A class or record was opened in a type section, whose `end` leads back to that section.
    type_section_structure: bool,
    open_digraphs: u32,
    open_parentheses: u32,
    in_assembler: bool,
    end: Option<End>,
    included_bytes: usize,
    macro_expansions: usize,
    searched_tokens: Cell<usize>,
    /// The macro that has just been left ends inside of a `//` comment.
    ends_with_line_comment: bool,
}

#[derive(Clone)]
struct Symbol {
    value: Option<Arc<str>>,
    /// Defined with `:=`, and therefore replaced in the source text.
    is_macro: bool,
}

impl<'a> Preprocessor<'a> {
    fn new(
        path: &Path,
        text: Arc<str>,
        options: &'a ParseOptions,
        includes: &'a dyn IncludeResolver,
        ignored_conditionals: Vec<FileRange>,
    ) -> Self {
        let estimated_tokens = match options.depth {
            ParseDepth::Interface => text.len() / 24,
            ParseDepth::Full => text.len() / 6,
        };
        let mut preprocessor = Self {
            options,
            includes,
            names: NameCache::default(),
            frames: vec![Frame {
                text: text.clone(),
                position: 0,
                file: FileIndex::ROOT,
                macro_site: None,
                failed_searches: FailedSearches::default(),
            }],
            files: vec![SourceFile {
                path: path.to_path_buf(),
                text,
                included_at: None,
            }],
            tokens: Vec::with_capacity(estimated_tokens),
            comments: Vec::new(),
            directives: Vec::new(),
            inactive_ranges: Vec::new(),
            errors: Vec::new(),
            switch_changes: Vec::new(),
            is_truncated: false,
            symbols: FxHashMap::default(),
            has_macros: options.defines.iter().any(|(_, value)| value.is_some()),
            conditionals: Vec::new(),
            ignored_conditionals,
            mode: options.mode,
            switches: options.switches,
            features: KeywordFeatures::for_mode(options.mode),
            letter_switches: 0,
            pushed_switches: Vec::new(),
            demoted_keywords: 0,
            context: LexContext::default(),
            section: Section::Declarations,
            type_section_structure: false,
            open_digraphs: 0,
            open_parentheses: 0,
            in_assembler: false,
            end: None,
            included_bytes: 0,
            macro_expansions: 0,
            searched_tokens: Cell::new(0),
            ends_with_line_comment: false,
        };
        preprocessor.start();
        preprocessor
    }

    fn start(&mut self) {
        let defaults: &[char] = if self.options.dialect.is_delphi() {
            &['A', 'C', 'D', 'G', 'H', 'I', 'L', 'O', 'P', 'V', 'X', 'Y']
        } else {
            &['I', 'J', 'X']
        };
        for letter in defaults {
            self.set_letter_switch(*letter, true);
        }
        let has_long_strings = self.switches.contains(ModeSwitches::ANSI_STRINGS);
        self.set_letter_switch('H', has_long_strings);
        for &(letter, enabled) in &self.options.letter_switches {
            self.apply_letter_switch(letter.to_ascii_uppercase(), enabled);
        }
        self.define_mode_symbols(None);
        self.switches_changed();
    }

    fn run(&mut self) {
        while self.end != Some(End::Stop) {
            let Some(frame) = self.frames.last() else {
                break;
            };
            let text = frame.text.clone();
            let file = frame.file;
            let macro_site = frame.macro_site;
            let mut scanner = Scanner::new(&text, frame.position);
            scanner.failed_searches = frame.failed_searches;
            let depth = self.frames.len();
            let is_finished = self.scan(&mut scanner, file, macro_site);
            // An include file or macro pushed a frame on top of the one being scanned.
            if let Some(frame) = self.frames.get_mut(depth - 1) {
                frame.position = scanner.position;
                frame.failed_searches = scanner.failed_searches;
            }
            if is_finished {
                self.frames.truncate(depth - 1);
                if std::mem::take(&mut self.ends_with_line_comment) {
                    self.skip_rest_of_line();
                }
            }
        }
    }

    /// The text of a macro replaces its name in the source, so that a `//` at the end of the macro
    /// turns the rest of the line into a comment: `{$DEFINE DebugLn := //}`.
    fn skip_rest_of_line(&mut self) {
        let Some(frame) = self.frames.last_mut() else {
            return;
        };
        if frame.macro_site.is_some() {
            frame.position = frame.text.len();
            self.ends_with_line_comment = true;
            return;
        }
        let start = frame.position;
        let rest = frame.text.get(start..).unwrap_or_default();
        let length = rest.find(['\r', '\n']).unwrap_or(rest.len());
        frame.position = start + length;
        let range = file_range(frame.file, start, start + length);
        self.comments.push(Comment {
            kind: CommentKind::Line,
            range,
            next_token: self.next_token_index(),
        });
    }

    /// Scans the current frame until its end (returning true), or until another one is entered.
    fn scan(
        &mut self,
        scanner: &mut Scanner,
        file: FileIndex,
        macro_site: Option<FileRange>,
    ) -> bool {
        let depth = self.frames.len();
        loop {
            if !self.is_active() && !self.skip_inactive(scanner, file) {
                return true;
            }
            let item = if self.in_assembler {
                scanner.next_assembler(self.context)
            } else {
                scanner.next(&mut self.names, self.context)
            };
            if let Some(error) = scanner.error.take() {
                self.report_lex_error(scanner, error, file, macro_site);
            }
            match item {
                LexItem::Token(token) => {
                    let range = macro_site.unwrap_or(FileRange {
                        file,
                        start: token.start as u32,
                        end: token.end as u32,
                    });
                    if token.kind == TokenKind::Identifier
                        && self.has_macros
                        && self.enter_macro(token.name, range)
                    {
                        return false;
                    }
                    self.push_token(token.kind, token.name, range, macro_site.is_some());
                    if self.end == Some(End::Stop) {
                        return false;
                    }
                }
                LexItem::Comment { kind, start, end } => {
                    if macro_site.is_none() {
                        self.comments.push(Comment {
                            kind,
                            range: file_range(file, start, end),
                            next_token: self.next_token_index(),
                        });
                    } else if kind == CommentKind::Line {
                        self.ends_with_line_comment = true;
                    }
                }
                LexItem::Directive { kind, start, end } => {
                    let directive = ParsedDirective::new(scanner, kind, file, start, end);
                    self.directive(&directive, macro_site);
                    if self.frames.len() != depth {
                        return false;
                    }
                }
                LexItem::EndOfFile => return true,
            }
        }
    }

    fn is_active(&self) -> bool {
        self.conditionals
            .last()
            .is_none_or(|conditional| conditional.is_active)
    }

    fn next_token_index(&self) -> TokenIndex {
        TokenIndex(self.tokens.len() as u32)
    }

    /// `end.Foo` and `end.;` are blocks in the middle of a unit, where someone is typing.
    fn is_continued_behind(&self, range: FileRange) -> bool {
        let rest = self
            .files
            .get(range.file.0 as usize)
            .and_then(|file| file.text.get(range.end as usize..))
            .unwrap_or_default();
        rest.starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
            || rest.trim_start_matches([' ', '\t']).starts_with(';')
    }

    fn push_token(&mut self, kind: TokenKind, name: Name, range: FileRange, from_macro: bool) {
        if self.end.is_some() {
            return;
        }
        if kind == TokenKind::String
            && !from_macro
            && let Some(last) = self.tokens.last_mut()
            && last.kind == TokenKind::String
            && last.from_macro
            && last.file == range.file
            && last.end == range.start
        {
            // `{$I %DATE%}#0` is one string.
            last.end = range.end;
            return;
        }
        let previous = self.tokens.last().map(|token| token.kind);
        let mut kind = kind;
        if let TokenKind::Keyword(keyword) = kind
            && self.demoted_keywords & (1 << keyword as u32) != 0
        {
            kind = TokenKind::Identifier;
        }
        self.tokens.push(Token {
            kind,
            file: range.file,
            start: range.start,
            end: range.end,
            name,
            from_macro,
        });
        let control_character = match kind {
            TokenKind::Keyword(keyword) => self.keyword_pushed(keyword, previous),
            TokenKind::LeftParen => {
                self.open_parentheses = self.open_parentheses.saturating_add(1);
                true
            }
            TokenKind::RightParen => {
                self.open_parentheses = self.open_parentheses.saturating_sub(1);
                false
            }
            TokenKind::Dot => {
                if previous == Some(TokenKind::Keyword(Keyword::End))
                    && (from_macro || !self.is_continued_behind(range))
                {
                    self.end = Some(End::IgnoreTokens);
                }
                false
            }
            TokenKind::LeftBracket | TokenKind::RightBracket => {
                if !from_macro && range.end - range.start == 2 {
                    self.open_digraphs = if kind == TokenKind::LeftBracket {
                        self.open_digraphs.saturating_add(1)
                    } else {
                        self.open_digraphs.saturating_sub(1)
                    };
                    self.context.digraph_open = self.open_digraphs > 0;
                }
                kind == TokenKind::LeftBracket
            }
            TokenKind::Equal => self.section != Section::Types,
            TokenKind::Semicolon | TokenKind::At => true,
            TokenKind::Identifier
            | TokenKind::Integer
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::Caret
            | TokenKind::Colon
            | TokenKind::Ellipsis
            | TokenKind::AsmText
            | TokenKind::Unknown
            | TokenKind::EndOfFile => false,
            _ => true,
        };
        self.context.control_character = control_character;
    }

    /// Updates the state that depends on keywords. Returns whether `^M` may follow.
    fn keyword_pushed(&mut self, keyword: Keyword, previous: Option<TokenKind>) -> bool {
        if matches!(
            keyword,
            Keyword::Begin | Keyword::End | Keyword::Type | Keyword::Implementation
        ) {
            self.open_parentheses = 0;
        }
        match keyword {
            // `const` and `var` in parentheses are parameters.
            Keyword::Const | Keyword::Var if self.open_parentheses > 0 => {}
            Keyword::Type => self.section = Section::Types,
            Keyword::Const | Keyword::ResourceString => self.section = Section::Constants,
            Keyword::Var | Keyword::ThreadVar => self.section = Section::Declarations,
            Keyword::Procedure | Keyword::Function => {
                let is_type = matches!(
                    previous,
                    Some(
                        TokenKind::Equal
                            | TokenKind::Colon
                            | TokenKind::Keyword(Keyword::To | Keyword::Of)
                    )
                );
                if !is_type {
                    self.section = Section::Declarations;
                }
            }
            Keyword::Begin | Keyword::Initialization | Keyword::Finalization => {
                self.section = Section::Statements;
                self.type_section_structure = false;
            }
            Keyword::Implementation => {
                self.section = Section::Declarations;
                self.type_section_structure = false;
                // An include file or a unit without its first line has no interface of its own.
                let is_unit = self
                    .tokens
                    .first()
                    .is_some_and(|token| token.kind == TokenKind::Keyword(Keyword::Unit));
                if is_unit && self.options.depth == ParseDepth::Interface {
                    self.end = Some(End::Stop);
                }
            }
            Keyword::Class
            | Keyword::Record
            | Keyword::Object
            | Keyword::Interface
            | Keyword::DispInterface => {
                if self.section == Section::Types {
                    self.type_section_structure = true;
                }
            }
            Keyword::End => {
                self.in_assembler = false;
                if self.type_section_structure {
                    self.section = Section::Types;
                }
            }
            Keyword::Asm => self.in_assembler = previous != Some(TokenKind::Dot),
            _ => {}
        }
        match keyword {
            Keyword::Nil
            | Keyword::String
            | Keyword::End
            | Keyword::Type
            | Keyword::Begin
            | Keyword::Do
            | Keyword::Then
            | Keyword::Else
            | Keyword::Inherited => false,
            Keyword::Of => self.section == Section::Statements,
            _ => true,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Directives
    // -----------------------------------------------------------------------------------------

    /// Moves to the next active text. Returns false at the end of the frame.
    fn skip_inactive(&mut self, scanner: &mut Scanner, file: FileIndex) -> bool {
        let mut start = scanner.position;
        let level = self.conditionals.len();
        loop {
            match scanner.skip_to_directive(self.context) {
                LexItem::Directive {
                    kind,
                    start: directive_start,
                    end,
                } => {
                    let directive = ParsedDirective::new(scanner, kind, file, directive_start, end);
                    let ends_branch = self.conditionals.len() == level
                        && ConditionalKind::from_name(&directive.name)
                            .is_some_and(|kind| !kind.opens());
                    if ends_branch {
                        self.push_inactive_range(file, start, directive_start);
                        start = end;
                    }
                    self.directive(&directive, None);
                    if self.is_active() {
                        return true;
                    }
                }
                _ => {
                    scanner.error = None;
                    self.push_inactive_range(file, start, scanner.position);
                    return false;
                }
            }
            scanner.error = None;
        }
    }

    fn push_inactive_range(&mut self, file: FileIndex, start: usize, end: usize) {
        // The text of a macro has no place in a file.
        let is_in_macro = self
            .frames
            .last()
            .is_some_and(|frame| frame.macro_site.is_some());
        if start < end && !is_in_macro {
            self.inactive_ranges.push(file_range(file, start, end));
        }
    }

    fn directive(&mut self, directive: &ParsedDirective, macro_site: Option<FileRange>) {
        let is_active = self.is_active();
        let conditional = ConditionalKind::from_name(&directive.name);
        let is_reported_active = match conditional {
            Some(kind) if !kind.opens() => self
                .conditionals
                .last()
                .is_none_or(|conditional| conditional.is_parent_active),
            _ => is_active,
        };
        let record_index = macro_site.is_none().then(|| {
            self.directives.push(Directive {
                range: directive.range,
                name: self.names.name(&directive.name),
                argument: directive.argument_range,
                active: is_reported_active,
                included_file: None,
                resolved_path: None,
            });
            self.directives.len() - 1
        });
        if let Some(kind) = conditional {
            self.conditional(kind, directive);
        } else if is_active {
            self.active_directive(directive, record_index, macro_site);
        }
    }

    fn conditional(&mut self, kind: ConditionalKind, directive: &ParsedDirective) {
        let is_parent_active = self.is_active();
        match kind {
            ConditionalKind::If
            | ConditionalKind::IfDef
            | ConditionalKind::IfNotDef
            | ConditionalKind::IfOption => {
                if self.ignored_conditionals.contains(&directive.range) {
                    return;
                }
                let is_active = is_parent_active && self.condition(kind, directive);
                self.conditionals.push(Conditional {
                    range: directive.range,
                    is_parent_active,
                    is_active,
                    was_active: is_active,
                    has_else: false,
                });
            }
            ConditionalKind::ElseIf => {
                let needs_evaluation = self.conditionals.last().is_some_and(|conditional| {
                    conditional.is_parent_active && !conditional.was_active && !conditional.has_else
                });
                let condition = needs_evaluation && self.condition(kind, directive);
                match self.conditionals.last_mut() {
                    Some(conditional) if !conditional.has_else => {
                        conditional.is_active = condition;
                        conditional.was_active |= condition;
                    }
                    _ => self.report_unexpected_conditional(directive),
                }
            }
            ConditionalKind::Else => match self.conditionals.last_mut() {
                Some(conditional) if !conditional.has_else => {
                    conditional.is_active = conditional.is_parent_active && !conditional.was_active;
                    conditional.was_active = true;
                    conditional.has_else = true;
                }
                _ => self.report_unexpected_conditional(directive),
            },
            ConditionalKind::EndIf => {
                if self.conditionals.pop().is_none() {
                    self.report_unexpected_conditional(directive);
                }
            }
        }
    }

    fn report_unexpected_conditional(&mut self, directive: &ParsedDirective) {
        // Text behind the end of the unit is not part of the program, and an `{$ELSE}` may belong to
        // a conditional whose missing end is reported instead.
        if self.end.is_none() && self.ignored_conditionals.is_empty() {
            self.report(
                SyntaxErrorKind::Directive,
                directive.range,
                format!("${} without $IF(N)DEF", directive.name.to_ascii_uppercase()),
            );
        }
    }

    fn condition(&mut self, kind: ConditionalKind, directive: &ParsedDirective) -> bool {
        let argument = directive.argument.as_str();
        match kind {
            ConditionalKind::IfDef | ConditionalKind::IfNotDef => {
                let Some(symbol) = first_word(argument) else {
                    self.report_invalid_expression(directive);
                    return false;
                };
                let name = self.names.name(symbol);
                let is_defined = self.is_symbol_defined(name);
                is_defined == (kind == ConditionalKind::IfDef)
            }
            ConditionalKind::IfOption => {
                let mut characters = argument.chars();
                let letter = characters.next();
                let state = characters.as_str().trim_start().to_ascii_lowercase();
                let expected = if state.starts_with('+') || state.starts_with("on") {
                    true
                } else if state.starts_with('-') || state.starts_with("off") {
                    false
                } else {
                    self.report_invalid_expression(directive);
                    return false;
                };
                letter.is_some_and(|letter| self.is_switch_enabled(letter) == expected)
            }
            _ => match evaluate(argument, self) {
                Ok(value) => value.truth().unwrap_or(false),
                Err(_) => {
                    self.report_invalid_expression(directive);
                    false
                }
            },
        }
    }

    fn report_invalid_expression(&mut self, directive: &ParsedDirective) {
        self.report(
            SyntaxErrorKind::Directive,
            directive.range,
            "Syntax error while parsing a conditional compiling expression".into(),
        );
    }

    fn active_directive(
        &mut self,
        directive: &ParsedDirective,
        record_index: Option<usize>,
        macro_site: Option<FileRange>,
    ) {
        let argument = directive.argument.as_str();
        let is_letter_switch = directive.name.len() == 1
            && !directive.has_blank
            && (argument.starts_with(['+', '-'])
                || argument.starts_with(|character: char| character.is_ascii_digit())
                || argument.contains(','));
        if is_letter_switch {
            self.letter_switch_list(&directive.name, argument);
            return;
        }
        match directive.name.as_str() {
            "define" | "definec" => {
                let Some(symbol) = first_word(argument) else {
                    self.report(
                        SyntaxErrorKind::Directive,
                        directive.range,
                        "A macro/compiler variable name cannot be empty".into(),
                    );
                    return;
                };
                let rest = argument
                    .get(symbol.len()..)
                    .unwrap_or_default()
                    .trim_start();
                let value = if directive.name == "definec" {
                    (!rest.is_empty()).then_some(rest)
                } else {
                    rest.strip_prefix(":=").map(str::trim)
                };
                let value = value.filter(|_| {
                    directive.name == "definec" || self.switches.contains(ModeSwitches::MACROS)
                });
                let name = self.names.name(symbol);
                self.set_symbol(name, value.map(Arc::from), value.is_some());
            }
            "undef" | "undefc" => {
                if let Some(symbol) = first_word(argument) {
                    let name = self.names.name(symbol);
                    self.symbols.insert(name, None);
                }
            }
            "setc" => {
                if let Some(symbol) = first_word(argument) {
                    let rest = argument
                        .get(symbol.len()..)
                        .unwrap_or_default()
                        .trim_start();
                    let expression = rest.trim_start_matches(':').trim_start_matches('=');
                    let value = match evaluate(expression, self) {
                        Ok(value) => match value.truth() {
                            Some(true) => "TRUE".to_string(),
                            Some(false) => "FALSE".to_string(),
                            None => String::new(),
                        },
                        Err(_) => {
                            self.report_invalid_expression(directive);
                            return;
                        }
                    };
                    let name = self.names.name(symbol);
                    self.set_symbol(name, Some(value.into()), false);
                }
            }
            "i" | "include" => self.include(directive, record_index, macro_site),
            "r" | "resource" => self.resource(directive, record_index),
            "mode" => {
                if let Some(name) = first_word(argument)
                    && !self.options.dialect.is_delphi()
                {
                    match mode_from_name(name, self.options.dialect.default_mode()) {
                        Some(mode) => self.set_mode(mode),
                        None => self.report(
                            SyntaxErrorKind::Directive,
                            directive.argument_range,
                            format!("Illegal compiler switch \"{name}\""),
                        ),
                    }
                }
            }
            "modeswitch" => {
                if let Some(name) = first_word(argument)
                    && !self.options.dialect.is_delphi()
                {
                    let rest = argument.get(name.len()..).unwrap_or_default();
                    let enabled = switch_state(rest).unwrap_or(true);
                    self.set_mode_switch(name, enabled, directive);
                }
            }
            "push" => self.pushed_switches.push(PushedSwitches {
                switches: self.switches,
                letter_switches: self.letter_switches,
            }),
            "pop" => match self.pushed_switches.pop() {
                Some(pushed) => {
                    self.switches.remove(LOCAL_SWITCHES);
                    self.switches.insert(pushed.switches & LOCAL_SWITCHES);
                    self.letter_switches = pushed.letter_switches;
                    self.switches_changed();
                }
                None => self.report(
                    SyntaxErrorKind::Directive,
                    directive.range,
                    "A POP without a preceding PUSH".into(),
                ),
            },
            name => {
                let Some(enabled) = switch_state(argument) else {
                    return;
                };
                match name {
                    "macro" => self.set_switch(ModeSwitches::MACROS, enabled),
                    "scopedenums" => self.set_switch(ModeSwitches::SCOPED_ENUMS, enabled),
                    "pointermath" => self.set_switch(ModeSwitches::POINTER_MATH, enabled),
                    "align" => self.set_letter_switch('A', enabled),
                    "booleval" => self.set_letter_switch('B', enabled),
                    "assertions" => self.set_letter_switch('C', enabled),
                    "debuginfo" => self.set_letter_switch('D', enabled),
                    "importeddata" => self.set_letter_switch('G', enabled),
                    "longstrings" => self.apply_letter_switch('H', enabled),
                    "iochecks" => self.set_letter_switch('I', enabled),
                    "writeableconst" => self.set_letter_switch('J', enabled),
                    "localsymbols" => self.set_letter_switch('L', enabled),
                    "typeinfo" => self.set_letter_switch('M', enabled),
                    "optimization" => self.set_letter_switch('O', enabled),
                    "openstrings" => self.set_letter_switch('P', enabled),
                    "overflowchecks" => self.set_letter_switch('Q', enabled),
                    "rangechecks" => self.set_letter_switch('R', enabled),
                    "stackchecking" => self.set_letter_switch('S', enabled),
                    "typedaddress" => self.set_letter_switch('T', enabled),
                    "safedivide" => self.set_letter_switch('U', enabled),
                    "varstringchecks" => self.set_letter_switch('V', enabled),
                    "stackframes" => self.set_letter_switch('W', enabled),
                    "extendedsyntax" => self.set_letter_switch('X', enabled),
                    "referenceinfo" | "definitioninfo" => self.set_letter_switch('Y', enabled),
                    _ => {}
                }
            }
        }
    }

    /// `{$I-,R+,H+}`
    fn letter_switch_list(&mut self, first: &str, argument: &str) {
        let mut letter = first.chars().next();
        let mut rest = argument;
        while let Some(current) = letter.take() {
            let current = current.to_ascii_uppercase();
            if rest.starts_with(|character: char| character.is_ascii_digit()) {
                // `{$A8}` sets the alignment; the number itself is not a switch.
                let digits = rest
                    .find(|character: char| !character.is_ascii_digit())
                    .unwrap_or(rest.len());
                rest = rest.get(digits..).unwrap_or_default().trim_start();
            } else {
                let enabled = rest.starts_with('+');
                if !enabled && !rest.starts_with('-') {
                    break;
                }
                self.apply_letter_switch(current, enabled);
                rest = rest.get(1..).unwrap_or_default().trim_start();
            }
            if let Some(following) = rest.strip_prefix(',') {
                let following = following.trim_start().trim_start_matches('$');
                let mut characters = following.chars();
                letter = characters
                    .next()
                    .filter(|letter| letter.is_ascii_alphabetic());
                rest = characters.as_str();
            }
        }
    }

    fn apply_letter_switch(&mut self, letter: char, enabled: bool) {
        self.set_letter_switch(letter, enabled);
        if letter == 'H' {
            self.set_switch(ModeSwitches::ANSI_STRINGS, enabled);
        }
    }

    fn set_letter_switch(&mut self, letter: char, enabled: bool) {
        if letter.is_ascii_uppercase() {
            let bit = 1 << (letter as u32 - 'A' as u32);
            if enabled {
                self.letter_switches |= bit;
            } else {
                self.letter_switches &= !bit;
            }
        }
    }

    fn set_switch(&mut self, switch: ModeSwitches, enabled: bool) {
        self.switches.set(switch, enabled);
        self.switches_changed();
    }

    fn set_mode(&mut self, mode: CompilerMode) {
        let previous = self.mode;
        self.mode = mode;
        // Macro support and scoped enumerations are not part of a mode.
        let kept = self.switches & (ModeSwitches::MACROS | ModeSwitches::SCOPED_ENUMS);
        self.switches = self.options.dialect.switches(mode) | kept;
        self.features = KeywordFeatures::for_mode(mode);
        let has_long_strings = self.switches.contains(ModeSwitches::ANSI_STRINGS);
        self.set_letter_switch('H', has_long_strings);
        self.define_mode_symbols(Some(previous));
        self.switches_changed();
    }

    fn set_mode_switch(&mut self, name: &str, enabled: bool, directive: &ParsedDirective) {
        if !set_mode_switch(&mut self.switches, name, enabled) {
            self.report(
                SyntaxErrorKind::Directive,
                directive.argument_range,
                format!("Illegal compiler switch \"{}\"", name.to_uppercase()),
            );
            return;
        }
        match name.to_ascii_lowercase().as_str() {
            "exceptions" => self.features.exceptions = enabled,
            "properties" => self.features.properties = enabled,
            "initfinal" => self.features.initialization = enabled,
            "ansistrings" | "unicodestrings" => {
                let has_long_strings = self.switches.contains(ModeSwitches::ANSI_STRINGS);
                self.set_letter_switch('H', has_long_strings);
                self.define_unicode_symbols();
            }
            _ => {}
        }
        self.switches_changed();
    }

    fn define_mode_symbols(&mut self, previous: Option<CompilerMode>) {
        if self.options.dialect.is_delphi() {
            return;
        }
        let symbol = |mode| match mode {
            CompilerMode::Fpc => None,
            CompilerMode::ObjFpc => Some("fpc_objfpc"),
            CompilerMode::Delphi | CompilerMode::DelphiUnicode => Some("fpc_delphi"),
            CompilerMode::TurboPascal => Some("fpc_tp"),
            CompilerMode::MacPascal => Some("fpc_macpas"),
            CompilerMode::Iso => Some("fpc_iso"),
            CompilerMode::ExtendedPascal => Some("fpc_extendedpascal"),
        };
        if let Some(symbol) = previous.and_then(symbol) {
            self.symbols.insert(Name::new(symbol), None);
        }
        if let Some(symbol) = symbol(self.mode) {
            self.set_symbol(Name::new(symbol), None, false);
        }
        self.define_unicode_symbols();
    }

    fn define_unicode_symbols(&mut self) {
        let is_unicode = self.switches.contains(ModeSwitches::UNICODE_STRINGS);
        for symbol in ["fpc_unicodestrings", "unicode"] {
            let name = Name::new(symbol);
            if is_unicode {
                self.set_symbol(name, None, false);
            } else if self.is_symbol_defined(name) {
                self.symbols.insert(name, None);
            }
        }
    }

    /// Has to be called after every change of the mode or the switches.
    fn switches_changed(&mut self) {
        let is_iso = matches!(self.mode, CompilerMode::Iso | CompilerMode::ExtendedPascal);
        self.context.nested_comments = self.switches.contains(ModeSwitches::NESTED_COMMENTS);
        self.context.iso_comments = self.mode == CompilerMode::Iso;
        self.context.mac_operators = self.mode == CompilerMode::MacPascal;

        self.demoted_keywords = 0;
        if !self.options.dialect.is_delphi() {
            if self.mode != CompilerMode::TurboPascal {
                self.demoted_keywords |= 1 << Keyword::Inline as u32;
            }
            let mut demote = |is_reserved: bool, keywords: &[Keyword]| {
                if !is_reserved {
                    for keyword in keywords {
                        self.demoted_keywords |= 1 << *keyword as u32;
                    }
                }
            };
            demote(
                self.switches.contains(ModeSwitches::CLASS),
                &[
                    Keyword::As,
                    Keyword::Is,
                    Keyword::Class,
                    Keyword::DispInterface,
                ],
            );
            demote(
                self.features.exceptions,
                &[
                    Keyword::Try,
                    Keyword::Raise,
                    Keyword::Except,
                    Keyword::Finally,
                ],
            );
            demote(self.features.properties, &[Keyword::Property]);
            demote(
                self.features.initialization,
                &[Keyword::Initialization, Keyword::Finalization],
            );
            demote(self.mode != CompilerMode::Iso, &[Keyword::Asm]);
            demote(
                !is_iso,
                &[
                    Keyword::Shl,
                    Keyword::Shr,
                    Keyword::Unit,
                    Keyword::Uses,
                    Keyword::Object,
                    Keyword::String,
                    Keyword::Exports,
                    Keyword::Library,
                    Keyword::Inherited,
                    Keyword::Interface,
                    Keyword::ThreadVar,
                    Keyword::Destructor,
                    Keyword::Constructor,
                    Keyword::Implementation,
                    Keyword::ResourceString,
                ],
            );
        }

        let change = SwitchChange {
            token: self.next_token_index(),
            mode: self.mode,
            switches: self.switches,
        };
        match self.switch_changes.last_mut() {
            Some(last) if last.token == change.token => *last = change,
            Some(last) if last.mode == change.mode && last.switches == change.switches => {}
            _ => self.switch_changes.push(change),
        }
    }

    fn include(
        &mut self,
        directive: &ParsedDirective,
        record_index: Option<usize>,
        macro_site: Option<FileRange>,
    ) {
        let name = file_argument(&directive.argument);
        if name.is_empty() || self.end.is_some() {
            return;
        }
        if let Some(variable) = name.strip_prefix('%') {
            let variable = variable.trim_end_matches('%').to_ascii_uppercase();
            let is_number = matches!(
                variable.as_str(),
                "DATEYEAR"
                    | "DATEMONTH"
                    | "DATEDAY"
                    | "TIMEHOUR"
                    | "TIMEMINUTE"
                    | "TIMESECOND"
                    | "LINENUM"
            );
            let kind = if is_number {
                TokenKind::Integer
            } else {
                TokenKind::String
            };
            self.push_token(
                kind,
                Name::EMPTY,
                macro_site.unwrap_or(directive.range),
                true,
            );
            return;
        }
        let open_files = self
            .frames
            .iter()
            .filter(|frame| frame.macro_site.is_none())
            .count();
        if open_files > MAX_INCLUDE_DEPTH
            || self.files.len() >= MAX_INCLUDED_FILES
            || self.included_bytes >= MAX_INCLUDED_BYTES
        {
            self.report(
                SyntaxErrorKind::Directive,
                directive.range,
                format!("Including include files exceeds a depth of {MAX_INCLUDE_DEPTH}."),
            );
            return;
        }
        let Some((path, text)) = self.find_include(directive.range.file, name) else {
            self.report(
                SyntaxErrorKind::MissingInclude,
                directive.argument_range,
                format!("Cannot open include file \"{name}\""),
            );
            return;
        };
        let file = FileIndex(self.files.len() as u16);
        self.included_bytes += text.len();
        if let Some(record) = record_index.and_then(|index| self.directives.get_mut(index)) {
            record.included_file = Some(file);
            record.resolved_path = Some(path.clone());
        }
        self.files.push(SourceFile {
            path,
            text: text.clone(),
            included_at: Some(directive.range),
        });
        self.frames.push(Frame {
            text,
            position: 0,
            file,
            macro_site: None,
            failed_searches: FailedSearches::default(),
        });
    }

    fn find_include(&self, from: FileIndex, name: &str) -> Option<(PathBuf, Arc<str>)> {
        let including_file = self.files.get(from.0 as usize)?.path.as_path();
        let name = self.replace_wildcard(including_file, name);
        if let Some(found) = self.includes.resolve_include(including_file, &name) {
            return Some(found);
        }
        let extension = file_extension(&name).to_ascii_lowercase();
        if !matches!(extension.as_str(), "inc" | "pp" | "pas") {
            for extension in ["inc", "pp", "pas"] {
                let name = format!("{name}.{extension}");
                if let Some(found) = self.includes.resolve_include(including_file, &name) {
                    return Some(found);
                }
            }
        }
        let name = name.strip_suffix('.')?;
        self.includes.resolve_include(including_file, name)
    }

    fn resource(&mut self, directive: &ParsedDirective, record_index: Option<usize>) {
        let name = file_argument(&directive.argument);
        let (Some(record_index), Some(file)) = (
            record_index,
            self.files.get(directive.range.file.0 as usize),
        ) else {
            return;
        };
        if name.is_empty() {
            return;
        }
        let name = self.replace_wildcard(&file.path, name);
        let path = self.includes.resolve_resource(&file.path, &name);
        if let Some(record) = self.directives.get_mut(record_index) {
            record.resolved_path = path;
        }
    }

    /// `{$R *.lfm}` names the resource with the base name of the current file.
    fn replace_wildcard(&self, file: &Path, name: &str) -> String {
        let directory_length = name.rfind(['/', '\\']).map_or(0, |separator| separator + 1);
        let (directory, file_name) = name.split_at(directory_length);
        match file_name.strip_prefix('*') {
            Some(rest) => {
                let stem = file.file_stem().unwrap_or_default().to_string_lossy();
                format!("{directory}{stem}{rest}")
            }
            None => name.to_string(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Symbols and macros
    // -----------------------------------------------------------------------------------------

    fn is_symbol_defined(&self, name: Name) -> bool {
        match self.symbols.get(&name) {
            Some(symbol) => symbol.is_some(),
            None => self.options.defines.is_defined(name),
        }
    }

    fn set_symbol(&mut self, name: Name, value: Option<Arc<str>>, is_macro: bool) {
        self.has_macros |= is_macro;
        self.symbols.insert(name, Some(Symbol { value, is_macro }));
    }

    fn enter_macro(&mut self, name: Name, site: FileRange) -> bool {
        if !self.switches.contains(ModeSwitches::MACROS) {
            return false;
        }
        let text = match self.symbols.get(&name) {
            Some(Some(Symbol {
                value: Some(value),
                is_macro: true,
            })) => value.clone(),
            Some(_) => return false,
            None => match self.options.defines.get(name) {
                Some(Some(value)) => value.clone(),
                _ => return false,
            },
        };
        let mut depth = 0;
        for frame in self.frames.iter().rev() {
            if frame.macro_site.is_none() {
                break;
            }
            let is_recursive = Arc::ptr_eq(&frame.text, &text);
            if is_recursive {
                return false;
            }
            depth += 1;
        }
        if depth >= MAX_MACRO_DEPTH
            || self.macro_expansions >= MAX_MACRO_EXPANSIONS
            || self.included_bytes >= MAX_INCLUDED_BYTES
        {
            return false;
        }
        self.macro_expansions += 1;
        self.included_bytes += text.len();
        self.frames.push(Frame {
            text,
            position: 0,
            file: site.file,
            macro_site: Some(site),
            failed_searches: FailedSearches::default(),
        });
        true
    }

    fn size_of_basic(&self, type_name: &str) -> Option<i64> {
        let pointer_size = if ["cpu64", "cpu64bits", "win64", "cpux64"]
            .iter()
            .any(|name| self.is_symbol_defined(Name::new(name)))
        {
            8
        } else if self.is_symbol_defined(Name::new("cpu16")) {
            2
        } else {
            4
        };
        Some(match type_name.rsplit('.').next()? {
            "byte" | "shortint" | "boolean" | "bytebool" | "ansichar" | "int8" | "uint8" => 1,
            "word" | "smallint" | "widechar" | "wordbool" | "int16" | "uint16" => 2,
            "char" => {
                if self.switches.contains(ModeSwitches::UNICODE_STRINGS) {
                    2
                } else {
                    1
                }
            }
            "integer" if !self.switches.contains(ModeSwitches::OBJPAS) => 2,
            "integer" | "longint" | "longword" | "cardinal" | "longbool" | "single" | "int32"
            | "uint32" | "dword" => 4,
            "int64" | "qword" | "uint64" | "double" | "currency" | "comp" | "real" => 8,
            "extended" => {
                let has_extended = ["fpc_has_type_extended", "cpux86"]
                    .iter()
                    .any(|name| self.is_symbol_defined(Name::new(name)));
                if has_extended { 10 } else { 8 }
            }
            "pointer" | "nativeint" | "nativeuint" | "ptrint" | "ptruint" | "sizeint"
            | "sizeuint" | "string" | "ansistring" | "unicodestring" | "widestring" | "pchar"
            | "tobject" | "tclass" | "thandle" => pointer_size,
            "variant" | "olevariant" => {
                if pointer_size == 8 {
                    24
                } else {
                    16
                }
            }
            "tguid" => 16,
            _ => return None,
        })
    }

    /// The tokens so far, for a search through all of them.
    fn searchable_tokens(&self) -> &[Token] {
        let searched_tokens = self.searched_tokens.get() + self.tokens.len();
        if searched_tokens > MAX_SEARCHED_TOKENS {
            return &[];
        }
        self.searched_tokens.set(searched_tokens);
        &self.tokens
    }

    /// `ValSInt = Int64;` in front of `{$IF SIZEOF(ValSInt) = 8}`.
    fn size_of_alias(&self, type_name: &str) -> Option<i64> {
        const MAX_ALIASES: usize = 16;
        let mut name = Name::new(type_name.rsplit('.').next()?);
        for _ in 0..MAX_ALIASES {
            let target =
                self.searchable_tokens()
                    .windows(4)
                    .rev()
                    .find_map(|tokens| match tokens {
                        [alias, equal, target, end]
                            if alias.name == name
                                && alias.kind == TokenKind::Identifier
                                && equal.kind == TokenKind::Equal
                                && end.kind == TokenKind::Semicolon =>
                        {
                            Some(target)
                        }
                        [alias, equal, caret, _]
                            if alias.name == name
                                && equal.kind == TokenKind::Equal
                                && caret.kind == TokenKind::Caret =>
                        {
                            Some(caret)
                        }
                        _ => None,
                    });
            match target {
                Some(target) if target.kind == TokenKind::Caret => {
                    return self.size_of("pointer");
                }
                Some(target) if !target.name.is_empty() && target.name != name => {
                    if let Some(size) = self.size_of_basic(target.name.as_str()) {
                        return Some(size);
                    }
                    name = target.name;
                }
                _ => break,
            }
        }
        self.includes.size_of(name.as_str())
    }

    // -----------------------------------------------------------------------------------------
    // Errors
    // -----------------------------------------------------------------------------------------

    fn report(&mut self, kind: SyntaxErrorKind, range: FileRange, message: String) {
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(SyntaxError {
                kind,
                range,
                message,
            });
        }
    }

    fn report_lex_error(
        &mut self,
        scanner: &Scanner,
        error: LexError,
        file: FileIndex,
        macro_site: Option<FileRange>,
    ) {
        if self.end.is_some() {
            return;
        }
        let message = match error.kind {
            LexErrorKind::UnterminatedComment => "Unexpected end of file in a comment".into(),
            LexErrorKind::UnterminatedString => "String exceeds line".into(),
            LexErrorKind::IllegalCharacter => {
                let text = scanner.slice(error.start, error.end);
                let code = text.chars().next().map_or(0, u32::from);
                format!("Illegal character \"{text}\" (${code:02X})")
            }
            LexErrorKind::InvalidNumber => "Error in real constant".into(),
            LexErrorKind::InvalidCharacterConstant => "Illegal char constant".into(),
        };
        let range = macro_site.unwrap_or(file_range(file, error.start, error.end));
        self.report(SyntaxErrorKind::Syntax, range, message);
    }

    /// The conditionals to ignore: the ones known before, and the ones around the end of the last
    /// file when that is in a skipped branch.
    fn unfinished_conditionals(&self) -> Vec<FileRange> {
        let mut unfinished = self.ignored_conditionals.clone();
        if self.end.is_none() {
            unfinished.extend(
                self.conditionals
                    .iter()
                    .skip_while(|conditional| conditional.is_active)
                    .map(|conditional| conditional.range),
            );
        }
        unfinished
    }

    fn finish(mut self) -> TokenStream {
        if self.end != Some(End::Stop) {
            self.is_truncated = !self.is_active();
            let unfinished = self
                .conditionals
                .iter()
                .map(|conditional| conditional.range);
            let mut unfinished: Vec<_> = unfinished.collect();
            unfinished.append(&mut self.ignored_conditionals);
            for range in unfinished {
                let text = self
                    .files
                    .get(range.file.0 as usize)
                    .and_then(|file| file.text.get(range.start as usize..range.end as usize))
                    .unwrap_or_default();
                let text = text
                    .trim_start_matches(['{', '(', '*'])
                    .trim_end_matches(['}', ')', '*']);
                let message = format!(
                    "$ENDIF expected for {}",
                    text.lines().next().unwrap_or_default().trim_end()
                );
                self.report(SyntaxErrorKind::Directive, range, message);
            }
        }
        let end = match (self.end, self.tokens.last()) {
            (Some(End::Stop), Some(token)) => FileRange {
                file: token.file,
                start: token.end,
                end: token.end,
            },
            _ => {
                let length = self.files.first().map_or(0, |file| file.text.len());
                file_range(FileIndex::ROOT, length, length)
            }
        };
        self.tokens.push(Token {
            kind: TokenKind::EndOfFile,
            file: end.file,
            start: end.start,
            end: end.end,
            name: Name::EMPTY,
            from_macro: false,
        });
        TokenStream {
            files: self.files,
            tokens: self.tokens,
            comments: self.comments,
            directives: self.directives,
            inactive_ranges: self.inactive_ranges,
            errors: self.errors,
            switch_changes: self.switch_changes,
            is_truncated: self.is_truncated,
        }
    }
}

const MAX_ERRORS: usize = 1000;

impl EvaluationContext for Preprocessor<'_> {
    fn is_defined(&self, name: &str) -> bool {
        self.is_symbol_defined(Name::new(name))
    }

    fn macro_value(&self, name: &str) -> Option<Arc<str>> {
        let interned = Name::new(name);
        match self.symbols.get(&interned) {
            Some(symbol) => symbol.as_ref()?.value.clone(),
            None => match self.options.defines.get(interned) {
                Some(value) => value.cloned(),
                None => {
                    let Dialect::Delphi { compiler_version } = self.options.dialect else {
                        return None;
                    };
                    matches!(interned, names::COMPILERVERSION | names::RTLVERSION).then(|| {
                        format!("{}.{}", compiler_version / 10, compiler_version % 10).into()
                    })
                }
            },
        }
    }

    fn constant_value(&self, name: &str) -> Option<Arc<str>> {
        let interned = Name::new(name);
        let own_value = self
            .tokens
            .windows(2)
            .enumerate()
            .rev()
            .find_map(|(index, tokens)| {
                let [constant, equal] = tokens else {
                    return None;
                };
                if constant.name != interned
                    || constant.kind != TokenKind::Identifier
                    || equal.kind != TokenKind::Equal
                {
                    return None;
                }
                let value = self.tokens.get(index + 2)?;
                if value.from_macro {
                    return None;
                }
                let mut end = value.end;
                let mut depth = 0usize;
                for token in self.tokens.get(index + 2..)? {
                    match token.kind {
                        TokenKind::LeftParen | TokenKind::LeftBracket => depth += 1,
                        TokenKind::RightParen | TokenKind::RightBracket => {
                            depth = depth.saturating_sub(1);
                        }
                        TokenKind::Semicolon if depth == 0 => {
                            let text = self.files.get(value.file.0 as usize)?.text.as_ref();
                            return text.get(value.start as usize..end as usize).map(Arc::from);
                        }
                        _ => {}
                    }
                    if token.file != value.file {
                        return None;
                    }
                    end = token.end;
                }
                None
            });
        own_value.or_else(|| self.includes.constant_value(name))
    }

    fn is_declared(&self, name: &str) -> bool {
        const BUILTIN: &[&str] = &[
            "ansichar",
            "ansistring",
            "boolean",
            "byte",
            "cardinal",
            "char",
            "comp",
            "currency",
            "double",
            "extended",
            "int64",
            "integer",
            "longint",
            "longword",
            "nativeint",
            "nativeuint",
            "olevariant",
            "pansichar",
            "pchar",
            "pointer",
            "pwidechar",
            "qword",
            "rawbytestring",
            "shortint",
            "shortstring",
            "single",
            "smallint",
            "string",
            "tobject",
            "uint64",
            "unicodestring",
            "utf8string",
            "variant",
            "widechar",
            "widestring",
            "word",
        ];
        let short_name = name.rsplit('.').next().unwrap_or(name);
        if BUILTIN.contains(&short_name) {
            return true;
        }
        let interned = Name::new(short_name);
        let is_declared_here = self
            .searchable_tokens()
            .iter()
            .enumerate()
            .any(|(index, token)| {
                if token.name != interned || token.kind != TokenKind::Identifier {
                    return false;
                }
                let previous = index
                    .checked_sub(1)
                    .and_then(|index| self.tokens.get(index))
                    .map(|token| token.kind);
                let following = self.tokens.get(index + 1).map(|token| token.kind);
                matches!(
                    previous,
                    Some(TokenKind::Keyword(Keyword::Procedure | Keyword::Function))
                ) || matches!(following, Some(TokenKind::Equal | TokenKind::Colon))
            });
        is_declared_here || self.includes.is_declared(name)
    }

    fn is_switch_enabled(&self, letter: char) -> bool {
        let letter = letter.to_ascii_uppercase();
        letter.is_ascii_uppercase()
            && self.letter_switches & (1 << (letter as u32 - 'A' as u32)) != 0
    }

    fn size_of(&self, type_name: &str) -> Option<i64> {
        self.size_of_basic(type_name)
            .or_else(|| self.size_of_alias(type_name))
    }

    fn include_file_exists(&self, name: &str) -> bool {
        self.find_include(
            self.frames
                .last()
                .map_or(FileIndex::ROOT, |frame| frame.file),
            name,
        )
        .is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConditionalKind {
    If,
    IfDef,
    IfNotDef,
    IfOption,
    ElseIf,
    Else,
    EndIf,
}

impl ConditionalKind {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "if" | "ifc" => Self::If,
            "ifdef" => Self::IfDef,
            "ifndef" => Self::IfNotDef,
            "ifopt" => Self::IfOption,
            "elseif" | "elifc" => Self::ElseIf,
            "else" | "elsec" => Self::Else,
            "endif" | "ifend" | "endc" => Self::EndIf,
            _ => return None,
        })
    }

    fn opens(self) -> bool {
        matches!(
            self,
            Self::If | Self::IfDef | Self::IfNotDef | Self::IfOption
        )
    }
}

struct ParsedDirective {
    range: FileRange,
    /// Lowercase.
    name: String,
    argument: String,
    argument_range: FileRange,
    /// There are blanks between the name and the argument.
    has_blank: bool,
}

impl ParsedDirective {
    fn new(
        scanner: &Scanner,
        kind: CommentKind,
        file: FileIndex,
        start: usize,
        end: usize,
    ) -> Self {
        let delimiter_length = if kind == CommentKind::Brace { 1 } else { 2 };
        let name_start = start + delimiter_length + 1;
        let closer = if kind == CommentKind::Brace {
            "}"
        } else {
            "*)"
        };
        let whole = scanner.slice(name_start, end);
        // An unterminated directive has no closing delimiter.
        let content = whole.strip_suffix(closer).unwrap_or(whole);
        let name_length = content
            .find(|character: char| !(character == '_' || character.is_ascii_alphanumeric()))
            .unwrap_or(content.len());
        let (name, rest) = content.split_at(name_length);
        let argument = rest.trim_start();
        let argument_start = name_start + name_length + (rest.len() - argument.len());
        let argument = argument.trim_end();
        Self {
            range: file_range(file, start, end),
            name: name.to_ascii_lowercase(),
            argument: argument.to_string(),
            argument_range: file_range(file, argument_start, argument_start + argument.len()),
            has_blank: argument_start > name_start + name_length,
        }
    }
}

fn file_range(file: FileIndex, start: usize, end: usize) -> FileRange {
    FileRange {
        file,
        start: start as u32,
        end: end as u32,
    }
}

/// The identifier at the start of a directive's argument.
fn first_word(text: &str) -> Option<&str> {
    let length = text
        .find(|character: char| !(character == '_' || character.is_alphanumeric()))
        .unwrap_or(text.len());
    text.get(..length).filter(|word| !word.is_empty())
}

/// `+`, `-`, `ON` or `OFF`.
fn switch_state(text: &str) -> Option<bool> {
    let text = text.trim_start();
    match text.chars().next()? {
        '+' => Some(true),
        '-' => Some(false),
        _ => match first_word(text)?.to_ascii_lowercase().as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        },
    }
}

/// The file name at the start of the argument of `{$I ...}`, without quotes.
fn file_argument(argument: &str) -> &str {
    if let Some(quoted) = argument.strip_prefix('\'') {
        return quoted.split('\'').next().unwrap_or_default();
    }
    argument
        .split(|character: char| character <= ' ')
        .next()
        .unwrap_or_default()
}

fn file_extension(name: &str) -> &str {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    file_name
        .rsplit_once('.')
        .map_or("", |(_, extension)| extension)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[derive(Default)]
    struct Files(HashMap<&'static str, &'static str>);

    impl IncludeResolver for Files {
        fn resolve_include(&self, _: &Path, name: &str) -> Option<(PathBuf, Arc<str>)> {
            let text = self.0.get(name)?;
            Some((PathBuf::from(name), Arc::from(*text)))
        }

        fn resolve_resource(&self, _: &Path, name: &str) -> Option<PathBuf> {
            (name == "main.lfm").then(|| PathBuf::from(name))
        }

        fn constant_value(&self, name: &str) -> Option<Arc<str>> {
            (name == "lcl_fullversion").then(|| "4990000".into())
        }
    }

    fn options(mode: CompilerMode) -> ParseOptions {
        let mut defines = Defines::free_pascal(30301, "linux", "x86_64");
        defines.define("Foo");
        ParseOptions::new(Dialect::default(), mode, Arc::new(defines))
    }

    fn spelling(stream: &TokenStream, token: &Token) -> String {
        if token.from_macro && !token.name.is_empty() {
            return token.name.to_string();
        }
        stream.files[token.file.0 as usize].text[token.start as usize..token.end as usize].into()
    }

    fn run_with(text: &str, options: &ParseOptions, files: &Files) -> (String, TokenStream) {
        let stream = preprocess(Path::new("main.pas"), text.into(), options, files);
        let tokens: Vec<_> = stream
            .tokens
            .iter()
            .filter(|token| token.kind != TokenKind::EndOfFile)
            .map(|token| spelling(&stream, token))
            .collect();
        (tokens.join(" "), stream)
    }

    #[track_caller]
    fn check(text: &str, expected: &str) {
        let (tokens, stream) = run_with(text, &options(CompilerMode::ObjFpc), &Files::default());
        assert_eq!(tokens, expected);
        assert!(stream.errors.is_empty(), "{:?}", stream.errors);
    }

    #[track_caller]
    fn messages(text: &str) -> Vec<String> {
        let (_, stream) = run_with(text, &options(CompilerMode::ObjFpc), &Files::default());
        stream
            .errors
            .into_iter()
            .map(|error| error.message)
            .collect()
    }

    #[test]
    fn macros_have_no_inactive_ranges() {
        let text = "{$macro on}{$define Head := {$ifdef bar}a{$else}b{$endif}} Head";
        let (_, stream) = run_with(text, &options(CompilerMode::ObjFpc), &Files::default());
        assert_eq!(stream.inactive_ranges, []);
    }

    #[test]
    fn conditional_branches() {
        check("{$ifdef foo}a{$else}b{$endif} c", "a c");
        check("{$ifndef foo}a{$else}b{$endif} c", "b c");
        check("{$ifdef bar}a{$elseif defined(foo)}b{$else}c{$endif}", "b");
        check(
            "{$ifdef bar}{$ifdef foo}a{$else}b{$endif}{$else}c{$endif}",
            "c",
        );
        check("(*$if defined(foo) and not defined(bar)*)a(*$ifend*)", "a");
        check("{$if FPC_FULLVERSION >= 30200}a{$else}b{$endif}", "a");
        check("{$define x}{$undef x}{$ifdef x}a{$endif}b", "b");
        check("{$ifopt I+}a{$endif}{$I-}{$ifopt i+}b{$endif}", "a");
        check("{$ifdef bar} 'it''s {$endif}' {$endif} b", "b");
        check(
            "{$ifdef CPUX86_64}a{$endif}{$if sizeof(pointer)=8}b{$endif}",
            "a b",
        );
    }

    #[test]
    fn unbalanced_conditionals() {
        assert_eq!(messages("a {$endif}"), ["$ENDIF without $IF(N)DEF"]);
        assert_eq!(
            messages("{$ifdef foo} a"),
            ["$ENDIF expected for $ifdef foo"]
        );
        assert_eq!(
            messages("{$ifdef foo}{$else}{$else}{$endif}"),
            ["$ELSE without $IF(N)DEF"]
        );
        assert_eq!(
            messages("{$if (} {$endif}"),
            ["Syntax error while parsing a conditional compiling expression"]
        );
    }

    #[test]
    fn inactive_ranges_cover_the_text_between_the_directives() {
        let text = "{$ifdef bar} a {$ifdef foo} b {$endif} c {$else} d {$endif}";
        let (tokens, stream) = run_with(text, &options(CompilerMode::ObjFpc), &Files::default());
        assert_eq!(tokens, "d");
        let ranges: Vec<_> = stream
            .inactive_ranges
            .iter()
            .map(|range| &text[range.start as usize..range.end as usize])
            .collect();
        assert_eq!(ranges, [" a {$ifdef foo} b {$endif} c "]);
        let active: Vec<_> = stream
            .directives
            .iter()
            .map(|directive| (directive.name.as_str(), directive.active))
            .collect();
        assert_eq!(
            active,
            [
                ("ifdef", true),
                ("ifdef", false),
                ("endif", false),
                ("else", true),
                ("endif", true)
            ]
        );
    }

    #[test]
    fn includes() {
        let files = Files(HashMap::from([
            ("a.inc", "x {$ifdef foo} {$i b}"),
            ("b.inc", "y {$endif} z"),
            ("self.inc", "s {$i self.inc}"),
            ("main_impl.inc", "w"),
        ]));
        let options = options(CompilerMode::ObjFpc);
        let (tokens, stream) = run_with("1 {$I a.inc} 2", &options, &files);
        assert_eq!(tokens, "1 x y z 2");
        assert!(stream.errors.is_empty());
        assert_eq!(stream.files.len(), 3);
        assert_eq!(stream.directives[0].included_file, Some(FileIndex(1)));

        let (tokens, _) = run_with("{$i 'a.inc'}{$include *_impl.inc}", &options, &files);
        assert_eq!(tokens, "x y z w");

        let (tokens, stream) = run_with("{$i self.inc} end", &options, &files);
        assert!(tokens.ends_with("s s end"));
        assert_eq!(stream.errors.len(), 1);

        let (tokens, stream) = run_with("a {$i missing.inc} b", &options, &files);
        assert_eq!(tokens, "a b");
        assert_eq!(stream.errors[0].kind, SyntaxErrorKind::MissingInclude);
        assert_eq!(
            stream.errors[0].message,
            "Cannot open include file \"missing.inc\""
        );

        let (_, stream) = run_with("{$R *.lfm}", &options, &files);
        assert_eq!(
            stream.directives[0].resolved_path,
            Some(PathBuf::from("main.lfm"))
        );

        let (tokens, stream) = run_with("a := {$I %DATE%} + {$i %line%}", &options, &files);
        assert_eq!(tokens, "a := {$I %DATE%} + {$i %line%}");
        assert_eq!(stream.tokens[2].kind, TokenKind::String);
        assert!(stream.errors.is_empty());

        let (tokens, _) = run_with(
            "{$if LCL_FULLVERSION >= 2000000}a{$endif}",
            &options,
            &files,
        );
        assert_eq!(tokens, "a");
    }

    #[test]
    fn macros() {
        check("{$define two:=1+1} two", "two");
        check("{$macro on}{$define two:=1+1}a two b", "a two two two b");
        check(
            "{$macro on}{$define inner:=x}{$define outer:=inner y}outer",
            "x y",
        );
        check("{$macro on}{$define v:=30000}{$if v > 20000}a{$endif}", "a");
        check("{$macro on}{$define debug:=//}a debug('b', c); d\ne", "a e");
        let (tokens, _) = run_with(
            "{$macro on}{$define a:=a a}a",
            &options(CompilerMode::ObjFpc),
            &Files::default(),
        );
        assert!(tokens.starts_with("a a"));
    }

    #[test]
    fn modes() {
        check("{$mode delphi}{$ifdef FPC_DELPHI}a{$endif}", "a");
        check(
            "{$ifdef FPC_OBJFPC}a{$endif}{$mode fpc}{$ifdef FPC_OBJFPC}b{$endif}",
            "a",
        );
        check("{ a { b } c } d", "d");
        check("{$mode delphi}{ a { b } c", "c");
        check(
            "{$mode delphiunicode}{$if sizeof(char)=2}a{$endif}{$ifdef unicode}b{$endif}",
            "a b",
        );
        check(
            "{$mode objfpc}{$ifopt h+}a{$endif}{$h+}{$ifopt h+}b{$endif}",
            "b",
        );
        check(
            "{$push}{$h+}{$pop}{$ifopt h+}a{$endif}{$longstrings on}{$ifopt h+}b{$endif}",
            "b",
        );

        let (_, stream) = run_with(
            "class {$mode fpc} class {$modeswitch class} class {$modeswitch class-} class",
            &options(CompilerMode::ObjFpc),
            &Files::default(),
        );
        let kinds: Vec<_> = stream.tokens.iter().map(|token| token.kind).collect();
        assert_eq!(
            kinds,
            [
                TokenKind::Keyword(Keyword::Class),
                TokenKind::Identifier,
                TokenKind::Keyword(Keyword::Class),
                TokenKind::Identifier,
                TokenKind::EndOfFile
            ]
        );
        assert_eq!(stream.switch_changes.len(), 4);
    }

    #[test]
    fn delphi_versions() {
        let options = ParseOptions::new(
            Dialect::Delphi {
                compiler_version: 360,
            },
            CompilerMode::DelphiUnicode,
            Arc::new(Defines::delphi(360, "Win32")),
        );
        let text = "{$IF CompilerVersion >= 24.0}a{$IFEND}{$IFDEF CONDITIONALEXPRESSIONS}
            {$IF RTLVersion > 36}b{$ELSEIF DECLARED(Foo)}c{$ELSE}d{$IFEND}{$ENDIF}
            {$IFDEF VER360}e{$ENDIF}{$IFDEF UNICODE}f{$ENDIF}";
        let (tokens, stream) = run_with(text, &options, &Files::default());
        assert_eq!(tokens, "a d e f");
        assert!(stream.errors.is_empty(), "{:?}", stream.errors);
    }

    #[test]
    fn control_characters() {
        let (tokens, stream) = run_with(
            "type p = procedure(x: y); a = ^_b; const c = ^M; d: ^e = ^J^K;
            begin x := y^+^M; f(^I, z^) end",
            &options(CompilerMode::ObjFpc),
            &Files::default(),
        );
        assert_eq!(
            tokens,
            "type p = procedure ( x : y ) ; a = ^ _b ; const c = ^M ; d : ^ e = ^J^K ; begin x := y ^ + ^M ; f ( ^I , z ^ ) end"
        );
        assert!(stream.errors.is_empty());
    }

    #[test]
    fn assembler_blocks() {
        let text = "asm\n  @@end: mov eax, 'end' // end\n {$ifdef foo}ret{$endif}\n end; next";
        check(text, "asm @@end: mov eax, 'end' ret end ; next");
    }

    #[test]
    fn nothing_counts_behind_the_final_end() {
        check(
            "begin end. ' unfinished {$ifdef foo} x {$endif} \u{1}",
            "begin end .",
        );
    }

    #[test]
    fn interface_depth_stops_at_the_implementation() {
        let mut options = options(CompilerMode::ObjFpc);
        options.depth = ParseDepth::Interface;
        let text = "unit x; interface {$ifdef foo} a implementation b {$endif} c";
        let (tokens, stream) = run_with(text, &options, &Files::default());
        assert_eq!(tokens, "unit x ; interface a implementation");
        assert!(stream.errors.is_empty());
    }
}
