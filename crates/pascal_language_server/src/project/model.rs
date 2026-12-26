//! The projects of a workspace, which of them a file belongs to, and what the user has selected.

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::{
    context::{CompilationContext, ContextSettings, Installation, WorkspaceFiles},
    delphi::{PROJECT_GROUP_EXTENSIONS, read_project_group},
    evaluation::{Variant, push_unique},
    files::{
        WalkOptions, extension, file_name, file_stem, map_in_parallel, normalize_path,
        parent_directory, path_key, read_text, resolve_path, starts_with, unit_name_of_file,
        walk_files,
    },
    fpc_sources::find_source_root,
    lazarus::LazarusPackageFile,
    packages::common_components,
    projects::{
        BuildMode, LooseFileKind, PROJECT_EXTENSIONS, Project, ProjectChoice, ProjectKind,
        ProjectLoader,
    },
    settings::{ServerSettings, SystemEnvironment},
    target::Target,
    toolchain::{ProblemKind, Toolchain, ToolchainProblem, probe_compiler},
};

const MAXIMUM_DEPTH: usize = 24;
const MAXIMUM_DIRECTORIES: usize = 50_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Files outside of the workspace belong to a project at most this many directories above.
const MAXIMUM_OUTSIDE_LEVELS: usize = 6;

/// Directories with copies and generated files.
const EXCLUDED_DIRECTORIES: &[&str] = &["node_modules", "__history", "__recovery", "backup", "cvs"];

/// Projects in such directories are not the main ones of a workspace.
const AUXILIARY_DIRECTORIES: &[&str] = &[
    "demo",
    "demos",
    "example",
    "examples",
    "sample",
    "samples",
    "test",
    "tests",
    "unittest",
    "unittests",
    "teste",
    "testes",
    "exemplo",
    "exemplos",
];

#[derive(Debug, Default)]
struct ScannedFiles {
    projects: Vec<PathBuf>,
    /// Project groups can refer to projects outside of the workspace.
    groups: Vec<PathBuf>,
    files: WorkspaceFiles,
    is_truncated: bool,
}

/// Whether the file describes a project. A `.dpr` beside a `.dproj` with the same name is a part of
/// that project.
fn is_project_file(name: &str) -> bool {
    has_extension(name, PROJECT_EXTENSIONS)
}

fn is_project_group(name: &str) -> bool {
    has_extension(name, PROJECT_GROUP_EXTENSIONS)
}

fn search_path_contains(settings: &ContextSettings, path: &Path) -> bool {
    settings
        .unit_directories
        .iter()
        .chain(&settings.include_directories)
        .any(|directory| path_key(directory) == path_key(path) || starts_with(path, directory))
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        extensions
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension))
    })
}

/// Under which name [`WorkspaceFiles`] contains a file.
enum IndexedName {
    Unit(String),
    Include(String),
}

fn indexed_name(file_name: &str) -> Option<IndexedName> {
    if let Some(unit) = unit_name_of_file(file_name) {
        return Some(IndexedName::Unit(unit.to_lowercase()));
    }
    let (_, extension) = file_name.rsplit_once('.')?;
    extension
        .eq_ignore_ascii_case("inc")
        .then(|| IndexedName::Include(file_name.to_lowercase()))
}

impl WorkspaceFiles {
    fn entry(&mut self, name: IndexedName) -> &mut Vec<PathBuf> {
        match name {
            IndexedName::Unit(name) => self.units.entry(name),
            IndexedName::Include(name) => self.includes.entry(name),
        }
        .or_default()
    }
}

fn is_excluded_directory(name: &str, settings: &ServerSettings) -> bool {
    if name.starts_with(['.', '~']) {
        return true;
    }
    let lowercase = name.to_ascii_lowercase();
    EXCLUDED_DIRECTORIES.contains(&lowercase.as_str())
        // The output directories of the IDE are called `x86_64-linux`.
        || (name.contains('-') && Target::parse(name).is_some())
        || settings
            .excluded_directories
            .iter()
            .any(|excluded| excluded.trim_end_matches('/').eq_ignore_ascii_case(name))
}

fn scan(roots: &[PathBuf], settings: &ServerSettings) -> ScannedFiles {
    let mut result = ScannedFiles::default();
    let mut seen = FxHashSet::default();
    for root in roots {
        // One root can be inside of another.
        if roots
            .iter()
            .any(|other| other != root && starts_with(root, other))
        {
            continue;
        }
        let files = walk_files(
            root,
            &WalkOptions {
                maximum_depth: MAXIMUM_DEPTH,
                maximum_directories: MAXIMUM_DIRECTORIES,
                enter_directory: &|name| !is_excluded_directory(name, settings),
                accept_file: &|name| {
                    is_project_file(name) || is_project_group(name) || indexed_name(name).is_some()
                },
            },
        );
        result.is_truncated |= files.truncated;
        for file in files.files {
            let path = resolve_path(root, &file);
            if !seen.insert(path.clone()) {
                continue;
            }
            match indexed_name(file.rsplit('/').next().unwrap_or(&file)) {
                Some(name) => result.files.entry(name).push(path),
                None if is_project_group(&file) => result.groups.push(path),
                None => result.projects.push(path),
            }
        }
    }
    retain_preferred_projects(&mut result.projects);
    result
}

/// Of `App.lpi` and `App.lpr`, or `App.dproj` and `App.dpr`, only the first is a project. `App.lpi`
/// and `App.dproj` are two.
fn retain_preferred_projects(projects: &mut Vec<PathBuf>) {
    let known: FxHashSet<PathBuf> = projects.iter().map(|file| path_key(file)).collect();
    let has =
        |file: &Path, extension: &str| known.contains(&path_key(&file.with_extension(extension)));
    projects.retain(|file| match extension(file).as_str() {
        "bdsproj" => !has(file, "dproj"),
        "dpr" | "dpk" => !has(file, "dproj") && !has(file, "bdsproj") && !has(file, "lpi"),
        "lpr" => !has(file, "lpi"),
        _ => true,
    });
}

#[derive(Clone, Debug)]
struct ProjectSlot {
    file: PathBuf,
    /// The message tells why the project could not be loaded.
    project: Result<Arc<Project>, String>,
}

/// Why a file belongs to a context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssociationReason {
    /// The project in the settings or the one the user has chosen.
    Selected,
    MainSource,
    Listed,
    SearchPath,
    Package,
    FreePascalSources,
    DelphiSources,
    /// The nearest project in the directories above.
    NearestProject,
    /// The selected project, or the only one of the workspace apart from examples and tests.
    OnlyProject,
    /// No project knows the file.
    None,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub project: Arc<Project>,
    pub reason: AssociationReason,
}

/// What a file belongs to.
#[derive(Clone, Debug)]
pub struct FileAssociation {
    pub context: Arc<CompilationContext>,
    pub project: Option<Arc<Project>>,
    pub reason: AssociationReason,
    /// All projects which contain the file, the best first.
    pub candidates: Vec<Candidate>,
}

/// A project as shown in the editor's list.
#[derive(Clone, Debug, Serialize)]
pub struct ProjectSummary {
    pub file: PathBuf,
    pub name: String,
    pub kind: Option<ProjectKind>,
    pub is_selected: bool,
    pub build_modes: Vec<BuildMode>,
    pub build_mode: String,
    pub platforms: Vec<String>,
    pub target: String,
    pub executable: Option<PathBuf>,
    /// Why the project can not be used, and warnings about what is missing.
    pub problems: Vec<String>,
}

/// The effect of changed files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChanges {
    /// Contexts have been replaced: files have to be associated again.
    pub contexts_changed: bool,
    /// The change concerns the installed tools. Load a new model.
    pub requires_reload: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    Created,
    Changed,
    Deleted,
}

/// Packages by the files they contain.
#[derive(Debug, Default)]
struct PackageIndex {
    packages: Vec<Arc<LazarusPackageFile>>,
    by_file: FxHashMap<PathBuf, usize>,
    by_directory: FxHashMap<PathBuf, usize>,
}

impl PackageIndex {
    fn new(packages: Vec<Arc<LazarusPackageFile>>) -> Self {
        let mut index = Self::default();
        for (position, package) in packages.iter().enumerate() {
            let directory = package.directory();
            let files = package
                .units
                .iter()
                .map(|unit| &unit.file)
                .chain(&package.other_files);
            for file in files {
                let path = path_key(&resolve_path(&directory, file));
                index
                    .by_directory
                    .entry(parent_directory(&path))
                    .or_insert(position);
                index.by_file.entry(path).or_insert(position);
            }
        }
        for (position, package) in packages.iter().enumerate() {
            index
                .by_directory
                .entry(path_key(&package.directory()))
                .or_insert(position);
        }
        index.packages = packages;
        index
    }

    /// The package that lists the file, or one with other files in the same directory.
    fn owner(&self, file: &Path) -> Option<&Arc<LazarusPackageFile>> {
        let key = path_key(file);
        let position = self
            .by_file
            .get(&key)
            .or_else(|| self.by_directory.get(key.parent()?))?;
        self.packages.get(*position)
    }
}

pub struct ProjectModel {
    pub settings: ServerSettings,
    pub roots: Vec<PathBuf>,
    installation: Arc<Installation>,
    slots: Vec<ProjectSlot>,
    files: Arc<WorkspaceFiles>,
    is_truncated: bool,
    selected: Option<PathBuf>,
    /// The project of the settings, which wins over the user's selection.
    forced: Option<PathBuf>,
    choices: FxHashMap<PathBuf, ProjectChoice>,
    workspace_packages: OnceLock<PackageIndex>,
    library_packages: OnceLock<PackageIndex>,
    loose_contexts: RwLock<FxHashMap<(PathBuf, LooseFileKind), Arc<CompilationContext>>>,
    /// Projects of files outside of the workspace.
    outside_projects: RwLock<FxHashMap<PathBuf, Option<Arc<Project>>>>,
    problems: Vec<String>,
}

impl Drop for ProjectModel {
    fn drop(&mut self) {
        self.installation.close();
    }
}

impl ProjectModel {
    /// Finds the toolchain and all projects below the workspace roots. Slow, up to seconds for
    /// large trees.
    pub fn load(settings: ServerSettings, roots: Vec<PathBuf>, system: SystemEnvironment) -> Self {
        let roots: Vec<PathBuf> = roots.iter().map(|root| normalize_path(root)).collect();
        let first_root = roots.first().cloned().unwrap_or_default();
        let mut toolchain = Toolchain::discover(&settings, &first_root, &system);
        if settings.fpc_source_directory.is_none()
            && let Some(sources) = find_source_root(&first_root.join("compiler"))
        {
            // Whoever works on Free Pascal wants to see the units in the workspace.
            toolchain.fpc_source_directory = Some(sources);
        }
        if settings.probe_compiler && toolchain.fpc_version.is_none() {
            ask_compiler(&mut toolchain);
        }
        let installation = Installation::new(toolchain, system);
        let ScannedFiles {
            projects,
            groups,
            files,
            is_truncated,
        } = scan(&roots, &settings);
        installation.packages.set_workspace_files(
            projects
                .iter()
                .filter(|file| extension(file) == "lpk")
                .cloned()
                .collect(),
        );
        let files = Arc::new(files);
        installation.set_workspace_files(files.clone());

        let mut problems = Vec::new();
        let mut projects = projects;
        for group in &groups {
            match read_project_group(group) {
                Ok(members) => {
                    for project in members {
                        if let Some(project) = installation.directories.find_file(&project) {
                            push_unique(&mut projects, project);
                        }
                    }
                }
                Err(error) => log::warn!("{error:#}"),
            }
        }
        projects.sort();
        let forced = settings.project_file.as_ref().and_then(|file| {
            let path = installation.system.resolve(&first_root, file);
            match installation.directories.find_file(&path) {
                Some(path) if is_project_file(&file_name(&path)) => Some(path),
                Some(_) => {
                    problems.push(format!(
                        "`{file}` in the setting `project_file` is not a project."
                    ));
                    None
                }
                None => {
                    problems.push(format!(
                        "The project `{file}` in the setting `project_file` was not found."
                    ));
                    None
                }
            }
        });
        if let Some(forced) = &forced {
            push_unique(&mut projects, forced.clone());
        }
        let mut model = Self {
            settings,
            roots,
            installation,
            slots: Vec::new(),
            files,
            is_truncated,
            selected: None,
            forced,
            choices: FxHashMap::default(),
            workspace_packages: OnceLock::new(),
            library_packages: OnceLock::new(),
            loose_contexts: RwLock::default(),
            outside_projects: RwLock::default(),
            problems,
        };
        let settings_problems = model.loader().settings_problems();
        model.problems.extend(settings_problems);
        // Prepared here, as the projects would all wait for it.
        model.installation.free_pascal_files();
        model.slots = map_in_parallel(&projects, |file| model.load_slot(file));
        model
    }

    pub fn installation(&self) -> &Arc<Installation> {
        &self.installation
    }

    pub fn toolchain(&self) -> &Toolchain {
        &self.installation.toolchain
    }

    /// What the user should know about the toolchain. That RAD Studio is missing only matters to
    /// those with projects for it.
    pub fn toolchain_problems(&self) -> Vec<&ToolchainProblem> {
        let has_delphi_project = self
            .projects()
            .any(|project| project.kind == ProjectKind::Delphi);
        self.toolchain()
            .problems
            .iter()
            .filter(|problem| has_delphi_project || problem.kind != ProblemKind::DelphiNotFound)
            .collect()
    }

    /// Problems with the settings of projects.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = self.problems.clone();
        if self.is_truncated {
            problems.push(format!(
                "The workspace contains more than {MAXIMUM_DIRECTORIES} folders. Projects in the \
                 remaining ones are not found."
            ));
        }
        problems
    }

    fn first_root(&self) -> &Path {
        self.roots.first().map_or(Path::new(""), PathBuf::as_path)
    }

    fn loader(&self) -> ProjectLoader<'_> {
        ProjectLoader {
            installation: &self.installation,
            settings: &self.settings,
            workspace_root: self.first_root(),
        }
    }

    /// After a preferred project file is deleted, the sibling `.lpr` or `.dpr` becomes the project.
    fn restore_sibling_projects(&mut self, directory: &Path) {
        let listing = self.installation.directories.listing(directory);
        let mut files: Vec<PathBuf> = listing
            .entries()
            .filter(|entry| !entry.is_directory && is_project_file(&entry.name))
            .map(|entry| directory.join(&*entry.name))
            .filter(|file| self.contains(file))
            .collect();
        retain_preferred_projects(&mut files);
        let mut added = false;
        for file in files {
            if !self.slots.iter().any(|slot| slot.file == file) {
                self.slots.push(self.load_slot(&file));
                added = true;
            }
        }
        if added {
            self.slots.sort_by(|left, right| left.file.cmp(&right.file));
        }
    }

    fn load_slot(&self, file: &Path) -> ProjectSlot {
        let choice = self.choices.get(file).cloned().unwrap_or_default();
        let project = self
            .loader()
            .load(file, &choice)
            .map(Arc::new)
            .map_err(|error| format!("{error:#}"));
        if let Err(error) = &project {
            log::warn!("failed to load {}: {error}", file.display());
        }
        ProjectSlot {
            file: file.to_path_buf(),
            project,
        }
    }

    /// All projects that could be loaded, in the order of their paths.
    pub fn projects(&self) -> impl Iterator<Item = &Arc<Project>> {
        self.slots
            .iter()
            .filter_map(|slot| slot.project.as_ref().ok())
    }

    pub fn project(&self, file: &Path) -> Option<&Arc<Project>> {
        self.projects().find(|project| project.file == file)
    }

    pub fn summaries(&self) -> Vec<ProjectSummary> {
        let selected = self.selected_file();
        self.slots
            .iter()
            .map(|slot| {
                let is_selected = selected == Some(slot.file.as_path());
                match &slot.project {
                    Ok(project) => ProjectSummary {
                        file: slot.file.clone(),
                        name: project.name.clone(),
                        kind: Some(project.kind),
                        is_selected,
                        build_modes: project.build_modes.clone(),
                        build_mode: project.build_mode.clone(),
                        platforms: project.platforms.clone(),
                        target: project.target.to_string(),
                        executable: project.executable.clone(),
                        problems: project.problems.clone(),
                    },
                    Err(error) => ProjectSummary {
                        file: slot.file.clone(),
                        name: file_stem(&slot.file),
                        kind: None,
                        is_selected,
                        build_modes: Vec::new(),
                        build_mode: String::new(),
                        platforms: Vec::new(),
                        target: String::new(),
                        executable: None,
                        problems: vec![error.clone()],
                    },
                }
            })
            .collect()
    }

    fn selected_file(&self) -> Option<&Path> {
        self.forced.as_deref().or(self.selected.as_deref())
    }

    /// The project chosen by the user, if any.
    pub fn selected_project(&self) -> Option<&Arc<Project>> {
        self.project(self.selected_file()?)
    }

    /// Makes a project the preferred one for all files it contains. Returns whether something
    /// changed.
    pub fn select_project(&mut self, file: Option<&Path>) -> bool {
        let file = file.map(normalize_path);
        if let Some(file) = &file
            && self.project(file).is_none()
        {
            let slot = self.load_slot(file);
            if slot.project.is_err() {
                return false;
            }
            self.slots.retain(|known| known.file != *file);
            self.slots.push(slot);
        }
        let changed = self.selected != file;
        self.selected = file;
        changed
    }

    /// Selects the build mode (or configuration) and the target of a project. `None` keeps the
    /// one of the project.
    pub fn choose(&mut self, file: &Path, choice: ProjectChoice) -> bool {
        if self.choices.get(file) == Some(&choice) {
            return false;
        }
        self.choices.insert(file.to_path_buf(), choice);
        self.reload(|project| project == file)
    }

    /// Loads projects again. Contexts without a difference stay the same object, so what has been
    /// computed for them remains valid.
    fn reload(&mut self, is_affected: impl Fn(&Path) -> bool) -> bool {
        let files: Vec<PathBuf> = self
            .slots
            .iter()
            .map(|slot| slot.file.clone())
            .filter(|file| is_affected(file))
            .collect();
        let mut contexts_changed = false;
        for mut slot in map_in_parallel(&files, |file| self.load_slot(file)) {
            let Some(current) = self.slots.iter_mut().find(|known| known.file == slot.file) else {
                continue;
            };
            if let (Ok(old), Ok(new)) = (&current.project, &mut slot.project)
                && old.context.key == new.context.key
                && old.context.fingerprint == new.context.fingerprint
                && let Some(project) = Arc::get_mut(new)
            {
                project.context = old.context.clone();
            } else {
                contexts_changed = true;
            }
            *current = slot;
        }
        contexts_changed
    }

    /// Has to be called for every change on disk which concerns Pascal and project files, or whole
    /// directories.
    pub fn files_changed(&mut self, changes: &[(PathBuf, FileChange)]) -> ModelChanges {
        let mut result = ModelChanges::default();
        let mut affected: FxHashSet<PathBuf> = FxHashSet::default();
        let mut packages_changed = false;
        let mut files_changed = false;
        for (path, change) in changes {
            let path = normalize_path(path);
            if *change != FileChange::Changed {
                self.installation.directories.invalidate(&path);
            }
            result.requires_reload |= self.is_toolchain_file(&path);
            let name = file_name(&path);
            let extension = extension(&path);
            if let Some(name) = indexed_name(&name) {
                if *change == FileChange::Deleted {
                    let files = Arc::make_mut(&mut self.files).entry(name);
                    files.retain(|file| *file != path);
                    files_changed = true;
                } else if *change == FileChange::Created && self.contains(&path) {
                    push_unique(Arc::make_mut(&mut self.files).entry(name), path.clone());
                    files_changed = true;
                }
            } else if is_project_file(&name) && self.contains(&path) {
                match change {
                    FileChange::Deleted => {
                        self.slots.retain(|slot| slot.file != path);
                        self.restore_sibling_projects(&parent_directory(&path));
                        result.contexts_changed = true;
                    }
                    _ if !self.slots.iter().any(|slot| slot.file == path) => {
                        let mut files: Vec<PathBuf> =
                            self.slots.iter().map(|slot| slot.file.clone()).collect();
                        files.push(path.clone());
                        retain_preferred_projects(&mut files);
                        self.slots.retain(|slot| files.contains(&slot.file));
                        if files.contains(&path) {
                            let slot = self.load_slot(&path);
                            self.slots.push(slot);
                            self.slots.sort_by(|left, right| left.file.cmp(&right.file));
                        }
                        result.contexts_changed = true;
                    }
                    _ => {}
                }
            }
            if extension == "lpk" {
                self.installation.package_changed(&path);
                packages_changed = true;
            }
            for slot in &self.slots {
                let is_affected = match &slot.project {
                    Ok(project) => {
                        project
                            .source_files
                            .iter()
                            .any(|file| path_key(file) == path_key(&path))
                            || (*change != FileChange::Changed
                                && project
                                    .units
                                    .iter()
                                    .any(|unit| path_key(&unit.file) == path_key(&path)))
                            || (extension == "lpk"
                                && !project.context.settings.missing_packages.is_empty())
                            || (extension == "optset"
                                && parent_directory(&slot.file) == parent_directory(&path))
                            || (*change != FileChange::Changed
                                && search_path_contains(&project.context.settings, &path))
                    }
                    Err(_) => slot.file == path,
                };
                if is_affected {
                    affected.insert(slot.file.clone());
                }
            }
        }
        if files_changed {
            self.installation.set_workspace_files(self.files.clone());
        }
        if packages_changed {
            self.installation
                .packages
                .set_workspace_files(self.workspace_package_files());
            self.workspace_packages = OnceLock::new();
        }
        if !affected.is_empty() {
            result.contexts_changed |= self.reload(|file| affected.contains(file));
        }
        if result.contexts_changed || packages_changed {
            self.outside_projects.write().clear();
            self.loose_contexts.write().clear();
            result.contexts_changed = true;
        }
        result
    }

    fn workspace_package_files(&self) -> Vec<PathBuf> {
        self.slots
            .iter()
            .map(|slot| &slot.file)
            .filter(|file| extension(file) == "lpk")
            .cloned()
            .collect()
    }

    fn is_toolchain_file(&self, path: &Path) -> bool {
        let toolchain = self.toolchain();
        let in_config_directory = toolchain
            .config_directory
            .as_ref()
            .is_some_and(|directory| {
                ["environmentoptions.xml", "packagefiles.xml"]
                    .iter()
                    .any(|name| directory.join(name) == path)
            });
        in_config_directory || toolchain.fpc_config_file.as_deref() == Some(path)
    }

    fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| {
            path.strip_prefix(root).is_ok_and(|relative| {
                relative.parent().is_none_or(|directories| {
                    !directories.components().any(|component| {
                        is_excluded_directory(
                            &component.as_os_str().to_string_lossy(),
                            &self.settings,
                        )
                    })
                })
            })
        })
    }

    /// The context in which a file is analyzed.
    pub fn associate(&self, file: &Path) -> FileAssociation {
        let file = normalize_path(file);
        let mut candidates = self.candidates(&file);
        let selected = self.selected_project().filter(|project| {
            candidates
                .iter()
                .any(|candidate| candidate.project.file == project.file)
        });
        if let Some(project) = selected {
            let project = project.clone();
            candidates.sort_by_key(|candidate| candidate.project.file != project.file);
            return FileAssociation {
                context: project.context.clone(),
                project: Some(project),
                reason: AssociationReason::Selected,
                candidates,
            };
        }
        let of_project = |project: Arc<Project>, reason, candidates| FileAssociation {
            context: project.context.clone(),
            project: Some(project),
            reason,
            candidates,
        };
        let best = candidates.first().cloned();
        if let Some(best) = &best
            && best.reason == AssociationReason::MainSource
        {
            return of_project(best.project.clone(), best.reason, candidates);
        }
        if let Some((context, reason)) = self.library_context(&file) {
            return FileAssociation {
                context,
                project: None,
                reason,
                candidates,
            };
        }
        let package = self
            .workspace_package_index()
            .owner(&file)
            .or_else(|| self.library_package_index().owner(&file));
        if let Some(package) = package {
            let users: Vec<&Arc<Project>> = self
                .projects()
                .filter(|project| project.kind != ProjectKind::LazarusPackage)
                .filter(|project| {
                    project
                        .required_packages
                        .iter()
                        .any(|required| required.file.as_ref() == Some(&package.path))
                })
                .collect();
            // A project can compile the sources of a package it does not require.
            let is_package_of_project = !users.is_empty() || best.is_none();
            if is_package_of_project {
                let user = self
                    .selected_project()
                    .filter(|project| users.iter().any(|user| user.file == project.file))
                    .or_else(|| users.first().copied());
                let variant = user
                    .and_then(|project| project.context.settings.packages.first())
                    .map(|used| used.variant.clone())
                    .unwrap_or_else(|| self.default_variant());
                return FileAssociation {
                    context: self.installation.package_context(package, &variant),
                    project: self
                        .project(&package.path)
                        .cloned()
                        .or_else(|| user.cloned()),
                    reason: AssociationReason::Package,
                    candidates,
                };
            }
        }
        if let Some(best) = best {
            return of_project(best.project, best.reason, candidates);
        }
        if let Some(project) = self.nearest_project(&file) {
            return of_project(project, AssociationReason::NearestProject, candidates);
        }
        if self.contains(&file)
            && let Some(project) = self.selected_project().or_else(|| self.main_project())
        {
            return of_project(project.clone(), AssociationReason::OnlyProject, candidates);
        }
        FileAssociation {
            context: self.loose_context(&file),
            project: None,
            reason: AssociationReason::None,
            candidates,
        }
    }

    fn default_variant(&self) -> Arc<Variant> {
        self.loader().default_variant(&ProjectChoice::default())
    }

    /// The projects which contain a file, the best first.
    fn candidates(&self, file: &Path) -> Vec<Candidate> {
        let directory = parent_directory(file);
        let mut candidates: Vec<Candidate> = self
            .projects()
            .filter(|project| project.kind != ProjectKind::LazarusPackage)
            .filter_map(|project| {
                let reason = if project.main_source.as_deref() == Some(file) || project.file == file
                {
                    AssociationReason::MainSource
                } else if project.lists(file) {
                    AssociationReason::Listed
                } else if project.context.reaches(file) {
                    AssociationReason::SearchPath
                } else {
                    return None;
                };
                Some(Candidate {
                    project: project.clone(),
                    reason,
                })
            })
            .collect();
        candidates.sort_by_cached_key(|candidate| {
            let project = &candidate.project;
            let project_directory = project.directory();
            (
                candidate.reason,
                Reverse(project_directory == directory),
                Reverse(starts_with(file, &project_directory)),
                self.is_auxiliary(&project.file),
                Reverse(common_components(&project_directory, &directory)),
                // A Delphi project and a Lazarus project can share everything.
                PROJECT_EXTENSIONS
                    .iter()
                    .position(|known| *known == extension(&project.file)),
                project.file.clone(),
            )
        });
        candidates
    }

    fn main_project(&self) -> Option<&Arc<Project>> {
        let mut projects = self.projects().filter(|project| {
            project.kind != ProjectKind::LazarusPackage && !self.is_auxiliary(&project.file)
        });
        let project = projects.next()?;
        projects.next().is_none().then_some(project)
    }

    fn is_auxiliary(&self, project: &Path) -> bool {
        let relative = self
            .roots
            .iter()
            .find_map(|root| project.strip_prefix(root).ok())
            .unwrap_or(project);
        relative.components().any(|component| {
            let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            AUXILIARY_DIRECTORIES.contains(&name.as_str())
        })
    }

    /// The context of a file in the sources of Free Pascal or RAD Studio.
    fn library_context(&self, file: &Path) -> Option<(Arc<CompilationContext>, AssociationReason)> {
        let target = self
            .selected_project()
            .map(|project| project.target.clone())
            .unwrap_or_else(|| self.default_variant().target.clone());
        if let Some(root) = &self.toolchain().fpc_source_directory
            && starts_with(file, root)
            // Compiler and utilities are programs with project files.
            && (starts_with(file, &root.join("rtl")) || starts_with(file, &root.join("packages")))
        {
            let context = self.installation.free_pascal_context(&target, file)?;
            return Some((context, AssociationReason::FreePascalSources));
        }
        let delphi = self.toolchain().delphi.as_ref()?;
        let sources = delphi.source_directory.as_ref()?;
        if starts_with(file, sources) {
            let target = if target.is_windows() {
                target
            } else {
                Target::new("i386", "win32")
            };
            let context = self.installation.delphi_library_context(&target)?;
            return Some((context, AssociationReason::DelphiSources));
        }
        None
    }

    fn workspace_package_index(&self) -> &PackageIndex {
        self.workspace_packages.get_or_init(|| {
            let files = self.workspace_package_files();
            PackageIndex::new(
                files
                    .iter()
                    .filter_map(|file| self.installation.packages.load(file))
                    .collect(),
            )
        })
    }

    /// The packages of Lazarus and those the IDE has links to.
    fn library_package_index(&self) -> &PackageIndex {
        self.library_packages.get_or_init(|| {
            let mut files: Vec<PathBuf> = self
                .installation
                .packages
                .linked_files()
                .map(Path::to_path_buf)
                .collect();
            files.sort();
            files.dedup();
            PackageIndex::new(
                map_in_parallel(&files, |file| self.installation.packages.load(file))
                    .into_iter()
                    .flatten()
                    .collect(),
            )
        })
    }

    /// The only project, or the one named like its directory, in the closest directory above.
    fn nearest_project(&self, file: &Path) -> Option<Arc<Project>> {
        let root = self
            .roots
            .iter()
            .filter(|root| starts_with(file, root))
            .max_by_key(|root| root.components().count());
        let Some(root) = root else {
            return self.nearest_outside_project(file);
        };
        for directory in file.ancestors().skip(1) {
            let mut projects: Vec<&Arc<Project>> = self
                .projects()
                .filter(|project| project.file.parent() == Some(directory))
                .collect();
            let name = file_name(directory).to_lowercase();
            projects.sort_by_key(|project| {
                (
                    project.kind == ProjectKind::LazarusPackage,
                    file_stem(&project.file).to_lowercase() != name,
                )
            });
            if let Some(project) = projects.first() {
                return Some((*project).clone());
            }
            if directory == root {
                break;
            }
        }
        None
    }

    fn nearest_outside_project(&self, file: &Path) -> Option<Arc<Project>> {
        for directory in file.ancestors().skip(1).take(MAXIMUM_OUTSIDE_LEVELS) {
            // Everything is below these; what lies directly in them is there by accident.
            if Some(directory) == self.installation.system.home_directory.as_deref()
                || directory.parent().is_none()
            {
                break;
            }
            let project = self.outside_projects.read().get(directory).cloned();
            let project = match project {
                Some(project) => project,
                None => {
                    let project = self.load_outside_project(directory);
                    self.outside_projects
                        .write()
                        .insert(directory.to_path_buf(), project.clone());
                    project
                }
            };
            if project.is_some() {
                return project;
            }
        }
        None
    }

    fn load_outside_project(&self, directory: &Path) -> Option<Arc<Project>> {
        let listing = self.installation.directories.listing(directory);
        let mut files: Vec<PathBuf> = listing
            .entries()
            .filter(|entry| !entry.is_directory && is_project_file(&entry.name))
            .map(|entry| directory.join(&*entry.name))
            .collect();
        retain_preferred_projects(&mut files);
        let name = file_name(directory).to_lowercase();
        files.sort_by_key(|file| {
            (
                extension(file) == "lpk",
                file_stem(file).to_lowercase() != name,
                file.clone(),
            )
        });
        files
            .iter()
            .find_map(|file| self.load_slot(file).project.ok())
    }

    fn loose_context(&self, file: &Path) -> Arc<CompilationContext> {
        let key = (parent_directory(file), self.loose_file_kind(file));
        if let Some(context) = self.loose_contexts.read().get(&key) {
            return context.clone();
        }
        let context = self
            .loader()
            .loose_file_context(&key.0, key.1, &ProjectChoice::default());
        self.loose_contexts
            .write()
            .entry(key)
            .or_insert(context)
            .clone()
    }

    fn loose_file_kind(&self, file: &Path) -> LooseFileKind {
        let cache = &self.installation.directories;
        let has = |extension: &str| cache.find_file(&file.with_extension(extension)).is_some();
        if matches!(extension(file).as_str(), "dpr" | "dpk") && !has("lpi") {
            return LooseFileKind::Delphi;
        }
        if has("lfm") {
            return LooseFileKind::FreePascal;
        }
        if has("dfm") {
            return LooseFileKind::Delphi;
        }
        if let Ok(text) = read_text(file) {
            let text = text.to_lowercase();
            let contains = |hints: &[&str]| hints.iter().any(|hint| text.contains(hint));
            if contains(&["{$mode", "{$r *.lfm"]) {
                return LooseFileKind::FreePascal;
            }
            if contains(&["{$ifdef fpc", "{$ifndef fpc", "lclintf", "lcltype"]) {
                return LooseFileKind::Shared;
            }
            if contains(&["{$r *.dfm", "winapi.", "vcl.", "system.sysutils"]) {
                return LooseFileKind::Delphi;
            }
        }
        let mut has_delphi_project = false;
        let mut has_other_project = false;
        for project in self.projects() {
            if project.kind == ProjectKind::Delphi {
                has_delphi_project = true;
                // An example does not tell for which compiler a library is made.
                has_other_project |= self.is_auxiliary(&project.file);
            } else {
                has_other_project = true;
            }
        }
        match (has_delphi_project, has_other_project) {
            (true, false) => LooseFileKind::Delphi,
            (true, true) => LooseFileKind::Shared,
            (false, _) => LooseFileKind::FreePascal,
        }
    }

    pub fn workspace_files(&self) -> &WorkspaceFiles {
        &self.files
    }
}

/// Fills in what could not be found out by looking at the files of the installation.
fn ask_compiler(toolchain: &mut Toolchain) {
    let Some(compiler) = &toolchain.compiler else {
        return;
    };
    match probe_compiler(compiler, None, &[], PROBE_TIMEOUT) {
        Ok(probe) => {
            toolchain.fpc_version = probe.version;
            if let Some(target) = probe.target {
                toolchain.default_target = target;
            }
        }
        Err(error) => log::warn!("failed to ask the compiler for its version: {error:#}"),
    }
}
