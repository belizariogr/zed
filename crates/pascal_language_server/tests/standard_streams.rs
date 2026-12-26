//! Starts the server like the editor does.

#![allow(
    clippy::disallowed_methods,
    reason = "nothing else runs on the thread which waits for the server"
)]

use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

struct Server {
    process: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Server {
    fn start() -> Result<Self> {
        let mut process = Command::new(env!("CARGO_BIN_EXE_pascal-language-server"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = process.stdin.take().context("no standard input")?;
        let output = BufReader::new(process.stdout.take().context("no standard output")?);
        Ok(Self {
            process,
            input,
            output,
        })
    }

    fn send(&mut self, message: Value) -> Result<()> {
        let content = message.to_string();
        write!(
            self.input,
            "Content-Length: {}\r\n\r\n{content}",
            content.len()
        )?;
        self.input.flush()?;
        Ok(())
    }

    /// Skips messages which the server sends on its own.
    fn response(&mut self, id: i64) -> Result<Value> {
        loop {
            let mut length = 0;
            loop {
                let mut line = String::new();
                self.output.read_line(&mut line)?;
                let line = line.trim_end();
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.parse()?;
                } else if line.is_empty() {
                    break;
                }
            }
            anyhow::ensure!(length > 0, "the server has closed its output");
            let mut content = vec![0; length];
            self.output.read_exact(&mut content)?;
            let message: Value = serde_json::from_slice(&content)?;
            if message["id"] == id && message.get("method").is_none() {
                return Ok(message);
            }
        }
    }

    fn initialize(&mut self) -> Result<Value> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "processId": null, "rootUri": null, "capabilities": {} },
        }))?;
        let response = self.response(1)?;
        self.send(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))?;
        Ok(response)
    }
}

#[test]
fn answers_until_exit() -> Result<()> {
    let mut server = Server::start()?;
    let response = server.initialize()?;
    assert!(response["result"]["capabilities"].is_object());

    server.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "pascal/unknown", "params": {} }))?;
    assert!(server.response(2)?["error"]["code"].is_i64());

    server.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "shutdown" }))?;
    let response = server.response(3)?;
    assert!(response["result"].is_null() && response.get("error").is_none());
    server.send(json!({ "jsonrpc": "2.0", "method": "exit" }))?;
    assert!(server.process.wait()?.success());
    Ok(())
}

#[test]
fn exits_with_the_editor() -> Result<()> {
    let mut server = Server::start()?;
    server.initialize()?;
    drop(server.input);
    server.process.wait()?;
    Ok(())
}
