use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use dap::{DapLocator, DebugRequest, adapters::DebugAdapterName};
use gpui::{BackgroundExecutor, SharedString};
use pascal_language_server::project::{
    compiler_options::split_command_line,
    files::extension,
    settings::{ServerSettings, SystemEnvironment},
    tasks::{CommandLine, run_command},
};
use serde_json::{Value, json};
use task::{
    BuildTaskDefinition, DebugScenario, LaunchRequest, SpawnInTerminal, TaskContext, TaskTemplate,
};

use super::program::ProjectRequest;
use crate::{
    BUILD_MODE_VARIABLE, PROJECT_VARIABLE, debug_build_task, is_debug_build_task, launch_command,
    state_directory, task_labels,
};

/// Turns the tasks which run a Pascal program, and tasks which call `lazbuild` or `fpc`, into debug
/// sessions.
pub struct PascalLocator;

impl PascalLocator {
    pub const NAME: &'static str = "pascal";
}

#[async_trait]
impl DapLocator for PascalLocator {
    fn name(&self) -> SharedString {
        SharedString::new_static(Self::NAME)
    }

    async fn create_scenario(
        &self,
        build_config: &TaskTemplate,
        resolved_label: &str,
        adapter: &DebugAdapterName,
    ) -> Option<DebugScenario> {
        if !matches!(adapter.as_ref(), "Pascal" | "GDB" | "CodeLLDB") {
            return None;
        }
        let (task_template, label, config) = match debug_build_task(build_config) {
            Some(task_template) => {
                let config = json!({
                    "projectFile": PROJECT_VARIABLE.template_value(),
                    // Programs without a project file have no build mode.
                    "buildMode": format!("${{{BUILD_MODE_VARIABLE}:}}"),
                });
                (task_template, debug_label(resolved_label), config)
            }
            None => {
                BuildCommand::parse(&build_config.command, &build_config.args)?;
                let label = format!("Debug ({resolved_label})");
                (build_config.clone(), label, Value::Null)
            }
        };
        Some(DebugScenario {
            adapter: adapter.0.clone(),
            label: label.into(),
            build: Some(BuildTaskDefinition::Template {
                task_template,
                locator_name: Some(Self::NAME.into()),
            }),
            config,
            tcp_connection: None,
        })
    }

    async fn run(
        &self,
        build_config: SpawnInTerminal,
        executor: BackgroundExecutor,
    ) -> Result<DebugRequest> {
        let command = match launch_command(&build_config) {
            Ok(command) => command,
            Err(error) => {
                let build = BuildCommand::parse(
                    build_config.command.as_deref().unwrap_or_default(),
                    &build_config.args,
                )
                .ok_or(error)?;
                executor
                    .spawn(async move { build.find_program(&build_config) })
                    .await?
            }
        };
        Ok(DebugRequest::Launch(LaunchRequest {
            program: command.program,
            cwd: Some(command.working_directory),
            args: command.arguments,
            env: command.environment.into_iter().collect(),
        }))
    }

    fn needs_current_context(&self, build_task: &TaskTemplate) -> bool {
        is_debug_build_task(build_task)
    }

    fn label_in_context(
        &self,
        label: &SharedString,
        previous: &TaskContext,
        current: &TaskContext,
    ) -> SharedString {
        task_labels(&previous.task_variables)
            .zip(task_labels(&current.task_variables))
            .find(|(previous, _)| {
                previous
                    .as_ref()
                    .is_some_and(|previous| debug_label(previous) == label.as_ref())
            })
            .and_then(|(_, current)| Some(debug_label(&current?).into()))
            .unwrap_or_else(|| label.clone())
    }
}

/// "Run app (Debug)" -> "Debug app (Debug)"
fn debug_label(label: &str) -> String {
    let subject = ["Run ", "Test "]
        .into_iter()
        .find_map(|verb| label.strip_prefix(verb))
        .unwrap_or(label);
    format!("Debug {subject}")
}

/// A command line of `lazbuild` or of the compiler.
#[derive(Debug, PartialEq, Eq)]
struct BuildCommand {
    is_compiler: bool,
    program: String,
    source: String,
    build_mode: Option<String>,
}

impl BuildCommand {
    fn parse(command: &str, arguments: &[String]) -> Option<Self> {
        // Tasks have the command and its arguments separately or in one line.
        let mut parts = if arguments.is_empty() {
            split_command_line(command)
        } else {
            let mut parts = vec![command.to_owned()];
            parts.extend(arguments.iter().cloned());
            parts
        }
        .into_iter();
        let program = parts.next()?;
        let name = Path::new(&program)
            .file_stem()?
            .to_string_lossy()
            .to_lowercase();
        let is_compiler = match name.as_str() {
            "lazbuild" => false,
            "fpc" => true,
            // ppcx64, ppcarm, ppcrossx64...
            _ if name.starts_with("ppc") => true,
            _ => return None,
        };
        let extensions: &[&str] = if is_compiler {
            &["lpr", "dpr", "pas", "pp", "p"]
        } else {
            &["lpi"]
        };

        let (mut source, mut build_mode) = (None, None);
        while let Some(part) = parts.next() {
            if let Some(mode) = part
                .strip_prefix("--build-mode=")
                .or(part.strip_prefix("--bm="))
            {
                build_mode = Some(mode.to_owned());
            } else if !is_compiler && matches!(part.as_str(), "--build-mode" | "--bm") {
                build_mode = parts.next();
            } else if !part.starts_with('-')
                && extensions.contains(&extension(Path::new(&part)).as_str())
            {
                source = Some(part);
            }
        }
        Some(Self {
            is_compiler,
            program,
            source: source?,
            build_mode,
        })
    }

    /// Reads the project to find out what the command has built.
    fn find_program(&self, task: &SpawnInTerminal) -> Result<CommandLine> {
        let mut system = SystemEnvironment::current();
        for (name, value) in &task.env {
            system.set_variable(name, value);
        }
        let directory = match &task.cwd {
            Some(directory) => directory.clone(),
            None => bail!("the task has no working directory"),
        };
        let mut settings = ServerSettings {
            probe_compiler: false,
            ..ServerSettings::default()
        };
        let program = PathBuf::from(&self.program);
        if program.is_absolute() {
            if self.is_compiler {
                settings.fpc_compiler = Some(self.program.clone());
            } else {
                settings.lazarus_directory = program
                    .parent()
                    .map(|directory| directory.to_string_lossy().into_owned());
            }
        }
        let project = ProjectRequest {
            root: directory.clone(),
            settings,
            system,
            state_directory: state_directory(),
            project_file: Some(directory.join(&self.source)),
            build_mode: self.build_mode.clone(),
        }
        .load()?;
        run_command(&project).context("the task does not build a program which can be debugged")
    }
}

#[cfg(test)]
mod tests {
    use collections::HashMap;
    use gpui::TestAppContext;
    use pretty_assertions::assert_eq;
    use std::fs;

    use super::*;
    use crate::tasks::{PROJECT_LABEL_VARIABLE, TEST_PROJECT_LABEL_VARIABLE, task_templates};

    async fn scenario(template: &TaskTemplate, label: &str) -> Option<DebugScenario> {
        PascalLocator
            .create_scenario(template, label, &DebugAdapterName("Pascal".into()))
            .await
    }

    #[gpui::test]
    async fn test_scenarios_of_own_tasks() {
        let mut labels = Vec::new();
        for template in task_templates(cfg!(windows)).0 {
            let scenario = scenario(&template, &template.label).await;
            assert_eq!(
                scenario.is_some(),
                template.label.starts_with("Run") || template.label.starts_with("Test"),
                "{}",
                template.label
            );
            let Some(scenario) = scenario else {
                continue;
            };
            let Some(BuildTaskDefinition::Template { task_template, .. }) = &scenario.build else {
                panic!("the scenario builds nothing");
            };
            assert!(PascalLocator.needs_current_context(task_template));
            assert_eq!(scenario.adapter, "Pascal");
            // Otherwise the configuration would be used without running the locator.
            assert_eq!(scenario.config.get("request"), None);
            assert_eq!(scenario.config["projectFile"], "$ZED_CUSTOM_PASCAL_PROJECT");
            labels.push(scenario.label.to_string());
        }
        assert!(labels.contains(&"Debug $ZED_CUSTOM_PASCAL_PROJECT_LABEL".to_owned()));
        assert!(labels.contains(&"Debug $ZED_CUSTOM_PASCAL_TEST_NAME".to_owned()));
    }

    #[gpui::test]
    async fn test_scenarios_of_other_tasks() {
        let template = |command: &str, args: &[&str]| TaskTemplate {
            label: "Compile".to_owned(),
            command: command.to_owned(),
            args: args.iter().map(ToString::to_string).collect(),
            ..TaskTemplate::default()
        };
        let build = template("lazbuild", &["--build-mode=Debug", "src/app.lpi"]);
        let scenario_of_build = scenario(&build, "Compile").await.unwrap();
        assert!(!PascalLocator.needs_current_context(&build));
        assert_eq!(scenario_of_build.label, "Debug (Compile)");
        assert_eq!(scenario_of_build.config, Value::Null);
        for other in [
            template("./build.sh", &["compile"]),
            template("lazbuild", &["package.lpk"]),
            template("fpc", &["-h"]),
            template("", &[]),
        ] {
            assert_eq!(scenario(&other, "Compile").await, None);
        }
    }

    #[test]
    fn labels_of_scenarios_which_run_again() {
        let context = |project: &str, tests: &str| TaskContext {
            task_variables: [
                (PROJECT_LABEL_VARIABLE, project.to_owned()),
                (TEST_PROJECT_LABEL_VARIABLE, tests.to_owned()),
            ]
            .into_iter()
            .collect(),
            ..TaskContext::default()
        };
        let previous = context("app (Release)", "alltests");
        let current = context("app (Debug)", "moretests");
        for (label, expected) in [
            ("Debug app (Release)", "Debug app (Debug)"),
            (
                "Debug all tests of alltests",
                "Debug all tests of moretests",
            ),
            ("Debug TMainTest.TestIt", "Debug TMainTest.TestIt"),
        ] {
            assert_eq!(
                PascalLocator.label_in_context(&label.into(), &previous, &current),
                expected
            );
        }
    }

    #[test]
    fn build_commands() {
        let parse = |command: &str, arguments: &[&str]| {
            let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
            BuildCommand::parse(command, &arguments)
                .map(|command| (command.source, command.build_mode, command.is_compiler))
        };
        let mode = |name: &str| Some(name.to_owned());
        assert_eq!(
            parse(
                "/opt/lazarus/lazbuild",
                &["-q", "--build-mode=Release", "a.lpi"]
            ),
            Some(("a.lpi".to_owned(), mode("Release"), false))
        );
        assert_eq!(
            parse("lazbuild --bm \"My mode\" 'my app.lpi'", &[]),
            Some(("my app.lpi".to_owned(), mode("My mode"), false))
        );
        assert_eq!(
            parse("ppcx64", &["-gw3", "-Fuunits", "hello.pas"]),
            Some(("hello.pas".to_owned(), None, true))
        );
        assert_eq!(parse("make", &["app.lpi"]), None);
    }

    #[gpui::test]
    async fn test_program_of_a_build_task(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("app.lpi"),
            r#"<CONFIG><ProjectOptions><Version Value="12"/><General><Title Value="app"/></General>
               <BuildModes><Item Name="Debug" Default="True"/><Item Name="Release"><CompilerOptions>
               <Version Value="11"/><Target><Filename Value="out/release/app"/></Target>
               </CompilerOptions></Item></BuildModes>
               <RunParams><FormatVersion Value="2"/><Modes><Mode Name="default"><local>
               <CommandLineParams Value="--port 80"/></local></Mode></Modes></RunParams>
               <Units><Unit><Filename Value="app.lpr"/><IsPartOfProject Value="True"/></Unit></Units>
               </ProjectOptions><CompilerOptions><Version Value="11"/>
               <Target><Filename Value="out/debug/app"/></Target></CompilerOptions></CONFIG>"#,
        )
        .unwrap();
        fs::write(directory.path().join("app.lpr"), "program app; begin end.").unwrap();
        let task = |build_mode: &str| SpawnInTerminal {
            command: Some("lazbuild".to_owned()),
            args: vec![format!("--build-mode={build_mode}"), "app.lpi".to_owned()],
            cwd: Some(directory.path().to_path_buf()),
            ..SpawnInTerminal::default()
        };
        for (build_mode, output) in [("Debug", "out/debug"), ("Release", "out/release")] {
            let request = PascalLocator
                .run(task(build_mode), cx.executor())
                .await
                .unwrap();
            let DebugRequest::Launch(launch) = request else {
                panic!("not a request to launch");
            };
            let program = Path::new(&launch.program);
            assert_eq!(program.file_stem(), Some("app".as_ref()));
            assert_eq!(
                program.parent(),
                Some(directory.path().join(output).as_path())
            );
            assert_eq!(launch.args, ["--port", "80"]);
            assert_eq!(launch.env, HashMap::default());
        }
        let error = PascalLocator.run(task("Other"), cx.executor()).await;
        assert!(error.unwrap_err().to_string().contains("no build mode"));
    }
}
