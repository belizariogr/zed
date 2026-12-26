//! Finds Lazarus packages by name and evaluates them for the target of a project.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    compiler_options::CompilerArguments,
    evaluation::{
        EvaluatedOptions, EvaluatedPaths, EvaluationContext, Evaluator, OptionsOwner, Variant,
        push_unique,
    },
    files::{
        DirectoryCache, extension, file_stem, map_in_parallel, parent_directory, read_text,
        resolve_path,
    },
    lazarus::{LazarusPackageFile, PackageDependency},
    macros::{MacroTable, expand_macros},
    toolchain::Toolchain,
    xml::{XmlFile, attribute, child, list_items, value},
};

/// One entry of the package links of the IDE.
#[derive(Clone, Debug)]
struct PackageLink {
    file: PathBuf,
    version: Vec<u32>,
    last_used: String,
}

impl LazarusPackageFile {
    pub fn owner(&self) -> OptionsOwner<'_> {
        OptionsOwner::Package {
            file: &self.path,
            name: &self.name,
            version: self.version,
            usage: &self.usage,
        }
    }
}

/// All packages the IDE and the workspace know, loaded when they are needed.
#[derive(Debug, Default)]
pub struct PackageRegistry {
    links: FxHashMap<String, Vec<PackageLink>>,
    workspace_files: RwLock<Vec<PathBuf>>,
    workspace_names: RwLock<OnceLock<FxHashMap<String, Vec<PathBuf>>>>,
    loaded: RwLock<FxHashMap<PathBuf, Option<Arc<LazarusPackageFile>>>>,
}

impl PackageRegistry {
    pub fn new(toolchain: &Toolchain) -> Self {
        let mut registry = Self::default();
        let mut macros = MacroTable::default();
        if let Some(directory) = &toolchain.lazarus_directory {
            macros.set("LazarusDir", directory.display().to_string());
        }
        if let Some(directory) = &toolchain.config_directory {
            registry.read_user_links(directory, &macros);
        }
        if let Some(directory) = &toolchain.lazarus_directory {
            registry.read_global_links(directory, &macros);
        }
        for links in registry.links.values_mut() {
            links.sort_by(|left, right| {
                (&right.last_used, &right.version).cmp(&(&left.last_used, &left.version))
            });
        }
        registry
    }

    fn read_user_links(&mut self, config_directory: &Path, macros: &MacroTable) {
        let file = config_directory.join("packagefiles.xml");
        if !file.is_file() {
            return;
        }
        let xml = match XmlFile::read(&file) {
            Ok(xml) => xml,
            Err(error) => {
                log::warn!("failed to read {}: {error:#}", file.display());
                return;
            }
        };
        let document = match xml.parse() {
            Ok(document) => document,
            Err(error) => {
                log::warn!("failed to read {}: {error:#}", file.display());
                return;
            }
        };
        for item in list_items(child(document.root_element(), "UserPkgLinks"), "Item") {
            let (Some(name), Some(path)) = (value(item, "Name"), value(item, "Filename")) else {
                continue;
            };
            let version = child(item, "Version")
                .map(|node| {
                    ["Major", "Minor", "Release", "Build"]
                        .iter()
                        .map(|part| {
                            attribute(node, part)
                                .and_then(|number| number.parse().ok())
                                .unwrap_or(0)
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.links
                .entry(name.to_lowercase())
                .or_default()
                .push(PackageLink {
                    file: resolve_path(config_directory, &expand_macros(&path, macros).text),
                    version,
                    // Written as yyyy/mm/dd, which sorts as text.
                    last_used: value(item, "LastUsed").unwrap_or_default(),
                });
        }
    }

    fn read_global_links(&mut self, lazarus_directory: &Path, macros: &MacroTable) {
        let directory = lazarus_directory.join("packager/globallinks");
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                log::warn!("failed to list {}: {error}", directory.display());
                return;
            }
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        files.retain(|file| extension(file) == "lpl");
        files.sort();
        for file in files {
            let stem = file_stem(&file);
            let Some((name, version)) = stem.rsplit_once('-') else {
                continue;
            };
            let text = match read_text(&file) {
                Ok(text) => text,
                Err(error) => {
                    log::warn!("failed to read {}: {error}", file.display());
                    continue;
                }
            };
            let Some(path) = text.lines().next().filter(|line| !line.trim().is_empty()) else {
                continue;
            };
            self.links
                .entry(name.to_lowercase())
                .or_default()
                .push(PackageLink {
                    file: resolve_path(lazarus_directory, &expand_macros(path, macros).text),
                    version: version
                        .split('.')
                        .map(|part| part.parse().unwrap_or(0))
                        .collect(),
                    last_used: String::new(),
                });
        }
    }

    /// The packages found in the workspace. They are used when the IDE has no link to a package,
    /// as many repositories contain their libraries without telling anyone.
    pub fn set_workspace_files(&self, files: Vec<PathBuf>) {
        *self.workspace_files.write() = files;
        *self.workspace_names.write() = OnceLock::new();
    }

    pub fn load(&self, file: &Path) -> Option<Arc<LazarusPackageFile>> {
        if let Some(package) = self.loaded.read().get(file) {
            return package.clone();
        }
        let package = if file.is_file() {
            LazarusPackageFile::read(file)
                .map_err(|error| log::warn!("failed to read {}: {error:#}", file.display()))
                .ok()
                .map(Arc::new)
        } else {
            None
        };
        self.loaded
            .write()
            .entry(file.to_path_buf())
            .or_insert(package)
            .clone()
    }

    /// Forgets a package file which has changed, or one that did not exist before.
    pub fn invalidate(&self, file: &Path) {
        self.loaded.write().remove(file);
        *self.workspace_names.write() = OnceLock::new();
    }

    /// `owner_directory` contains the file which requires the package.
    pub fn find(
        &self,
        dependency: &PackageDependency,
        owner_directory: &Path,
    ) -> Option<Arc<LazarusPackageFile>> {
        let name = &dependency.name;
        let load = |file: PathBuf| {
            self.load(&file)
                .filter(|package| package.name.eq_ignore_ascii_case(name))
        };
        let default_file = dependency
            .default_file
            .as_ref()
            .map(|file| resolve_path(owner_directory, file));
        if dependency.prefers_default_file
            && let Some(package) = default_file.clone().and_then(load)
        {
            return Some(package);
        }
        self.find_link(name)
            .or_else(|| default_file.and_then(load))
            .or_else(|| load(owner_directory.join(format!("{name}.lpk"))))
            .or_else(|| self.find_in_workspace(name, owner_directory))
    }

    pub fn find_by_name(&self, name: &str) -> Option<Arc<LazarusPackageFile>> {
        self.find_link(name)
            .or_else(|| self.find_in_workspace(name, Path::new("")))
    }

    fn find_link(&self, name: &str) -> Option<Arc<LazarusPackageFile>> {
        self.links
            .get(&name.to_lowercase())?
            .iter()
            .filter_map(|link| self.load(&link.file))
            .find(|package| package.name.eq_ignore_ascii_case(name))
    }

    fn find_in_workspace(
        &self,
        name: &str,
        owner_directory: &Path,
    ) -> Option<Arc<LazarusPackageFile>> {
        let names = self.workspace_names.read();
        let names = names.get_or_init(|| {
            let mut names: FxHashMap<String, Vec<PathBuf>> = FxHashMap::default();
            let files = self.workspace_files.read();
            let packages: Vec<Arc<LazarusPackageFile>> =
                map_in_parallel(&files, |file| self.load(file))
                    .into_iter()
                    .flatten()
                    .collect();
            for package in &packages {
                names
                    .entry(package.name.to_lowercase())
                    .or_default()
                    .push(package.path.clone());
            }
            for package in &packages {
                for provided in &package.provides {
                    names
                        .entry(provided.to_lowercase())
                        .or_insert_with(|| vec![package.path.clone()]);
                }
            }
            names
        });
        let files = names.get(&name.to_lowercase())?;
        let nearest = files
            .iter()
            .max_by_key(|file| common_components(file, owner_directory))?;
        self.load(nearest)
    }

    /// Every package that is known by name, for messages and for finding the owner of a file.
    pub fn linked_files(&self) -> impl Iterator<Item = &Path> {
        self.links
            .values()
            .flatten()
            .map(|link| link.file.as_path())
    }
}

/// How many leading components two paths share.
pub fn common_components(left: &Path, right: &Path) -> usize {
    left.components()
        .zip(right.components())
        .take_while(|(left, right)| left == right)
        .count()
}

/// A unit listed in a package.
#[derive(Clone, Debug)]
pub struct PackageUnit {
    pub name: String,
    pub file: PathBuf,
}

/// A package with all macros replaced for one [`Variant`].
#[derive(Clone, Debug)]
pub struct EvaluatedPackage {
    pub file: Arc<LazarusPackageFile>,
    pub variant: Arc<Variant>,
    pub options: EvaluatedOptions,
    /// The package's own unit search path.
    pub unit_directories: Vec<PathBuf>,
    pub include_directories: Vec<PathBuf>,
    /// Existing files of the list in the package, by lowercase unit name.
    pub units: FxHashMap<String, PackageUnit>,
    /// The directories of `units`.
    pub file_directories: Vec<PathBuf>,
    /// Directories with sources which the package adds to the search path of its users.
    pub usage_directories: Vec<PathBuf>,
    pub usage_include_directories: Vec<PathBuf>,
    /// Package files required directly.
    pub required: Vec<PathBuf>,
    /// Names of required packages which could not be found.
    pub missing: Vec<String>,
}

impl EvaluatedPackage {
    pub fn name(&self) -> &str {
        &self.file.name
    }

    fn new(
        file: Arc<LazarusPackageFile>,
        variant: Arc<Variant>,
        context: EvaluationContext,
        cache: &DirectoryCache,
        inherited_macros: &[(String, String)],
        required: Vec<PathBuf>,
        missing: Vec<String>,
    ) -> Self {
        let options =
            Evaluator::new(context, file.owner(), &file.options, inherited_macros).evaluate();
        if !options.unknown_macros.is_empty() {
            log::debug!(
                "unknown macros in {}: {:?}",
                file.path.display(),
                options.unknown_macros
            );
        }
        let directory = file.directory();
        let mut units: FxHashMap<String, PackageUnit> = FxHashMap::default();
        let mut file_directories = Vec::new();
        for unit in &file.units {
            // Packages of the RTL list units of Free Pascal under names of files that do not exist.
            let Some(path) = cache.find_file(&resolve_path(&directory, &unit.file)) else {
                continue;
            };
            push_unique(&mut file_directories, parent_directory(&path));
            units
                .entry(unit.unit_name.to_lowercase())
                .or_insert_with(|| PackageUnit {
                    name: unit.unit_name.clone(),
                    file: path,
                });
        }
        let output = &options.output_directory;
        let usage_directories = expand(&options.usage.unit_directories, cache)
            .into_iter()
            .filter(|directory| directory != output)
            .collect();
        Self {
            unit_directories: expand(&options.own.unit_directories, cache),
            include_directories: expand(&options.own.include_directories, cache),
            usage_include_directories: expand(&options.usage.include_directories, cache),
            units,
            file_directories,
            usage_directories,
            required,
            missing,
            file,
            variant,
            options,
        }
    }

    /// The package's own search path comes before its list of files, as the list of the LCL
    /// contains the units of all widget sets.
    pub fn find_unit(&self, cache: &DirectoryCache, name: &str) -> Option<PathBuf> {
        let in_directories = |directories: &[PathBuf]| {
            directories
                .iter()
                .find_map(|directory| cache.find_unit(directory, name))
        };
        in_directories(&self.unit_directories)
            .or_else(|| {
                self.units
                    .get(&name.to_lowercase())
                    .map(|unit| unit.file.clone())
            })
            .or_else(|| in_directories(&self.file_directories))
            .or_else(|| in_directories(&self.usage_directories))
    }

    /// Directories whose files belong to the package.
    pub fn directories(&self) -> impl Iterator<Item = &PathBuf> {
        self.unit_directories
            .iter()
            .chain(&self.file_directories)
            .chain(&self.include_directories)
    }
}

/// Existing directories for the entries of a search path, with their spelling on disk.
pub fn expand(patterns: &[PathBuf], cache: &DirectoryCache) -> Vec<PathBuf> {
    expand_search_path(patterns, cache, false)
}

/// Like [`expand`], but keeps folders which do not exist yet, so they are searched once they appear.
pub fn expand_keeping_missing(patterns: &[PathBuf], cache: &DirectoryCache) -> Vec<PathBuf> {
    expand_search_path(patterns, cache, true)
}

fn expand_search_path(
    patterns: &[PathBuf],
    cache: &DirectoryCache,
    keep_missing: bool,
) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for pattern in patterns {
        let mut found = false;
        for directory in cache.expand_directories(pattern) {
            if let Some(directory) = cache.find_directory(&directory) {
                push_unique(&mut directories, directory);
                found = true;
            } else if keep_missing && !is_directory_pattern(&directory) {
                push_unique(&mut directories, directory);
                found = true;
            }
        }
        if keep_missing && !found && !is_directory_pattern(pattern) {
            push_unique(&mut directories, pattern.clone());
        }
    }
    directories
}

fn is_directory_pattern(path: &Path) -> bool {
    path.to_string_lossy().contains(['*', '?'])
}

/// The packages a project or package uses, directly and indirectly.
#[derive(Clone, Debug, Default)]
pub struct PackageClosure {
    /// In the order in which they are compiled, those without requirements first.
    pub packages: Vec<Arc<EvaluatedPackage>>,
    pub missing: Vec<String>,
}

impl PackageClosure {
    /// What the packages add to the command line of their user.
    pub fn usage_arguments(&self) -> CompilerArguments {
        let mut arguments = CompilerArguments::default();
        for package in self.packages.iter().rev() {
            let EvaluatedPaths {
                arguments: usage, ..
            } = &package.options.usage;
            arguments.extend(usage.clone());
        }
        arguments
    }
}

pub type EvaluatedPackages = RwLock<FxHashMap<(PathBuf, Arc<Variant>), Arc<EvaluatedPackage>>>;

pub struct PackageResolver<'a> {
    pub toolchain: &'a Toolchain,
    pub system: &'a super::settings::SystemEnvironment,
    pub registry: &'a PackageRegistry,
    pub cache: &'a DirectoryCache,
    pub evaluated: &'a EvaluatedPackages,
}

struct ClosureBuilder<'a> {
    resolver: &'a PackageResolver<'a>,
    variant: Arc<Variant>,
    skip_design_time: bool,
    /// The length of the longest chain of requirements below each package.
    levels: FxHashMap<PathBuf, usize>,
    packages: Vec<(usize, Arc<EvaluatedPackage>)>,
    missing: Vec<String>,
    visiting: FxHashSet<PathBuf>,
}

impl PackageResolver<'_> {
    pub fn closure(
        &self,
        dependencies: &[PackageDependency],
        owner_directory: &Path,
        variant: &Arc<Variant>,
        skip_design_time: bool,
    ) -> PackageClosure {
        let mut builder = ClosureBuilder {
            resolver: self,
            variant: variant.clone(),
            skip_design_time,
            levels: FxHashMap::default(),
            packages: Vec::new(),
            missing: Vec::new(),
            visiting: FxHashSet::default(),
        };
        builder.visit(dependencies, owner_directory);
        let mut packages = builder.packages;
        packages.sort_by_cached_key(|(level, package)| (*level, package.name().to_lowercase()));
        PackageClosure {
            packages: packages.into_iter().map(|(_, package)| package).collect(),
            missing: builder.missing,
        }
    }

    /// The package itself together with everything it requires.
    pub fn package(
        &self,
        file: &Arc<LazarusPackageFile>,
        variant: &Arc<Variant>,
    ) -> (Arc<EvaluatedPackage>, PackageClosure) {
        let closure = self.closure(&file.required_packages, &file.directory(), variant, false);
        let package = self.evaluate(file, variant, &closure.packages);
        (package, closure)
    }

    fn evaluate(
        &self,
        file: &Arc<LazarusPackageFile>,
        variant: &Arc<Variant>,
        available: &[Arc<EvaluatedPackage>],
    ) -> Arc<EvaluatedPackage> {
        let key = (file.path.clone(), variant.clone());
        if let Some(package) = self.evaluated.read().get(&key) {
            return package.clone();
        }
        let directory = file.directory();
        let mut required = Vec::new();
        let mut missing = Vec::new();
        let mut macros: Vec<(String, String)> = Vec::new();
        for dependency in file
            .required_packages
            .iter()
            .filter(|dependency| !dependency.is_fpmake)
        {
            let Some(package) = self.registry.find(dependency, &directory) else {
                missing.push(dependency.name.clone());
                continue;
            };
            if let Some(evaluated) = available
                .iter()
                .find(|candidate| candidate.file.path == package.path)
            {
                macros.extend(evaluated.options.exported_macros.iter().cloned());
            }
            required.push(package.path.clone());
        }
        let context = EvaluationContext {
            toolchain: self.toolchain,
            system: self.system,
            registry: self.registry,
            variant,
        };
        let package = Arc::new(EvaluatedPackage::new(
            file.clone(),
            variant.clone(),
            context,
            self.cache,
            &macros,
            required,
            missing,
        ));
        self.evaluated.write().entry(key).or_insert(package).clone()
    }
}

impl ClosureBuilder<'_> {
    /// Returns the highest level of the dependencies.
    fn visit(&mut self, dependencies: &[PackageDependency], owner_directory: &Path) -> usize {
        let mut highest = 0;
        for dependency in dependencies {
            // Packages of Free Pascal are found through its sources.
            if dependency.is_fpmake {
                continue;
            }
            let Some(file) = self.resolver.registry.find(dependency, owner_directory) else {
                push_unique(&mut self.missing, dependency.name.clone());
                continue;
            };
            if let Some(level) = self.levels.get(&file.path) {
                highest = highest.max(*level);
                continue;
            }
            if (self.skip_design_time && file.is_design_time_only)
                || !self.visiting.insert(file.path.clone())
            {
                continue;
            }
            let level = 1 + self.visit(&file.required_packages, &file.directory());
            let available: Vec<Arc<EvaluatedPackage>> = self
                .packages
                .iter()
                .map(|(_, package)| package.clone())
                .collect();
            let package = self.resolver.evaluate(&file, &self.variant, &available);
            self.levels.insert(file.path.clone(), level);
            self.packages.push((level, package));
            highest = highest.max(level);
        }
        highest
    }
}
