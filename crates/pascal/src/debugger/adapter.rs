use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use dap::{
    DebugRequest, StartDebuggingRequestArguments, StartDebuggingRequestArgumentsRequest,
    adapters::{
        DapDelegate, DebugAdapter, DebugAdapterBinary, DebugAdapterName, DebugTaskDefinition,
    },
};
use gpui::{AppContext as _, AsyncApp, SharedString};
use language::LanguageName;
use pascal_language_server::project::{
    files::extension,
    settings::SystemEnvironment,
    tasks::{CommandLine, run_command},
};
use serde_json::{Map, Value};
use task::{DebugScenario, ZedDebugConfig};
use util::ResultExt as _;

use super::{
    configuration::{self, DebugConfiguration, Engine, SCRIPT_OPTIONS_VARIABLE},
    gdb::{self, GdbProblem},
    program::{ProjectDebuggerOptions, ProjectRequest, is_free_pascal_program},
    scripts::{self, GDB_SCRIPT, LLDB_SCRIPT},
};
use crate::{LANGUAGE_NAME, server_settings, state_directory};

const USING_CODE_LLDB: &str =
    "Using CodeLLDB instead, which can not call functions of the program.";

/// What the user has set for the adapter in the section `dap` of the settings.
#[derive(Clone, Default)]
struct UserOverrides {
    path: Option<PathBuf>,
    arguments: Option<Vec<String>>,
    environment: HashMap<String, String>,
}

/// Debugs programs of Free Pascal with GDB or CodeLLDB, extended by scripts which know the types and
/// the runtime library of Pascal.
pub struct PascalDebugAdapter {
    pub code_lldb: Option<Arc<dyn DebugAdapter>>,
}

impl PascalDebugAdapter {
    pub const NAME: &'static str = "Pascal";

    async fn start(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        label: &SharedString,
        mut configuration: DebugConfiguration,
        overrides: UserOverrides,
        cx: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        let mut environment = delegate.shell_env().await;
        environment.extend(overrides.environment.clone());
        self.complete_from_project(delegate, &mut configuration, &environment, cx)
            .await?;
        find_program(delegate, &mut configuration).await?;
        let directory = scripts::install(
            &delegate.fs(),
            &paths::debug_adapters_dir().join(Self::NAME),
        )
        .await?;

        let has_lldb_path = overrides
            .path
            .as_ref()
            .and_then(|path| path.file_stem())
            .is_some_and(|name| name.to_string_lossy().contains("lldb"));
        let chosen_engine = configuration.engine.or(overrides.path.as_ref().map(|_| {
            if has_lldb_path {
                Engine::Lldb
            } else {
                Engine::Gdb
            }
        }));
        if chosen_engine.unwrap_or_else(Engine::default_for_host) == Engine::Gdb {
            let path = configuration.gdb_path.clone().or_else(|| {
                let path = overrides.path.as_ref().filter(|_| !has_lldb_path)?;
                Some(path.to_string_lossy().into_owned())
            });
            match gdb::find(path, delegate.as_ref(), &environment).await {
                Ok(path) => {
                    let script = directory.join(GDB_SCRIPT);
                    return gdb_binary(
                        delegate,
                        &configuration,
                        &path,
                        &script,
                        overrides.arguments,
                        environment,
                    );
                }
                Err(problem) if chosen_engine.is_some() => return Err(problem.into()),
                Err(problem) => {
                    delegate.output_to_console(format!("{problem}\n{USING_CODE_LLDB}"));
                }
            }
        }
        let overrides = UserOverrides {
            path: overrides.path.filter(|_| has_lldb_path),
            ..overrides
        };
        self.lldb_binary(delegate, label, &configuration, &directory, overrides, cx)
            .await
    }

    /// Takes what the configuration does not tell from the project.
    async fn complete_from_project(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        configuration: &mut DebugConfiguration,
        environment: &HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let is_launch = configuration.request == StartDebuggingRequestArgumentsRequest::Launch;
        let needs_program = configuration.program.is_none()
            && (is_launch
                || configuration.core_file.is_some()
                || configuration.remote_target.is_some());
        if needs_program {
            let mut system = SystemEnvironment::current();
            for (name, value) in environment {
                system.set_variable(name, value);
            }
            let worktree_id = delegate.worktree_id();
            let request = ProjectRequest {
                root: delegate.worktree_root_path().to_path_buf(),
                settings: cx.update(|cx| server_settings(Some(worktree_id), cx)),
                system,
                state_directory: state_directory(),
                project_file: configuration.project_file.clone(),
                build_mode: configuration.build_mode.clone(),
            };
            let (project, command) = cx
                .background_spawn(async move {
                    let project = request.load()?;
                    let command = run_command(&project)?;
                    anyhow::Ok((project, command))
                })
                .await?;
            configuration.project_file = Some(project.file.clone());
            if !project.build_mode.is_empty() {
                configuration.build_mode = Some(project.build_mode.clone());
            }
            use_run_command(configuration, command);
        }

        let Some(project_file) = configuration
            .project_file
            .clone()
            .filter(|file| extension(file) == "lpi")
        else {
            return Ok(());
        };
        let build_mode = configuration.build_mode.clone();
        let options = cx
            .background_spawn(async move {
                ProjectDebuggerOptions::read(&project_file, build_mode.as_deref())
            })
            .await
            .log_err()
            .unwrap_or_default();
        if options.optimization_level >= 2 {
            delegate.output_to_console(format!(
                "The program is built with optimizations (-O{}): variables can be missing and steps can jump. \
                 Debug a build mode with -O- or -O1.",
                options.optimization_level
            ));
        }
        use_project_options(configuration, options);
        Ok(())
    }

    async fn lldb_binary(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        label: &SharedString,
        configuration: &DebugConfiguration,
        scripts_directory: &Path,
        overrides: UserOverrides,
        cx: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        let code_lldb = self
            .code_lldb
            .as_ref()
            .context("the debug adapter CodeLLDB is not available")?;
        let definition = DebugTaskDefinition {
            label: label.clone(),
            adapter: code_lldb.name(),
            config: configuration.lldb_configuration(
                &scripts_directory.join(LLDB_SCRIPT),
                delegate.worktree_root_path(),
            )?,
            tcp_connection: None,
        };
        let mut binary = code_lldb
            .get_binary(
                delegate,
                &definition,
                overrides.path,
                overrides.arguments,
                Some(overrides.environment),
                cx,
            )
            .await?;
        binary.envs.insert(
            SCRIPT_OPTIONS_VARIABLE.to_owned(),
            script_options(configuration)?,
        );
        Ok(binary)
    }
}

fn use_run_command(configuration: &mut DebugConfiguration, command: CommandLine) {
    configuration.program = Some(command.program);
    if configuration.arguments.is_none() && !command.arguments.is_empty() {
        configuration.arguments = Some(command.arguments.into());
    }
    configuration
        .working_directory
        .get_or_insert(command.working_directory);
    for (name, value) in command.environment {
        configuration
            .environment
            .entry(name)
            .or_insert(value.into());
    }
}

fn use_project_options(configuration: &mut DebugConfiguration, options: ProjectDebuggerOptions) {
    let script_options = &mut configuration.script_options;
    if options.ignores_all_exceptions {
        script_options
            .break_on_exceptions
            .get_or_insert_with(|| "unhandled".to_owned());
    }
    if !options.ignored_exceptions.is_empty() {
        script_options
            .ignore_exact_exceptions
            .get_or_insert(options.ignored_exceptions);
    }
}

/// Makes the path of the program absolute, because the debuggers do not agree about what it is
/// relative to.
async fn find_program(
    delegate: &Arc<dyn DapDelegate>,
    configuration: &mut DebugConfiguration,
) -> Result<()> {
    let candidates = configuration.program_candidates(delegate.worktree_root_path());
    let Some(first) = candidates.first() else {
        return Ok(());
    };
    for candidate in &candidates {
        if delegate.fs().is_file(candidate).await {
            configuration.program = Some(candidate.to_string_lossy().into_owned());
            return Ok(());
        }
    }
    bail!(
        "The program {} does not exist. Build the project first, or name the task which builds it with \
         `build` in the debug configuration.",
        first.display()
    )
}

fn script_options(configuration: &DebugConfiguration) -> Result<String> {
    Ok(serde_json::to_string(&configuration.script_options)?)
}

fn gdb_binary(
    delegate: &Arc<dyn DapDelegate>,
    configuration: &DebugConfiguration,
    gdb: &Path,
    script: &Path,
    user_arguments: Option<Vec<String>>,
    mut environment: HashMap<String, String>,
) -> Result<DebugAdapterBinary> {
    let root = delegate.worktree_root_path();
    let mut arguments = vec!["-q".to_owned()];
    arguments.extend(
        configuration
            .gdb_arguments
            .clone()
            .or(user_arguments)
            .unwrap_or_default()
            .into_iter()
            .filter(|argument| argument.trim() != "-i=dap"),
    );
    arguments.extend([
        "-ix".to_owned(),
        script.to_string_lossy().into_owned(),
        "-i=dap".to_owned(),
    ]);
    environment.insert(
        SCRIPT_OPTIONS_VARIABLE.to_owned(),
        script_options(configuration)?,
    );
    Ok(DebugAdapterBinary {
        command: Some(gdb.to_string_lossy().into_owned()),
        arguments,
        envs: environment,
        cwd: Some(root.to_path_buf()),
        connection: None,
        request_args: StartDebuggingRequestArguments {
            request: configuration.request,
            configuration: configuration.gdb_request(root),
        },
    })
}

#[async_trait(?Send)]
impl DebugAdapter for PascalDebugAdapter {
    fn name(&self) -> DebugAdapterName {
        DebugAdapterName(SharedString::new_static(Self::NAME))
    }

    fn adapter_language_name(&self) -> Option<LanguageName> {
        Some(LanguageName::new_static(LANGUAGE_NAME))
    }

    fn replaces_previous_session(&self, _: Option<&DebugAdapterBinary>) -> bool {
        true
    }

    async fn config_from_zed_format(&self, scenario: ZedDebugConfig) -> Result<DebugScenario> {
        let mut config = Map::new();
        let mut insert = |name: &str, value: Value| config.insert(name.to_owned(), value);
        match &scenario.request {
            DebugRequest::Launch(launch) => {
                insert("request", "launch".into());
                insert("program", launch.program.clone().into());
                if !launch.args.is_empty() {
                    insert("args", launch.args.clone().into());
                }
                if !launch.env.is_empty() {
                    insert("env", launch.env_json());
                }
                if let Some(directory) = &launch.cwd {
                    insert("cwd", directory.to_string_lossy().into());
                }
            }
            DebugRequest::Attach(attach) => {
                insert("request", "attach".into());
                insert("pid", attach.process_id.into());
            }
        }
        if let Some(stop_on_entry) = scenario.stop_on_entry {
            insert("stopOnEntry", stop_on_entry.into());
        }
        Ok(DebugScenario {
            adapter: scenario.adapter,
            label: scenario.label,
            build: None,
            config: config.into(),
            tcp_connection: None,
        })
    }

    fn dap_schema(&self) -> Value {
        configuration::schema()
    }

    async fn get_binary(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        config: &DebugTaskDefinition,
        user_installed_path: Option<PathBuf>,
        user_args: Option<Vec<String>>,
        user_env: Option<HashMap<String, String>>,
        cx: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        let mut configuration =
            DebugConfiguration::parse(&config.config, delegate.worktree_root_path())?;
        configuration
            .console
            .get_or_insert_with(|| "integratedTerminal".to_owned());
        let overrides = UserOverrides {
            path: user_installed_path,
            arguments: user_args,
            environment: user_env.unwrap_or_default(),
        };
        self.start(delegate, &config.label, configuration, overrides, cx)
            .await
    }
}

/// An adapter for native programs which leaves those of Free Pascal to [`PascalDebugAdapter`], so
/// that configurations written for the common adapters show Pascal values too.
/// `"pascal": false` in a configuration keeps the stock behavior.
pub struct PascalAwareAdapter {
    pub stock: Arc<dyn DebugAdapter>,
    pub pascal: Arc<PascalDebugAdapter>,
    pub engine: Engine,
}

impl PascalAwareAdapter {
    /// The configuration, when it is for a program of Free Pascal.
    async fn pascal_configuration(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        config: &Value,
    ) -> Option<DebugConfiguration> {
        if config.get("pascal") == Some(&Value::Bool(false)) {
            return None;
        }
        let root = delegate.worktree_root_path();
        // The stock adapter may accept what is not understood here.
        let mut configuration = DebugConfiguration::parse(config, root).ok()?;
        for candidate in configuration.program_candidates(root) {
            if delegate.fs().is_file(&candidate).await {
                is_free_pascal_program(&delegate.fs(), &candidate)
                    .await
                    .log_err()
                    .filter(|is_pascal| *is_pascal)?;
                configuration.engine.get_or_insert(self.engine);
                configuration
                    .console
                    .get_or_insert_with(|| "internalConsole".to_owned());
                return Some(configuration);
            }
        }
        None
    }
}

#[async_trait(?Send)]
impl DebugAdapter for PascalAwareAdapter {
    fn name(&self) -> DebugAdapterName {
        self.stock.name()
    }

    async fn config_from_zed_format(&self, scenario: ZedDebugConfig) -> Result<DebugScenario> {
        self.stock.config_from_zed_format(scenario).await
    }

    async fn get_binary(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        config: &DebugTaskDefinition,
        user_installed_path: Option<PathBuf>,
        user_args: Option<Vec<String>>,
        user_env: Option<HashMap<String, String>>,
        cx: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        if let Some(configuration) = self.pascal_configuration(delegate, &config.config).await {
            // The settings are for the debugger of the stock adapter.
            let is_same_engine = configuration.engine == Some(self.engine);
            let overrides = UserOverrides {
                path: user_installed_path.clone().filter(|_| is_same_engine),
                arguments: user_args.clone().filter(|_| is_same_engine),
                environment: user_env.clone().unwrap_or_default(),
            };
            let result = self
                .pascal
                .start(
                    delegate,
                    &config.label,
                    configuration.clone(),
                    overrides.clone(),
                    cx,
                )
                .await;
            let error = match result {
                Err(error) if error.is::<GdbProblem>() => error,
                result => return result,
            };
            let has_gdb = !matches!(
                error.downcast_ref(),
                Some(GdbProblem::NotFound(_) | GdbProblem::DoesNotStart(..))
            );
            if has_gdb || self.pascal.code_lldb.is_none() {
                delegate.output_to_console(format!("Pascal values are not formatted: {error}"));
            } else {
                // Projects shared between systems have configurations for GDB, which macOS lacks.
                delegate.output_to_console(format!("{error}\n{USING_CODE_LLDB}"));
                let configuration = DebugConfiguration {
                    engine: Some(Engine::Lldb),
                    ..configuration
                };
                let overrides = UserOverrides {
                    environment: overrides.environment,
                    ..UserOverrides::default()
                };
                return self
                    .pascal
                    .start(delegate, &config.label, configuration, overrides, cx)
                    .await;
            }
        }
        self.stock
            .get_binary(
                delegate,
                config,
                user_installed_path,
                user_args,
                user_env,
                cx,
            )
            .await
    }

    fn adapter_language_name(&self) -> Option<LanguageName> {
        self.stock.adapter_language_name()
    }

    async fn request_kind(&self, config: &Value) -> Result<StartDebuggingRequestArgumentsRequest> {
        self.stock.request_kind(config).await
    }

    fn dap_schema(&self) -> Value {
        self.stock.dap_schema()
    }

    fn label_for_child_session(
        &self,
        arguments: &StartDebuggingRequestArguments,
    ) -> Option<String> {
        self.stock.label_for_child_session(arguments)
    }

    fn compact_child_session(&self) -> bool {
        self.stock.compact_child_session()
    }

    fn prefer_thread_name(&self) -> bool {
        self.stock.prefer_thread_name()
    }

    fn replaces_previous_session(&self, binary: Option<&DebugAdapterBinary>) -> bool {
        // Other programs than those of Pascal are started without the scripts.
        self.stock.replaces_previous_session(binary)
            || binary.is_some_and(|binary| binary.envs.contains_key(SCRIPT_OPTIONS_VARIABLE))
    }

    fn keep_session_on_last_child_exit(&self, config: &Value) -> bool {
        self.stock.keep_session_on_last_child_exit(config)
    }
}
