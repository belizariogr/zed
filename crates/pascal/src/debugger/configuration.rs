use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use dap::StartDebuggingRequestArgumentsRequest as RequestKind;
use serde::Serialize;
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Gdb,
    Lldb,
}

impl Engine {
    pub fn default_for_host() -> Self {
        // GDB has to be signed to debug programs on macOS and does not support its ARM processors.
        if cfg!(target_os = "macos") {
            Self::Lldb
        } else {
            Self::Gdb
        }
    }

    fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "gdb" => Ok(Self::Gdb),
            "lldb" | "codelldb" => Ok(Self::Lldb),
            _ => bail!("`engine` is \"{name}\", but it has to be \"gdb\" or \"lldb\""),
        }
    }
}

/// What the scripts read from the environment variable [`SCRIPT_OPTIONS_VARIABLE`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ScriptOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_functions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub break_on_exceptions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_exceptions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_exact_exceptions: Option<Vec<String>>,
}

pub const SCRIPT_OPTIONS_VARIABLE: &str = "PASCAL_DEBUG_OPTIONS";

/// A configuration of this adapter, or one written for another adapter which can debug Pascal: the
/// names used by GDB, CodeLLDB, fpDebug and the extensions of VS Code are understood too.
#[derive(Clone, Debug)]
pub struct DebugConfiguration {
    pub request: RequestKind,
    pub engine: Option<Engine>,
    pub program: Option<String>,
    /// A list, or a command line for the shell.
    pub arguments: Option<Value>,
    pub working_directory: Option<PathBuf>,
    pub environment: Map<String, Value>,
    pub stop_on_entry: Option<bool>,
    pub console: Option<String>,
    pub process_id: Option<i64>,
    /// `host:port` of a gdbserver.
    pub remote_target: Option<String>,
    pub core_file: Option<String>,
    pub setup_commands: Vec<Value>,
    pub gdb_path: Option<String>,
    pub gdb_arguments: Option<Vec<String>>,
    pub project_file: Option<PathBuf>,
    pub build_mode: Option<String>,
    pub script_options: ScriptOptions,
    /// Everything else, which can be for CodeLLDB.
    pub others: Map<String, Value>,
}

impl DebugConfiguration {
    pub fn parse(config: &Value, root: &Path) -> Result<Self> {
        let mut fields = Fields(
            config
                .as_object()
                .context("the debug configuration is not a JSON object")?
                .clone(),
        );
        let request = match fields.take_string(&["request"])?.as_deref() {
            Some("launch") | None => RequestKind::Launch,
            Some("attach") => RequestKind::Attach,
            Some(other) => {
                bail!("`request` is \"{other}\", but it has to be \"launch\" or \"attach\"")
            }
        };
        let is_attach = request == RequestKind::Attach;

        let mut engine = fields
            .take_string(&["engine", "MIMode"])?
            .map(|name| Engine::parse(&name))
            .transpose()?;
        let gdb_path = fields.take_string(&["gdb_path", "gdbPath", "gdbpath"])?;
        if gdb_path.is_some() {
            engine.get_or_insert(Engine::Gdb);
        }
        let debugger_path = fields.take_string(&["miDebuggerPath"])?;
        let gdb_path = gdb_path.or(debugger_path.filter(|_| engine != Some(Engine::Lldb)));

        let target = match fields.take(&["target"]) {
            Some(Value::Number(process_id)) => Some(process_id.to_string()),
            Some(Value::String(target)) => Some(target),
            Some(_) => bail!("`target` has to be a string"),
            None => None,
        };
        let mut process_id = fields.take_process_id()?;
        let mut program = fields.take_string(&["program"])?;
        let mut remote_target = fields.take_string(&["miDebuggerServerAddress"])?;
        if let Some(target) = target {
            if let Ok(number) = target.parse()
                && is_attach
            {
                process_id.get_or_insert(number);
            } else if is_attach || is_remote_address(&target) {
                remote_target.get_or_insert(target);
            } else {
                program.get_or_insert(target);
            }
        }

        let console = match (
            fields.take_string(&["console", "terminal"])?.as_deref(),
            fields.take_bool(&["externalConsole"])?,
            fields.take_bool(&["runInTerminal"])?,
        ) {
            (Some("integratedTerminal" | "integrated"), _, _) => Some("integratedTerminal"),
            (Some("externalTerminal" | "external"), _, _) => Some("externalTerminal"),
            (Some("internalConsole" | "console" | "none"), _, _) => Some("internalConsole"),
            (Some(""), _, _) | (None, None, None) => None,
            (Some(other), _, _) => bail!(
                "`console` is \"{other}\", but it has to be \"integratedTerminal\", \"externalTerminal\" or \"internalConsole\""
            ),
            (None, Some(true), _) => Some("externalTerminal"),
            (None, _, Some(false)) => Some("internalConsole"),
            (None, _, _) => Some("integratedTerminal"),
        };

        let mut setup_commands = fields.take_list(&["setupCommands"])?;
        setup_commands.extend(fields.take_list(&["autorun"])?);

        let working_directory = fields
            .take_string(&["cwd", "workingDirectory", "workingdirectory"])?
            .filter(|directory| !directory.is_empty())
            .map(|directory| root.join(directory));
        let project_file = fields
            .take_string(&["projectFile"])?
            .filter(|file| !file.is_empty())
            .map(|file| root.join(file));

        Ok(Self {
            request,
            engine,
            program: program.filter(|program| !program.is_empty()),
            arguments: fields.take_arguments()?,
            working_directory,
            environment: fields.take_environment()?,
            stop_on_entry: fields.take_bool(&[
                "stopOnEntry",
                "stopAtEntry",
                "stopAtBeginningOfMainSubprogram",
            ])?,
            console: console.map(str::to_owned),
            process_id,
            remote_target,
            core_file: fields.take_string(&["coreFile", "coreDumpPath"])?,
            setup_commands,
            gdb_path,
            gdb_arguments: fields
                .take_names(&["gdb_args", "gdbArgs", "debugger_args"], ' ')?
                .map(|arguments| {
                    let is_added_later = |argument: &String| argument.trim() == "-i=dap";
                    arguments
                        .into_iter()
                        .filter(|argument| !is_added_later(argument))
                        .collect()
                }),
            project_file,
            build_mode: fields
                .take_string(&["buildMode"])?
                .filter(|mode| !mode.is_empty()),
            script_options: ScriptOptions {
                call_functions: fields.take_choice(
                    "callFunctions",
                    ["never", "watch", "always"],
                    ("never", "watch"),
                )?,
                break_on_exceptions: fields.take_choice(
                    "breakOnExceptions",
                    ["always", "unhandled", "never"],
                    ("never", "always"),
                )?,
                ignore_exceptions: fields.take_names(&["ignoreExceptions"], ',')?,
                ignore_exact_exceptions: fields.take_names(&["ignoreExactExceptions"], ',')?,
            },
            others: fields.0,
        })
    }

    /// Where the program can be, the preferred path first. Debuggers search it in the working
    /// directory, but in a configuration paths are often relative to the project.
    pub fn program_candidates(&self, root: &Path) -> Vec<PathBuf> {
        let Some(program) = self.program.as_deref() else {
            return Vec::new();
        };
        let directories = self.working_directory.iter().map(PathBuf::as_path);
        let mut candidates: Vec<PathBuf> = directories
            .chain([root])
            .map(|directory| directory.join(program))
            .collect();
        candidates.dedup();
        if cfg!(windows) {
            let with_extension: Vec<PathBuf> = candidates
                .iter()
                .map(|path| {
                    let mut path = path.clone().into_os_string();
                    path.push(".exe");
                    PathBuf::from(path)
                })
                .collect();
            candidates.extend(with_extension);
        }
        candidates
    }

    /// The arguments of the requests `launch` and `attach` for the scripts in GDB.
    pub fn gdb_request(&self, root: &Path) -> Value {
        let mut arguments = Map::new();
        let mut insert = |name: &str, value: Option<Value>| {
            if let Some(value) = value {
                arguments.insert(name.to_owned(), value);
            }
        };
        insert("program", self.program.clone().map(Value::from));
        insert(
            "cwd",
            Some(path_text(self.working_directory.as_deref().unwrap_or(root)).into()),
        );
        insert("stopOnEntry", self.stop_on_entry.map(Value::from));
        match self.request {
            RequestKind::Launch => {
                insert("args", self.arguments.clone());
                insert("console", self.console.clone().map(Value::from));
                if !self.environment.is_empty() {
                    insert("env", Some(self.environment.clone().into()));
                }
                if !self.setup_commands.is_empty() {
                    insert("setupCommands", Some(self.setup_commands.clone().into()));
                }
            }
            RequestKind::Attach => {
                insert("pid", self.process_id.map(Value::from));
                insert("target", self.remote_target.clone().map(Value::from));
                insert("coreFile", self.core_file.clone().map(Value::from));
            }
        }
        Value::Object(arguments)
    }

    /// A configuration for CodeLLDB, which imports `script`.
    pub fn lldb_configuration(&self, script: &Path, root: &Path) -> Result<Value> {
        if self.core_file.is_some() {
            bail!("core files can only be opened with \"engine\": \"gdb\"");
        }
        let mut configuration = self.others.clone();
        let commands = |configuration: &Map<String, Value>, name: &str, first: String| {
            let mut commands = vec![Value::from(first)];
            match configuration.get(name) {
                Some(Value::Array(others)) => commands.extend(others.iter().cloned()),
                Some(other) => commands.push(other.clone()),
                None => {}
            }
            commands
        };
        let import = format!("command script import {}", quote_for_lldb(script));
        let init_commands = commands(&configuration, "initCommands", import);
        configuration.insert("initCommands".to_owned(), init_commands.into());
        // The breakpoints for exceptions need the program, which is loaded after `initCommands`, and
        // is only known after attaching to a process.
        let hook = match self.request {
            RequestKind::Launch => "preRunCommands",
            RequestKind::Attach => "postRunCommands",
        };
        let run_commands = commands(&configuration, hook, "pascal_prepare".to_owned());
        configuration.insert(hook.to_owned(), run_commands.into());
        configuration
            .entry("expressions")
            .or_insert("python".into());

        let is_attach = self.request == RequestKind::Attach && self.remote_target.is_none();
        let mut insert = |name: &str, value: Option<Value>| {
            if let Some(value) = value {
                configuration.insert(name.to_owned(), value);
            }
        };
        insert(
            "request",
            Some(if is_attach { "attach" } else { "launch" }.into()),
        );
        insert("program", self.program.clone().map(Value::from));
        insert(
            "cwd",
            Some(path_text(self.working_directory.as_deref().unwrap_or(root)).into()),
        );
        insert("args", self.arguments.clone());
        if !self.environment.is_empty() {
            insert("env", Some(self.environment.clone().into()));
        }
        insert("stopOnEntry", self.stop_on_entry.map(Value::from));
        insert("console", self.console.clone().map(Value::from));
        insert("pid", self.process_id.map(Value::from));
        if let Some(target) = &self.remote_target {
            let program = self
                .program
                .as_deref()
                .context("`program` is needed for a remote target")?;
            let create = format!("target create {}", quote_for_lldb(Path::new(program)));
            let connect = format!("gdb-remote {target}");
            insert("targetCreateCommands", Some(json!([create])));
            insert("processCreateCommands", Some(json!([connect])));
        }
        Ok(Value::Object(configuration))
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn quote_for_lldb(path: &Path) -> String {
    let path = path_text(path).replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{path}\"")
}

/// Like `localhost:1234`, in contrast to `C:\program.exe`.
fn is_remote_address(target: &str) -> bool {
    target
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// The fields which were not read yet.
struct Fields(Map<String, Value>);

impl Fields {
    /// Removes all the names of a field and returns the first value.
    fn take(&mut self, names: &[&str]) -> Option<Value> {
        let mut result = None;
        for name in names {
            let value = self.0.remove(*name).filter(|value| !value.is_null());
            result = result.or(value);
        }
        result
    }

    fn take_string(&mut self, names: &[&str]) -> Result<Option<String>> {
        match self.take(names) {
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => bail!("`{}` has to be a string", field_name(names)),
            None => Ok(None),
        }
    }

    fn take_bool(&mut self, names: &[&str]) -> Result<Option<bool>> {
        match self.take(names) {
            Some(Value::Bool(value)) => Ok(Some(value)),
            Some(_) => bail!("`{}` has to be true or false", field_name(names)),
            None => Ok(None),
        }
    }

    fn take_list(&mut self, names: &[&str]) -> Result<Vec<Value>> {
        match self.take(names) {
            Some(Value::Array(items)) => Ok(items),
            Some(_) => bail!("`{}` has to be a list", field_name(names)),
            None => Ok(Vec::new()),
        }
    }

    /// A list of texts, or a single text with a separator.
    fn take_names(&mut self, names: &[&str], separator: char) -> Result<Option<Vec<String>>> {
        let items = match self.take(names) {
            Some(Value::String(text)) => text
                .split(separator)
                .map(|name| name.trim().to_owned())
                .collect(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .with_context(|| format!("`{}` has to contain strings", field_name(names)))?,
            Some(_) => bail!("`{}` has to be a list of strings", field_name(names)),
            None => return Ok(None),
        };
        Ok(Some(
            items.into_iter().filter(|name| !name.is_empty()).collect(),
        ))
    }

    /// One of some words. `false` and `true` stand for two of them.
    fn take_choice(
        &mut self,
        name: &str,
        choices: [&str; 3],
        (disabled, enabled): (&str, &str),
    ) -> Result<Option<String>> {
        let choice = match self.take(&[name]) {
            Some(Value::Bool(false)) => disabled,
            Some(Value::Bool(true)) => enabled,
            Some(Value::String(text)) => choices
                .into_iter()
                .find(|choice| text.eq_ignore_ascii_case(choice))
                .with_context(|| format!("`{name}` has to be one of {}", choices.join(", ")))?,
            Some(_) => bail!("`{name}` has to be one of {}", choices.join(", ")),
            None => return Ok(None),
        };
        Ok(Some(choice.to_owned()))
    }

    fn take_arguments(&mut self) -> Result<Option<Value>> {
        match self.take(&["args", "arguments", "parameters"]) {
            Some(Value::Array(items)) => {
                let items = items.iter().map(scalar_text).collect::<Option<Vec<_>>>();
                Ok(Some(items.context("`args` has to contain strings")?.into()))
            }
            Some(Value::String(line)) if line.trim().is_empty() => Ok(None),
            Some(Value::String(line)) => Ok(Some(line.into())),
            Some(_) => bail!("`args` has to be a list or a string"),
            None => Ok(None),
        }
    }

    /// An object, or the list of names and values of the C++ extension of VS Code.
    fn take_environment(&mut self) -> Result<Map<String, Value>> {
        let mut environment = Map::new();
        for value in [self.take(&["env"]), self.take(&["environment"])] {
            match value {
                Some(Value::Object(variables)) => environment.extend(variables),
                Some(Value::Array(variables)) => {
                    for variable in &variables {
                        let (name, value) = match variable {
                            Value::String(text) => text
                                .split_once('=')
                                .map(|(name, value)| (name.to_owned(), Value::from(value))),
                            _ => variable
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .zip(variable.get("value").cloned()),
                        }
                        .context("`environment` has to contain objects with `name` and `value`")?;
                        environment.insert(name, value);
                    }
                }
                Some(_) => bail!("`env` has to be an object"),
                None => {}
            }
        }
        Ok(environment)
    }

    fn take_process_id(&mut self) -> Result<Option<i64>> {
        match self.take(&["pid", "processId"]) {
            Some(Value::Number(number)) => {
                Ok(Some(number.as_i64().context("`pid` is not a process")?))
            }
            Some(Value::String(text)) => {
                Ok(Some(text.trim().parse().with_context(|| {
                    format!("`pid` is \"{text}\", which is not a number")
                })?))
            }
            Some(_) => bail!("`pid` has to be a number"),
            None => Ok(None),
        }
    }
}

fn field_name<'a>(names: &[&'a str]) -> &'a str {
    names.first().copied().unwrap_or_default()
}

pub fn schema() -> Value {
    let common = json!({
        "engine": {
            "type": "string",
            "enum": ["gdb", "lldb"],
            "description": "The debugger. GDB 15 or newer is the default on Linux and Windows and can call functions of the program, LLDB (CodeLLDB) is the default on macOS."
        },
        "program": {
            "type": "string",
            "description": "The program to debug. Without it, it is the one that `projectFile` or the active project builds."
        },
        "projectFile": {
            "type": "string",
            "description": "The project (.lpi, .lpr, .dproj, ...) which builds the program. Its run parameters and ignored exceptions are used when this configuration does not have them."
        },
        "buildMode": {
            "type": "string",
            "description": "The build mode of `projectFile`."
        },
        "cwd": {
            "type": "string",
            "description": "The working directory of the program."
        },
        "breakOnExceptions": {
            "enum": ["always", "unhandled", "never", true, false],
            "description": "When to stop at exceptions: at every `raise`, only when no handler exists, or never.",
            "default": "always"
        },
        "ignoreExceptions": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Exception classes at which the program does not stop, neither at their descendants.",
            "default": ["EAbort"]
        },
        "ignoreExactExceptions": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Exception classes at which the program does not stop. Their descendants are not included."
        },
        "callFunctions": {
            "enum": ["never", "watch", "always"],
            "description": "Whether expressions may call functions of the program, such as getters of properties: never, in watches and in the console, or also when hovering a name. Only for GDB.",
            "default": "watch"
        },
        "gdb_path": {
            "type": "string",
            "description": "GDB 15 or newer, built with Python."
        },
        "gdb_args": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Additional arguments for GDB."
        }
    });
    let request = |request: &str, properties: Value| {
        let mut all = Map::from_iter([(
            "request".to_owned(),
            json!({ "type": "string", "enum": [request] }),
        )]);
        for properties in [&common, &properties] {
            all.extend(
                properties
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(name, property)| (name.clone(), property.clone())),
            );
        }
        json!({ "type": "object", "required": ["request"], "properties": all })
    };
    json!({
        "oneOf": [
            request("launch", json!({
                "args": {
                    "oneOf": [
                        { "type": "array", "items": { "type": "string" } },
                        { "type": "string" }
                    ],
                    "description": "The arguments of the program: a list, or a command line for the shell."
                },
                "env": {
                    "type": "object",
                    "additionalProperties": { "type": ["string", "null"] },
                    "description": "Environment variables of the program."
                },
                "stopOnEntry": {
                    "type": "boolean",
                    "description": "Stop at the first line of the program.",
                    "default": false
                },
                "console": {
                    "type": "string",
                    "enum": ["integratedTerminal", "externalTerminal", "internalConsole"],
                    "description": "Where the program runs. It can only read its input in a terminal.",
                    "default": "integratedTerminal"
                },
                "setupCommands": {
                    "type": "array",
                    "items": { "type": ["string", "object"] },
                    "description": "GDB commands to execute before the program starts."
                }
            })),
            request("attach", json!({
                "pid": {
                    "type": ["integer", "string"],
                    "description": "The process to debug."
                },
                "target": {
                    "type": "string",
                    "description": "The address of a gdbserver, for example \"localhost:1234\"."
                },
                "coreFile": {
                    "type": "string",
                    "description": "A core dump of the program. Only for GDB."
                },
                "stopOnEntry": {
                    "type": "boolean",
                    "description": "Pause the process after attaching to it.",
                    "default": true
                }
            }))
        ]
    })
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn parse(config: Value) -> Result<DebugConfiguration> {
        DebugConfiguration::parse(&config, Path::new("/work"))
    }

    fn gdb_request(config: Value) -> Value {
        parse(config).unwrap().gdb_request(Path::new("/work"))
    }

    #[test]
    fn own_configuration() {
        let configuration = parse(json!({
            "request": "launch",
            "program": "bin/app",
            "args": ["a", 1],
            "cwd": "run",
            "env": { "A": "b", "N": 1 },
            "stopOnEntry": true,
            "console": "externalTerminal",
            "engine": "gdb",
            "gdb_path": "/opt/gdb",
            "gdb_args": ["-i=dap", "-iex", "set x"],
            "breakOnExceptions": false,
            "ignoreExceptions": "EAbort, EFoo",
            "ignoreExactExceptions": [],
            "callFunctions": "ALWAYS",
            "projectFile": "app.lpi",
            "buildMode": "Debug",
            "setupCommands": [{ "text": "set print elements 10" }],
        }))
        .unwrap();
        assert_eq!(configuration.engine, Some(Engine::Gdb));
        assert_eq!(configuration.gdb_path.as_deref(), Some("/opt/gdb"));
        assert_eq!(
            configuration.gdb_arguments.as_deref(),
            Some(["-iex".to_owned(), "set x".to_owned()].as_slice())
        );
        assert_eq!(
            configuration.project_file.as_deref(),
            Some(Path::new("/work/app.lpi"))
        );
        assert_eq!(configuration.build_mode.as_deref(), Some("Debug"));
        assert_eq!(
            serde_json::to_value(&configuration.script_options).unwrap(),
            json!({
                "call_functions": "always",
                "break_on_exceptions": "never",
                "ignore_exceptions": ["EAbort", "EFoo"],
                "ignore_exact_exceptions": [],
            })
        );
        assert!(configuration.others.is_empty());
        assert_eq!(
            configuration.gdb_request(Path::new("/work")),
            json!({
                "program": "bin/app",
                "args": ["a", "1"],
                "cwd": "/work/run",
                "env": { "A": "b", "N": 1 },
                "stopOnEntry": true,
                "console": "externalTerminal",
                "setupCommands": [{ "text": "set print elements 10" }],
            })
        );
    }

    #[test]
    fn configurations_of_other_adapters() {
        assert_eq!(
            gdb_request(json!({
                "request": "launch",
                "MIMode": "gdb",
                "miDebuggerPath": "/usr/bin/gdb",
                "program": "/bin/app",
                "args": [],
                "stopAtEntry": false,
                "externalConsole": true,
                "environment": [{ "name": "A", "value": "b" }],
            })),
            json!({
                "program": "/bin/app",
                "args": [],
                "cwd": "/work",
                "env": { "A": "b" },
                "stopOnEntry": false,
                "console": "externalTerminal",
            })
        );
        assert_eq!(
            gdb_request(json!({
                "request": "launch",
                "target": "./app",
                "arguments": "--name 'a b'",
                "cwd": "/work/bin",
                "valuesFormatting": "parseText",
                "autorun": ["set print elements 0"],
            })),
            json!({
                "program": "./app",
                "args": "--name 'a b'",
                "cwd": "/work/bin",
                "setupCommands": ["set print elements 0"],
            })
        );
        assert_eq!(
            gdb_request(json!({ "request": "attach", "target": "4321" })),
            json!({ "pid": 4321, "cwd": "/work" })
        );
        assert_eq!(
            gdb_request(json!({
                "request": "attach", "target": "localhost:1234", "program": "app"
            })),
            json!({ "target": "localhost:1234", "program": "app", "cwd": "/work" })
        );
        assert_eq!(
            gdb_request(json!({ "request": "attach", "processId": "77" })),
            json!({ "pid": 77, "cwd": "/work" })
        );
    }

    #[test]
    fn lldb_configuration() {
        let configuration = parse(json!({
            "request": "launch",
            "program": "/work/app",
            "terminal": "integrated",
            "sourceMap": { "/a": "/b" },
            "initCommands": ["settings set target.x86-disassembly-flavor intel"],
        }))
        .unwrap();
        assert_eq!(
            configuration
                .lldb_configuration(Path::new("/my data/pascal_lldb.py"), Path::new("/work"))
                .unwrap(),
            json!({
                "request": "launch",
                "program": "/work/app",
                "cwd": "/work",
                "console": "integratedTerminal",
                "sourceMap": { "/a": "/b" },
                "expressions": "python",
                "initCommands": [
                    "command script import \"/my data/pascal_lldb.py\"",
                    "settings set target.x86-disassembly-flavor intel",
                ],
                "preRunCommands": ["pascal_prepare"],
            })
        );
        let configuration = parse(json!({
            "request": "attach", "program": "/work/app", "target": "localhost:1234",
        }))
        .unwrap()
        .lldb_configuration(Path::new("pascal_lldb.py"), Path::new("/work"))
        .unwrap();
        assert_eq!(configuration["request"], "launch");
        assert_eq!(
            configuration["processCreateCommands"],
            json!(["gdb-remote localhost:1234"])
        );
    }

    #[test]
    fn invalid_configurations() {
        for (config, expected) in [
            (json!([]), "not a JSON object"),
            (json!({ "request": "run" }), "`request` is \"run\""),
            (json!({ "engine": "fpdebug" }), "`engine` is \"fpdebug\""),
            (json!({ "program": 1 }), "`program` has to be a string"),
            (json!({ "args": { "a": 1 } }), "`args`"),
            (json!({ "env": "A=B" }), "`env`"),
            (json!({ "pid": "abc" }), "not a number"),
            (json!({ "console": "window" }), "`console` is \"window\""),
            (json!({ "breakOnExceptions": "sometimes" }), "one of always"),
        ] {
            let error = parse(config).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn programs_are_searched() {
        let candidates = |config| {
            parse(config)
                .unwrap()
                .program_candidates(Path::new("/work"))
        };
        assert_eq!(
            candidates(json!({ "program": "bin/app", "cwd": "run" })),
            [Path::new("/work/run/bin/app"), Path::new("/work/bin/app")]
        );
        assert_eq!(
            candidates(json!({ "program": "/bin/app" })),
            [Path::new("/bin/app")]
        );
        assert!(candidates(json!({})).is_empty());
    }
}
