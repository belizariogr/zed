//! What the compiler knows when it compiles a unit: symbols, modes, and where to look for other
//! units and include files. A project has one context; its packages and the units of Free Pascal
//! are compiled with other options and have their own.

use std::{
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use serde::Serialize;

use crate::syntax::{
    ast::{CompilerMode, ModeSwitches, ParseDepth},
    preprocessor::{Defines, Dialect, ParseOptions},
};

use super::{
    compiler_options::CompilerArguments,
    delphi_names::{DelphiSources, StandInOwner, StandIns, is_related_source},
    evaluation::Variant,
    files::{
        DirectoryCache, extension, file_name, parent_directory, path_key, resolve_path,
        unit_name_of_file,
    },
    fpc_config::{CompilerConfig, InstalledUnits},
    fpc_sources::{FreePascalFiles, FreePascalSources, package_of},
    lazarus::{LazarusPackageFile, PackageDependency},
    packages::{
        EvaluatedPackage, EvaluatedPackages, PackageClosure, PackageRegistry, PackageResolver,
        common_components,
    },
    projects::LooseFileKind,
    settings::SystemEnvironment,
    target::{Target, delphi_defines, free_pascal_defines},
    toolchain::Toolchain,
};

/// Values which are computed once per key, also when several threads ask at the same time.
#[derive(Debug)]
struct Memo<Key, Value> {
    cells: Mutex<FxHashMap<Key, Arc<OnceLock<Value>>>>,
}

impl<Key, Value> Default for Memo<Key, Value> {
    fn default() -> Self {
        Self {
            cells: Mutex::default(),
        }
    }
}

impl<Key: Hash + Eq + Clone, Value: Clone> Memo<Key, Value> {
    fn get_or_init(&self, key: &Key, create: impl FnOnce() -> Value) -> Value {
        let cell = self.cells.lock().entry(key.clone()).or_default().clone();
        cell.get_or_init(create).clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextKey {
    Project {
        file: PathBuf,
        build_mode: String,
        target: String,
    },
    Package {
        file: PathBuf,
        #[serde(skip)]
        variant: Arc<Variant>,
    },
    /// Units of Free Pascal. Some packages are compiled with options of their own.
    FreePascal { target: String, package: String },
    /// Units of RAD Studio.
    DelphiLibrary { target: String },
    /// A file which belongs to no project.
    LooseFile {
        directory: PathBuf,
        #[serde(rename = "language")]
        kind: LooseFileKind,
        target: String,
    },
}

/// The files of the workspace, the last resort for what no search path leads to.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceFiles {
    /// By lowercase unit name.
    pub units: FxHashMap<String, Vec<PathBuf>>,
    /// Include files by lowercase file name.
    pub includes: FxHashMap<String, Vec<PathBuf>>,
}

/// The installed tools and libraries together with everything derived from them. All contexts
/// share one.
#[derive(Debug, Default)]
pub struct Installation {
    pub toolchain: Toolchain,
    pub system: SystemEnvironment,
    pub directories: DirectoryCache,
    pub packages: PackageRegistry,
    evaluated_packages: EvaluatedPackages,
    free_pascal_files: OnceLock<Option<Arc<FreePascalFiles>>>,
    free_pascal: Memo<Target, Option<Arc<FreePascalSources>>>,
    stand_ins: Memo<Target, Option<Arc<FreePascalSources>>>,
    delphi_sources: Memo<Target, Option<Arc<DelphiSources>>>,
    compiler_configs: Memo<Target, Arc<CompilerConfig>>,
    /// `None` after [`Self::close`]. Contexts refer to the installation, so keeping them here
    /// would otherwise keep everything alive forever.
    contexts: RwLock<Option<FxHashMap<ContextKey, Arc<CompilationContext>>>>,
    workspace_files: RwLock<Arc<WorkspaceFiles>>,
}

impl Installation {
    pub fn new(toolchain: Toolchain, system: SystemEnvironment) -> Arc<Self> {
        Arc::new(Self {
            packages: PackageRegistry::new(&toolchain),
            toolchain,
            system,
            contexts: RwLock::new(Some(FxHashMap::default())),
            ..Self::default()
        })
    }

    /// Has to be called when the installation is replaced. Contexts in use stay valid.
    pub fn close(&self) {
        *self.contexts.write() = None;
    }

    pub fn set_workspace_files(&self, files: Arc<WorkspaceFiles>) {
        *self.workspace_files.write() = files;
    }

    /// Forgets the packages and contexts which depend on a changed package file.
    pub fn package_changed(&self, file: &Path) {
        self.packages.invalidate(file);
        self.evaluated_packages.write().clear();
        if let Some(contexts) = self.contexts.write().as_mut() {
            contexts.retain(|key, _| !matches!(key, ContextKey::Package { .. }));
        }
    }

    pub fn compiler_config(&self, target: &Target) -> Arc<CompilerConfig> {
        self.compiler_configs.get_or_init(target, || {
            Arc::new(self.toolchain.compiler_config(target, &self.system))
        })
    }

    pub fn free_pascal_files(&self) -> Option<Arc<FreePascalFiles>> {
        self.free_pascal_files
            .get_or_init(|| {
                let root = self.toolchain.fpc_source_directory.as_ref()?;
                let files = FreePascalFiles::read(root);
                (!files.is_empty()).then(|| Arc::new(files))
            })
            .clone()
    }

    pub fn free_pascal(&self, target: &Target) -> Option<Arc<FreePascalSources>> {
        self.free_pascal.get_or_init(target, || {
            let files = self.free_pascal_files()?;
            let installed = self.toolchain.installed_units(
                target,
                &self.compiler_config(target),
                &self.directories,
            );
            Some(Arc::new(FreePascalSources::new(
                files,
                target.clone(),
                installed,
            )))
        })
    }

    /// The units of Free Pascal which can replace those of Delphi.
    pub fn free_pascal_stand_ins(&self, target: &Target) -> Option<Arc<FreePascalSources>> {
        self.stand_ins.get_or_init(target, || {
            Some(Arc::new(FreePascalSources::filtered(
                self.free_pascal_files()?,
                target.clone(),
                InstalledUnits::default(),
                &is_related_source,
            )))
        })
    }

    pub fn delphi_sources(&self, target: &Target) -> Option<Arc<DelphiSources>> {
        self.delphi_sources.get_or_init(target, || {
            let installation = self.toolchain.delphi.as_ref()?;
            DelphiSources::read(installation, target, &self.system, &self.directories).map(Arc::new)
        })
    }

    fn resolver(&self) -> PackageResolver<'_> {
        PackageResolver {
            toolchain: &self.toolchain,
            system: &self.system,
            registry: &self.packages,
            cache: &self.directories,
            evaluated: &self.evaluated_packages,
        }
    }

    pub fn package_closure(
        &self,
        dependencies: &[PackageDependency],
        owner_directory: &Path,
        variant: &Arc<Variant>,
        skip_design_time: bool,
    ) -> PackageClosure {
        self.resolver()
            .closure(dependencies, owner_directory, variant, skip_design_time)
    }

    /// Symbols and options every compilation with Free Pascal starts with.
    pub fn free_pascal_arguments(&self, target: &Target) -> (Defines, CompilerArguments) {
        let defines = free_pascal_defines(self.toolchain.version(), target);
        let mut arguments = self.compiler_config(target).arguments.clone();
        arguments.unit_paths.clear();
        arguments.include_paths.clear();
        (defines, arguments)
    }

    /// The symbols which are defined without any options.
    pub fn free_pascal_defines(&self, target: &Target) -> Defines {
        let (mut defines, arguments) = self.free_pascal_arguments(target);
        for change in &arguments.defines {
            change.apply(&mut defines);
        }
        defines
    }

    fn context(
        self: &Arc<Self>,
        key: ContextKey,
        create: impl FnOnce() -> ContextSettings,
    ) -> Arc<CompilationContext> {
        if let Some(context) = self
            .contexts
            .read()
            .as_ref()
            .and_then(|contexts| contexts.get(&key))
        {
            return context.clone();
        }
        let context = CompilationContext::new(self.clone(), key.clone(), create());
        match self.contexts.write().as_mut() {
            Some(contexts) => contexts.entry(key).or_insert(context).clone(),
            None => context,
        }
    }

    /// The context of a package, whose units are compiled with the options of the package.
    pub fn package_context(
        self: &Arc<Self>,
        file: &Arc<LazarusPackageFile>,
        variant: &Arc<Variant>,
    ) -> Arc<CompilationContext> {
        let key = ContextKey::Package {
            file: file.path.clone(),
            variant: variant.clone(),
        };
        self.context(key, || {
            let (package, closure) = self.resolver().package(file, variant);
            let (mut defines, mut arguments) = self.free_pascal_arguments(&variant.target);
            // The IDE passes the mode and string type before all custom options.
            arguments.mode = Some(file.options.mode);
            if file.options.ansi_strings {
                arguments.ansi_strings = Some(true);
            }
            file.options.apply_letter_switches(&mut arguments);
            arguments.extend(closure.usage_arguments());
            arguments.extend(package.options.own.arguments.clone());
            for change in &arguments.defines {
                change.apply(&mut defines);
            }
            let dialect = Dialect::FreePascal {
                version: self.toolchain.version(),
            };
            let mode = arguments.mode.unwrap_or(file.options.mode);
            let mut include_directories = package.include_directories.clone();
            for required in closure.packages.iter().rev() {
                include_directories.extend(required.usage_include_directories.iter().cloned());
            }
            ContextSettings {
                name: file.name.clone(),
                target: variant.target.clone(),
                dialect,
                mode,
                switches: arguments.switches(dialect, mode),
                letter_switches: arguments.letter_switches.clone(),
                defines: Arc::new(defines),
                base_directory: file.directory(),
                unit_directories: package.unit_directories.clone(),
                include_directories,
                unit_scopes: arguments.namespaces,
                packages: closure.packages,
                own_package: Some(package),
                missing_packages: closure.missing,
                free_pascal: self.free_pascal(&variant.target),
                ..ContextSettings::default()
            }
        })
    }

    /// The context of a file in the sources of Free Pascal.
    pub fn free_pascal_context(
        self: &Arc<Self>,
        target: &Target,
        file: &Path,
    ) -> Option<Arc<CompilationContext>> {
        let files = self.free_pascal_files()?;
        let relative = files.relative(file)?;
        let package = package_of(&relative);
        let package_arguments = files.package_arguments(package);
        let has_own_options =
            package == "rtl" || *package_arguments != CompilerArguments::default();
        let package = if has_own_options { package } else { "packages" };
        let key = ContextKey::FreePascal {
            target: target.to_string(),
            package: package.to_owned(),
        };
        Some(self.context(key, || {
            let dialect = Dialect::FreePascal {
                version: self.toolchain.version(),
            };
            let mut defines = free_pascal_defines(self.toolchain.version(), target);
            if package == "rtl"
                && (target.is_darwin()
                    || matches!(
                        target.operating_system.as_str(),
                        "aix" | "beos" | "haiku" | "openbsd" | "solaris"
                    ))
            {
                defines.define("FPC_USE_LIBC");
            }
            // The makefiles of Free Pascal pass this on the command line.
            defines.define(&target.processor);
            for change in &package_arguments.defines {
                change.apply(&mut defines);
            }
            let mode = package_arguments.mode.unwrap_or(CompilerMode::Fpc);
            let sources = self.free_pascal(target);
            ContextSettings {
                name: format!("Free Pascal ({package})"),
                target: target.clone(),
                dialect,
                mode,
                switches: package_arguments.switches(dialect, mode),
                defines: Arc::new(defines),
                base_directory: files.root.clone(),
                include_directories: match &sources {
                    Some(sources) if package == "rtl" => sources.rtl_include_directories(),
                    _ => Vec::new(),
                },
                is_free_pascal: true,
                free_pascal: sources,
                ..ContextSettings::default()
            }
        }))
    }

    /// The context of the sources of RAD Studio.
    pub fn delphi_library_context(
        self: &Arc<Self>,
        target: &Target,
    ) -> Option<Arc<CompilationContext>> {
        let sources = self.delphi_sources(target)?;
        let compiler_version = self.toolchain.delphi.as_ref()?.compiler_version;
        let key = ContextKey::DelphiLibrary {
            target: target.to_string(),
        };
        Some(self.context(key, || {
            let dialect = Dialect::Delphi { compiler_version };
            let mode = dialect.default_mode();
            ContextSettings {
                name: "RAD Studio".to_owned(),
                target: target.clone(),
                dialect,
                mode,
                switches: dialect.switches(mode),
                defines: Arc::new(delphi_defines(compiler_version, target.delphi_platform())),
                base_directory: sources.root.clone(),
                include_directories: sources.include_directories.clone(),
                unit_scopes: super::delphi_names::DEFAULT_UNIT_SCOPES
                    .iter()
                    .chain(super::delphi_names::VCL_UNIT_SCOPES)
                    .map(|scope| (*scope).to_owned())
                    .collect(),
                delphi_sources: Some(sources),
                ..ContextSettings::default()
            }
        }))
    }
}

/// The data of a [`CompilationContext`].
#[derive(Clone, Debug, Default)]
pub struct ContextSettings {
    pub name: String,
    pub target: Target,
    pub dialect: Dialect,
    pub mode: CompilerMode,
    pub switches: ModeSwitches,
    /// Letter switches from the project and the command line, for `{$IFOPT}`.
    pub letter_switches: Vec<(char, bool)>,
    pub defines: Arc<Defines>,
    /// The directory of the main source file or of the package.
    pub base_directory: PathBuf,
    /// Units listed in the project, by lowercase name.
    pub listed_units: FxHashMap<String, PathBuf>,
    /// Lowercase names of listed units whose file does not exist.
    pub dangling_units: FxHashSet<String>,
    pub unit_directories: Vec<PathBuf>,
    pub include_directories: Vec<PathBuf>,
    /// Lowercase name -> the unit used instead.
    pub unit_aliases: FxHashMap<String, String>,
    /// Prefixes to try for units which are not found.
    pub unit_scopes: Vec<String>,
    /// In the order in which they are searched.
    pub packages: Vec<Arc<EvaluatedPackage>>,
    pub missing_packages: Vec<String>,
    pub free_pascal: Option<Arc<FreePascalSources>>,
    pub delphi_sources: Option<Arc<DelphiSources>>,
    /// Sources of Free Pascal which stand in for those of RAD Studio.
    pub stand_ins: Option<Arc<FreePascalSources>>,
    /// Set for the context of a package.
    pub own_package: Option<Arc<EvaluatedPackage>>,
    /// Set for the context of Free Pascal's own units.
    pub is_free_pascal: bool,
    /// Whether to look for missing units everywhere in the workspace.
    pub searches_workspace: bool,
}

impl ContextSettings {
    fn fingerprint(&self) -> u64 {
        let mut hasher = FxHasher::default();
        self.hash_parsing(&mut hasher);
        self.base_directory.hash(&mut hasher);
        self.unit_directories.hash(&mut hasher);
        self.include_directories.hash(&mut hasher);
        self.unit_scopes.hash(&mut hasher);
        self.missing_packages.hash(&mut hasher);
        let mut units: Vec<_> = self.listed_units.iter().collect();
        units.sort();
        units.hash(&mut hasher);
        let mut aliases: Vec<_> = self.unit_aliases.iter().collect();
        aliases.sort();
        aliases.hash(&mut hasher);
        for package in &self.packages {
            package.file.path.hash(&mut hasher);
            package.unit_directories.hash(&mut hasher);
            package.include_directories.hash(&mut hasher);
            package.file_directories.hash(&mut hasher);
            package.usage_directories.hash(&mut hasher);
            package.usage_include_directories.hash(&mut hasher);
            package.missing.hash(&mut hasher);
            let mut units: Vec<_> = package.units.iter().collect();
            units.sort_by(|left, right| left.0.cmp(right.0));
            for (name, unit) in units {
                name.hash(&mut hasher);
                unit.file.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn hash_parsing(&self, hasher: &mut FxHasher) {
        self.dialect.hash(hasher);
        self.mode.hash(hasher);
        self.switches.hash(hasher);
        self.letter_switches.hash(hasher);
        self.defines.hash(hasher);
        self.include_directories.hash(hasher);
    }
}

/// How a unit was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitOrigin {
    /// `uses Name in 'file'`
    InClause,
    /// In the directory of the unit that uses it.
    SameDirectory,
    /// Listed in the project or package.
    ProjectUnit,
    SearchPath,
    Package,
    FreePascal,
    Delphi,
    /// A unit of Free Pascal or the LCL in place of the one of Delphi.
    StandIn,
    /// Like `StandIn`, but the unit declares only a part of the original.
    ApproximateStandIn,
    /// Free Pascal has the unit for other systems only: the compiler will not find it.
    OtherSystem,
    /// No search path leads to the unit, but the workspace contains a file with this name: the
    /// compiler will not find it.
    Workspace,
}

impl UnitOrigin {
    /// Whether the compiler finds the unit too.
    pub fn is_found_by_compiler(self) -> bool {
        !matches!(self, Self::OtherSystem | Self::Workspace)
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedUnit {
    pub file: PathBuf,
    /// The context in which the unit itself is compiled.
    pub context: Arc<CompilationContext>,
    pub origin: UnitOrigin,
}

/// A unit that could be added to a `uses` clause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleUnit {
    pub name: String,
    pub file: PathBuf,
    pub origin: UnitOrigin,
}

/// Processors and systems to try for units which Free Pascal does not have for the target of a
/// project: code for Windows is often opened on other systems.
const OTHER_SYSTEMS: &[(&str, &str)] = &[
    ("x86_64", "win64"),
    ("x86_64", "linux"),
    ("aarch64", "darwin"),
];

#[derive(Clone, Copy, Debug)]
enum Owner {
    This,
    Package(usize),
    FreePascal,
    /// An index into [`OTHER_SYSTEMS`].
    OtherFreePascal(usize),
    DelphiLibrary,
}

#[derive(Clone, Debug)]
struct FoundUnit {
    file: PathBuf,
    owner: Owner,
    origin: UnitOrigin,
}

#[derive(Debug, Default)]
struct FoundUnits {
    /// The state of the directory cache the entries were computed with.
    generation: u64,
    units: FxHashMap<Box<str>, Option<FoundUnit>>,
}

/// Immutable, apart from caches.
#[derive(Debug)]
pub struct CompilationContext {
    pub key: ContextKey,
    pub settings: ContextSettings,
    /// Two contexts with the same key and fingerprint are interchangeable.
    pub fingerprint: u64,
    installation: Arc<Installation>,
    found_units: RwLock<FoundUnits>,
}

impl CompilationContext {
    pub fn new(
        installation: Arc<Installation>,
        key: ContextKey,
        settings: ContextSettings,
    ) -> Arc<Self> {
        let mut hasher = rustc_hash::FxHasher::default();
        settings.fingerprint().hash(&mut hasher);
        for directory in settings
            .unit_directories
            .iter()
            .chain(&settings.include_directories)
        {
            installation
                .directories
                .listing(directory)
                .exists()
                .hash(&mut hasher);
        }
        Arc::new(Self {
            fingerprint: hasher.finish(),
            key,
            settings,
            installation,
            found_units: RwLock::default(),
        })
    }

    pub fn installation(&self) -> &Arc<Installation> {
        &self.installation
    }

    /// Contexts with the same value parse a file with the same result, provided the units used by
    /// `{$IF DECLARED(...)}` are the same. Loose files in different directories share it.
    pub fn parse_fingerprint(&self) -> u64 {
        let mut hasher = FxHasher::default();
        self.settings.hash_parsing(&mut hasher);
        self.settings.unit_directories.hash(&mut hasher);
        if !self.is_loose_file() {
            self.settings.base_directory.hash(&mut hasher);
        }
        hasher.finish()
    }

    fn is_loose_file(&self) -> bool {
        matches!(self.key, ContextKey::LooseFile { .. })
    }

    pub fn parse_options(&self, depth: ParseDepth) -> ParseOptions {
        let settings = &self.settings;
        ParseOptions {
            mode: settings.mode,
            switches: settings.switches,
            defines: settings.defines.clone(),
            depth,
            dialect: settings.dialect,
            letter_switches: settings.letter_switches.clone(),
        }
    }

    /// Whether the units of Delphi's libraries are replaced by those of Free Pascal.
    pub fn uses_stand_ins(&self) -> bool {
        self.settings.dialect.is_delphi() && self.settings.delphi_sources.is_none()
    }

    /// Units which the compiler adds in front of the `uses` clause of a unit, given the mode and
    /// switches at its start. The last one is searched first.
    pub fn implicit_units(
        &self,
        unit_name: &str,
        mode: CompilerMode,
        switches: ModeSwitches,
    ) -> Vec<&'static str> {
        if unit_name.eq_ignore_ascii_case("system") {
            return Vec::new();
        }
        if self.settings.dialect.is_delphi() {
            return if self.uses_stand_ins() {
                vec!["System", "ObjPas"]
            } else {
                vec!["System", "SysInit"]
            };
        }
        let mut units = vec!["System"];
        if switches.contains(ModeSwitches::OBJPAS) {
            units.push("ObjPas");
        }
        match mode {
            CompilerMode::MacPascal => units.push("MacPas"),
            CompilerMode::Iso => units.push("ISO7185"),
            CompilerMode::ExtendedPascal => units.extend(["ISO7185", "ExtPas"]),
            _ => {}
        }
        if switches.contains(ModeSwitches::UNICODE_STRINGS) {
            units.push("UUChar");
        }
        if switches.contains(ModeSwitches::OBJECTIVE_C) {
            units.extend(["ObjC", "ObjCBase"]);
        }
        units.retain(|unit| !unit.eq_ignore_ascii_case(unit_name));
        units
    }

    /// Finds the unit `name` used by `using_file`. `in_file` is the text of the `in` clause.
    pub fn resolve_unit(
        self: &Arc<Self>,
        using_file: &Path,
        name: &str,
        in_file: Option<&str>,
    ) -> Option<ResolvedUnit> {
        let using_directory = parent_directory(using_file);
        let found = in_file
            .and_then(|file| self.find_in_clause(&using_directory, file))
            .or_else(|| self.find_beside(&using_directory, name))
            .or_else(|| self.find_by_name(name));
        let is_certain = |found: &FoundUnit| {
            found.origin.is_found_by_compiler()
                && !matches!(
                    found.origin,
                    UnitOrigin::StandIn | UnitOrigin::ApproximateStandIn
                )
        };
        let found = match found {
            Some(found) if is_certain(&found) => found,
            uncertain => {
                let stand_in = uncertain
                    .as_ref()
                    .filter(|found| found.origin.is_found_by_compiler())
                    .cloned();
                self.find_in_same_directory(&using_directory, name)
                    .or(stand_in)
                    .or_else(|| self.find_in_workspace(using_file, name))
                    .or_else(|| self.find_stand_in(name, true))
                    .or(uncertain)?
            }
        };
        let context = self.context_of(&found);
        Some(ResolvedUnit {
            file: found.file,
            context,
            origin: found.origin,
        })
    }

    fn context_of(self: &Arc<Self>, found: &FoundUnit) -> Arc<Self> {
        let settings = &self.settings;
        match found.owner {
            Owner::This => None,
            Owner::Package(index) => settings.packages.get(index).map(|package| {
                self.installation
                    .package_context(&package.file, &self.package_variant())
            }),
            Owner::FreePascal => self
                .installation
                .free_pascal_context(&settings.target, &found.file),
            Owner::OtherFreePascal(index) => {
                OTHER_SYSTEMS.get(index).and_then(|(processor, system)| {
                    self.installation
                        .free_pascal_context(&Target::new(processor, system), &found.file)
                })
            }
            Owner::DelphiLibrary => self.installation.delphi_library_context(&settings.target),
        }
        .unwrap_or_else(|| self.clone())
    }

    /// All packages of a context are evaluated for the same variant.
    fn package_variant(&self) -> Arc<Variant> {
        if let ContextKey::Package { variant, .. } = &self.key {
            return variant.clone();
        }
        self.settings
            .packages
            .first()
            .map(|package| package.variant.clone())
            .unwrap_or_default()
    }

    fn find_in_clause(&self, using_directory: &Path, file: &str) -> Option<FoundUnit> {
        let cache = &self.installation.directories;
        [using_directory, &self.settings.base_directory]
            .iter()
            .find_map(|directory| cache.find_file(&resolve_path(directory, file)))
            .map(|file| FoundUnit {
                file,
                owner: Owner::This,
                origin: UnitOrigin::InClause,
            })
    }

    /// Free Pascal prefers units beside the one it compiles, Delphi knows only the project's.
    fn find_beside(&self, using_directory: &Path, name: &str) -> Option<FoundUnit> {
        let settings = &self.settings;
        if settings.dialect.is_delphi() {
            return None;
        }
        // The run-time library is compiled from the directory of the target, and the directories
        // contain variants of the same unit.
        if settings.is_free_pascal
            && settings
                .free_pascal
                .as_ref()
                .and_then(|sources| sources.files.relative(using_directory))
                .is_none_or(|directory| directory == "rtl" || directory.starts_with("rtl/"))
        {
            return None;
        }
        self.find_in_same_directory(using_directory, name)
    }

    fn find_in_same_directory(&self, using_directory: &Path, name: &str) -> Option<FoundUnit> {
        self.installation
            .directories
            .find_unit(using_directory, name)
            .map(|file| FoundUnit {
                file,
                owner: Owner::This,
                origin: UnitOrigin::SameDirectory,
            })
    }

    fn find_by_name(&self, name: &str) -> Option<FoundUnit> {
        let generation = self.installation.directories.generation();
        let key = name.to_lowercase();
        {
            let found = self.found_units.read();
            if found.generation == generation
                && let Some(unit) = found.units.get(key.as_str())
            {
                return unit.clone();
            }
        }
        let unit = self.search(name, &key);
        let mut found = self.found_units.write();
        if found.generation != generation {
            found.units.clear();
            found.generation = generation;
        }
        found.units.insert(key.into_boxed_str(), unit.clone());
        unit
    }

    fn search(&self, name: &str, key: &str) -> Option<FoundUnit> {
        let settings = &self.settings;
        let name = settings
            .unit_aliases
            .get(key)
            .map(String::as_str)
            .unwrap_or(name);
        let mut best = None;
        let scoped = settings
            .unit_scopes
            .iter()
            .map(|scope| format!("{scope}.{name}"));
        for candidate in std::iter::once(name.to_owned()).chain(scoped) {
            match self.search_exact(&candidate) {
                Some(found) if found.origin.is_found_by_compiler() => return Some(found),
                other => best = best.or(other),
            }
        }
        if settings.dangling_units.contains(key) {
            // The project lists a file that has moved. `resolve_unit` looks for it in the workspace
            // before anything with the same name is taken from another library.
            let in_workspace = self
                .installation
                .workspace_files
                .read()
                .units
                .contains_key(key);
            if in_workspace {
                return None;
            }
        }
        self.find_stand_in(name, false).or(best)
    }

    fn search_exact(&self, name: &str) -> Option<FoundUnit> {
        let settings = &self.settings;
        let cache = &self.installation.directories;
        let found = |file: PathBuf, owner: Owner, origin: UnitOrigin| {
            Some(FoundUnit {
                file,
                owner,
                origin,
            })
        };
        let key = name.to_lowercase();
        if let Some(package) = &settings.own_package {
            if let Some(file) = package.find_unit(cache, name) {
                return found(file, Owner::This, UnitOrigin::ProjectUnit);
            }
        } else if !settings.is_free_pascal {
            if let Some(file) = settings.listed_units.get(&key) {
                return found(file.clone(), Owner::This, UnitOrigin::ProjectUnit);
            }
            for directory in std::iter::once(&settings.base_directory)
                .chain(&settings.unit_directories)
                .filter(|directory| !directory.as_os_str().is_empty())
            {
                if let Some(file) = cache.find_unit(directory, name) {
                    return found(file, Owner::This, UnitOrigin::SearchPath);
                }
            }
        }
        // Without RAD Studio the packages of the LCL only take part through `find_stand_in`, as
        // they contain units which have nothing to do with the one of Delphi.
        if !settings.dialect.is_delphi() {
            for (index, package) in settings.packages.iter().enumerate() {
                if let Some(file) = package.find_unit(cache, name) {
                    return found(file, Owner::Package(index), UnitOrigin::Package);
                }
            }
        }
        if let Some(sources) = &settings.delphi_sources {
            if let Some(file) = sources.unit(name) {
                return found(file.clone(), Owner::DelphiLibrary, UnitOrigin::Delphi);
            }
            if let Some(file) = sources
                .library_directories
                .iter()
                .find_map(|directory| cache.find_unit(directory, name))
            {
                return found(file, Owner::This, UnitOrigin::SearchPath);
            }
        }
        let sources = settings.free_pascal.as_ref()?;
        if let Some(file) = sources
            .installed
            .source_directories
            .iter()
            .find_map(|directory| cache.find_unit(directory, name))
        {
            return found(file, Owner::This, UnitOrigin::SearchPath);
        }
        let unit = sources.unit(name, cache)?;
        if unit.is_available {
            return found(unit.file, Owner::FreePascal, UnitOrigin::FreePascal);
        }
        for (index, (processor, system)) in OTHER_SYSTEMS.iter().enumerate() {
            let target = Target::new(processor, system);
            if target != settings.target
                && let Some(sources) = self.installation.free_pascal(&target)
                && let Some(unit) = sources.unit(name, cache).filter(|unit| unit.is_available)
            {
                let owner = Owner::OtherFreePascal(index);
                return found(unit.file, owner, UnitOrigin::OtherSystem);
            }
        }
        found(unit.file, Owner::FreePascal, UnitOrigin::OtherSystem)
    }

    /// `any_library` includes the packages of Free Pascal which share names with user code.
    fn find_stand_in(&self, name: &str, any_library: bool) -> Option<FoundUnit> {
        if !self.uses_stand_ins() {
            return None;
        }
        self.with_stand_ins(|stand_ins| {
            if any_library {
                stand_ins.find_in_all_packages(name)
            } else {
                stand_ins.find(name)
            }
        })
        .map(|stand_in| FoundUnit {
            file: stand_in.file,
            owner: match stand_in.owner {
                StandInOwner::FreePascal => Owner::FreePascal,
                StandInOwner::Package(index) => Owner::Package(index),
            },
            origin: if stand_in.is_approximate {
                UnitOrigin::ApproximateStandIn
            } else {
                UnitOrigin::StandIn
            },
        })
    }

    fn with_stand_ins<Output>(&self, function: impl FnOnce(&StandIns) -> Output) -> Output {
        let cache = &self.installation.directories;
        let in_packages = |name: &str| {
            self.settings
                .packages
                .iter()
                .enumerate()
                .find_map(|(index, package)| Some((index, package.find_unit(cache, name)?)))
        };
        function(&StandIns {
            free_pascal: self.settings.stand_ins.as_deref(),
            packages: &in_packages,
        })
    }

    fn find_in_workspace(&self, using_file: &Path, name: &str) -> Option<FoundUnit> {
        if !self.settings.searches_workspace {
            return None;
        }
        let files = self.installation.workspace_files.read().clone();
        let file = nearest(files.units.get(&name.to_lowercase())?, using_file)?;
        Some(FoundUnit {
            file: file.clone(),
            owner: Owner::This,
            origin: UnitOrigin::Workspace,
        })
    }

    /// Finds the file of `{$I name}`. `unit_file` is the unit being compiled and `including_file`
    /// the file with the directive.
    pub fn find_include(
        &self,
        unit_file: &Path,
        including_file: &Path,
        name: &str,
    ) -> Option<PathBuf> {
        let cache = &self.installation.directories;
        let settings = &self.settings;
        let mut directories: Vec<&Path> = Vec::new();
        directories.extend(including_file.parent());
        directories.extend(unit_file.parent());
        // Left out for loose files, whose directory is no part of the fingerprint: otherwise all
        // library units would be parsed again for each directory with open files.
        if !settings.is_free_pascal && !self.is_loose_file() {
            directories.push(&settings.base_directory);
        }
        let in_directory = |directory: &Path| cache.find_file(&resolve_path(directory, name));
        directories
            .into_iter()
            .chain(settings.include_directories.iter().map(PathBuf::as_path))
            .find_map(in_directory)
            .or_else(|| {
                settings
                    .free_pascal
                    .as_ref()
                    .filter(|_| settings.is_free_pascal)?
                    .package_include(unit_file, name)
            })
            // Delphi searches these for include files too.
            .or_else(|| {
                settings
                    .unit_directories
                    .iter()
                    .find_map(|directory| in_directory(directory))
            })
            .or_else(|| {
                if !settings.searches_workspace {
                    return None;
                }
                let files = self.installation.workspace_files.read().clone();
                let name = name.rsplit(['/', '\\']).next()?.to_lowercase();
                nearest(files.includes.get(&name)?, including_file).cloned()
            })
    }

    /// Finds the file of `{$R name}`.
    pub fn find_resource(&self, unit_file: &Path, name: &str) -> Option<PathBuf> {
        let name = match name.strip_prefix('*') {
            Some(rest) => format!("{}{rest}", super::files::file_stem(unit_file)),
            None => name.to_owned(),
        };
        self.find_include(unit_file, unit_file, &name)
    }

    /// Whether the search path leads to a file, that is whether the project compiles it when some
    /// unit uses it.
    pub fn reaches(&self, file: &Path) -> bool {
        let settings = &self.settings;
        let directory = path_key(&parent_directory(file));
        let is_directory = |candidate: &PathBuf| path_key(candidate) == directory;
        if is_directory(&settings.base_directory)
            || settings.unit_directories.iter().any(is_directory)
        {
            return true;
        }
        if extension(file) == "inc" {
            return settings.include_directories.iter().any(is_directory);
        }
        let name = file_name(file);
        unit_name_of_file(&name)
            .and_then(|unit| settings.listed_units.get(&unit.to_lowercase()))
            .is_some_and(|listed| path_key(listed) == path_key(file))
    }

    /// Every unit which can be used, each name once. The list is long and not sorted.
    pub fn visible_units(&self) -> Vec<VisibleUnit> {
        let settings = &self.settings;
        let cache = &self.installation.directories;
        let mut units = UnitCollector::default();
        if let Some(package) = &settings.own_package {
            units.add_package(cache, package, UnitOrigin::ProjectUnit);
        }
        for (key, file) in &settings.listed_units {
            let name = file_name(file);
            let name = unit_name_of_file(&name).unwrap_or(key);
            units.add(name, file.clone(), UnitOrigin::ProjectUnit);
        }
        if !settings.is_free_pascal {
            units.add_directory(cache, &settings.base_directory, UnitOrigin::SearchPath);
        }
        for directory in &settings.unit_directories {
            units.add_directory(cache, directory, UnitOrigin::SearchPath);
        }
        if !settings.dialect.is_delphi() {
            for package in &settings.packages {
                units.add_package(cache, package, UnitOrigin::Package);
            }
        }
        if let Some(sources) = &settings.delphi_sources {
            for (name, file) in sources.units() {
                units.add(name, file.clone(), UnitOrigin::Delphi);
            }
            for directory in &sources.library_directories {
                units.add_directory(cache, directory, UnitOrigin::SearchPath);
            }
        }
        if let Some(sources) = &settings.free_pascal {
            for directory in &sources.installed.source_directories {
                units.add_directory(cache, directory, UnitOrigin::SearchPath);
            }
            for (name, file) in sources.available_units() {
                units.add(name, file, UnitOrigin::FreePascal);
            }
        }
        if self.uses_stand_ins() {
            for (name, stand_in) in self.with_stand_ins(|stand_ins| stand_ins.known_units()) {
                units.add(
                    name,
                    stand_in.file,
                    if stand_in.is_approximate {
                        UnitOrigin::ApproximateStandIn
                    } else {
                        UnitOrigin::StandIn
                    },
                );
            }
        }
        units.units
    }
}

/// Of several files with one name, the one nearest to the file that refers to it.
fn nearest<'a>(files: &'a [PathBuf], using_file: &Path) -> Option<&'a PathBuf> {
    files
        .iter()
        .filter(|file| *file != using_file)
        // The first of several equally near files.
        .rev()
        .max_by_key(|file| common_components(file, using_file))
}

#[derive(Default)]
struct UnitCollector {
    seen: FxHashSet<String>,
    units: Vec<VisibleUnit>,
}

impl UnitCollector {
    fn add(&mut self, name: &str, file: PathBuf, origin: UnitOrigin) {
        if self.seen.insert(name.to_lowercase()) {
            self.units.push(VisibleUnit {
                name: name.to_owned(),
                file,
                origin,
            });
        }
    }

    fn add_directory(&mut self, cache: &DirectoryCache, directory: &Path, origin: UnitOrigin) {
        for file in cache.listing(directory).unit_files() {
            if let Some(name) = unit_name_of_file(file) {
                self.add(name, directory.join(file), origin);
            }
        }
    }

    fn add_package(
        &mut self,
        cache: &DirectoryCache,
        package: &EvaluatedPackage,
        origin: UnitOrigin,
    ) {
        // The names in the list have the case of the declaration, files are often lowercase.
        for unit in package.units.values() {
            let file = package
                .find_unit(cache, &unit.name)
                .unwrap_or_else(|| unit.file.clone());
            self.add(&unit.name, file, origin);
        }
        for directory in package
            .unit_directories
            .iter()
            .chain(&package.usage_directories)
        {
            self.add_directory(cache, directory, origin);
        }
    }
}
