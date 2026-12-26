//! Finds the source file of every unit of Free Pascal. Installations contain compiled units only
//! and those do not tell where they came from, so the choice between the variants for different
//! systems follows the rules of CodeTools (`fpcsrcrules.inc`).

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
    sync::Arc,
};

use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    compiler_options::CompilerArguments,
    files::{
        DirectoryCache, WalkOptions, file_name, read_text, resolve_path, unit_name_of_file,
        walk_files,
    },
    fpc_config::InstalledUnits,
    target::Target,
};

const MAXIMUM_DEPTH: usize = 9;
const MAXIMUM_DIRECTORIES: usize = 20_000;

/// Directories of `packages` whose name differs from the one of the installed package.
const PACKAGE_DIRECTORIES: &[(&str, &str)] = &[
    ("libxml2", "packages/libxml"),
    ("gst", "packages/gstreamer"),
    ("rsvg", "packages/librsvg"),
    ("utils-pas2js", "utils/pas2js"),
];

struct Rule {
    /// `*` or words of [`Target::source_words`].
    targets: &'static [&'static str],
    score: i32,
    prefixes: &'static [&'static str],
}

const RULES: &[Rule] = &[
    Rule {
        targets: &["*"],
        score: 100,
        prefixes: &["rtl", "packages/fcl-"],
    },
    Rule {
        targets: &["*"],
        score: 1,
        prefixes: &[
            "rtl/objpas",
            "packages",
            "packages/fv",
            "packages/ncurses",
            "packages/hash",
        ],
    },
    Rule {
        targets: &["*"],
        score: -10,
        prefixes: &[
            "tests",
            "packages/libgbafpc/examples",
            "packages/ptc/examples",
            "packages/ncurses/examples",
            "packages/libndsfpc/examples",
            "packages/regexpr/src/old",
            "packages/amunits/src/otherlibs",
            "packages/httpd20/examples",
            "packages/httpd22/examples",
            "packages/cocoaint/utils/cocoa-skel/src",
            "packages/fcl-base/src/wince",
            // Contains stand-ins for `gdbint`. The rules of CodeTools choose them by mistake.
            "packages/ide",
        ],
    },
    Rule {
        targets: &["wince"],
        score: 10,
        prefixes: &[
            "rtl/wince",
            "packages/winceunits",
            "packages/fcl-base/src/wince",
        ],
    },
    Rule {
        targets: &["win32", "win64"],
        score: -10,
        prefixes: &["packages/winceunits"],
    },
    Rule {
        targets: &["win"],
        score: -10,
        prefixes: &["packages/winunits-base"],
    },
    Rule {
        targets: &["unix"],
        score: 105,
        prefixes: &["packages/libc"],
    },
    Rule {
        targets: &["netware"],
        score: 10,
        prefixes: &["rtl/netwlibc"],
    },
    Rule {
        targets: &["jvm"],
        score: 10,
        prefixes: &["rtl/java"],
    },
    Rule {
        targets: &["wasicommon"],
        score: 10,
        prefixes: &["rtl/wasicommon"],
    },
    Rule {
        targets: &["wasicommon"],
        score: 1,
        prefixes: &["rtl/embedded"],
    },
];

/// Directory names which mean that the files are for one system.
const SYSTEM_WORDS: &[&str] = &[
    "aix",
    "amicommon",
    "amiga",
    "android",
    "aros",
    "atari",
    "beos",
    "bsd",
    "darwin",
    "dragonfly",
    "embedded",
    "emx",
    "freebsd",
    "freertos",
    "gba",
    "go32v2",
    "haiku",
    "human68k",
    "ios",
    "iphonesim",
    "java",
    "linux",
    "macos",
    "macosclassic",
    "macosx",
    "morphos",
    "msdos",
    "msxdos",
    "nativent",
    "nds",
    "netbsd",
    "netware",
    "netwcomn",
    "netwlibc",
    "openbsd",
    "os2",
    "os2commn",
    "palmos",
    "ps1",
    "qnx",
    "sinclairql",
    "solaris",
    "symbian",
    "unix",
    "wasi",
    "wasicommon",
    "wasip1",
    "wasip1threads",
    "wasip2",
    "watcom",
    "wii",
    "win",
    "win16",
    "win32",
    "win64",
    "wince",
    "zxspectrum",
];

/// Packages for one family of systems which do not declare it in a way read here.
const SYSTEM_PACKAGES: &[(&str, &str)] = &[
    ("ami-extra", "amiga"),
    ("libgbafpc", "gba"),
    ("libndsfpc", "nds"),
    ("libogcfpc", "wii"),
    ("palmunits", "palmos"),
    ("winunits-base", "win"),
    ("winunits-jedi", "win"),
];

const UNIX_SYSTEM_SET: &[&str] = &[
    "linux",
    "freebsd",
    "netbsd",
    "openbsd",
    "darwin",
    "qnx",
    "beos",
    "solaris",
    "haiku",
    "iphonesim",
    "ios",
    "aix",
    "android",
    "dragonfly",
];

/// The files below a Free Pascal source directory. They are the same for all targets.
#[derive(Debug)]
pub struct FreePascalFiles {
    pub root: PathBuf,
    /// Relative to `root`, with `/`.
    files: Vec<Box<str>>,
    /// Lowercase file name -> indexes in `files`.
    by_name: FxHashMap<Box<str>, Vec<u32>>,
    package_arguments: RwLock<FxHashMap<String, Arc<CompilerArguments>>>,
}

impl FreePascalFiles {
    pub fn read(root: &Path) -> Self {
        let result = walk_files(
            root,
            &WalkOptions {
                maximum_depth: MAXIMUM_DEPTH,
                maximum_directories: MAXIMUM_DIRECTORIES,
                enter_directory: &|name| {
                    !name.starts_with(['.', '~']) && !matches!(name, "CVS" | "backup")
                },
                accept_file: &|name| {
                    unit_name_of_file(name).is_some()
                        || name
                            .rsplit_once('.')
                            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("inc"))
                },
            },
        );
        let files: Vec<Box<str>> = result
            .files
            .into_iter()
            .map(String::into_boxed_str)
            .collect();
        let mut by_name: FxHashMap<Box<str>, Vec<u32>> = FxHashMap::default();
        for (index, file) in files.iter().enumerate() {
            by_name
                .entry(base_name(file).to_lowercase().into_boxed_str())
                .or_default()
                .push(index as u32);
        }
        Self {
            root: root.to_path_buf(),
            files,
            by_name,
            package_arguments: RwLock::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The path relative to the root, with `/`.
    pub fn relative(&self, file: &Path) -> Option<String> {
        let relative = file.strip_prefix(&self.root).ok()?;
        let parts: Vec<_> = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect();
        Some(parts.join("/"))
    }

    /// The options `fpmake.pp` passes to the compiler for the units of a package, as
    /// `packages/fcl-css`.
    pub fn package_arguments(&self, package: &str) -> Arc<CompilerArguments> {
        if let Some(arguments) = self.package_arguments.read().get(package) {
            return arguments.clone();
        }
        // The options of these depend on how the GNU debugger is linked.
        let is_dynamic = matches!(package, "packages/ide" | "packages/gdbint");
        let mut arguments = CompilerArguments::default();
        if package.starts_with("packages/")
            && !is_dynamic
            && let Ok(text) = read_text(&self.root.join(package).join("fpmake.pp"))
        {
            for line in text.lines() {
                let line = line.trim_start();
                if line.starts_with("//") {
                    continue;
                }
                if let Some((_, option)) = line.split_once("P.Options.Add('")
                    && let Some((option, _)) = option.split_once("')")
                    && option.starts_with(['-'])
                    && matches!(option.as_bytes().get(1), Some(b'S' | b'd' | b'M'))
                {
                    arguments.add(option);
                }
            }
        }
        self.package_arguments
            .write()
            .entry(package.to_owned())
            .or_insert_with(|| Arc::new(arguments))
            .clone()
    }
}

fn base_name(file: &str) -> &str {
    file.rsplit('/').next().unwrap_or(file)
}

fn directory_name(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// `packages/fcl-json`, `utils/pas2js`, `rtl` or `compiler`.
pub fn package_of(relative_file: &str) -> &str {
    let mut separators = relative_file.match_indices('/').map(|(index, _)| index);
    let first = separators.next().unwrap_or(0);
    let end = match relative_file.get(..first) {
        Some("packages" | "utils") => separators.next().unwrap_or(first),
        _ => first,
    };
    relative_file.get(..end).unwrap_or_default()
}

#[derive(Clone, Copy, Debug)]
struct SourceUnit {
    file: u32,
    is_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreePascalUnit {
    pub file: PathBuf,
    /// Whether the unit exists for the target. The file of another system is still better than
    /// nothing when someone wants to read it.
    pub is_available: bool,
}

/// The units of Free Pascal for one target.
#[derive(Debug)]
pub struct FreePascalSources {
    pub files: Arc<FreePascalFiles>,
    pub target: Target,
    pub installed: InstalledUnits,
    units: FxHashMap<Box<str>, SourceUnit>,
    /// Lowercase names with a scope, as `system.sysutils`, and the unit they stand for.
    aliases: FxHashMap<Box<str>, Box<str>>,
    /// Names with the case used in code. File names are lowercase.
    display_names: FxHashMap<Box<str>, Box<str>>,
}

struct Scoring<'a> {
    words: Vec<&'a str>,
    foreign_words: Vec<&'static str>,
}

impl<'a> Scoring<'a> {
    fn new(target: &'a Target) -> Self {
        let words = target.source_words();
        let foreign_words = SYSTEM_WORDS
            .iter()
            .filter(|word| !words.contains(word) && !is_shared_directory(word, target))
            .copied()
            .collect();
        Self {
            words,
            foreign_words,
        }
    }

    fn directory(&self, file: &str) -> i32 {
        directory_words(file)
            .filter(|word| self.words.contains(word))
            .count() as i32
    }

    fn rules(&self, file: &str) -> i32 {
        let file = file.to_ascii_lowercase();
        RULES
            .iter()
            .filter(|rule| {
                rule.targets
                    .iter()
                    .any(|target| *target == "*" || self.words.contains(target))
            })
            .map(|rule| {
                let matches = rule
                    .prefixes
                    .iter()
                    .filter(|prefix| file.starts_with(**prefix))
                    .count();
                rule.score * matches as i32
            })
            .sum()
    }

    fn is_foreign(&self, file: &str) -> bool {
        directory_words(file).any(|word| self.foreign_words.contains(&word))
    }
}

/// Directories for one system which others use as well.
fn is_shared_directory(word: &str, target: &Target) -> bool {
    match word {
        "macosx" | "darwin" => target.is_darwin(),
        "win32" => target.is_windows(),
        "wasi" => target.operating_system.starts_with("wasi"),
        "amicommon" => matches!(
            target.operating_system.as_str(),
            "amiga" | "aros" | "morphos"
        ),
        "netwcomn" => target.operating_system.starts_with("netw"),
        "os2commn" => matches!(target.operating_system.as_str(), "os2" | "emx"),
        "java" => target.processor == "jvm",
        _ => false,
    }
}

fn directory_words(file: &str) -> impl Iterator<Item = &str> {
    directory_name(file)
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
}

impl FreePascalSources {
    pub fn new(files: Arc<FreePascalFiles>, target: Target, installed: InstalledUnits) -> Self {
        Self::filtered(files, target, installed, &|_| true)
    }

    /// Considers only files with an accepted relative path.
    pub fn filtered(
        files: Arc<FreePascalFiles>,
        target: Target,
        installed: InstalledUnits,
        accept: &dyn Fn(&str) -> bool,
    ) -> Self {
        let scoring = Scoring::new(&target);
        let knows_installed_units = !installed.units.is_empty();
        let mut best: FxHashMap<Box<str>, (i32, u32)> = FxHashMap::default();
        let mut wrappers = Vec::new();
        for (index, file) in files.files.iter().enumerate() {
            let Some(name) = unit_name_of_file(base_name(file)) else {
                continue;
            };
            if name.eq_ignore_ascii_case("fpmake") || !accept(file) {
                continue;
            }
            if file.contains("/namespaced/") {
                wrappers.push((name, index as u32));
                continue;
            }
            let key = name.to_lowercase().into_boxed_str();
            let mut score = scoring.directory(file) + scoring.rules(file);
            if scoring.is_foreign(file) {
                score -= 50;
            }
            if let Some(package) = installed.units.get(&*key)
                && is_in_package(file, &file_name(package))
            {
                score += 1000;
            }
            let candidate = (score, index as u32);
            // Files are sorted, so the higher index is the greater path, which wins a tie.
            best.entry(key)
                .and_modify(|current| *current = candidate.max(*current))
                .or_insert(candidate);
        }

        let mut foreign_packages: FxHashMap<&str, bool> = FxHashMap::default();
        let mut units: FxHashMap<Box<str>, SourceUnit> = FxHashMap::default();
        for (key, (_, index)) in best {
            let Some(file) = files.files.get(index as usize) else {
                continue;
            };
            let is_available = if knows_installed_units {
                installed.units.contains_key(&*key)
            } else {
                let package = package_of(file);
                (package == "rtl" || package.starts_with("packages/"))
                    && !scoring.is_foreign(file)
                    && !directory_words(file)
                        .any(|word| matches!(word, "examples" | "example" | "tests" | "demo"))
                    && !*foreign_packages
                        .entry(package)
                        .or_insert_with(|| is_foreign_package(&files.root, package, &target))
            };
            units.insert(
                key,
                SourceUnit {
                    file: index,
                    is_available,
                },
            );
        }

        let mut aliases = FxHashMap::default();
        let mut display_names = FxHashMap::default();
        for (name, index) in wrappers {
            let key = name.to_lowercase();
            if units.contains_key(key.as_str()) {
                continue;
            }
            // Nearly always the unit is the name without the scope, which saves reading 2700 files.
            let unit =
                suffixes(name).find(|suffix| units.contains_key(suffix.to_lowercase().as_str()));
            let canonical: Box<str> = match unit {
                Some(unit) => {
                    let canonical = unit.to_lowercase().into_boxed_str();
                    display_names
                        .entry(canonical.clone())
                        .or_insert_with(|| Box::from(unit));
                    canonical
                }
                None => match files
                    .files
                    .get(index as usize)
                    .and_then(|file| included_unit(&files.root.join(&**file)))
                {
                    Some(unit) if units.contains_key(unit.as_str()) => unit.into_boxed_str(),
                    _ => continue,
                },
            };
            aliases.insert(key.into_boxed_str(), canonical);
        }
        Self {
            files,
            target,
            installed,
            units,
            aliases,
            display_names,
        }
    }

    /// `name` may have a scope as in `System.SysUtils`, which leads to the unit without it.
    pub fn unit(&self, name: &str, cache: &DirectoryCache) -> Option<FreePascalUnit> {
        let key = name.to_lowercase();
        if let Some(unit) = self.units.get(key.as_str()) {
            return Some(self.source(unit));
        }
        if let Some(canonical) = self.aliases.get(key.as_str())
            && let Some(unit) = self.units.get(canonical)
        {
            let mut unit = self.source(unit);
            unit.is_available &=
                self.installed.units.is_empty() || self.installed.units.contains_key(&key);
            return Some(unit);
        }
        self.unit_of_separate_package(&key, cache)
            .map(|file| FreePascalUnit {
                file,
                is_available: true,
            })
    }

    /// Like [`Self::unit`] for a unit that must be in one of the given top directories.
    pub fn unit_matching(
        &self,
        name: &str,
        accept: impl Fn(&str) -> bool,
    ) -> Option<FreePascalUnit> {
        let unit = self.units.get(name.to_lowercase().as_str())?;
        let file = self.files.files.get(unit.file as usize)?;
        accept(file).then(|| self.source(unit))
    }

    fn source(&self, unit: &SourceUnit) -> FreePascalUnit {
        let file = self.files.files.get(unit.file as usize);
        FreePascalUnit {
            file: resolve_path(&self.files.root, file.map_or("", |file| &**file)),
            is_available: unit.is_available,
        }
    }

    /// Packages installed with fppkg keep the directory of their sources in a file.
    fn unit_of_separate_package(&self, name: &str, cache: &DirectoryCache) -> Option<PathBuf> {
        let directory = self.installed.units.get(name)?;
        if let Some(file) = cache.find_unit(directory, name) {
            return Some(file);
        }
        let package = file_name(directory);
        let target_directory = directory.parent()?;
        let root = target_directory.parent()?.parent()?;
        let description = root
            .join("fpmkinst")
            .join(file_name(target_directory))
            .join(format!("{package}.fpm"));
        let text = read_text(&description).ok()?;
        let source = text
            .lines()
            .find_map(|line| line.strip_prefix("SourcePath="))
            .filter(|path| !path.trim().is_empty())?;
        let source = resolve_path(root, source);
        let mut directories = vec![source];
        for _ in 0..3 {
            if let Some(file) = directories
                .iter()
                .find_map(|directory| cache.find_unit(directory, name))
            {
                return Some(file);
            }
            directories = directories
                .iter()
                .flat_map(|directory| cache.expand_directories(&directory.join("*")))
                .collect();
        }
        None
    }

    /// Names and files of all units which exist for the target.
    pub fn available_units(&self) -> impl Iterator<Item = (&str, PathBuf)> {
        self.units
            .iter()
            .filter(|(_, unit)| unit.is_available)
            .filter_map(|(key, unit)| {
                let file = self.files.files.get(unit.file as usize)?;
                let name = match self.display_names.get(key) {
                    Some(name) => name,
                    None => unit_name_of_file(base_name(file))?,
                };
                Some((name, resolve_path(&self.files.root, file)))
            })
    }

    /// The directories in which the units of the run-time library find their include files.
    pub fn rtl_include_directories(&self) -> Vec<PathBuf> {
        let system = self.target.operating_system.as_str();
        let processor = self.target.processor.as_str();
        let family = self.target.source_system();
        let second = self.target.second_source_system();
        let mut names = vec![system.to_owned()];
        if self.target.is_darwin() {
            names.push("darwin".to_owned());
        }
        names.extend(["inc".to_owned(), processor.to_owned(), family.to_owned()]);
        if let Some(second) = second {
            names.push(second.to_owned());
            names.push(format!("{second}/{processor}"));
        }
        if self.target.is_darwin() {
            names.push(format!("darwin/{processor}"));
        }
        names.push(format!("{system}/{processor}"));
        if self.target.is_windows() {
            names.push(format!("{system}/wininc"));
            names.push("win/wininc".to_owned());
        }
        if matches!(system, "amiga" | "aros" | "morphos") {
            names.push("amicommon".to_owned());
        }
        if let Some(generic) = self.target.source_processor() {
            names.push(generic.to_owned());
        }
        names.extend(
            ["objpas", "objpas/sysutils", "objpas/classes", "inc/graph"].map(str::to_owned),
        );
        let mut seen = FxHashSet::default();
        names.retain(|name| seen.insert(name.clone()));
        names
            .into_iter()
            .map(|name| resolve_path(&self.files.root, &format!("rtl/{name}")))
            .filter(|directory| directory.is_dir())
            .collect()
    }

    /// An include file of the package which contains `unit_file`. The packages pass different
    /// include directories to the compiler for each target; the score of the directory leads to
    /// the same files.
    pub fn package_include(&self, unit_file: &Path, name: &str) -> Option<PathBuf> {
        let relative = self.files.relative(unit_file)?;
        let package = package_of(&relative);
        if package.is_empty() || package == "rtl" {
            return None;
        }
        let mut name = name.replace('\\', "/").to_lowercase();
        if name == "gdbver.inc" {
            // Written when the package is built. This is what it is copied from without a debugger.
            name = "gdbver_nogdb.inc".to_owned();
        }
        let scoring = Scoring::new(&self.target);
        let best = self
            .files
            .by_name
            .get(base_name(&name))?
            .iter()
            .filter_map(|index| Some((*index, self.files.files.get(*index as usize)?)))
            .filter(|(_, file)| {
                package_of(file) == package
                    && (!name.contains('/') || {
                        let file = file.to_lowercase();
                        file.ends_with(name.trim_start_matches(['.', '/']))
                    })
            })
            .max_by_key(|(index, file)| {
                (
                    !scoring.is_foreign(file),
                    scoring.directory(file) + scoring.rules(file),
                    Reverse(*index),
                )
            })?;
        Some(resolve_path(&self.files.root, best.1))
    }

    pub fn unit_count(&self) -> usize {
        self.units.len()
    }

    /// Relative path of the source of a unit, for tests against an installation.
    pub fn relative_source(&self, name: &str) -> Option<&str> {
        let unit = self.units.get(name.to_lowercase().as_str())?;
        self.files.files.get(unit.file as usize).map(|file| &**file)
    }
}

fn is_in_package(file: &str, package: &str) -> bool {
    if package == "rtl" {
        return file.starts_with("rtl/");
    }
    let directory = PACKAGE_DIRECTORIES
        .iter()
        .find(|(name, _)| *name == package)
        .map(|(_, directory)| *directory);
    match directory {
        Some(directory) => package_of(file) == directory,
        None => package_of(file)
            .strip_prefix("packages/")
            .is_some_and(|name| name.eq_ignore_ascii_case(package)),
    }
}

/// `A.B.C` -> `B.C`, `C`
fn suffixes(name: &str) -> impl Iterator<Item = &str> {
    name.match_indices('.')
        .filter_map(|(index, _)| name.get(index + 1..))
}

/// The unit a wrapper `unit System.SysUtils; {$DEFINE FPC_DOTTEDUNITS} {$i sysutils.pp}` includes.
fn included_unit(file: &Path) -> Option<String> {
    let text = read_text(file).ok()?.to_lowercase();
    let after = ["{$i ", "{$include "]
        .iter()
        .find_map(|directive| Some(text.split_once(directive)?.1))?;
    let (name, _) = after.split_once('}')?;
    unit_name_of_file(name.trim().trim_matches('\'')).map(str::to_owned)
}

fn is_foreign_package(root: &Path, package: &str, target: &Target) -> bool {
    let words = target.source_words();
    if let Some((_, system)) = SYSTEM_PACKAGES
        .iter()
        .find(|(name, _)| package.strip_prefix("packages/") == Some(name))
    {
        return !words.contains(system);
    }
    if !package.starts_with("packages/") {
        return false;
    }
    read_text(&root.join(package).join("fpmake.pp"))
        .is_ok_and(|text| !is_supported_by_package(&text, &target.operating_system))
}

/// Evaluates assignments like `P.OSes := AllUnixOSes + [win32] - [qnx];`.
fn is_supported_by_package(fpmake: &str, system: &str) -> bool {
    let mut supported = true;
    let mut is_conditional = false;
    for line in fpmake.lines() {
        let line = line.trim().to_ascii_lowercase();
        let was_conditional = std::mem::replace(&mut is_conditional, line.starts_with("if "));
        let Some(expression) = line
            .strip_prefix("p.oses")
            .and_then(|rest| rest.trim_start().strip_prefix(":="))
        else {
            continue;
        };
        if was_conditional {
            continue;
        }
        let mut value = false;
        let mut is_added = true;
        let mut rest = expression.split("//").next().unwrap_or_default().trim();
        while let Some(first) = rest.chars().next() {
            let (term_contains, length) = if first == '[' {
                let end = rest.find(']').unwrap_or(rest.len());
                let contains = rest
                    .get(1..end)
                    .unwrap_or_default()
                    .split(',')
                    .any(|name| name.trim() == system);
                (contains, end + 1)
            } else if first.is_ascii_alphabetic() {
                let end = rest
                    .find(|character: char| !character.is_ascii_alphanumeric() && character != '.')
                    .unwrap_or(rest.len());
                let contains = match rest.get(..end).unwrap_or_default() {
                    "p.oses" => supported,
                    "allunixoses" => UNIX_SYSTEM_SET.contains(&system),
                    "allbsdoses" => matches!(
                        system,
                        "freebsd"
                            | "netbsd"
                            | "openbsd"
                            | "darwin"
                            | "iphonesim"
                            | "ios"
                            | "dragonfly"
                    ),
                    "allwindowsoses" => matches!(system, "win32" | "win64" | "wince"),
                    "allamigalikeoses" => matches!(system, "amiga" | "aros" | "morphos"),
                    // A constant declared elsewhere in the file.
                    _ => is_added,
                };
                (contains, end)
            } else {
                match first {
                    '+' => is_added = true,
                    '-' => is_added = false,
                    _ => {}
                }
                rest = rest.get(first.len_utf8()..).unwrap_or_default();
                continue;
            };
            if term_contains {
                value = is_added;
            }
            rest = rest.get(length..).unwrap_or_default();
        }
        supported = value;
    }
    supported
}

/// The root of the Free Pascal sources which contain `file`, if any.
pub fn find_source_root(file: &Path) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .find(|directory| directory.join("rtl/inc/systemh.inc").is_file())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{super::files::parent_directory, *};

    fn write(root: &Path, files: &[(&str, &str)]) -> std::io::Result<()> {
        for (name, text) in files {
            let path = resolve_path(root, name);
            fs::create_dir_all(parent_directory(&path))?;
            fs::write(path, text)?;
        }
        Ok(())
    }

    #[test]
    fn units_depend_on_the_target() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        write(
            root,
            &[
                ("rtl/unix/sysutils.pp", ""),
                ("rtl/win/sysutils.pp", ""),
                ("rtl/unix/baseunix.pp", ""),
                ("rtl/win32/windows.pp", ""),
                ("rtl/win64/windows.pp", ""),
                ("rtl/wince/windows.pp", ""),
                ("rtl/objpas/classes/classes.inc", ""),
                ("rtl/objpas/math.pp", ""),
                ("rtl/unix/classes.pp", ""),
                ("rtl/namespaced/common/System.SysUtils.pp", ""),
                (
                    "rtl/namespaced/common/Odd.Name.pp",
                    "unit Odd.Name; {$i math.pp}",
                ),
                ("packages/fv/src/dialogs.pas", ""),
                ("packages/winunits-base/src/activex.pp", ""),
                ("packages/x11/src/xlib.pp", ""),
                (
                    "packages/x11/fpmake.pp",
                    "P.OSes := AllUnixOSes-[qnx];\nif X then\n P.OSes := P.OSes - [linux];",
                ),
                ("packages/x11/src/unix/a.inc", ""),
                ("packages/x11/src/win/a.inc", ""),
                ("tests/sysutils.pp", ""),
            ],
        )?;
        let files = Arc::new(FreePascalFiles::read(root));
        let cache = DirectoryCache::default();
        let sources = |target: &str| {
            FreePascalSources::new(
                files.clone(),
                Target::parse(target).unwrap_or_default(),
                InstalledUnits::default(),
            )
        };
        let linux = sources("x86_64-linux");
        let windows = sources("win64");
        let source = |sources: &FreePascalSources, name: &str| {
            sources.unit(name, &cache).map(|unit| {
                (
                    files.relative(&unit.file).unwrap_or_default(),
                    unit.is_available,
                )
            })
        };
        for (name, on_linux, on_windows) in [
            (
                "SysUtils",
                ("rtl/unix/sysutils.pp", true),
                ("rtl/win/sysutils.pp", true),
            ),
            (
                "system.sysutils",
                ("rtl/unix/sysutils.pp", true),
                ("rtl/win/sysutils.pp", true),
            ),
            (
                "Odd.Name",
                ("rtl/objpas/math.pp", true),
                ("rtl/objpas/math.pp", true),
            ),
            (
                "BaseUnix",
                ("rtl/unix/baseunix.pp", true),
                ("rtl/unix/baseunix.pp", false),
            ),
            (
                "ActiveX",
                ("packages/winunits-base/src/activex.pp", false),
                ("packages/winunits-base/src/activex.pp", true),
            ),
            (
                "xlib",
                ("packages/x11/src/xlib.pp", true),
                ("packages/x11/src/xlib.pp", false),
            ),
        ] {
            let owned = |(path, is_available): (&str, bool)| Some((path.to_owned(), is_available));
            assert_eq!(source(&linux, name), owned(on_linux), "{name}");
            assert_eq!(source(&windows, name), owned(on_windows), "{name}");
        }
        assert_eq!(
            source(&windows, "windows"),
            Some(("rtl/win64/windows.pp".to_owned(), true))
        );
        assert!(source(&linux, "windows").is_some_and(|(_, is_available)| !is_available));
        assert_eq!(source(&linux, "nothing"), None);
        let include = linux
            .package_include(&root.join("packages/x11/src/xlib.pp"), "A.inc")
            .and_then(|file| files.relative(&file));
        assert_eq!(include.as_deref(), Some("packages/x11/src/unix/a.inc"));
        assert!(linux.available_units().any(|(name, _)| name == "SysUtils"));
        Ok(())
    }

    #[test]
    fn packages_are_the_first_directories() {
        for (file, package) in [
            ("packages/fcl-json/src/a.pp", "packages/fcl-json"),
            ("rtl/inc/a.inc", "rtl"),
            ("fpmake.pp", ""),
            ("utils/x.pp", "utils"),
        ] {
            assert_eq!(package_of(file), package);
        }
        assert!(is_supported_by_package("P.OSes:=[Linux];", "linux"));
        assert!(!is_supported_by_package("P.OSes:=[Linux];", "win32"));
        assert!(is_supported_by_package(
            "P.OSes := MyOSes - [qnx];",
            "win32"
        ));
    }
}
