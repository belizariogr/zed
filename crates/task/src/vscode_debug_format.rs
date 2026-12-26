use serde::Deserialize;
use serde_json::{Map, Value};
use util::{ResultExt as _, shell::ShellKind};

use crate::{
    BuildTaskDefinition, DebugScenario, DebugTaskFile, EnvVariableReplacer, TcpArgumentsTemplate,
    VariableName,
};

#[derive(Clone, Debug, PartialEq)]
struct VsCodeDebugTaskDefinition {
    r#type: String,
    name: String,
    port: Option<u16>,
    other_attributes: serde_json::Value,
}

impl<'de> Deserialize<'de> for VsCodeDebugTaskDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Definition {
            r#type: String,
            name: String,
            #[serde(default)]
            port: Option<u16>,
            #[serde(flatten)]
            other_attributes: serde_json::Value,
        }

        let mut configuration = serde_json::Value::deserialize(deserializer)?;
        apply_platform_overrides(&mut configuration, std::env::consts::OS);
        let definition: Definition =
            serde_json::from_value(configuration).map_err(serde::de::Error::custom)?;
        Ok(Self {
            r#type: definition.r#type,
            name: definition.name,
            port: definition.port,
            other_attributes: definition.other_attributes,
        })
    }
}

fn apply_platform_overrides(configuration: &mut serde_json::Value, operating_system: &str) {
    let Some(configuration) = configuration.as_object_mut() else {
        return;
    };
    let overrides = match operating_system {
        "macos" => configuration.remove("osx"),
        "windows" | "linux" => configuration.remove(operating_system),
        _ => None,
    };
    for platform in ["windows", "linux", "osx"] {
        configuration.remove(platform);
    }
    if let Some(serde_json::Value::Object(overrides)) = overrides {
        configuration.extend(overrides);
    }
}

impl VsCodeDebugTaskDefinition {
    fn try_to_zed(mut self, replacer: &EnvVariableReplacer) -> anyhow::Result<DebugScenario> {
        let label = replacer.replace(&self.name);
        let mut config = replacer.replace_value(self.other_attributes);
        let adapter = task_type_to_adapter_name(&self.r#type);
        let mut build = None;
        if let Some(config) = config.as_object_mut() {
            match adapter.as_str() {
                "JavaScript" | "Bun" => {
                    config.insert("type".to_owned(), self.r#type.clone().into());
                    if let Some(port) = self.port.take() {
                        config.insert("port".to_owned(), port.into());
                    }
                }
                // Other adapters keep ignoring `preLaunchTask`: there it often starts a server
                // which never exits, and a build task has to exit before the program is started.
                "CodeLLDB" | "GDB" | "Pascal" => build = take_pre_launch_task(config),
                _ => {}
            }
            if matches!(self.r#type.as_str(), "gdb" | "lldb-mi") {
                convert_native_debug_configuration(config);
            }
        }
        let definition = DebugScenario {
            label: label.into(),
            build,
            adapter: adapter.into(),
            tcp_connection: self.port.map(|port| TcpArgumentsTemplate {
                port: Some(port),
                host: None,
                timeout: None,
            }),
            config,
        };
        Ok(definition)
    }
}

fn take_pre_launch_task(config: &mut Map<String, Value>) -> Option<BuildTaskDefinition> {
    let label = config.get("preLaunchTask")?.as_str()?;
    // The default build task is not known here.
    if label.contains("${") {
        return None;
    }
    let build = BuildTaskDefinition::ByName(label.to_owned().into());
    config.remove("preLaunchTask");
    Some(build)
}

/// Converts the attributes of the extension Native Debug (webfreak.debug) to those of the debug
/// adapters of GDB and CodeLLDB.
fn convert_native_debug_configuration(config: &mut Map<String, Value>) {
    for (name, new_name) in [
        ("arguments", "args"),
        ("gdbpath", "gdb_path"),
        ("stopAtEntry", "stopOnEntry"),
        ("executable", "program"),
    ] {
        if let Some(value) = config.remove(name) {
            config.entry(new_name).or_insert(value);
        }
    }
    if let Some(arguments) = config.get("args").and_then(Value::as_str)
        && let Some(arguments) = ShellKind::Posix.split(arguments)
    {
        config.insert("args".to_owned(), arguments.into());
    }

    let is_remote = config.get("remote") == Some(&Value::Bool(true));
    let Some(target) = config
        .get("target")
        .and_then(Value::as_str)
        .filter(|_| !is_remote)
        .map(str::to_owned)
    else {
        return;
    };
    if config.get("request").and_then(Value::as_str) == Some("attach") {
        let process_id = target.parse::<u32>().map(Value::from);
        let process_id = process_id.unwrap_or_else(|_| target.into());
        config.entry("pid").or_insert(process_id);
    } else {
        // GDB is started in `cwd`, so that is what a relative target is relative to.
        let is_relative = !target.starts_with(['/', '\\', '$', '~']) && !target.contains(':');
        let program = match config.get("cwd").and_then(Value::as_str) {
            Some(directory) if is_relative => format!(
                "{}/{}",
                directory.trim_end_matches('/'),
                target.strip_prefix("./").unwrap_or(&target)
            ),
            _ => target,
        };
        config.entry("program").or_insert(program.into());
    }
    config.remove("target");
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VsCodeDebugTaskFile {
    #[serde(default)]
    version: Option<String>,
    configurations: Vec<VsCodeDebugTaskDefinition>,
    // Flattening buffers unknown values instead of using serde_json_lenient's
    // skip path, which rejects trailing commas inside objects and arrays.
    #[serde(flatten)]
    _ignored_fields: serde::de::IgnoredAny,
}

impl TryFrom<VsCodeDebugTaskFile> for DebugTaskFile {
    type Error = anyhow::Error;

    fn try_from(file: VsCodeDebugTaskFile) -> Result<Self, Self::Error> {
        let replacer = EnvVariableReplacer::vscode().with_commands([(
            "pickMyProcess".to_owned(),
            VariableName::PickProcessId.to_string(),
        )]);
        let templates = file
            .configurations
            .into_iter()
            .filter_map(|config| config.try_to_zed(&replacer).log_err())
            .collect::<Vec<_>>();
        Ok(DebugTaskFile(templates))
    }
}

fn task_type_to_adapter_name(task_type: &str) -> String {
    match task_type {
        "pwa-node" | "node" | "node-terminal" | "chrome" | "pwa-chrome" | "edge" | "pwa-edge"
        | "msedge" | "pwa-msedge" => "JavaScript",
        "bun" | "bun-dap-x" => "Bun",
        "go" => "Delve",
        "php" => "Xdebug",
        "cppdbg" | "lldb" | "lldb-mi" => "CodeLLDB",
        "gdb" => "GDB",
        "fpDebug" | "fpdebug" | "fpc" | "pascal" => "Pascal",
        "debugpy" => "Debugpy",
        "rdbg" => "rdbg",
        _ => task_type,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{
        BuildTaskDefinition, DebugScenario, DebugTaskFile, TaskTemplates, VariableName,
        VsCodeTaskFile,
    };

    use super::{VsCodeDebugTaskFile, apply_platform_overrides};

    #[test]
    fn test_platform_overrides_replace_properties() {
        for (operating_system, platform) in
            [("windows", "windows"), ("linux", "linux"), ("macos", "osx")]
        {
            let mut configuration = json!({
                "request": "launch",
                "runtimeExecutable": "default-browser",
                "runtimeArgs": ["--default"],
                "env": {"BASE": "base"},
                "windows": {"runtimeExecutable": "windows-browser"},
                "linux": {"runtimeExecutable": "linux-browser"},
                "osx": {"runtimeExecutable": "osx-browser"},
            });
            configuration[platform]["runtimeArgs"] = json!(["--platform"]);
            configuration[platform]["env"] = json!({"PLATFORM": "platform"});
            apply_platform_overrides(&mut configuration, operating_system);
            assert_eq!(
                configuration,
                json!({
                    "request": "launch",
                    "runtimeExecutable": format!("{platform}-browser"),
                    "runtimeArgs": ["--platform"],
                    "env": {"PLATFORM": "platform"},
                })
            );
        }
    }

    #[test]
    fn test_missing_platform_override_preserves_defaults() {
        let mut configuration = json!({
            "runtimeExecutable": "default-browser",
            "runtimeArgs": ["--default"],
            "windows": {"runtimeExecutable": "windows-browser"},
        });
        apply_platform_overrides(&mut configuration, "linux");
        assert_eq!(
            configuration,
            json!({"runtimeExecutable": "default-browser", "runtimeArgs": ["--default"]})
        );
    }

    #[test]
    fn test_platform_specific_launch_options() -> anyhow::Result<()> {
        let parsed: VsCodeDebugTaskFile = serde_json::from_value(json!({
            "configurations": [{
                "name": "Launch Chrome",
                "type": "chrome",
                "request": "launch",
                "url": "http://localhost:3000/",
                "webRoot": "${workspaceFolder}",
                "runtimeExecutable": "default-browser",
                "runtimeArgs": ["--default"],
                "port": 9222,
                "windows": {
                    "runtimeExecutable": "C:\\Chromium\\chrome.exe",
                    "runtimeArgs": ["--user-data-dir=C:\\Chrome Dev"],
                    "port": 9223,
                },
                "linux": {
                    "runtimeExecutable": "/usr/bin/chromium",
                    "runtimeArgs": ["--user-data-dir=${workspaceFolder}/chrome-dev"],
                    "port": 9224,
                },
                "osx": {
                    "runtimeExecutable": "/Applications/Chromium.app/Contents/MacOS/Chromium",
                    "runtimeArgs": ["--user-data-dir=${workspaceFolder}/chrome-dev"],
                    "port": 9225,
                },
            }],
        }))?;
        let scenarios = DebugTaskFile::try_from(parsed)?;
        let scenario = scenarios
            .0
            .first()
            .expect("Chrome configuration should convert");
        let (executable, arguments, port) = if cfg!(target_os = "windows") {
            (
                "C:\\Chromium\\chrome.exe",
                json!(["--user-data-dir=C:\\Chrome Dev"]),
                9223,
            )
        } else if cfg!(target_os = "macos") {
            (
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                json!(["--user-data-dir=${ZED_WORKTREE_ROOT}/chrome-dev"]),
                9225,
            )
        } else {
            (
                "/usr/bin/chromium",
                json!(["--user-data-dir=${ZED_WORKTREE_ROOT}/chrome-dev"]),
                9224,
            )
        };
        assert_eq!(scenario.config["runtimeExecutable"], executable);
        assert_eq!(scenario.config["runtimeArgs"], arguments);
        assert_eq!(scenario.config["port"], port);
        assert_eq!(scenario.config["webRoot"], "${ZED_WORKTREE_ROOT}");
        for platform in ["windows", "linux", "osx"] {
            assert!(scenario.config.get(platform).is_none());
        }
        Ok(())
    }

    #[test]
    fn test_predefined_variables() -> anyhow::Result<()> {
        let parsed: VsCodeDebugTaskFile = serde_json::from_value(json!({
            "configurations": [{
                "name": "Launch",
                "type": "node",
                "request": "launch",
                "runtimeArgs": ["--user-data-dir=${userHome}${/}profile${pathSeparator}dev"],
                "program": "${fileDirname}/${fileBasenameNoExtension}.js",
                "args": ["${relativeFileDirname}", "${fileBasename}", "${lineNumber}:${columnNumber}"],
            }],
        }))?;
        let scenarios = DebugTaskFile::try_from(parsed)?;
        let scenario = scenarios.0.first().expect("configuration should convert");
        let home = util::paths::home_dir().to_string_lossy().into_owned();
        let separator = std::path::MAIN_SEPARATOR;
        assert_eq!(
            scenario.config["runtimeArgs"],
            json!([format!(
                "--user-data-dir={home}{separator}profile{separator}dev"
            )])
        );
        assert_eq!(scenario.config["program"], "${ZED_DIRNAME}/${ZED_STEM}.js");
        assert_eq!(
            scenario.config["args"],
            json!([
                "${ZED_RELATIVE_DIR}",
                "${ZED_FILENAME}",
                "${ZED_ROW}:${ZED_COLUMN}"
            ])
        );
        Ok(())
    }

    #[test]
    fn test_parsing_vscode_launch_json() {
        let raw = r#"
            {
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Debug my JS app",
                        "request": "launch",
                        "type": "node",
                        "program": "${workspaceFolder}/xyz.js",
                        "showDevDebugOutput": false,
                        "stopOnEntry": true,
                        "args": ["--foo", "${workspaceFolder}/thing"],
                        "cwd": "${workspaceFolder}/${env:FOO}/sub",
                        "env": {
                            "X": "Y"
                        },
                        "port": 17
                    },
                ]
            }
        "#;
        let parsed: VsCodeDebugTaskFile =
            serde_json_lenient::from_str(raw).expect("deserializing launch.json");
        let zed = DebugTaskFile::try_from(parsed).expect("converting to Zed debug templates");
        pretty_assertions::assert_eq!(
            zed,
            DebugTaskFile(vec![DebugScenario {
                label: "Debug my JS app".into(),
                adapter: "JavaScript".into(),
                config: json!({
                    "request": "launch",
                    "program": "${ZED_WORKTREE_ROOT}/xyz.js",
                    "showDevDebugOutput": false,
                    "stopOnEntry": true,
                    "args": [
                        "--foo",
                        "${ZED_WORKTREE_ROOT}/thing",
                    ],
                    "cwd": "${ZED_WORKTREE_ROOT}/${FOO}/sub",
                    "env": {
                        "X": "Y",
                    },
                    "type": "node",
                    "port": 17,
                }),
                tcp_connection: None,
                build: None
            }])
        );
    }

    #[test]
    fn test_parsing_vscode_launch_json_with_compounds_and_trailing_commas() {
        let expected = DebugTaskFile(
            ["Server", "Client"]
                .into_iter()
                .map(|label| DebugScenario {
                    label: label.into(),
                    adapter: "JavaScript".into(),
                    config: json!({"request": "launch", "type": "node"}),
                    tcp_connection: None,
                    build: None,
                })
                .collect(),
        );

        for compounds in [
            r#"[{"name": "Full Stack", "configurations": ["Server", "Client"]}]"#,
            r#"[{"name": "Full Stack", "configurations": ["Server", "Client"],}]"#,
            r#"[{"name": "Full Stack", "configurations": ["Server", "Client"]},]"#,
            r#"[{"name": "Full Stack", "configurations": ["Server", "Client",],},]"#,
        ] {
            let launch_json = format!(
                r#"{{
                    "version": "0.2.0",
                    "configurations": [
                        {{"name": "Server", "type": "node", "request": "launch"}},
                        {{"name": "Client", "type": "node", "request": "launch"}},
                    ],
                    "compounds": {compounds},
                }}"#
            );
            let parsed: VsCodeDebugTaskFile = serde_json_lenient::from_str(&launch_json)
                .expect("deserializing launch.json with compounds");
            let zed = DebugTaskFile::try_from(parsed).expect("converting to Zed debug templates");
            pretty_assertions::assert_eq!(zed, expected, "compounds: {compounds}");
        }
    }

    #[test]
    fn test_parsing_vscode_launch_json_rejects_invalid_files() {
        for (launch_json, expected_error) in [
            (r#"{}"#, "missing field `configurations`"),
            (
                r#"{"configurations": [{"type": "node"}]}"#,
                "missing field `name`",
            ),
            (
                r#"{"configurations": [{"name": "Server"}]}"#,
                "missing field `type`",
            ),
            (
                r#"{"configurations": [], "configurations": []}"#,
                "duplicate field `configurations`",
            ),
            (
                r#"{"configurations": [], "version": "0.2.0", "version": "0.2.0"}"#,
                "duplicate field `version`",
            ),
            (
                r#"{"configurations": [], "compounds": [,]}"#,
                "expected value",
            ),
        ] {
            let error = serde_json_lenient::from_str::<VsCodeDebugTaskFile>(launch_json)
                .expect_err("invalid launch.json must be rejected");
            assert!(
                error.to_string().contains(expected_error),
                "expected {expected_error:?} for {launch_json}, got {error}"
            );
        }
    }

    fn convert_configuration(configuration: serde_json::Value) -> DebugScenario {
        let parsed: VsCodeDebugTaskFile =
            serde_json::from_value(json!({ "configurations": [configuration] }))
                .expect("deserializing launch.json");
        let mut zed = DebugTaskFile::try_from(parsed).expect("converting to Zed debug templates");
        zed.0.pop().expect("configuration should convert")
    }

    #[test]
    fn test_native_debug_configurations() {
        let launch = convert_configuration(json!({
            "name": "Debug",
            "type": "gdb",
            "request": "launch",
            "target": "./app",
            "cwd": "${workspaceRoot}/bin/debug",
            "arguments": "--port 80 \"a b\"",
            "stopAtEntry": true,
            "gdbpath": "/opt/gdb",
            "valuesFormatting": "parseText",
            "preLaunchTask": "Build",
        }));
        pretty_assertions::assert_eq!(
            launch,
            DebugScenario {
                label: "Debug".into(),
                adapter: "GDB".into(),
                config: json!({
                    "request": "launch",
                    "program": "${ZED_WORKTREE_ROOT}/bin/debug/app",
                    "cwd": "${ZED_WORKTREE_ROOT}/bin/debug",
                    "args": ["--port", "80", "a b"],
                    "stopOnEntry": true,
                    "gdb_path": "/opt/gdb",
                    "valuesFormatting": "parseText",
                }),
                tcp_connection: None,
                build: Some(BuildTaskDefinition::ByName("Build".into())),
            }
        );

        for (configuration, expected) in [
            (
                json!({
                    "type": "lldb-mi",
                    "request": "launch",
                    "target": "${workspaceFolder}/app",
                    "cwd": "/run",
                }),
                json!({
                    "request": "launch",
                    "program": "${ZED_WORKTREE_ROOT}/app",
                    "cwd": "/run",
                }),
            ),
            (
                json!({
                    "type": "gdb",
                    "request": "attach",
                    "executable": "./app",
                    "target": "4285",
                }),
                json!({ "request": "attach", "program": "./app", "pid": 4285 }),
            ),
            (
                json!({
                    "type": "gdb",
                    "request": "attach",
                    "executable": "./app",
                    "target": ":2345",
                    "remote": true,
                }),
                json!({
                    "request": "attach",
                    "program": "./app",
                    "target": ":2345",
                    "remote": true,
                }),
            ),
        ] {
            let mut configuration = configuration;
            configuration["name"] = "Debug".into();
            pretty_assertions::assert_eq!(convert_configuration(configuration).config, expected);
        }
    }

    /// The files of a real project for the extension Native Debug.
    #[test]
    fn test_project_of_native_debug() {
        let tasks = r#"{
            "version": "2.0.0",
            "runner": "terminal",
            "tasks": [
                {
                    "label": "Debug",
                    "command": "./build.sh",
                    "args": ["compile"],
                    "type": "shell",
                    "presentation": {
                        "echo": true,
                        "reveal": "always",
                        "focus": false,
                        "panel": "shared"
                    },
                    "problemMatcher": {
                        "owner": "external",
                        "fileLocation": ["absolute"],
                        "pattern": {
                            "regexp": "(\\/?(?:[^\\/:*?\\\"<>|\\r\\n]+\\/)*[^\\/\\s\\(:*?\\\"<>|\\r\\n]*)\\((\\d+),(\\d+)\\)\\s.*(Fatal|Error|Warning|Hint|Note):\\s\\((\\d+)\\)\\s(.*)$",
                            "file": 1,
                            "line": 2,
                            "column": 3,
                            "severity": 4,
                            "code": 5,
                            "message": 6
                        },
                        "severity": "error"
                    },
                    "group": { "kind": "build", "isDefault": true }
                },
                {
                    "label": "Clean and Build",
                    "command": "./build.sh",
                    "args": ["clean"],
                    "type": "shell"
                },
            ]
        }"#;
        let launch = r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Debug",
                    "type": "gdb",
                    "request": "launch",
                    "target": "./dfe",
                    "cwd": "${workspaceRoot}/bin/debug",
                    "valuesFormatting": "parseText",
                    "preLaunchTask": "Debug",
                    "windows": {
                        "target": "./dfe.exe"
                    }
                }
            ]
        }"#;
        let tasks: VsCodeTaskFile = serde_json_lenient::from_str(tasks).unwrap();
        let tasks = TaskTemplates::try_from(tasks).unwrap();
        let launch: VsCodeDebugTaskFile = serde_json_lenient::from_str(launch).unwrap();
        let scenarios = DebugTaskFile::try_from(launch).unwrap();

        let program = if cfg!(windows) { "dfe.exe" } else { "dfe" };
        pretty_assertions::assert_eq!(
            scenarios.0,
            [DebugScenario {
                label: "Debug".into(),
                adapter: "GDB".into(),
                config: json!({
                    "request": "launch",
                    "program": format!("${{ZED_WORKTREE_ROOT}}/bin/debug/{program}"),
                    "cwd": "${ZED_WORKTREE_ROOT}/bin/debug",
                    "valuesFormatting": "parseText",
                }),
                tcp_connection: None,
                build: Some(BuildTaskDefinition::ByName("Debug".into())),
            }]
        );
        let build = tasks.0.iter().find(|task| task.label == "Debug").unwrap();
        assert_eq!(build.command, "./build.sh");
        assert_eq!(build.args, ["compile"]);
    }

    #[test]
    fn test_pre_launch_tasks() {
        for (debug_type, label, adapter, expected) in [
            ("cppdbg", "Build", "CodeLLDB", true),
            ("lldb", "Build", "CodeLLDB", true),
            ("fpDebug", "Build", "Pascal", true),
            ("pascal", "Build", "Pascal", true),
            ("gdb", "${defaultBuildTask}", "GDB", false),
            ("node", "Start server", "JavaScript", false),
        ] {
            let scenario = convert_configuration(json!({
                "name": "Debug",
                "type": debug_type,
                "request": "launch",
                "program": "app",
                "preLaunchTask": label,
            }));
            assert_eq!(scenario.adapter.as_ref(), adapter);
            let expected = expected.then(|| BuildTaskDefinition::ByName(label.into()));
            assert_eq!(scenario.build, expected, "{debug_type}");
        }
    }

    #[test]
    fn test_command_pickmyprocess_replacement() {
        let raw = r#"
            {
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Attach to Process",
                        "request": "attach",
                        "type": "cppdbg",
                        "processId": "${command:pickMyProcess}"
                    }
                ]
            }
        "#;
        let parsed: VsCodeDebugTaskFile =
            serde_json_lenient::from_str(raw).expect("deserializing launch.json");
        let zed = DebugTaskFile::try_from(parsed).expect("converting to Zed debug templates");

        let expected_placeholder = format!("${{{}}}", VariableName::PickProcessId);
        pretty_assertions::assert_eq!(
            zed,
            DebugTaskFile(vec![DebugScenario {
                label: "Attach to Process".into(),
                adapter: "CodeLLDB".into(),
                config: json!({
                    "request": "attach",
                    "processId": expected_placeholder,
                }),
                tcp_connection: None,
                build: None
            }])
        );
    }

    #[test]
    fn test_parsing_bun_launch_json() -> anyhow::Result<()> {
        for task_type in ["bun", "bun-dap-x"] {
            let parsed: VsCodeDebugTaskFile = serde_json::from_value(json!({
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Debug Bun file",
                        "type": task_type,
                        "request": "launch",
                        "program": "${file}",
                        "cwd": "${workspaceFolder}",
                        "runtime": "bun",
                    },
                    {
                        "name": "Attach to Bun",
                        "type": task_type,
                        "request": "attach",
                        "host": "127.0.0.1",
                        "port": 6499,
                        "path": "/inspector-id",
                    },
                ],
            }))?;
            let zed = DebugTaskFile::try_from(parsed)?;
            assert_eq!(
                zed,
                DebugTaskFile(vec![
                    DebugScenario {
                        label: "Debug Bun file".into(),
                        adapter: "Bun".into(),
                        config: json!({
                            "type": task_type,
                            "request": "launch",
                            "program": "${ZED_FILE}",
                            "cwd": "${ZED_WORKTREE_ROOT}",
                            "runtime": "bun",
                        }),
                        tcp_connection: None,
                        build: None,
                    },
                    DebugScenario {
                        label: "Attach to Bun".into(),
                        adapter: "Bun".into(),
                        config: json!({
                            "type": task_type,
                            "request": "attach",
                            "host": "127.0.0.1",
                            "port": 6499,
                            "path": "/inspector-id",
                        }),
                        tcp_connection: None,
                        build: None,
                    },
                ])
            );
        }
        Ok(())
    }
}
