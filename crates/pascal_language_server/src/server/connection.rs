//! The messages of the protocol, and the threads which read and write them.

use std::{
    io::{self, BufRead, BufReader, ErrorKind, Write},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use lsp_types::{NumberOrString, notification::Notification as NotificationKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type RequestId = NumberOrString;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const REQUEST_FAILED: i64 = -32803;
pub const CONTENT_MODIFIED: i64 = -32801;
pub const REQUEST_CANCELLED: i64 = -32800;

/// Protects against a corrupted length, which would ask for more memory than there is.
const MAXIMUM_MESSAGE_LENGTH: usize = 1 << 30;

/// How long the last messages may take to be written when the server exits.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct Request {
    pub id: RequestId,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug)]
pub struct Response {
    pub id: RequestId,
    pub result: Result<Value, ResponseError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseError {
    pub code: i64,
    pub message: String,
}

impl ResponseError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    Request(Request),
    Notification(Notification),
    Response(Response),
}

#[derive(Deserialize)]
struct IncomingMessage {
    id: Option<RequestId>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    error: Option<ResponseError>,
}

impl Message {
    pub fn parse(content: &[u8]) -> Result<Self> {
        let message: IncomingMessage =
            serde_json::from_slice(content).context("a message is not valid JSON-RPC")?;
        Ok(match (message.method, message.id) {
            (Some(method), Some(id)) => Self::Request(Request {
                id,
                method,
                params: message.params,
            }),
            (Some(method), None) => Self::Notification(Notification {
                method,
                params: message.params,
            }),
            (None, Some(id)) => Self::Response(Response {
                id,
                result: match message.error {
                    Some(error) => Err(error),
                    None => Ok(message.result),
                },
            }),
            (None, None) => bail!("a message has neither a method nor an id"),
        })
    }
}

/// What the reading side of a connection delivers.
#[derive(Debug)]
pub enum Input {
    Message(Message),
    /// Something that is not a message. The following ones can still be read.
    Invalid(String),
}

enum Output {
    Message(String),
    /// Everything has been written once this sender is dropped.
    Close(#[allow(dead_code, reason = "is dropped to give the signal")] Sender<()>),
}

/// The sending side of a connection. Cheap to clone, and messages are never split.
#[derive(Clone)]
pub struct MessageSender {
    sender: Sender<Output>,
}

#[derive(Serialize)]
struct OutgoingNotification<'a, P> {
    jsonrpc: &'static str,
    method: &'a str,
    params: P,
}

#[derive(Serialize)]
struct OutgoingRequest<'a, P> {
    jsonrpc: &'static str,
    id: &'a RequestId,
    method: &'a str,
    params: P,
}

#[derive(Serialize)]
struct OutgoingResult<'a, R> {
    jsonrpc: &'static str,
    id: &'a RequestId,
    result: R,
}

#[derive(Serialize)]
struct OutgoingError<'a> {
    jsonrpc: &'static str,
    id: Option<&'a RequestId>,
    error: &'a ResponseError,
}

const VERSION: &str = "2.0";

impl MessageSender {
    pub fn notify<N: NotificationKind>(&self, params: N::Params) {
        self.notify_with(N::METHOD, params);
    }

    pub fn notify_with(&self, method: &str, params: impl Serialize) {
        self.send(&OutgoingNotification {
            jsonrpc: VERSION,
            method,
            params,
        });
    }

    pub fn request(&self, id: &RequestId, method: &str, params: impl Serialize) {
        self.send(&OutgoingRequest {
            jsonrpc: VERSION,
            id,
            method,
            params,
        });
    }

    pub fn respond(&self, id: &RequestId, result: Result<impl Serialize, ResponseError>) {
        match result {
            Ok(result) => self.send(&OutgoingResult {
                jsonrpc: VERSION,
                id,
                result,
            }),
            Err(error) => self.respond_with_error(Some(id), &error),
        }
    }

    pub fn respond_with_error(&self, id: Option<&RequestId>, error: &ResponseError) {
        self.send(&OutgoingError {
            jsonrpc: VERSION,
            id,
            error,
        });
    }

    fn send(&self, message: &impl Serialize) {
        match serde_json::to_string(message) {
            Ok(content) => {
                if self.sender.send(Output::Message(content)).is_err() {
                    log::debug!("a message was dropped because the client is gone");
                }
            }
            Err(error) => log::error!("failed to serialize a message: {error}"),
        }
    }

    /// Waits until the messages sent so far have been written.
    pub fn close(&self) {
        let (sender, receiver) = mpsc::channel();
        if self.sender.send(Output::Close(sender)).is_ok()
            && receiver.recv_timeout(CLOSE_TIMEOUT) == Err(RecvTimeoutError::Timeout)
        {
            log::warn!("the client does not read the last messages");
        }
    }
}

/// Calls `deliver` for all messages until the end of the input, which also comes when the editor
/// has crashed, or until `deliver` returns false.
pub fn read_messages(input: impl io::Read, mut deliver: impl FnMut(Input) -> bool) -> Result<()> {
    let mut input = BufReader::with_capacity(64 * 1024, input);
    while let Some(content) = read_content(&mut input)? {
        let message = match Message::parse(&content) {
            Ok(message) => Input::Message(message),
            Err(error) => Input::Invalid(format!("{error:#}")),
        };
        if !deliver(message) {
            break;
        }
    }
    Ok(())
}

fn read_content(input: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut length: Option<usize> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(None);
        }
        let header = line.trim_ascii();
        if header.is_empty() {
            // Without a length this is not the end of a header: go on until there is one.
            if length.is_some() {
                break;
            }
            continue;
        }
        let separator = header.iter().position(|byte| *byte == b':');
        if let Some((name, value)) =
            separator.and_then(|position| header.split_at_checked(position))
            && name.eq_ignore_ascii_case(b"content-length")
        {
            let value = value.strip_prefix(b":").unwrap_or(value).trim_ascii();
            length = Some(
                str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .filter(|length| *length <= MAXIMUM_MESSAGE_LENGTH)
                    .with_context(|| {
                        format!("invalid Content-Length {}", String::from_utf8_lossy(value))
                    })?,
            );
        }
    }
    let mut content = vec![0; length.unwrap_or_default()];
    match input.read_exact(&mut content) {
        Ok(()) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Starts a thread which writes the messages, so that nobody waits for a slow client.
pub fn spawn_writer(output: impl Write + Send + 'static) -> Result<MessageSender> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("writer".to_owned())
        .spawn(move || {
            if let Err(error) = write_messages(output, &receiver) {
                log::debug!("the client does not read any more: {error}");
            }
        })?;
    Ok(MessageSender { sender })
}

fn write_messages(output: impl Write, receiver: &Receiver<Output>) -> io::Result<()> {
    let mut output = io::BufWriter::new(output);
    while let Ok(first) = receiver.recv() {
        // Everything that is already waiting goes out in one piece.
        let mut next = Some(first);
        while let Some(message) = next {
            match message {
                Output::Message(content) => {
                    write!(output, "Content-Length: {}\r\n\r\n", content.len())?;
                    output.write_all(content.as_bytes())?;
                }
                Output::Close(_) => return output.flush(),
            }
            next = receiver.try_recv().ok();
        }
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read_all(input: &str) -> Vec<String> {
        let mut messages = Vec::new();
        read_messages(input.as_bytes(), |message| {
            messages.push(match message {
                Input::Message(Message::Request(request)) => {
                    format!(
                        "request {:?} {} {}",
                        request.id, request.method, request.params
                    )
                }
                Input::Message(Message::Notification(notification)) => {
                    format!(
                        "notification {} {}",
                        notification.method, notification.params
                    )
                }
                Input::Message(Message::Response(response)) => {
                    format!("response {:?} {:?}", response.id, response.result)
                }
                Input::Invalid(error) => format!("invalid: {error}"),
            });
            true
        })
        .unwrap();
        messages
    }

    fn with_header(content: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{content}", content.len())
    }

    #[test]
    fn reads_messages() {
        let mut input = with_header(r#"{"jsonrpc":"2.0","id":1,"method":"a","params":{"b":"ç"}}"#);
        input += "content-length:2\nContent-Type: application/vscode-jsonrpc\n\n{}";
        input += &with_header("{nonsense");
        input += &with_header(r#"{"jsonrpc":"2.0","method":"exit"}"#);
        input += &with_header(r#"{"jsonrpc":"2.0","id":"x","result":null}"#);
        input += &with_header(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"no"}}"#);
        input += "Content-Length: 100\r\n\r\n{";
        let messages = read_all(&input);
        assert_eq!(messages.len(), 6, "{messages:#?}");
        assert_eq!(messages[0], r#"request Number(1) a {"b":"ç"}"#);
        assert!(messages[1].starts_with("invalid"));
        assert!(messages[2].starts_with("invalid"));
        assert_eq!(messages[3], "notification exit null");
        assert_eq!(messages[4], "response String(\"x\") Ok(Null)");
        assert!(messages[5].contains("code: -1"));
    }

    #[test]
    fn writes_messages() {
        #[derive(Clone, Default)]
        struct Shared(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let output = Shared::default();
        let sender = spawn_writer(output.clone()).unwrap();
        let id = RequestId::Number(7);
        sender.respond(&id, Ok(json!({"a": 1})));
        sender.respond(&id, Err::<(), _>(ResponseError::new(INTERNAL_ERROR, "ç")));
        sender.notify_with("test", json!([]));
        sender.close();
        let output = String::from_utf8(output.0.lock().clone()).unwrap();
        assert_eq!(
            output,
            [
                r#"{"jsonrpc":"2.0","id":7,"result":{"a":1}}"#,
                r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32603,"message":"ç"}}"#,
                r#"{"jsonrpc":"2.0","method":"test","params":[]}"#,
            ]
            .map(with_header)
            .concat()
        );
    }
}
