use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use anyhow::{Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use dap::{
    DapRegistry, DebugRequest, StartDebuggingRequestArguments,
    adapters::{
        DapDelegate, DebugAdapter, DebugAdapterBinary, DebugAdapterName, DebugTaskDefinition,
    },
};
use fs::{FakeFs, Fs};
use gpui::{AsyncApp, TestAppContext};
use parking_lot::Mutex;
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use settings::SettingsStore;
use task::{
    AttachRequest, BuildTaskDefinition, DebugScenario, DebugTaskFile, LaunchRequest,
    VsCodeDebugTaskFile, ZedDebugConfig,
};

use super::*;

const PASCAL_PROGRAM: &str = "\x7fELF FPC 3.2.2 [2021/05/15] for x86_64 - Linux\0";

struct TestDelegate {
    root: PathBuf,
    fs: Arc<FakeFs>,
    commands: HashMap<OsString, PathBuf>,
    console: Mutex<Vec<String>>,
}

#[async_trait]
impl DapDelegate for TestDelegate {
    fn worktree_id(&self) -> ::settings::WorktreeId {
        ::settings::WorktreeId::from_usize(0)
    }

    fn worktree_root_path(&self) -> &Path {
        &self.root
    }

    fn http_client(&self) -> Arc<dyn http_client::HttpClient> {
        unimplemented!()
    }

    fn managed_resources(&self) -> gpui::Entity<managed_resources::ManagedResourceStore> {
        unimplemented!()
    }

    fn toolchain_store(&self) -> Arc<dyn language::LanguageToolchainStore> {
        unimplemented!()
    }

    fn fs(&self) -> Arc<dyn Fs> {
        self.fs.clone()
    }

    fn output_to_console(&self, message: String) {
        self.console.lock().push(message);
    }

    async fn which(&self, command: &OsStr) -> Option<PathBuf> {
        self.commands.get(command).cloned()
    }

    async fn read_text_file(&self, _: &util::rel_path::RelPath) -> Result<String> {
        bail!("no files")
    }

    async fn shell_env(&self) -> HashMap<String, String> {
        HashMap::from_iter([("FROM_SHELL".to_owned(), "1".to_owned())])
    }

    fn is_headless(&self) -> bool {
        false
    }
}

/// An adapter which only answers with the configuration it got.
struct StockAdapter(&'static str);

#[async_trait(?Send)]
impl DebugAdapter for StockAdapter {
    fn name(&self) -> DebugAdapterName {
        DebugAdapterName(self.0.into())
    }

    async fn config_from_zed_format(&self, _: ZedDebugConfig) -> Result<DebugScenario> {
        bail!("not needed")
    }

    fn dap_schema(&self) -> Value {
        json!({ "stock": self.0 })
    }

    async fn get_binary(
        &self,
        _: &Arc<dyn DapDelegate>,
        config: &DebugTaskDefinition,
        user_installed_path: Option<PathBuf>,
        user_args: Option<Vec<String>>,
        user_env: Option<HashMap<String, String>>,
        _: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        Ok(DebugAdapterBinary {
            command: Some(match user_installed_path {
                Some(path) => path.to_string_lossy().into_owned(),
                None => format!("stock {}", self.0),
            }),
            arguments: user_args.unwrap_or_default(),
            envs: user_env.unwrap_or_default(),
            cwd: None,
            connection: None,
            request_args: StartDebuggingRequestArguments {
                request: self.request_kind(&config.config).await?,
                configuration: config.config.clone(),
            },
        })
    }
}

struct Session {
    delegate: Arc<TestDelegate>,
    directory: tempfile::TempDir,
}

impl Session {
    /// The project model and the check of GDB work with real files, everything else with those of
    /// `delegate`, which has the programs too.
    fn new(cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            let registry = DapRegistry::global(cx).clone();
            registry.add_adapter(Arc::new(StockAdapter("GDB")));
            registry.add_adapter(Arc::new(StockAdapter("CodeLLDB")));
            init_debugger(cx);
        });
        let directory = tempfile::tempdir().unwrap();
        let delegate = Arc::new(TestDelegate {
            root: directory.path().to_path_buf(),
            fs: FakeFs::new(cx.executor()),
            commands: HashMap::default(),
            console: Mutex::default(),
        });
        Self {
            delegate,
            directory,
        }
    }

    #[cfg(unix)]
    fn install_gdb(&mut self, version: &str) -> String {
        let gdb = test_data().join(format!("fake_gdb_{version}.sh"));
        let path = gdb.to_string_lossy().into_owned();
        let delegate = Arc::get_mut(&mut self.delegate).unwrap();
        delegate.commands.insert("gdb".into(), gdb);
        path
    }

    async fn add_program(&self, path: &str, content: &str) -> String {
        let path = self.directory.path().join(path);
        self.delegate
            .fs
            .create_dir(path.parent().unwrap())
            .await
            .unwrap();
        self.delegate.fs.insert_file(&path, content.into()).await;
        path.to_string_lossy().into_owned()
    }

    async fn start(
        &self,
        adapter: &str,
        config: Value,
        cx: &mut TestAppContext,
    ) -> Result<DebugAdapterBinary> {
        self.start_with_settings(adapter, config, None, None, cx)
            .await
    }

    async fn start_with_settings(
        &self,
        adapter: &str,
        config: Value,
        user_path: Option<PathBuf>,
        user_arguments: Option<Vec<String>>,
        cx: &mut TestAppContext,
    ) -> Result<DebugAdapterBinary> {
        let adapter = cx
            .update(|cx| DapRegistry::global(cx).adapter(adapter))
            .unwrap();
        let definition = DebugTaskDefinition {
            label: "Debug".into(),
            adapter: adapter.name(),
            config,
            tcp_connection: None,
        };
        let delegate: Arc<dyn DapDelegate> = self.delegate.clone();
        adapter
            .get_binary(
                &delegate,
                &definition,
                user_path,
                user_arguments,
                None,
                &mut cx.to_async(),
            )
            .await
    }

    fn root(&self) -> String {
        self.directory.path().to_string_lossy().into_owned()
    }
}

fn is_pascal(binary: &DebugAdapterBinary) -> bool {
    binary
        .envs
        .contains_key(configuration::SCRIPT_OPTIONS_VARIABLE)
}

#[cfg(unix)]
#[gpui::test]
async fn test_launch_with_gdb(cx: &mut TestAppContext) {
    let mut session = Session::new(cx);
    let gdb = session.install_gdb("18.1");
    let program = session.add_program("bin/app", PASCAL_PROGRAM).await;
    let config = json!({
        "request": "launch",
        "program": "bin/app",
        "engine": "gdb",
        "args": ["--port", "80"],
        "env": { "A": "b" },
        "ignoreExceptions": ["EAbort"],
        "gdb_args": ["-iex", "set debuginfod enabled off"],
    });
    let binary = session.start("Pascal", config, cx).await.unwrap();
    assert_eq!(binary.command, Some(gdb));
    let [quiet, option, setting, execute, script, interface] = binary.arguments.as_slice() else {
        panic!("{:?}", binary.arguments);
    };
    assert_eq!(
        [quiet, option, setting, execute, interface],
        ["-q", "-iex", "set debuginfod enabled off", "-ix", "-i=dap"]
    );
    assert!(session.delegate.fs.is_file(Path::new(script)).await);
    assert_eq!(binary.envs["FROM_SHELL"], "1");
    assert_eq!(
        binary.envs[configuration::SCRIPT_OPTIONS_VARIABLE],
        r#"{"ignore_exceptions":["EAbort"]}"#
    );
    assert_eq!(
        binary.request_args.configuration,
        json!({
            "program": program,
            "cwd": session.root(),
            "args": ["--port", "80"],
            "env": { "A": "b" },
            "console": "integratedTerminal",
        })
    );
}

#[cfg(unix)]
#[gpui::test]
async fn test_choice_of_the_debugger(cx: &mut TestAppContext) {
    let mut session = Session::new(cx);
    session.add_program("app", PASCAL_PROGRAM).await;
    let config = json!({ "request": "launch", "program": "app" });
    let with = |name: &str, value: Value| {
        let mut config = config.clone();
        config[name] = value;
        config
    };

    let error = session
        .start("Pascal", with("engine", "gdb".into()), cx)
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("GDB was not found (gdb)."));

    let binary = session.start("Pascal", config.clone(), cx).await.unwrap();
    assert_eq!(binary.command.as_deref(), Some("stock CodeLLDB"));
    assert!(is_pascal(&binary));
    if !cfg!(target_os = "macos") {
        let console = session.delegate.console.lock().join("\n");
        assert!(console.contains("Using CodeLLDB instead"), "{console}");
    }

    let old_gdb = session.install_gdb("13.1");
    let error = session
        .start("Pascal", with("gdb_path", old_gdb.into()), cx)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("too old"), "{error}");

    let gdb = session.install_gdb("18.1");
    let arguments = Some(vec!["-iex".to_owned(), "set confirm off".to_owned()]);
    let binary = session
        .start_with_settings(
            "Pascal",
            config.clone(),
            Some(PathBuf::from(&gdb)),
            arguments,
            cx,
        )
        .await
        .unwrap();
    assert_eq!(binary.command.as_ref(), Some(&gdb));
    assert_eq!(binary.arguments.get(2).unwrap(), "set confirm off");

    let binary = session
        .start_with_settings(
            "Pascal",
            config.clone(),
            Some(PathBuf::from("/opt/codelldb/adapter/codelldb")),
            None,
            cx,
        )
        .await
        .unwrap();
    assert_eq!(
        binary.command.as_deref(),
        Some("/opt/codelldb/adapter/codelldb")
    );
}

#[gpui::test]
async fn test_missing_program(cx: &mut TestAppContext) {
    let session = Session::new(cx);
    let config = json!({ "request": "launch", "program": "app", "cwd": "bin" });
    let error = session.start("Pascal", config, cx).await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("does not exist. Build the project first"),
        "{message}"
    );

    let config = json!({ "request": "launch" });
    let error = session.start("Pascal", config, cx).await.unwrap_err();
    assert!(error.to_string().contains("there is no project"), "{error}");
}

#[cfg(unix)]
#[gpui::test]
async fn test_program_of_the_project(cx: &mut TestAppContext) {
    let mut session = Session::new(cx);
    session.install_gdb("18.1");
    let root = session.directory.path().to_path_buf();
    std::fs::write(
        root.join("app.lpi"),
        r#"<CONFIG><ProjectOptions><Version Value="12"/><General><Title Value="app"/></General>
           <BuildModes><Item Name="Debug" Default="True"/></BuildModes>
           <RunParams><FormatVersion Value="2"/><Modes><Mode Name="default"><local>
           <CommandLineParams Value="--port 80"/><WorkingDirectory Value="run"/></local>
           <environment><UserOverrides><Variable Name="MODE" Value="test"/></UserOverrides></environment>
           </Mode></Modes></RunParams>
           <Units><Unit><Filename Value="app.lpr"/><IsPartOfProject Value="True"/></Unit></Units>
           </ProjectOptions><CompilerOptions><Version Value="11"/>
           <Target><Filename Value="bin/app"/></Target><CodeGeneration><Optimizations>
           <OptimizationLevel Value="2"/></Optimizations></CodeGeneration></CompilerOptions>
           <Debugging><Exceptions><Item><Name Value="EAbort"/></Item></Exceptions></Debugging>
           </CONFIG>"#,
    )
    .unwrap();
    std::fs::write(root.join("app.lpr"), "program app; begin end.").unwrap();
    let program = session.add_program("bin/app", PASCAL_PROGRAM).await;

    let config = json!({ "request": "launch" });
    let binary = session.start("Pascal", config, cx).await.unwrap();
    let configuration = &binary.request_args.configuration;
    assert_eq!(configuration["program"], program);
    assert_eq!(configuration["args"], json!(["--port", "80"]));
    assert_eq!(configuration["cwd"], format!("{}/run", session.root()));
    assert_eq!(configuration["env"], json!({ "MODE": "test" }));
    assert_eq!(
        binary.envs[configuration::SCRIPT_OPTIONS_VARIABLE],
        r#"{"ignore_exact_exceptions":["EAbort"]}"#
    );
    let console = session.delegate.console.lock().join("\n");
    assert!(console.contains("optimizations (-O2)"), "{console}");

    let config = json!({
        "request": "launch",
        "args": [],
        "cwd": "elsewhere",
        "projectFile": "app.lpi",
        "buildMode": "Debug",
        "ignoreExactExceptions": [],
    });
    let binary = session.start("Pascal", config, cx).await.unwrap();
    let configuration = &binary.request_args.configuration;
    assert_eq!(configuration["args"], json!([]));
    assert_eq!(
        configuration["cwd"],
        format!("{}/elsewhere", session.root())
    );
    assert_eq!(
        binary.envs[configuration::SCRIPT_OPTIONS_VARIABLE],
        r#"{"ignore_exact_exceptions":[]}"#
    );
}

#[cfg(unix)]
#[gpui::test]
async fn test_common_adapters_recognize_pascal(cx: &mut TestAppContext) {
    let mut session = Session::new(cx);
    let gdb = session.install_gdb("18.1");
    let program = session.add_program("app", PASCAL_PROGRAM).await;
    let other = session.add_program("other", "\x7fELF GCC 15").await;
    let config = |program: &str| json!({ "request": "launch", "program": program });

    for adapter in ["GDB", "CodeLLDB"] {
        let binary = session.start(adapter, config(&other), cx).await.unwrap();
        assert_eq!(binary.command, Some(format!("stock {adapter}")));
        assert_eq!(binary.request_args.configuration, config(&other));
        assert!(!is_pascal(&binary));

        let mut stock_config = config(&program);
        stock_config["pascal"] = false.into();
        let binary = session.start(adapter, stock_config, cx).await.unwrap();
        assert!(!is_pascal(&binary));
        let registered = cx.update(|cx| DapRegistry::global(cx).adapter(adapter).unwrap());
        assert!(!registered.replaces_previous_session(Some(&binary)));

        let binary = session.start(adapter, config(&program), cx).await.unwrap();
        assert!(is_pascal(&binary));
        assert!(registered.replaces_previous_session(Some(&binary)));
        assert_eq!(
            binary.request_args.configuration["console"],
            "internalConsole"
        );
    }

    let binary = session.start("GDB", config(&program), cx).await.unwrap();
    assert_eq!(binary.command, Some(gdb));
    let commands = std::mem::take(&mut Arc::get_mut(&mut session.delegate).unwrap().commands);
    let binary = session.start("GDB", config(&program), cx).await.unwrap();
    assert_eq!(binary.command.as_deref(), Some("stock CodeLLDB"));
    assert!(is_pascal(&binary));
    Arc::get_mut(&mut session.delegate).unwrap().commands = commands;
    let binary = session
        .start("CodeLLDB", config(&program), cx)
        .await
        .unwrap();
    assert_eq!(binary.command.as_deref(), Some("stock CodeLLDB"));

    // An old GDB can still debug the program, without formatting the values.
    session.install_gdb("13.1");
    let binary = session.start("GDB", config(&program), cx).await.unwrap();
    assert_eq!(binary.command.as_deref(), Some("stock GDB"));
    let console = session.delegate.console.lock().join("\n");
    assert!(console.contains("too old"), "{console}");

    let schema = cx.update(|cx| DapRegistry::global(cx).adapter("GDB").unwrap().dap_schema());
    assert_eq!(schema, json!({ "stock": "GDB" }));
}

/// A project as it is often set up for the extensions Native Debug and Pascal Language Server in
/// VS Code.
#[cfg(unix)]
#[gpui::test]
async fn test_launch_configuration_of_vs_code(cx: &mut TestAppContext) {
    let mut session = Session::new(cx);
    session.install_gdb("18.1");
    let program = session.add_program("bin/debug/dfe", PASCAL_PROGRAM).await;
    let file: VsCodeDebugTaskFile = serde_json::from_value(json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Debug",
            "type": "gdb",
            "request": "launch",
            "target": "./dfe",
            "cwd": "${workspaceRoot}/bin/debug",
            "valuesFormatting": "parseText",
            "preLaunchTask": "Debug",
            "windows": { "target": "./dfe.exe" },
        }],
    }))
    .unwrap();
    let scenario = DebugTaskFile::try_from(file).unwrap().0.remove(0);
    assert_eq!(scenario.label, "Debug");
    assert_eq!(
        scenario.build,
        Some(BuildTaskDefinition::ByName("Debug".into()))
    );
    let config = scenario
        .config
        .to_string()
        .replace("${ZED_WORKTREE_ROOT}", &session.root());
    let config = serde_json::from_str(&config).unwrap();
    let binary = session.start(&scenario.adapter, config, cx).await.unwrap();
    assert!(is_pascal(&binary));
    assert_eq!(
        binary.request_args.configuration,
        json!({
            "program": program,
            "cwd": format!("{}/bin/debug", session.root()),
            "console": "internalConsole",
        })
    );
}

#[gpui::test]
async fn test_scenarios_of_the_new_process_modal(cx: &mut TestAppContext) {
    Session::new(cx);
    let adapter = cx
        .update(|cx| DapRegistry::global(cx).adapter(PascalDebugAdapter::NAME))
        .unwrap();
    let scenario = |request| ZedDebugConfig {
        label: "app".into(),
        adapter: PascalDebugAdapter::NAME.into(),
        request,
        stop_on_entry: Some(true),
    };
    let launch = LaunchRequest {
        program: "bin/app".to_owned(),
        cwd: Some(PathBuf::from("run")),
        args: vec!["a".to_owned()],
        env: [("A".to_owned(), "b".to_owned())].into_iter().collect(),
    };
    let launch = adapter
        .config_from_zed_format(scenario(DebugRequest::Launch(launch)))
        .await
        .unwrap();
    assert_eq!(
        launch.config,
        json!({
            "request": "launch",
            "program": "bin/app",
            "cwd": "run",
            "args": ["a"],
            "env": { "A": "b" },
            "stopOnEntry": true,
        })
    );
    let attach = AttachRequest {
        process_id: Some(42),
    };
    let attach = adapter
        .config_from_zed_format(scenario(DebugRequest::Attach(attach)))
        .await
        .unwrap();
    assert_eq!(
        attach.config,
        json!({ "request": "attach", "pid": 42, "stopOnEntry": true })
    );
}

fn test_data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("test_data/debugger")
}

#[allow(clippy::disallowed_methods)]
fn run_python_tests(file: &str) {
    let status = Command::new("python3")
        .arg(test_data().join(file))
        .status()
        .unwrap();
    assert!(status.success());
}

/// Needs `python3`.
#[test]
#[ignore]
fn debugger_scripts() {
    run_python_tests("test_scripts.py");
}

/// Debugs real programs. `test_debugger.py` tells which environment variables it needs.
#[test]
#[ignore]
fn debugger_sessions() {
    run_python_tests("test_debugger.py");
}

/// Makes sure that the debuggers understand what the adapter tells them. Needs the same environment
/// variables as `debugger_sessions`.
#[gpui::test]
#[ignore]
#[allow(clippy::disallowed_methods)]
async fn test_sessions_with_real_debuggers(cx: &mut TestAppContext) {
    let session = Session::new(cx);
    let source = session.directory.path().join("hello.pas");
    std::fs::write(
        &source,
        "{$mode objfpc} uses SysUtils; begin
           try raise Exception.Create('oops'); except end;
           WriteLn('hello ', ParamStr(1));
         end.",
    )
    .unwrap();
    let compiler = std::env::var("PASCAL_TEST_FPC").unwrap_or_else(|_| "fpc".to_owned());
    let output = Command::new(compiler)
        .arg("-gw3")
        .arg(&source)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    session.add_program("hello", PASCAL_PROGRAM).await;

    let gdb = std::env::var("PASCAL_TEST_GDB").unwrap_or_else(|_| "/usr/bin/gdb".to_owned());
    let mut configurations = vec![(json!({ "engine": "gdb", "gdb_path": gdb }), None)];
    if let Ok(code_lldb) = std::env::var("PASCAL_TEST_CODELLDB") {
        configurations.push((json!({ "engine": "lldb" }), Some(PathBuf::from(code_lldb))));
    }
    for (mut config, code_lldb) in configurations {
        config["request"] = "launch".into();
        config["program"] = "hello".into();
        config["args"] = json!(["world"]);
        config["console"] = "internalConsole".into();
        let binary = session
            .start_with_settings("Pascal", config.clone(), code_lldb, None, cx)
            .await
            .unwrap();
        let description = json!({
            "command": binary.command,
            "arguments": binary.arguments,
            "environment": binary.envs,
            "configuration": binary.request_args.configuration,
        });
        let installed = session
            .delegate
            .fs
            .paths(false)
            .into_iter()
            .find(|path| path.ends_with(scripts::GDB_SCRIPT))
            .and_then(|path| Some(path.parent()?.to_string_lossy().into_owned()))
            .unwrap();
        // The scripts were installed in the fake file system.
        let description = description.to_string().replace(
            &installed,
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/debugger/scripts"),
        );
        let result = Command::new("python3")
            .arg(test_data().join("dap_client.py"))
            .arg(description)
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{config}\n{errors}");
        let result: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            result["stops"].as_array().map(Vec::len),
            Some(1),
            "{result}"
        );
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("oops"), "{output}");
        assert!(output.contains("hello world"), "{output}");
    }
}
