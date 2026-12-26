//! Processor and operating system a project is compiled for, and what the compilers predefine for
//! them.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::syntax::preprocessor::Defines;

/// In the spelling of Free Pascal: `x86_64`, `aarch64`, `i386` and `linux`, `win64`, `darwin`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Target {
    pub processor: String,
    pub operating_system: String,
}

impl Default for Target {
    fn default() -> Self {
        Self::host()
    }
}

/// `x86_64-linux`, the name of the directories holding compiled units.
impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}-{}", self.processor, self.operating_system)
    }
}

const UNIX_SYSTEMS: &[&str] = &[
    "linux",
    "android",
    "freebsd",
    "netbsd",
    "openbsd",
    "dragonfly",
    "darwin",
    "ios",
    "iphonesim",
    "solaris",
    "haiku",
    "beos",
    "aix",
];

const PROCESSORS: &[&str] = &[
    "x86_64",
    "aarch64",
    "i386",
    "arm",
    "powerpc",
    "powerpc64",
    "sparc",
    "sparc64",
    "mips",
    "mipsel",
    "mips64",
    "mips64el",
    "riscv32",
    "riscv64",
    "loongarch64",
    "m68k",
    "i8086",
    "avr",
    "xtensa",
    "wasm32",
    "z80",
    "jvm",
];

impl Target {
    pub fn new(processor: &str, operating_system: &str) -> Self {
        Self {
            processor: processor.to_ascii_lowercase(),
            operating_system: operating_system.to_ascii_lowercase(),
        }
    }

    /// The system the language server runs on.
    pub fn host() -> Self {
        let processor = match std::env::consts::ARCH {
            "x86" => "i386",
            "powerpc64" => "powerpc64",
            other => other,
        };
        let operating_system = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" if processor == "i386" => "win32",
            "windows" => "win64",
            other => other,
        };
        Self::new(processor, operating_system)
    }

    /// Accepts `x86_64-linux`, an operating system alone, and the platform names of Delphi.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        if let Some(target) = Self::from_delphi_platform(&text) {
            return Some(target);
        }
        if let Some((processor, operating_system)) = text.split_once('-') {
            return PROCESSORS
                .contains(&processor)
                .then(|| Self::new(processor, operating_system))
                .filter(|target| !target.operating_system.is_empty());
        }
        let host = Self::host();
        match text.as_str() {
            "macos" => Some(Self::new(&host.processor, "darwin")),
            "windows" => Some(Self::new("x86_64", "win64")),
            system if UNIX_SYSTEMS.contains(&system) => Some(Self::new(&host.processor, system)),
            _ => None,
        }
    }

    /// The target for a platform name as used in .dproj files.
    pub fn from_delphi_platform(platform: &str) -> Option<Self> {
        let (processor, operating_system) = match platform.trim().to_ascii_lowercase().as_str() {
            "win32" | "x86" => ("i386", "win32"),
            "win64" | "win64x" | "x64" => ("x86_64", "win64"),
            "winarm64ec" | "winarm64" => ("aarch64", "win64"),
            "osx32" => ("i386", "darwin"),
            "osx64" => ("x86_64", "darwin"),
            "osxarm64" => ("aarch64", "darwin"),
            "linux64" => ("x86_64", "linux"),
            "iosdevice" | "iosdevice32" => ("arm", "ios"),
            "iosdevice64" => ("aarch64", "ios"),
            "iossimulator" => ("i386", "iphonesim"),
            "iossimarm64" => ("aarch64", "iphonesim"),
            "android" | "android32" => ("arm", "android"),
            "android64" => ("aarch64", "android"),
            _ => return None,
        };
        Some(Self::new(processor, operating_system))
    }

    pub fn delphi_platform(&self) -> &'static str {
        match (self.operating_system.as_str(), self.processor.as_str()) {
            ("win64", "aarch64") => "WinARM64EC",
            ("win64", _) => "Win64",
            ("darwin", "aarch64") => "OSXARM64",
            ("darwin", "i386") => "OSX32",
            ("darwin", _) => "OSX64",
            ("linux", _) => "Linux64",
            ("ios", "arm") => "iOSDevice32",
            ("ios", _) => "iOSDevice64",
            ("iphonesim", "aarch64") => "iOSSimARM64",
            ("iphonesim", _) => "iOSSimulator",
            ("android", "aarch64") => "Android64",
            ("android", _) => "Android",
            _ => "Win32",
        }
    }

    pub fn is_windows(&self) -> bool {
        matches!(self.operating_system.as_str(), "win32" | "win64" | "wince")
    }

    pub fn is_unix(&self) -> bool {
        UNIX_SYSTEMS.contains(&self.operating_system.as_str())
    }

    pub fn is_darwin(&self) -> bool {
        matches!(
            self.operating_system.as_str(),
            "darwin" | "ios" | "iphonesim"
        )
    }

    /// `$(SrcOS)`: the family whose sources the system shares.
    pub fn source_system(&self) -> &str {
        if self.is_unix() {
            "unix"
        } else if self.is_windows() {
            "win"
        } else if self.operating_system.starts_with("wasi") {
            "wasicommon"
        } else {
            &self.operating_system
        }
    }

    /// `$(SrcOS2)`
    pub fn second_source_system(&self) -> Option<&'static str> {
        match self.operating_system.as_str() {
            "freebsd" | "netbsd" | "openbsd" | "dragonfly" | "darwin" | "ios" | "iphonesim" => {
                Some("bsd")
            }
            "android" => Some("linux"),
            _ => None,
        }
    }

    pub fn source_processor(&self) -> Option<&'static str> {
        matches!(self.processor.as_str(), "i386" | "x86_64").then_some("x86")
    }

    /// The directory names in the sources of Free Pascal which apply to this target.
    pub fn source_words(&self) -> Vec<&str> {
        let mut words = vec![
            self.operating_system.as_str(),
            self.processor.as_str(),
            self.source_system(),
        ];
        words.extend(self.second_source_system());
        words.extend(self.source_processor());
        words.dedup();
        words
    }

    pub fn executable_extension(&self) -> &'static str {
        match self.operating_system.as_str() {
            "win32" | "win64" | "wince" | "go32v2" | "os2" | "emx" | "msdos" => ".exe",
            "embedded" => ".elf",
            "browser" | "nodejs" | "electron" | "module" => ".js",
            system if system.starts_with("wasi") => ".wasm",
            _ => "",
        }
    }

    pub fn library_extension(&self) -> &'static str {
        if self.is_windows() {
            ".dll"
        } else if self.is_darwin() {
            ".dylib"
        } else if self.operating_system.starts_with("wasi") {
            ".wasm"
        } else if self.processor == "jvm" {
            ".jar"
        } else {
            ".so"
        }
    }

    pub fn is_host(&self) -> bool {
        *self == Self::host()
    }

    /// The widget set of the LCL on this target when nothing selects another one.
    pub fn default_widget_set(&self) -> &'static str {
        match self.operating_system.as_str() {
            "win32" | "win64" => "win32",
            "wince" => "wince",
            "darwin" => "cocoa",
            "amiga" | "aros" | "morphos" => "mui",
            _ => "gtk2",
        }
    }
}

/// `3.2.2` -> 30202, the value of `FPC_FULLVERSION`.
pub fn parse_compiler_version(text: &str) -> Option<u32> {
    let mut parts = text
        .trim()
        .split(|character: char| !character.is_ascii_digit())
        .map(|part| part.parse::<u32>().ok());
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next().flatten().unwrap_or(0);
    (major < 100 && minor < 100 && patch < 100).then_some(major * 10_000 + minor * 100 + patch)
}

pub fn format_compiler_version(version: u32) -> String {
    format!(
        "{}.{}.{}",
        version / 10_000,
        version / 100 % 100,
        version % 100
    )
}

const FREE_PASCAL_COMMON: &[&str] = &[
    "CONSOLE",
    "FPC",
    "FPC_ALIGNED_THREADVARTABLES",
    "FPC_DYNARRAYCOPY_FIXED",
    "FPC_HAS_CEXTENDED",
    "FPC_HAS_CONSTREF",
    "FPC_HAS_CPSTRING",
    "FPC_HAS_FEATURE_SUPPORT",
    "FPC_HAS_INTERNAL_ABS_INT64",
    "FPC_HAS_INTERNAL_ABS_LONG",
    "FPC_HAS_INTERNAL_BSF",
    "FPC_HAS_INTERNAL_BSR",
    "FPC_HAS_INTERNAL_ROX",
    "FPC_HAS_INTERNAL_SAR",
    "FPC_HAS_MEMBAR",
    "FPC_HAS_OPERATOR_ENUMERATOR",
    "FPC_HAS_RESSTRINITS",
    "FPC_HAS_TYPE_DOUBLE",
    "FPC_HAS_TYPE_SINGLE",
    "FPC_HAS_UNICODESTRING",
    "FPC_HAS_WINLIKERESOURCES",
    "FPC_LINK_STATIC",
    "FPC_RTTI_PACKSET1",
    "FPC_SETBASE_USED",
    "FPC_STATICRIPFIXED",
    "FPC_VARIANTCOPY_FIXED",
    "INTERNAL_BACKTRACE",
    "STR_CONCAT_PROCS",
];

/// Defined once the system unit is loaded, so `fpc -va` does not list them. The system unit itself
/// loses ansistrings, classes and more without them.
const FREE_PASCAL_FEATURES: &[&str] = &[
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
];

/// What Free Pascal defines before reading any option, as measured with `fpc -n -va`. The symbols of
/// the compiler mode such as `FPC_OBJFPC` are managed by the preprocessor.
pub fn free_pascal_defines(version: u32, target: &Target) -> Defines {
    let mut defines = Defines::default();
    define_all(&mut defines, FREE_PASCAL_COMMON);
    for feature in FREE_PASCAL_FEATURES {
        defines.define(&format!("FPC_HAS_FEATURE_{feature}"));
    }
    if version >= 30300 {
        defines.define("FPC_HAS_ANSICHAR_CHAR");
    }
    let (major, minor, patch) = (version / 10_000, version / 100 % 100, version % 100);
    defines.define(&format!("VER{major}"));
    defines.define(&format!("VER{major}_{minor}"));
    defines.define(&format!("VER{major}_{minor}_{patch}"));
    defines.define_value("FPC_VERSION", major.to_string());
    defines.define_value("FPC_RELEASE", minor.to_string());
    defines.define_value("FPC_PATCH", patch.to_string());
    defines.define_value("FPC_FULLVERSION", version.to_string());

    let stack_alignment = match (target.processor.as_str(), target.operating_system.as_str()) {
        ("x86_64" | "aarch64" | "powerpc64", _) | ("i386", "linux" | "darwin") => "16",
        ("arm" | "mips" | "mipsel" | "sparc" | "riscv32" | "riscv64", _) => "8",
        _ => "4",
    };
    defines.define_value("FPC_STACKALIGNMENT", stack_alignment);
    define_processor(&mut defines, version, target);
    define_system(&mut defines, target);
    if !target.is_host() {
        defines.define("FPC_CROSSCOMPILING");
        if target.processor != Target::host().processor {
            defines.define("FPC_CPUCROSSCOMPILING");
        }
    }
    defines
}

fn define_all(defines: &mut Defines, names: &[&str]) {
    for name in names {
        defines.define(name);
    }
}

fn define_processor(defines: &mut Defines, version: u32, target: &Target) {
    let processor = target.processor.as_str();
    let names: &[&str] = match processor {
        "x86_64" => &[
            "CPUX86_64",
            "CPUAMD64",
            "CPUX64",
            "CPUX86_HAS_BSWAP",
            "CPUX86_HAS_BTX",
            "CPUX86_HAS_CMOV",
            "CPUX86_HAS_SSE2",
            "CPUX86_HAS_SSEUNIT",
            "FPC_ABI_DEFAULT",
            "FPC_HAS_RIP_RELATIVE",
            "FPUSSE64",
            "REGCALL",
        ],
        "i386" => &[
            "CPU86",
            "CPU87",
            "CPU386",
            "CPUI386",
            "CPUX86",
            "CPUX86_HAS_BSWAP",
            "CPUX86_HAS_BTX",
            "CPUX86_HAS_CMOV",
            "CPUPENTIUM2",
            "FPC_ABI_DEFAULT",
            "FPC_HAS_TYPE_EXTENDED",
            "FPUX87",
            "REGCALL",
        ],
        "aarch64" => &[
            "CPUAARCH64",
            "CPUAARCH64_HAS_VFP",
            "FPC_COMP_IS_INT64",
            "FPC_CURRENCY_IS_INT64",
            "FPUVFP",
        ],
        "arm" => &[
            "CPUARM",
            "CPUARMEL",
            "FPC_COMP_IS_INT64",
            "FPC_CURRENCY_IS_INT64",
            "FPC_REQUIRES_PROPER_ALIGNMENT",
        ],
        "powerpc" => &["CPUPOWERPC", "CPUPOWERPC32"],
        "powerpc64" => &["CPUPOWERPC", "CPUPOWERPC64"],
        "sparc" => &["CPUSPARC", "CPUSPARC32"],
        "sparc64" => &["CPUSPARC64", "CPUSPARCGEN"],
        "mips" => &["CPUMIPS", "CPUMIPS32", "CPUMIPSEB"],
        "mipsel" => &["CPUMIPS", "CPUMIPS32", "CPUMIPSEL"],
        "riscv32" => &["CPURISCV", "CPURISCV32"],
        "riscv64" => &["CPURISCV", "CPURISCV64"],
        "loongarch64" => &["CPULOONGARCH", "CPULOONGARCH64"],
        "m68k" => &["CPU68K", "CPUM68K", "CPU32"],
        "i8086" => &["CPU86", "CPU87", "CPUI8086"],
        "wasm32" => &["CPUWASM", "CPUWASM32"],
        "jvm" => &["CPUJVM"],
        "avr" => &["CPUAVR"],
        "xtensa" => &["CPUXTENSA"],
        "z80" => &["CPUZ80"],
        _ => &[],
    };
    define_all(defines, names);
    match processor {
        "x86_64" => {
            if version < 30300 {
                defines.define("CPUATHLON64");
            }
            if !target.is_windows() {
                defines.define("FPC_HAS_TYPE_EXTENDED");
            }
        }
        "aarch64" => {
            if target.is_darwin() {
                define_all(
                    defines,
                    &[
                        "CPUAARCH64_HAS_DOTPROD",
                        "CPUAARCH64_HAS_LSE",
                        "CPUAARCH64_HAS_PAUTH",
                        "FPC_ABI_AARCH64IOS",
                    ],
                );
            } else {
                define_all(defines, &["CPUARMV8", "FPC_ABI_DEFAULT"]);
            }
            if !target.is_windows() {
                defines.define("FPC_REQUIRES_PROPER_ALIGNMENT");
            }
        }
        _ => {}
    }

    let bits = match processor {
        "i8086" | "avr" | "z80" => "16",
        "x86_64" | "aarch64" | "powerpc64" | "sparc64" | "mips64" | "mips64el" | "riscv64"
        | "loongarch64" => "64",
        _ => "32",
    };
    defines.define(&format!("CPU{bits}"));
    defines.define(&format!("CPUINT{bits}"));
    let is_big_endian = matches!(
        processor,
        "powerpc" | "powerpc64" | "sparc" | "sparc64" | "mips" | "mips64" | "m68k" | "jvm"
    );
    define_all(
        defines,
        if is_big_endian {
            &["ENDIAN_BIG", "FPC_BIG_ENDIAN"]
        } else {
            &["ENDIAN_LITTLE", "FPC_LITTLE_ENDIAN"]
        },
    );
}

fn define_system(defines: &mut Defines, target: &Target) {
    let system = target.operating_system.as_str();
    defines.define(&system.to_ascii_uppercase());
    if target.is_unix() {
        define_all(
            defines,
            &["UNIX", "HASUNIX", "FPC_WIDESTRING_EQUAL_UNICODESTRING"],
        );
    }
    if target.second_source_system() == Some("bsd") {
        defines.define("BSD");
    }
    if target.is_darwin() {
        define_all(
            defines,
            &[
                "DARWIN",
                "FPC_HAS_INDIRECT_ENTRY_INFORMATION",
                "FPC_PIC",
                "PIC",
            ],
        );
        let minimum = if target.processor == "aarch64" {
            "1100"
        } else {
            "1080"
        };
        defines.define_value("MAC_OS_X_VERSION_MIN_REQUIRED", minimum);
    }
    if system == "linux" && target.processor == "x86_64" {
        defines.define("FPC_HAS_INDIRECT_ENTRY_INFORMATION");
    }
    match system {
        "win32" | "win64" => {
            define_all(
                defines,
                &[
                    "WINDOWS",
                    "MSWINDOWS",
                    "FPC_HAS_INDIRECT_ENTRY_INFORMATION",
                    "FPC_HAS_INDIRECT_VAR_ACCESS",
                    "FPC_USE_TLS_DIRECTORY",
                    "FPC_WINLIKEWIDESTRING",
                ],
            );
            match (system, target.processor.as_str()) {
                ("win32", _) => defines.define("FPC_USE_WIN32_SEH"),
                (_, "x86_64") => define_all(
                    defines,
                    &[
                        "FPC_COMP_IS_INT64",
                        "FPC_CURRENCY_IS_INT64",
                        "FPC_NO_GENERIC_STACK_CHECK",
                        "FPC_USE_WIN64_SEH",
                    ],
                ),
                _ => defines.define("FPC_NO_GENERIC_STACK_CHECK"),
            }
        }
        "wince" => define_all(
            defines,
            &[
                "WINDOWS",
                "UNDER_CE",
                "FPC_OS_UNICODE",
                "FPC_WINLIKEWIDESTRING",
            ],
        ),
        "wasip1" | "wasip2" | "wasip1threads" => defines.define("WASI"),
        _ => {}
    }
}

/// The newest Delphi release this table knows, assumed for projects which do not tell.
pub const LATEST_DELPHI: u32 = 370;

/// The symbols of a Delphi compiler. `compiler_version` is ten times `CompilerVersion`.
pub fn delphi_defines(compiler_version: u32, platform: &str) -> Defines {
    let mut defines = Defines::default();
    define_all(&mut defines, &["DCC"]);
    defines.define(&format!("VER{compiler_version}"));
    if compiler_version >= 140 {
        defines.define("CONDITIONALEXPRESSIONS");
    }
    if compiler_version == 185 {
        defines.define("VER180");
    }
    if compiler_version >= 185 {
        defines.define("NATIVECODE");
    }
    if compiler_version >= 200 {
        defines.define("UNICODE");
    }
    let platform = platform.to_ascii_lowercase();
    let is_64_bit = platform.contains("64");
    let is_arm = platform.contains("arm")
        || platform.starts_with("android")
        || platform.starts_with("iosdevice");
    if platform.starts_with("win") {
        define_all(&mut defines, &["MSWINDOWS", "ASSEMBLER"]);
        define_all(
            &mut defines,
            if is_64_bit {
                &["WIN64", "TABLE_BASED_EXCEPTIONS"]
            } else {
                &["WIN32", "STACK_BASED_EXCEPTIONS", "UNDERSCOREIMPORTNAME"]
            },
        );
    } else {
        let bits = if is_64_bit { "64" } else { "32" };
        define_all(&mut defines, &["POSIX", "PIC", "EXTERNALLINKER"]);
        defines.define(&format!("POSIX{bits}"));
        if platform.starts_with("osx") || platform.starts_with("ios") {
            define_all(&mut defines, &["MACOS", "UNDERSCOREIMPORTNAME"]);
            defines.define(&format!("MACOS{bits}"));
            let family = if platform.starts_with("osx") {
                "OSX"
            } else {
                "IOS"
            };
            defines.define(family);
            defines.define(&format!("{family}{bits}"));
        } else if platform.starts_with("android") {
            defines.define("ANDROID");
            defines.define(&format!("ANDROID{bits}"));
            defines.define("ELF");
        } else {
            define_all(&mut defines, &["LINUX", "ELF"]);
            defines.define(&format!("LINUX{bits}"));
        }
        let is_mobile = platform.starts_with("android") || platform.starts_with("ios");
        if is_mobile && compiler_version < 340 {
            define_all(
                &mut defines,
                &["AUTOREFCOUNT", "NEXTGEN", "WEAKREF", "WEAKINTFREF"],
            );
        }
    }
    let processor: &[&str] = match (is_arm, is_64_bit) {
        (true, true) => &["CPUARM", "CPUARM64"],
        (true, false) => &["CPUARM", "CPUARM32"],
        (false, true) => &["CPUX64"],
        (false, false) => &["CPUX86", "CPU386"],
    };
    define_all(&mut defines, processor);
    if compiler_version >= 290 {
        defines.define(if is_64_bit { "CPU64BITS" } else { "CPU32BITS" });
    }
    defines
}

#[cfg(test)]
mod tests {
    use crate::syntax::name::Name;

    use super::*;

    fn is_defined(defines: &Defines, name: &str) -> bool {
        defines.is_defined(Name::new(name))
    }

    #[test]
    fn target_names_parse() {
        let parse = |text| Target::parse(text).map(|target| target.to_string());
        assert_eq!(parse("x86_64-linux").as_deref(), Some("x86_64-linux"));
        assert_eq!(parse("Win64").as_deref(), Some("x86_64-win64"));
        assert_eq!(parse("win32").as_deref(), Some("i386-win32"));
        assert_eq!(parse("OSXARM64").as_deref(), Some("aarch64-darwin"));
        assert_eq!(parse("AArch64-Darwin").as_deref(), Some("aarch64-darwin"));
        assert_eq!(
            parse("linux"),
            Some(format!("{}-linux", Target::host().processor))
        );
        for invalid in ["", "x86_64-", "foo-linux", "plan9"] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn source_directories_of_targets() {
        assert_eq!(
            Target::new("x86_64", "linux").source_words(),
            ["linux", "x86_64", "unix", "x86"]
        );
        assert_eq!(
            Target::new("aarch64", "darwin").source_words(),
            ["darwin", "aarch64", "unix", "bsd"]
        );
        assert_eq!(
            Target::new("i386", "win32").source_words(),
            ["win32", "i386", "win", "x86"]
        );
    }

    #[test]
    fn compiler_versions_parse() {
        assert_eq!(parse_compiler_version("3.2.2"), Some(30202));
        assert_eq!(parse_compiler_version("3.3.1-18382-gabc"), Some(30301));
        assert_eq!(parse_compiler_version("3.0"), Some(30000));
        assert_eq!(parse_compiler_version("x"), None);
        assert_eq!(format_compiler_version(30202), "3.2.2");
    }

    #[test]
    fn defines_depend_on_the_target() {
        let linux = free_pascal_defines(30301, &Target::new("x86_64", "linux"));
        let windows = free_pascal_defines(30202, &Target::new("x86_64", "win64"));
        assert!(is_defined(&linux, "Unix") && !is_defined(&windows, "unix"));
        assert!(is_defined(&linux, "FPC_HAS_TYPE_EXTENDED"));
        assert!(!is_defined(&windows, "FPC_HAS_TYPE_EXTENDED"));
        assert!(is_defined(&windows, "VER3_2_2") && is_defined(&windows, "MSWINDOWS"));
        assert!(!is_defined(&windows, "FPC_HAS_ANSICHAR_CHAR"));
        assert_eq!(
            linux
                .get(Name::new("fpc_fullversion"))
                .flatten()
                .map(|value| &**value),
            Some("30301")
        );

        let delphi = delphi_defines(360, "Win32");
        for name in ["VER360", "MSWINDOWS", "WIN32", "CPUX86", "UNICODE", "DCC"] {
            assert!(is_defined(&delphi, name), "{name}");
        }
        for name in ["FPC", "WINDOWS", "LCL", "WIN64"] {
            assert!(!is_defined(&delphi, name), "{name}");
        }
        assert!(is_defined(&delphi_defines(185, "Win32"), "VER180"));
        assert!(!is_defined(&delphi_defines(150, "Win32"), "UNICODE"));
    }

    /// Compares the built-in table with a real compiler: `PASCAL_FPC` is the compiler to run.
    #[test]
    #[ignore = "needs a Free Pascal installation"]
    fn defines_match_the_compiler() -> anyhow::Result<()> {
        let compiler = std::env::var("PASCAL_FPC")?;
        let has_deployment_target = std::env::var_os("MACOSX_DEPLOYMENT_TARGET").is_some();
        let mut differences = Vec::new();
        for target in ["x86_64-linux", "x86_64-win64", "x86_64-darwin"] {
            let Some(target) = Target::parse(target) else {
                continue;
            };
            let probe = super::super::toolchain::probe_compiler(
                std::path::Path::new(&compiler),
                Some(&target),
                &["-n".to_owned()],
                std::time::Duration::from_secs(20),
            )?;
            let expected = free_pascal_defines(probe.version.unwrap_or(30301), &target);
            let names = |defines: &Defines| -> std::collections::BTreeSet<String> {
                defines
                    .iter()
                    .map(|(name, value)| match value {
                        Some(value) => format!("{name}={value}"),
                        None => name.to_string(),
                    })
                    .filter(|name| !name.starts_with("fpc_has_feature_"))
                    // Can not be tested in `{$ifdef}`.
                    .filter(|name| !name.contains('-'))
                    // The compiler takes this version from the environment, and Cargo sets the
                    // variable in this workspace.
                    .filter(|name| {
                        !(has_deployment_target
                            && name.starts_with("mac_os_x_version_min_required="))
                    })
                    .collect()
            };
            let (expected, actual) = (names(&expected), names(&probe.defines));
            for name in expected.symmetric_difference(&actual) {
                differences.push(format!("{target}: {name}"));
            }
        }
        anyhow::ensure!(differences.is_empty(), "{differences:#?}");
        Ok(())
    }
}
