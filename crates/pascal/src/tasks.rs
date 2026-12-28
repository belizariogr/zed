use std::{
    borrow::Cow,
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash as _, Hasher as _},
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, Error, Result};
use collections::HashMap;
use gpui::{App, AppContext as _, Entity, Task};
use language::{Buffer, ContextLocation, ContextProvider, LanguageToolchainStore};
use parking_lot::Mutex;
use pascal_language_server::project::{
    delphi::read_main_source,
    files::{extension, file_stem, parent_directory, read_text},
    model::{AssociationReason, FileAssociation, ProjectModel},
    projects::{Project, ProjectChoice, ProjectLoader},
    selection::{Selection, SelectionStore},
    settings::{ServerSettings, SystemEnvironment},
    target::Target,
    tasks::{BuildAction, CommandLine, build_command, check_command, run_command},
};
use task::{
    RevealStrategy, SaveStrategy, Shell, SpawnInTerminal, TaskTemplate, TaskTemplates,
    TaskVariables, VariableName,
};

use crate::{server_settings, state_directory};

const fn custom(name: &'static str) -> VariableName {
    VariableName::Custom(Cow::Borrowed(name))
}

/// The absolute path of the active project.
pub const PROJECT_VARIABLE: VariableName = custom("PASCAL_PROJECT");
/// The project the user had selected, empty without one. Tells whether the selection has changed
/// since the context was built.
const SELECTED_PROJECT_VARIABLE: VariableName = custom("PASCAL_SELECTED_PROJECT");
pub const PROJECT_NAME_VARIABLE: VariableName = custom("PASCAL_PROJECT_NAME");
/// The name together with the build mode, when there is a choice.
pub const PROJECT_LABEL_VARIABLE: VariableName = custom("PASCAL_PROJECT_LABEL");
pub const PROJECT_DIRECTORY_VARIABLE: VariableName = custom("PASCAL_PROJECT_DIRECTORY");
pub const BUILD_MODE_VARIABLE: VariableName = custom("PASCAL_BUILD_MODE");
pub const EXECUTABLE_VARIABLE: VariableName = custom("PASCAL_EXECUTABLE");
/// Like [`PROJECT_LABEL_VARIABLE`] for the project which runs the tests of the file.
pub(crate) const TEST_PROJECT_LABEL_VARIABLE: VariableName = custom("PASCAL_TEST_PROJECT_LABEL");
/// `TClass.Method`
const TEST_NAME_VARIABLE: VariableName = custom("PASCAL_TEST_NAME");

/// The tags and captures of `runnables.scm`.
const PROGRAM_TAG: &str = "pascal-program";
const TEST_TAG: &str = "pascal-test";
const PROGRAM_CAPTURE: VariableName = custom("_pascal_program");
const TEST_CLASS_CAPTURE: VariableName = custom("_test_class");
const TEST_METHOD_CAPTURE: VariableName = custom("_test_method");

/// Set for the tasks of [`debug_build_task`].
const LAUNCH_ENVIRONMENT_VARIABLE: &str = "PASCAL_DEBUG_LAUNCH";

/// Projects which were created or deleted in the meantime appear after this time. Changes of known
/// projects are noticed at once.
const MODEL_LIFETIME: Duration = Duration::from_secs(30);

/// What a task does. The commands depend on the project of the file and are therefore stored in
/// task variables, while the templates are always the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Build,
    Rebuild,
    Run,
    Check,
    BuildTests,
    /// Runs a single test.
    RunTest,
    RunAllTests,
}

impl Action {
    const ALL: [Self; 7] = [
        Self::Build,
        Self::Rebuild,
        Self::Run,
        Self::Check,
        Self::BuildTests,
        Self::RunTest,
        Self::RunAllTests,
    ];

    fn variable(self, suffix: &str) -> VariableName {
        let name = match self {
            Self::Build => "BUILD",
            Self::Rebuild => "REBUILD",
            Self::Run => "RUN",
            Self::Check => "CHECK",
            Self::BuildTests => "BUILD_TESTS",
            Self::RunTest => "RUN_TEST",
            Self::RunAllTests => "RUN_ALL_TESTS",
        };
        VariableName::Custom(format!("PASCAL_{name}_{suffix}").into())
    }

    fn command(self) -> VariableName {
        self.variable("COMMAND")
    }

    fn directory(self) -> VariableName {
        self.variable("DIRECTORY")
    }

    /// What is started after the build, as JSON.
    fn launch(self) -> VariableName {
        self.variable("LAUNCH")
    }

    /// The action which builds what this one starts.
    fn build_action(self) -> Option<Self> {
        match self {
            Self::Run => Some(Self::Build),
            Self::RunTest | Self::RunAllTests => Some(Self::BuildTests),
            Self::Build | Self::Rebuild | Self::Check | Self::BuildTests => None,
        }
    }

    fn insert_command(self, command: &CommandLine, variables: &mut TaskVariables) {
        variables.insert(self.command(), command_text(command));
        variables.insert(self.directory(), text(&command.working_directory));
    }

    /// Stores a command which builds the project and then starts it.
    fn insert_launch(
        self,
        build: &CommandLine,
        launch: &CommandLine,
        variables: &mut TaskVariables,
    ) -> Result<()> {
        variables.insert(self.launch(), serde_json::to_string(launch)?);
        variables.insert(
            self.command(),
            format!("{} && {}", command_text(build), launch_text(launch)),
        );
        variables.insert(self.directory(), text(&build.working_directory));
        Ok(())
    }

    fn template(self, label: String, runs_on_windows: bool) -> TaskTemplate {
        TaskTemplate {
            label,
            command: self.command().template_value(),
            cwd: Some(self.directory().template_value()),
            // The commands are written for these shells, whatever the user works with.
            shell: Shell::Program(if runs_on_windows { "cmd.exe" } else { "sh" }.to_owned()),
            save: SaveStrategy::All,
            reveal: if self.build_action().is_some() {
                RevealStrategy::Always
            } else {
                RevealStrategy::NoFocus
            },
            ..TaskTemplate::default()
        }
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Quotes a part of a command for `sh`, or for `cmd.exe` on Windows.
fn quote(part: &str) -> Cow<'_, str> {
    let is_plain = |character: char| {
        character.is_alphanumeric()
            || "_-+=:,./@".contains(character)
            || (cfg!(windows) && character == '\\')
    };
    if !part.is_empty() && part.chars().all(is_plain) {
        Cow::Borrowed(part)
    } else if cfg!(windows) {
        Cow::Owned(format!("\"{}\"", part.replace('"', "\\\"")))
    } else {
        Cow::Owned(format!("'{}'", part.replace('\'', r"'\''")))
    }
}

fn command_text(command: &CommandLine) -> String {
    // `cmd.exe` is the shell of the task anyway.
    if command.program.eq_ignore_ascii_case("cmd.exe")
        && let Some(script) = command.arguments.last()
    {
        return script.clone();
    }
    let mut result = quote(&command.program).into_owned();
    for argument in &command.arguments {
        result.push(' ');
        result.push_str(&quote(argument));
    }
    result
}

/// Tells the user why there is no command, for example because the compiler was not found.
fn failing_command(error: &Error, working_directory: PathBuf) -> CommandLine {
    let message = format!("{error:#}");
    let (program, arguments) = if cfg!(windows) {
        let message = message.replace(['"', '%', '\n', '\r'], " ");
        let script = format!("(echo \"{message}\" 1>&2 & exit /b 1)");
        (
            "cmd.exe",
            ["/D", "/S", "/C", &script].map(str::to_owned).to_vec(),
        )
    } else {
        let script = format!("echo {} >&2; exit 1", quote(&message));
        ("sh", ["-c", &script].map(str::to_owned).to_vec())
    };
    CommandLine {
        program: program.to_owned(),
        arguments,
        working_directory,
        environment: Vec::new(),
    }
}

fn launch_text(command: &CommandLine) -> String {
    let directory = text(&command.working_directory);
    let mut result = if cfg!(windows) {
        format!("cd /D {}", quote(&directory))
    } else {
        format!("cd {}", quote(&directory))
    };
    result.push_str(" && ");
    if cfg!(windows) {
        for (name, value) in &command.environment {
            result.push_str(&format!("set \"{name}={value}\" && "));
        }
    } else {
        // Signals should reach the program instead of the shell.
        result.push_str("exec ");
        if !command.environment.is_empty() {
            result.push_str("env ");
        }
        for (name, value) in &command.environment {
            result.push_str(&quote(&format!("{name}={value}")));
            result.push(' ');
        }
    }
    result.push_str(&command_text(command));
    result
}

pub(crate) fn task_templates(runs_on_windows: bool) -> TaskTemplates {
    let project = PROJECT_LABEL_VARIABLE.template_value();
    let tests = TEST_PROJECT_LABEL_VARIABLE.template_value();
    let template = |action: Action, label: String| action.template(label, runs_on_windows);
    let run = template(Action::Run, format!("Run {project}"));
    let build = template(Action::Build, format!("Build {project}"));
    let run_all_tests = template(Action::RunAllTests, format!("Run all tests of {tests}"));
    let with_tag = |template: &TaskTemplate, tag: &str| TaskTemplate {
        tags: vec![tag.to_owned()],
        ..template.clone()
    };
    TaskTemplates(vec![
        // Templates with tags are only offered at the places which have them.
        with_tag(&run, PROGRAM_TAG),
        with_tag(&build, PROGRAM_TAG),
        with_tag(
            &template(
                Action::RunTest,
                format!("Test {}", TEST_NAME_VARIABLE.template_value()),
            ),
            TEST_TAG,
        ),
        with_tag(&run_all_tests, TEST_TAG),
        run,
        build,
        template(Action::Rebuild, format!("Rebuild {project} (clean)")),
        template(
            Action::Check,
            format!(
                "Check syntax of {}",
                VariableName::Filename.template_value()
            ),
        ),
        run_all_tests,
    ])
}

/// Makes the task of a debugger out of a task which runs a program: it only builds the program and
/// tells [`launch_command`] what to start. `None` for other tasks.
pub fn debug_build_task(template: &TaskTemplate) -> Option<TaskTemplate> {
    let action = Action::ALL
        .into_iter()
        .find(|action| action.command().template_value() == template.command)?;
    let build_action = action.build_action()?;
    let mut environment = template.env.clone();
    environment.insert(
        LAUNCH_ENVIRONMENT_VARIABLE.to_owned(),
        action.launch().template_value(),
    );
    Some(TaskTemplate {
        command: build_action.command().template_value(),
        cwd: Some(build_action.directory().template_value()),
        env: environment,
        tags: Vec::new(),
        ..template.clone()
    })
}

pub(crate) fn is_debug_build_task(template: &TaskTemplate) -> bool {
    template.env.contains_key(LAUNCH_ENVIRONMENT_VARIABLE)
}

/// The labels of the tasks which name a project and can be debugged, always in the same order.
pub(crate) fn task_labels(variables: &TaskVariables) -> impl Iterator<Item = Option<String>> {
    [
        ("Run", PROJECT_LABEL_VARIABLE),
        ("Run all tests of", TEST_PROJECT_LABEL_VARIABLE),
    ]
    .map(|(action, variable)| Some(format!("{action} {}", variables.get(&variable)?)))
    .into_iter()
}

/// The program to debug after the build task made by [`debug_build_task`].
pub fn launch_command(task: &SpawnInTerminal) -> Result<CommandLine> {
    let launch = task
        .env
        .get(LAUNCH_ENVIRONMENT_VARIABLE)
        .context("the task does not tell which program to debug")?;
    serde_json::from_str(launch).context("the program to debug is not valid JSON")
}

/// How a program which runs tests can be told to run a single one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestRunner {
    FpcUnitConsole,
    DUnitX,
    /// Runs all of its tests, or shows a window to choose them.
    Other,
}

impl TestRunner {
    fn of_project(project: &Project) -> Option<Self> {
        let source = read_text(project.main_source.as_deref()?).ok()?;
        let units: Vec<String> = read_main_source(&source)
            .units
            .into_iter()
            .map(|unit| unit.name.to_lowercase())
            .collect();
        let uses = |name: &str| units.iter().any(|unit| unit == name);
        if uses("consoletestrunner") {
            Some(Self::FpcUnitConsole)
        } else if units.iter().any(|unit| unit.starts_with("dunitx.")) {
            Some(Self::DUnitX)
        } else if ["guitestrunner", "texttestrunner", "testregistry", "fpcunit"]
            .into_iter()
            .any(uses)
        {
            Some(Self::Other)
        } else {
            None
        }
    }

    fn arguments_for_all(self) -> Vec<String> {
        match self {
            Self::FpcUnitConsole => vec!["--all".to_owned(), "--format=plain".to_owned()],
            Self::DUnitX | Self::Other => Vec::new(),
        }
    }

    fn arguments_for(self, unit: &str, class: &str, method: &str) -> Vec<String> {
        match self {
            Self::FpcUnitConsole => vec![
                format!("--suite={class}.{method}"),
                "--format=plain".to_owned(),
            ],
            Self::DUnitX => vec![format!("--run:{unit}.{class}.{method}")],
            Self::Other => Vec::new(),
        }
    }
}

/// The projects of a worktree. Loading them takes up to some hundred milliseconds, and the editor
/// asks for tasks whenever a file is opened.
struct CachedModel {
    settings: ServerSettings,
    selection: Selection,
    model: ProjectModel,
    loaded_at: Instant,
    /// The project files with the times of their last change.
    files: Vec<(PathBuf, Option<SystemTime>)>,
    test_projects: OnceLock<Vec<(PathBuf, TestRunner)>>,
}

fn modification_time(file: &Path) -> Option<SystemTime> {
    fs::metadata(file).ok()?.modified().ok()
}

impl CachedModel {
    fn load(
        settings: ServerSettings,
        selection: Selection,
        root: Option<PathBuf>,
        system: SystemEnvironment,
    ) -> Self {
        let mut model = ProjectModel::load(settings.clone(), root.into_iter().collect(), system);
        selection.apply(&mut model);
        let mut files: Vec<PathBuf> = model
            .projects()
            .flat_map(|project| project.source_files.iter().cloned())
            .collect();
        files.sort();
        files.dedup();
        let files = files
            .into_iter()
            .map(|file| {
                let time = modification_time(&file);
                (file, time)
            })
            .collect();
        Self {
            settings,
            selection,
            model,
            loaded_at: Instant::now(),
            files,
            test_projects: OnceLock::new(),
        }
    }

    fn is_valid(&self, settings: &ServerSettings, selection: &Selection) -> bool {
        self.settings == *settings
            && self.selection == *selection
            && self.loaded_at.elapsed() < MODEL_LIFETIME
            && self
                .files
                .iter()
                .all(|(file, time)| modification_time(file) == *time)
    }

    fn test_projects(&self) -> &[(PathBuf, TestRunner)] {
        self.test_projects.get_or_init(|| {
            self.model
                .projects()
                .filter_map(|project| {
                    Some((project.file.clone(), TestRunner::of_project(project)?))
                })
                .collect()
        })
    }
}

/// By worktree root. Every model has a lock of its own, so worktrees do not wait for each other.
type ModelCache = Mutex<HashMap<Option<PathBuf>, Arc<Mutex<Option<CachedModel>>>>>;

/// The projects of a context which is built again.
struct PreviousProjects {
    active: PathBuf,
    selected: Option<PathBuf>,
}

impl PreviousProjects {
    fn from_variables(variables: &TaskVariables) -> Option<Self> {
        Some(Self {
            active: variables.get(&PROJECT_VARIABLE)?.into(),
            selected: variables
                .get(&SELECTED_PROJECT_VARIABLE)
                .filter(|file| !file.is_empty())
                .map(PathBuf::from),
        })
    }
}

/// Everything a background thread needs to find out what can be done with a file.
struct ContextRequest {
    file: PathBuf,
    worktree_root: Option<PathBuf>,
    settings: ServerSettings,
    system: SystemEnvironment,
    state_directory: PathBuf,
    /// For what the compiler generates when a file is checked.
    output_directory: PathBuf,
    is_program: bool,
    /// The class and the method.
    test: Option<(String, String)>,
    previous: Option<PreviousProjects>,
}

impl ContextRequest {
    fn variables(self, cache: &ModelCache) -> Result<TaskVariables> {
        let selection = self
            .worktree_root
            .as_deref()
            .map(|root| SelectionStore::new(&self.state_directory).load(root))
            .unwrap_or_default();
        let entry = cache
            .lock()
            .entry(self.worktree_root.clone())
            .or_default()
            .clone();
        let mut cached = entry.lock();
        cached.take_if(|cached| !cached.is_valid(&self.settings, &selection));
        let cached = cached.get_or_insert_with(|| {
            CachedModel::load(
                self.settings.clone(),
                selection,
                self.worktree_root.clone(),
                self.system.clone(),
            )
        });

        let mut variables = TaskVariables::default();
        let association = cached.model.associate(&self.file);
        let selected = cached.model.selected_project();
        variables.insert(
            SELECTED_PROJECT_VARIABLE,
            selected.map_or_else(String::new, |project| text(&project.file)),
        );
        if let Some(project) = self.active_project(&cached.model, &association) {
            self.insert_project(&project, &cached.model, &mut variables)?;
        }
        self.insert_check(&cached.model, &association, &mut variables);
        self.insert_tests(cached, &association, &mut variables)?;
        Ok(variables)
    }

    fn active_project(
        &self,
        model: &ProjectModel,
        association: &FileAssociation,
    ) -> Option<Arc<Project>> {
        if let Some(previous) = &self.previous {
            // Running something again keeps its project, unless the user has selected another one.
            let selected = model
                .selected_project()
                .filter(|project| previous.selected.as_ref() != Some(&project.file));
            if let Some(project) = selected.or_else(|| model.project(&previous.active)) {
                return Some(project.clone());
            }
        }
        let project_of_program = || {
            association
                .candidates
                .iter()
                .find(|candidate| candidate.reason == AssociationReason::MainSource)
                .map(|candidate| candidate.project.clone())
                .or_else(|| self.program_without_project(model))
        };
        if self.is_program
            && let Some(project) = project_of_program()
        {
            return Some(project);
        }
        model
            .selected_project()
            .cloned()
            .or_else(|| association.project.clone())
            .or_else(project_of_program)
    }

    fn program_without_project(&self, model: &ProjectModel) -> Option<Arc<Project>> {
        if !matches!(extension(&self.file).as_str(), "lpr" | "pas" | "pp" | "p") {
            return None;
        }
        let source = read_text(&self.file).ok()?;
        let has_header = matches!(
            read_main_source(&source).keyword.as_str(),
            "program" | "library"
        );
        if !has_header && !self.is_program {
            return None;
        }
        let choice = ProjectChoice {
            build_mode: None,
            target: self.settings.target.as_deref().and_then(Target::parse),
        };
        let loader = ProjectLoader {
            installation: model.installation(),
            settings: &model.settings,
            workspace_root: model.roots.first().map_or(Path::new(""), PathBuf::as_path),
        };
        match loader.load(&self.file, &choice) {
            Ok(project) => Some(Arc::new(project)),
            Err(error) => {
                log::debug!("{} is not a program: {error:#}", self.file.display());
                None
            }
        }
    }

    fn insert_project(
        &self,
        project: &Project,
        model: &ProjectModel,
        variables: &mut TaskVariables,
    ) -> Result<()> {
        variables.insert(PROJECT_VARIABLE, text(&project.file));
        variables.insert(PROJECT_NAME_VARIABLE, project.name.clone());
        variables.insert(PROJECT_LABEL_VARIABLE, project_label(project));
        variables.insert(PROJECT_DIRECTORY_VARIABLE, text(&project.directory()));
        if !project.build_mode.is_empty() {
            variables.insert(BUILD_MODE_VARIABLE, project.build_mode.clone());
        }
        if let Some(executable) = &project.executable {
            variables.insert(EXECUTABLE_VARIABLE, text(executable));
        }

        let command = |action| {
            build_command(project, model.toolchain(), action)
                .unwrap_or_else(|error| failing_command(&error, project.directory()))
        };
        let build = command(BuildAction::Build);
        Action::Build.insert_command(&build, variables);
        Action::Rebuild.insert_command(&command(BuildAction::Rebuild), variables);
        match run_command(project) {
            Ok(launch) => Action::Run.insert_launch(&build, &launch, variables)?,
            // Otherwise the program of the previous project would be started.
            Err(error) if self.previous.is_some() => {
                let error = error.context(format!("{} can not be started", project.name));
                let command = failing_command(&error, project.directory());
                Action::Build.insert_command(&command, variables);
            }
            Err(error) => log::debug!("{} can not be started: {error:#}", project.name),
        }
        Ok(())
    }

    fn insert_check(
        &self,
        model: &ProjectModel,
        association: &FileAssociation,
        variables: &mut TaskVariables,
    ) {
        let is_source = matches!(
            extension(&self.file).as_str(),
            "pas" | "pp" | "p" | "lpr" | "dpr"
        );
        if !is_source || association.context.settings.dialect.is_delphi() {
            return;
        }
        let command = check_directory(&self.output_directory, association)
            .context("failed to create a directory for the output of the compiler")
            .and_then(|directory| {
                check_command(
                    &association.context,
                    association.project.as_deref(),
                    model.toolchain(),
                    &self.file,
                    &directory,
                )
            })
            .unwrap_or_else(|error| failing_command(&error, parent_directory(&self.file)));
        Action::Check.insert_command(&command, variables);
    }

    fn insert_tests(
        &self,
        cached: &CachedModel,
        association: &FileAssociation,
        variables: &mut TaskVariables,
    ) -> Result<()> {
        let Some((project, runner)) = test_project(cached, association) else {
            return Ok(());
        };
        let launch = match run_command(project) {
            Ok(launch) => launch,
            Err(error) => {
                log::debug!("{} can not run tests: {error:#}", project.name);
                return Ok(());
            }
        };
        let build = build_command(project, cached.model.toolchain(), BuildAction::Build)
            .unwrap_or_else(|error| failing_command(&error, project.directory()));
        variables.insert(TEST_PROJECT_LABEL_VARIABLE, project_label(project));
        Action::BuildTests.insert_command(&build, variables);
        let all_tests = CommandLine {
            arguments: runner.arguments_for_all(),
            ..launch.clone()
        };
        Action::RunAllTests.insert_launch(&build, &all_tests, variables)?;
        if let Some((class, method)) = &self.test {
            variables.insert(TEST_NAME_VARIABLE, format!("{class}.{method}"));
            let test = CommandLine {
                arguments: runner.arguments_for(&file_stem(&self.file), class, method),
                ..launch
            };
            Action::RunTest.insert_launch(&build, &test, variables)?;
        }
        Ok(())
    }
}

fn project_label(project: &Project) -> String {
    if project.build_modes.len() > 1 {
        format!("{} ({})", project.name, project.build_mode)
    } else {
        project.name.clone()
    }
}

/// The program which runs the tests of a file: the active project, one which contains the file, or
/// the only one there is.
fn test_project<'a>(
    cached: &'a CachedModel,
    association: &FileAssociation,
) -> Option<(&'a Project, TestRunner)> {
    let test_projects = cached.test_projects();
    let preferred = cached
        .model
        .selected_project()
        .into_iter()
        .chain(&association.project)
        .chain(
            association
                .candidates
                .iter()
                .map(|candidate| &candidate.project),
        );
    let (file, runner) = preferred
        .filter_map(|project| {
            test_projects
                .iter()
                .find(|(test_project, _)| *test_project == project.file)
        })
        .next()
        .or(match test_projects {
            [test_project] => Some(test_project),
            _ => None,
        })?;
    Some((cached.model.project(file)?, *runner))
}

/// Where the compiler puts what it generates when a file is checked. Units remain there, so that
/// checking again is fast.
fn check_directory(parent: &Path, association: &FileAssociation) -> io::Result<PathBuf> {
    let mut hasher = DefaultHasher::new();
    match &association.project {
        Some(project) => (&project.file, &project.build_mode).hash(&mut hasher),
        None => association
            .context
            .settings
            .base_directory
            .hash(&mut hasher),
    }
    let directory = parent.join(format!("{:016x}", hasher.finish()));

    // Units which were compiled with other options are of no use.
    let options_file = directory.join("options");
    let options = association.context.fingerprint.to_string();
    if fs::read_to_string(&options_file).ok().as_ref() != Some(&options) {
        match fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::create_dir_all(&directory)?;
        fs::write(&options_file, options)?;
    }
    Ok(directory)
}

#[derive(Default)]
pub struct PascalContextProvider {
    cache: Arc<ModelCache>,
}

impl ContextProvider for PascalContextProvider {
    fn build_context(
        &self,
        variables: &TaskVariables,
        location: ContextLocation<'_>,
        project_env: Option<HashMap<String, String>>,
        _: Arc<dyn LanguageToolchainStore>,
        cx: &mut App,
    ) -> Task<Result<TaskVariables>> {
        let Some(file) = variables.get(&VariableName::File) else {
            return Task::ready(Ok(TaskVariables::default()));
        };
        let worktree_id = location
            .file_location
            .buffer
            .read(cx)
            .file()
            .map(|file| file.worktree_id(cx));
        let mut system = SystemEnvironment::current();
        for (name, value) in project_env.iter().flatten() {
            system.set_variable(name, value);
        }
        let file = PathBuf::from(file);
        let previous = PreviousProjects::from_variables(variables);
        let captured_test = variables
            .get(&TEST_CLASS_CAPTURE)
            .zip(variables.get(&TEST_METHOD_CAPTURE));
        // The captures are not kept in a context.
        let previous_test = || variables.get(&TEST_NAME_VARIABLE)?.rsplit_once('.');
        let request = ContextRequest {
            worktree_root: location.worktree_root,
            settings: ServerSettings {
                // Its answers have no effect on the commands.
                probe_compiler: false,
                ..server_settings(worktree_id, cx)
            },
            system,
            state_directory: state_directory(),
            output_directory: paths::temp_dir().join("pascal"),
            is_program: variables.get(&PROGRAM_CAPTURE).is_some()
                || previous
                    .as_ref()
                    .is_some_and(|previous| previous.active == file),
            test: captured_test
                .or_else(previous_test)
                .map(|(class, method)| (class.to_owned(), method.to_owned())),
            previous,
            file,
        };
        let cache = self.cache.clone();
        cx.background_spawn(async move { request.variables(&cache) })
    }

    fn associated_tasks(
        &self,
        buffer: Option<Entity<Buffer>>,
        cx: &App,
    ) -> Task<Option<TaskTemplates>> {
        // The project can be on another system than the editor.
        let runs_on_windows = buffer
            .and_then(|buffer| Some(buffer.read(cx).file()?.path_style(cx).is_windows()))
            .unwrap_or(cfg!(windows));
        Task::ready(Some(task_templates(runs_on_windows)))
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use pascal_language_server::project::selection::StoredChoice;
    use pretty_assertions::assert_eq;
    use task::TaskContext;
    use tempfile::TempDir;

    use super::*;

    const FILES: &[(&str, &str)] = &[
        // Creates the program which the project describes.
        (
            "tools/lazarus/lazbuild",
            indoc! {r#"
                #!/bin/sh
                echo "lazbuild $*" > ../log
                mkdir -p bin
                printf '#!/bin/sh\nprintf "%%s|" "$PWD" "$GREETING" "$@"' > bin/app
                chmod +x bin/app
            "#},
        ),
        ("tools/lazarus/ide/version.inc", "'4.0'"),
        ("tools/lazarus/lcl/forms.pp", "unit Forms;"),
        ("tools/lazarus/packager/readme", ""),
        ("tools/fpc/fpc", ""),
        (
            "it's work/app/app.lpi",
            r#"<CONFIG><ProjectOptions><Version Value="12"/>
               <General><Title Value="app"/></General>
               <BuildModes>
               <Item Name="Debug" Default="True"/>
               <Item Name="Release"><CompilerOptions><Version Value="11"/>
               <Target><Filename Value="bin/app"/></Target>
               </CompilerOptions></Item>
               </BuildModes>
               <RunParams><FormatVersion Value="2"/><Modes><Mode Name="default">
               <local><CommandLineParams Value="--name &quot;two words&quot; $HOME"/></local>
               <environment><UserOverrides Count="1">
               <Variable0 Name="GREETING" Value="it's me"/>
               </UserOverrides></environment>
               </Mode></Modes></RunParams>
               <Units>
               <Unit><Filename Value="app.lpr"/><IsPartOfProject Value="True"/></Unit>
               <Unit><Filename Value="main.pas"/><IsPartOfProject Value="True"/></Unit>
               </Units></ProjectOptions>
               <CompilerOptions><Version Value="11"/>
               <Target><Filename Value="bin/app"/></Target>
               </CompilerOptions></CONFIG>"#,
        ),
        (
            "it's work/app/app.lpr",
            "program app; uses Main; begin end.",
        ),
        (
            "it's work/app/main.pas",
            "unit Main; interface implementation end.",
        ),
        (
            "it's work/tests/alltests.lpr",
            "program alltests; uses Classes, ConsoleTestRunner, TestMain in 'testmain.pas'; begin end.",
        ),
        (
            "it's work/tests/testmain.pas",
            "unit TestMain; interface implementation end.",
        ),
        ("it's work/loose/hello.pas", "program hello; begin end."),
        ("it's work/loose/bare.pas", "begin end."),
        (
            "it's work/loose/some.pas",
            "unit some; interface implementation end.",
        ),
    ];

    struct Fixture {
        directory: TempDir,
        cache: ModelCache,
    }

    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                directory: tempfile::tempdir().unwrap(),
                cache: ModelCache::default(),
            };
            for (path, content) in FILES {
                let path = fixture.path(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, content).unwrap();
                #[cfg(unix)]
                if path.ends_with("lazbuild") {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                }
            }
            fixture
        }

        fn path(&self, path: &str) -> PathBuf {
            // The temporary directory of macOS is a link.
            self.directory.path().canonicalize().unwrap().join(path)
        }

        fn root(&self) -> PathBuf {
            self.path("it's work")
        }

        fn select(&self, selection: &Selection) {
            SelectionStore::new(&self.path("state"))
                .save(&self.root(), selection)
                .unwrap();
        }

        fn request(&self, file: &str) -> ContextRequest {
            ContextRequest {
                file: self.root().join(file),
                worktree_root: Some(self.root()),
                settings: ServerSettings {
                    lazarus_directory: Some(text(&self.path("tools/lazarus"))),
                    fpc_compiler: Some(text(&self.path("tools/fpc/fpc"))),
                    probe_compiler: false,
                    ..ServerSettings::default()
                },
                system: SystemEnvironment::isolated(self.directory.path()),
                state_directory: self.path("state"),
                output_directory: self.path("output"),
                is_program: false,
                test: None,
                previous: None,
            }
        }

        /// The tasks which are offered for a file, with paths relative to the fixture.
        fn tasks(&self, request: ContextRequest) -> Vec<SpawnInTerminal> {
            let mut task_variables = TaskVariables::from_iter([(
                VariableName::Filename,
                request
                    .file
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            )]);
            task_variables.extend(request.variables(&self.cache).unwrap());
            let context = TaskContext {
                task_variables,
                ..TaskContext::default()
            };
            task_templates(cfg!(windows))
                .0
                .iter()
                .filter(|template| template.tags.is_empty() || template.tags == [TEST_TAG])
                .filter_map(|template| template.resolve_task("test", &context))
                .map(|task| task.resolved)
                .collect()
        }

        fn labels(&self, request: ContextRequest) -> Vec<String> {
            self.tasks(request)
                .into_iter()
                .map(|task| task.full_label)
                .collect()
        }

        fn command(&self, request: ContextRequest, label: &str) -> String {
            let command = self
                .tasks(request)
                .into_iter()
                .find(|task| task.full_label == label)
                .and_then(|task| task.command)
                .unwrap();
            command.replace(&text(&self.path("")), "/")
        }
    }

    #[test]
    fn tasks_depend_on_the_project() {
        let fixture = Fixture::new();
        let of_project = |mode: &str| {
            vec![
                "Run all tests of alltests".to_owned(),
                format!("Run app ({mode})"),
                format!("Build app ({mode})"),
                format!("Rebuild app ({mode}) (clean)"),
                "Check syntax of main.pas".to_owned(),
                "Run all tests of alltests".to_owned(),
            ]
        };
        assert_eq!(
            fixture.labels(fixture.request("app/main.pas")),
            of_project("Debug")
        );

        let mut selection = Selection {
            project_file: Some(fixture.path("it's work/app/app.lpi")),
            ..Selection::default()
        };
        selection.choose(
            &fixture.path("it's work/app/app.lpi"),
            StoredChoice {
                build_mode: Some("Release".to_owned()),
                target: None,
            },
        );
        fixture.select(&selection);
        assert_eq!(
            fixture.labels(fixture.request("app/main.pas")),
            of_project("Release")
        );
        // The selected project is the active one for all files, but a program can always be run.
        let request = fixture.request("loose/hello.pas");
        assert!(
            fixture
                .labels(request)
                .contains(&"Run app (Release)".to_owned())
        );
        let request = ContextRequest {
            is_program: true,
            ..fixture.request("loose/hello.pas")
        };
        assert!(fixture.labels(request).contains(&"Run hello".to_owned()));
    }

    #[test]
    fn running_again_follows_the_selection() {
        let fixture = Fixture::new();
        let select = |project: &str, build_mode: Option<&str>| {
            let project_file = fixture.root().join(project);
            let mut selection = Selection {
                project_file: Some(project_file.clone()),
                ..Selection::default()
            };
            selection.choose(
                &project_file,
                StoredChoice {
                    build_mode: build_mode.map(str::to_owned),
                    target: None,
                },
            );
            fixture.select(&selection);
        };
        let variables = |file: &str, is_program: bool, previous: Option<&TaskVariables>| {
            ContextRequest {
                is_program,
                previous: previous.and_then(PreviousProjects::from_variables),
                ..fixture.request(file)
            }
            .variables(&fixture.cache)
            .unwrap()
        };
        let label = |variables: &TaskVariables| {
            variables
                .get(&PROJECT_LABEL_VARIABLE)
                .map(str::to_owned)
                .unwrap()
        };

        let first = variables("app/main.pas", false, None);
        assert_eq!(label(&first), "app (Debug)");
        select("app/app.lpi", Some("Release"));
        let second = variables("app/main.pas", false, Some(&first));
        assert_eq!(label(&second), "app (Release)");
        let command = second.get(&Action::Build.command()).unwrap();
        assert!(command.contains("--build-mode=Release"), "{command}");

        // A program that was started by itself remains until another project is selected.
        let hello = variables("loose/hello.pas", true, None);
        assert_eq!(label(&hello), "hello");
        let hello = variables("loose/hello.pas", true, Some(&hello));
        assert_eq!(label(&hello), "hello");
        select("tests/alltests.lpr", None);
        let tests = variables("loose/hello.pas", true, Some(&hello));
        assert_eq!(label(&tests), "alltests");
        assert_eq!(
            label(&variables("app/main.pas", false, Some(&second))),
            "alltests"
        );
    }

    #[test]
    fn programs_need_no_project() {
        let fixture = Fixture::new();
        for (file, is_program, expected) in [
            ("loose/hello.pas", false, Some("Run hello")),
            ("loose/bare.pas", true, Some("Run bare")),
            ("loose/some.pas", false, None),
        ] {
            fs::remove_dir_all(fixture.path("it's work/app")).ok();
            fs::remove_dir_all(fixture.path("it's work/tests")).ok();
            let request = ContextRequest {
                is_program,
                ..fixture.request(file)
            };
            let labels = fixture.labels(request);
            assert_eq!(
                labels
                    .iter()
                    .map(String::as_str)
                    .find(|label| label.starts_with("Run")),
                expected,
                "{file}"
            );
            assert!(labels.iter().any(|label| label.starts_with("Check syntax")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn commands_are_written_for_the_shell() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.command(fixture.request("app/main.pas"), "Build app (Debug)"),
            "/tools/lazarus/lazbuild --quiet --build-mode=Debug '/it'\\''s work/app/app.lpi'"
        );
        let request = ContextRequest {
            test: Some(("TMainTest".to_owned(), "TestIt".to_owned())),
            ..fixture.request("tests/testmain.pas")
        };
        let command = fixture.command(request, "Test TMainTest.TestIt");
        assert!(
            command.ends_with(
                "alltests.lpr && cd '/it'\\''s work/tests' && \
                 exec '/it'\\''s work/tests/alltests' --suite=TMainTest.TestIt --format=plain"
            ),
            "{command}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "nothing else runs on the thread which waits for the commands"
    )]
    fn commands_build_and_run() {
        let fixture = Fixture::new();
        let run = || {
            let task = fixture
                .tasks(fixture.request("app/main.pas"))
                .into_iter()
                .find(|task| task.full_label == "Run app (Debug)")
                .unwrap();
            assert_eq!(task.shell, Shell::Program("sh".to_owned()));
            std::process::Command::new("sh")
                .arg("-c")
                .arg(task.command.unwrap())
                .current_dir(task.cwd.unwrap())
                .output()
                .unwrap()
        };
        let output = run();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "{}|it's me|--name|two words|$HOME|",
                text(&fixture.path("it's work/app/bin"))
            )
        );
        assert!(fixture.path("it's work/log").is_file());

        fs::remove_file(fixture.path("tools/lazarus/lazbuild")).unwrap();
        let output = run();
        assert!(!output.status.success() && output.stdout.is_empty());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("`lazbuild` was not found"), "{message}");
    }

    #[test]
    fn debuggers_get_what_a_task_runs() {
        let fixture = Fixture::new();
        let variables = fixture
            .request("app/main.pas")
            .variables(&fixture.cache)
            .unwrap();
        let context = TaskContext {
            task_variables: variables,
            ..TaskContext::default()
        };
        let templates = task_templates(cfg!(windows)).0;
        let debug_tasks: Vec<TaskTemplate> =
            templates.iter().filter_map(debug_build_task).collect();
        assert_eq!(
            debug_tasks
                .iter()
                .map(|template| template.label.clone())
                .collect::<Vec<_>>(),
            templates
                .iter()
                .filter(|template| template.label.starts_with("Run")
                    || template.label.starts_with("Test"))
                .map(|template| template.label.clone())
                .collect::<Vec<_>>()
        );
        let task = debug_tasks[0].resolve_task("test", &context).unwrap();
        let build = templates
            .iter()
            .find(|template| template.label.starts_with("Build"))
            .and_then(|template| template.resolve_task("test", &context))
            .unwrap();
        assert_eq!(task.resolved.command, build.resolved.command);
        let launch = launch_command(&task.resolved).unwrap();
        assert_eq!(
            Path::new(&launch.program).parent(),
            Some(fixture.path("it's work/app/bin").as_path())
        );
        assert_eq!(launch.arguments, ["--name", "two words", "$HOME"]);
        assert!(launch_command(&build.resolved).is_err());
    }

    #[test]
    fn models_are_reused_until_a_project_changes() {
        let fixture = Fixture::new();
        let loaded_at = || {
            let entry = fixture.cache.lock().get(&Some(fixture.root())).cloned();
            entry
                .and_then(|entry| entry.lock().as_ref().map(|cached| cached.loaded_at))
                .unwrap()
        };
        fixture.labels(fixture.request("app/main.pas"));
        let first = loaded_at();
        fixture.labels(fixture.request("tests/testmain.pas"));
        assert_eq!(loaded_at(), first);

        let project_file = fs::File::options()
            .write(true)
            .open(fixture.path("it's work/app/app.lpi"))
            .unwrap();
        project_file
            .set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        fixture.labels(fixture.request("app/main.pas"));
        assert!(loaded_at() > first);
    }

    #[test]
    fn output_of_other_options_is_removed() {
        let fixture = Fixture::new();
        fixture.labels(fixture.request("app/main.pas"));
        let directories: Vec<PathBuf> = fs::read_dir(fixture.path("output"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let [directory] = directories.as_slice() else {
            panic!("expected one directory instead of {directories:?}");
        };
        let unit = directory.join("main.ppu");
        fs::write(&unit, "").unwrap();
        fixture.labels(fixture.request("app/main.pas"));
        assert!(unit.exists());

        let mut request = fixture.request("app/main.pas");
        request.settings.defines = vec!["OTHER".to_owned()];
        fixture.labels(request);
        assert!(directory.exists() && !unit.exists());
    }
}
