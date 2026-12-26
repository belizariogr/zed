//! Talks to the server like an editor does, over pipes instead of the standard streams.

use std::{
    collections::VecDeque,
    fs,
    io::{PipeReader, PipeWriter, Write as _},
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    connection::{self, Input, Message, RequestId, ResponseError},
    main_loop::serve,
};
use crate::{
    features::uri_of_path, project::files::normalize_path, project::settings::SystemEnvironment,
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Client {
    directory: TempDir,
    output: Option<PipeWriter>,
    input: Receiver<Message>,
    /// What came while the client was waiting for something else.
    skipped: VecDeque<Message>,
    server: Option<JoinHandle<()>>,
    next_id: i32,
}

impl Client {
    fn start(files: &[(&str, &str)]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = directory.path().join("work").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fs::create_dir_all(directory.path().join("work")).unwrap();
        let (server_input, output): (PipeReader, PipeWriter) = std::io::pipe().unwrap();
        let (input, server_output): (PipeReader, PipeWriter) = std::io::pipe().unwrap();
        let mut environment = SystemEnvironment::isolated(&directory.path().join("home"));
        environment.set_variable(
            "ZED_PASCAL_STATE_DIRECTORY",
            directory.path().join("state").to_string_lossy(),
        );
        let server = thread::spawn(move || {
            serve(server_input, server_output, environment).unwrap();
        });
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            connection::read_messages(input, |message| match message {
                Input::Message(message) => sender.send(message).is_ok(),
                // Answers to broken messages have no id.
                Input::Invalid(_) => true,
            })
            .unwrap();
        });
        Self {
            directory,
            output: Some(output),
            input: receiver,
            skipped: VecDeque::new(),
            server: Some(server),
            next_id: 0,
        }
    }

    fn started(files: &[(&str, &str)]) -> Self {
        let mut client = Self::start(files);
        client.initialize(json!({}), json!({}));
        client
    }

    fn initialize(&mut self, capabilities: Value, options: Value) -> Value {
        let result = self
            .request(
                "initialize",
                json!({
                    "processId": null,
                    "rootUri": self.uri(""),
                    "capabilities": capabilities,
                    "initializationOptions": options,
                }),
            )
            .unwrap();
        self.notify("initialized", json!({}));
        result
    }

    fn path(&self, name: &str) -> PathBuf {
        normalize_path(&self.directory.path().join("work").join(name))
    }

    fn uri(&self, name: &str) -> Value {
        json!(uri_of_path(&self.path(name)).unwrap())
    }

    fn write(&mut self, message: &Value) {
        let content = message.to_string();
        let output = self.output.as_mut().unwrap();
        write!(output, "Content-Length: {}\r\n\r\n{content}", content.len()).unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn send(&mut self, method: &str, params: Value) -> RequestId {
        self.next_id += 1;
        self.write(
            &json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }),
        );
        RequestId::Number(self.next_id)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, ResponseError> {
        let id = self.send(method, params);
        self.response(&id)
    }

    fn response(&mut self, id: &RequestId) -> Result<Value, ResponseError> {
        self.wait_for(|message| match message {
            Message::Response(response) if response.id == *id => Some(response.result.clone()),
            _ => None,
        })
    }

    fn wait_for<T>(&mut self, mut accept: impl FnMut(&Message) -> Option<T>) -> T {
        if let Some((position, result)) = self
            .skipped
            .iter()
            .enumerate()
            .find_map(|(position, message)| Some((position, accept(message)?)))
        {
            self.skipped.remove(position);
            return result;
        }
        let end = Instant::now() + TIMEOUT;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            let message = self.input.recv_timeout(remaining).unwrap_or_else(|error| {
                panic!("{error} while waiting, skipped {:#?}", self.skipped)
            });
            if let Some(result) = accept(&message) {
                return result;
            }
            self.skipped.push_back(message);
        }
    }

    fn server_request(&mut self, method: &str) -> (RequestId, Value) {
        self.wait_for(|message| match message {
            Message::Request(request) if request.method == method => {
                Some((request.id.clone(), request.params.clone()))
            }
            _ => None,
        })
    }

    fn notification(&mut self, method: &str) -> Value {
        self.wait_for(|message| match message {
            Message::Notification(notification) if notification.method == method => {
                Some(notification.params.clone())
            }
            _ => None,
        })
    }

    fn open(&mut self, name: &str, text: &str) {
        let uri = self.uri(name);
        self.notify(
            "textDocument/didOpen",
            json!({ "textDocument": {
                "uri": uri, "languageId": "pascal", "version": 0, "text": text,
            }}),
        );
    }

    fn change(&mut self, name: &str, version: i32, range: [u32; 4], text: &str) {
        let uri = self.uri(name);
        let [start_line, start_character, end_line, end_character] = range;
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{
                    "range": {
                        "start": { "line": start_line, "character": start_character },
                        "end": { "line": end_line, "character": end_character },
                    },
                    "text": text,
                }],
            }),
        );
    }

    fn symbol_names(&mut self, name: &str) -> Vec<String> {
        let uri = self.uri(name);
        let result = self.request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": uri } }),
        );
        let result = result.unwrap();
        let names = result.as_array().unwrap().iter();
        names
            .map(|symbol| symbol["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn command(&mut self, command: &str, argument: Value) -> Result<Value, ResponseError> {
        self.request(
            "workspace/executeCommand",
            json!({ "command": command, "arguments": [argument] }),
        )
    }

    fn stop(mut self) {
        self.request("shutdown", Value::Null).unwrap();
        self.notify("exit", Value::Null);
        self.server.take().unwrap().join().unwrap();
    }
}

fn hierarchical_symbols() -> Value {
    json!({ "textDocument": {
        "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
    }})
}

#[test]
fn starts_and_stops() {
    let mut client = Client::start(&[]);
    let error = client.request("textDocument/hover", json!({})).unwrap_err();
    assert_eq!(error.code, -32002);
    let result = client.initialize(json!({}), Value::Null);
    let capabilities = &result["capabilities"];
    assert_eq!(capabilities["typeHierarchyProvider"], true);
    assert!(capabilities.get("diagnosticProvider").is_none());
    assert_eq!(capabilities["textDocumentSync"]["change"], 2);
    let error = client.request("pascal/unknown", json!({})).unwrap_err();
    assert_eq!(error.code, connection::METHOD_NOT_FOUND);
    let error = client.request("initialize", json!({})).unwrap_err();
    assert_eq!(error.code, connection::INVALID_REQUEST);
    let error = client
        .request("textDocument/hover", json!({ "a": 1 }))
        .unwrap_err();
    assert_eq!(error.code, connection::INVALID_PARAMS);
    client.request("shutdown", Value::Null).unwrap();
    let error = client.request("textDocument/hover", json!({})).unwrap_err();
    assert_eq!(error.code, connection::INVALID_REQUEST);
    client.notify("exit", Value::Null);
    client.server.take().unwrap().join().unwrap();
}

#[test]
fn ends_with_the_input() {
    let mut client = Client::started(&[]);
    client.output = None;
    client.server.take().unwrap().join().unwrap();
}

#[test]
fn survives_garbage() {
    let mut client = Client::started(&[]);
    write!(
        client.output.as_mut().unwrap(),
        "Content-Length: 3\r\n\r\n{{x}}"
    )
    .unwrap();
    client.write(&json!([1, 2]));
    client.write(&json!({ "id": 700, "result": 5 }));
    client.notify("textDocument/didChange", json!({ "textDocument": 5 }));
    client.change("missing.pas", 5, [0, 0, 0, 0], "x");
    client.open(
        "a.pas",
        "unit a; interface var é: Integer; implementation end.",
    );
    // Beyond the end of the document.
    client.change("a.pas", 1, [700, 5, 3, 2], "\n");
    assert_eq!(
        client.symbol_names("a.pas"),
        ["interface", "é", "implementation"]
    );
    client.stop();
}

#[test]
fn requests_wait_for_the_projects_and_see_changes_in_order() {
    let mut client = Client::start(&[(
        "a.pas",
        "unit a; interface var old: Integer; implementation end.",
    )]);
    client.initialize(hierarchical_symbols(), json!({}));
    client.open(
        "a.pas",
        "unit a;\ninterface\nvar one: Integer;\nimplementation\nend.\n",
    );
    client.change("a.pas", 1, [2, 4, 2, 7], "two, three");
    let uri = client.uri("a.pas");
    let document = json!({ "textDocument": { "uri": uri } });
    let names = |client: &mut Client| {
        let result = client.request("textDocument/documentSymbol", document.clone());
        let symbols = result.unwrap()[0]["children"].clone();
        let symbols = symbols.as_array().unwrap().iter();
        symbols
            .map(|symbol| symbol["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&mut client), ["two", "three"]);
    client.change("a.pas", 2, [2, 4, 2, 9], "");
    assert_eq!(names(&mut client), ["three"]);
    client.notify("textDocument/didClose", document.clone());
    assert_eq!(names(&mut client), ["old"]);
    client.stop();
}

#[test]
fn cancels_requests() {
    let mut client = Client::start(&[]);
    client.initialize(json!({}), json!({}));
    let uri = client.uri("a.pas");
    client.open("a.pas", "unit a; interface implementation end.");
    let params = json!({ "textDocument": { "uri": uri } });
    let requests: Vec<RequestId> = (0..50)
        .map(|_| {
            let id = client.send("textDocument/foldingRange", params.clone());
            client.notify("$/cancelRequest", json!({ "id": id }));
            id
        })
        .collect();
    // Whether an answer comes before the cancellation does not matter, but there has to be one.
    for id in requests {
        if let Err(error) = client.response(&id) {
            assert_eq!(error.code, connection::REQUEST_CANCELLED);
        }
    }
    client.notify("$/cancelRequest", json!({ "id": 12345 }));
    client.stop();
}

#[test]
fn edits_during_requests() {
    let mut text = "unit big;\ninterface\n".to_owned();
    for index in 0..3000 {
        text.push_str(&format!("procedure Name{index}(a, b: Integer);\n"));
    }
    text.push_str("implementation\nend.\n");
    let mut client = Client::started(&[("big.pas", &text), ("other.pas", "unit other;")]);
    client.open("big.pas", &text);
    client.open("other.pas", "unit other; interface implementation end.");
    let methods = [
        ("textDocument/documentSymbol", "big.pas"),
        ("textDocument/foldingRange", "big.pas"),
        ("textDocument/semanticTokens/full", "other.pas"),
        ("textDocument/documentLink", "other.pas"),
    ];
    let mut requests = Vec::new();
    for version in 1..=150 {
        // Types `x` below the first line again and again.
        client.change("big.pas", version, [1, 0, 1, 0], "{x}");
        for (method, name) in methods {
            let uri = client.uri(name);
            let id = client.send(method, json!({ "textDocument": { "uri": uri } }));
            requests.push((id, name));
        }
        if version % 20 == 0 {
            thread::sleep(Duration::from_millis(30));
        }
    }
    let mut answered = 0;
    for (id, name) in requests {
        match client.response(&id) {
            Ok(_) => answered += 1,
            Err(error) => {
                assert_eq!(error.code, connection::CONTENT_MODIFIED);
                assert_eq!(name, "big.pas", "nobody has changed the other document");
            }
        }
    }
    assert!(answered >= 300);
    assert_eq!(client.symbol_names("big.pas").len(), 3002);
    client.stop();
}

#[test]
fn asks_for_settings_and_watches_files() {
    let mut client = Client::start(&[]);
    client.initialize(
        json!({
            "workspace": {
                "configuration": true,
                "didChangeWatchedFiles": { "dynamicRegistration": true },
                "semanticTokens": { "refreshSupport": true },
            },
            "window": { "workDoneProgress": true },
        }),
        Value::Null,
    );
    let (id, params) = client.server_request("client/registerCapability");
    assert_eq!(
        params["registrations"][0]["method"],
        "workspace/didChangeWatchedFiles"
    );
    client.write(&json!({ "jsonrpc": "2.0", "id": id, "result": null }));
    let (id, params) = client.server_request("workspace/configuration");
    assert_eq!(params["items"][0]["section"], "pascal");
    client.write(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": [{ "max_diagnostics": "many", "project_file": "missing.lpi" }],
    }));
    let message = client.notification("window/showMessage");
    assert!(
        message["message"]
            .as_str()
            .unwrap()
            .contains("max_diagnostics")
    );
    client.server_request("window/workDoneProgress/create");
    assert_eq!(client.notification("$/progress")["value"]["kind"], "begin");
    assert_eq!(client.notification("$/progress")["value"]["kind"], "end");
    client.wait_for(|message| match message {
        Message::Notification(notification) => notification.params["message"]
            .as_str()
            .filter(|message| message.contains("missing.lpi"))
            .map(|_| ()),
        _ => None,
    });

    // The same settings do not change anything, others load the projects again.
    let settings = json!({ "pascal": { "project_file": "missing.lpi" } });
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": settings }),
    );
    let report = client.command("pascal.projects", json!({})).unwrap();
    assert!(!client.skipped.iter().any(
        |message| matches!(message, Message::Request(request) if request.method.contains("rogress"))
    ));
    assert_eq!(report["active"], Value::Null);
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "pascal": { "defines": ["DEBUG"] } } }),
    );
    client.server_request("window/workDoneProgress/create");
    client.server_request("workspace/semanticTokens/refresh");
    client.stop();
}

fn project(name: &str, build_modes: &[&str]) -> String {
    let modes: String = build_modes
        .iter()
        .enumerate()
        .map(|(index, mode)| {
            format!(
                r#"<Item{0} Name="{mode}"{1}/>"#,
                index + 1,
                if index == 0 { r#" Default="True""# } else { "" }
            )
        })
        .collect();
    format!(
        r#"<CONFIG><ProjectOptions><General><Title Value="{name}"/></General>
        <BuildModes Count="{}">{modes}</BuildModes>
        <Units Count="1"><Unit0><Filename Value="{name}.lpr"/><IsPartOfProject Value="True"/>
        </Unit0></Units></ProjectOptions></CONFIG>"#,
        build_modes.len()
    )
}

#[test]
fn selects_projects() {
    let mut client = Client::started(&[
        ("one/one.lpi", &project("one", &["Default", "Release"])),
        ("one/one.lpr", "program one; begin end."),
        ("two/two.lpi", &project("two", &["Default"])),
        ("two/two.lpr", "program two; begin end."),
        ("broken.lpi", "<CONFIG>"),
        ("unit1.pas", "unit unit1; interface implementation end."),
    ]);
    let uri = client.uri("unit1.pas");
    let one = client.path("one/one.lpi");
    let select = |client: &mut Client, file: Value, build_mode: Value| {
        client.command(
            "pascal.selectProject",
            json!({ "uri": uri, "projectFile": file, "buildMode": build_mode, "target": null }),
        )
    };
    let report = select(&mut client, json!(one), json!("Release")).unwrap();
    assert_eq!(report["active"]["projectFile"], json!(one));
    assert_eq!(report["active"]["buildMode"], "Release");
    assert_eq!(report["active"]["automatic"], false);

    let missing = client.path("three.lpi");
    let error = select(&mut client, json!(missing), Value::Null).unwrap_err();
    assert_eq!(error.code, connection::REQUEST_FAILED);
    let broken = client.path("broken.lpi");
    select(&mut client, json!(broken), Value::Null).unwrap_err();
    let report = client
        .command("pascal.projects", json!({ "uri": uri }))
        .unwrap();
    assert_eq!(report["active"]["projectFile"], json!(one));

    // Loading everything again keeps the choice, and so does a new server.
    let report = client.command("pascal.reload", json!({})).unwrap();
    assert_eq!(report["active"]["projectFile"], json!(one));
    assert_eq!(report["active"]["buildMode"], "Release");
    let state = fs::read_to_string(
        client
            .directory
            .path()
            .join("state")
            .join("selected_projects.json"),
    );
    assert!(state.unwrap().contains("Release"));

    let report = select(&mut client, Value::Null, Value::Null).unwrap();
    assert_eq!(
        report["active"],
        Value::Null,
        "two projects suit equally well"
    );
    client.stop();
}

#[test]
fn files_change_on_disk() {
    let mut client = Client::started(&[(
        "a.pas",
        "unit a; interface var b: Byte; implementation end.",
    )]);
    assert_eq!(
        client.symbol_names("a.pas"),
        ["interface", "b", "implementation"]
    );
    fs::write(
        client.path("a.pas"),
        "unit a; interface var c: Byte; implementation end.",
    )
    .unwrap();
    fs::write(client.path("new.lpi"), project("new", &["Default"])).unwrap();
    fs::write(client.path("new.lpr"), "program new; begin end.").unwrap();
    let changes = [
        client.uri("a.pas"),
        client.uri("new.lpi"),
        client.uri("new.lpr"),
    ];
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [
            { "uri": changes[0], "type": 2 },
            { "uri": changes[1], "type": 1 },
            { "uri": changes[2], "type": 1 },
        ]}),
    );
    assert_eq!(
        client.symbol_names("a.pas"),
        ["interface", "c", "implementation"]
    );
    let report = client
        .command("pascal.projects", json!({ "uri": changes[2] }))
        .unwrap();
    assert_eq!(report["active"]["name"], "new");
    client.stop();
}
