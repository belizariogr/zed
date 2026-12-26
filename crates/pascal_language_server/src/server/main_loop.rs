//! Owns the state of the server and decides what happens with each message.

use std::{
    io::{Read, Write},
    mem,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use lsp_types::{
    ConfigurationItem, ConfigurationParams, Diagnostic, DidChangeConfigurationParams,
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidChangeWatchedFilesRegistrationOptions, DidChangeWorkspaceFoldersParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, ExecuteCommandParams, FileChangeType,
    FileSystemWatcher, GlobPattern, InitializeParams, MessageType, ProgressParams,
    ProgressParamsValue, ProgressToken, PublishDiagnosticsParams, Registration, RegistrationParams,
    ShowMessageParams, Unregistration, UnregistrationParams, Uri, WorkDoneProgress,
    WorkDoneProgressBegin, WorkDoneProgressCreateParams, WorkDoneProgressEnd,
    notification::{self, Notification as NotificationKind},
    request::{self, Request as RequestKind},
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};

use super::{
    STACK_SIZE,
    capabilities::{self, ClientSupport},
    connection::{
        self, Input, Message, MessageSender, Notification, Request, RequestId, Response,
        ResponseError,
    },
    logging::SLOW_REQUEST,
    parent_process,
    requests::{self, RequestContext, RequestError, SemanticTokensCache},
    worker_pool::{Priority, WorkerPool, catch_panic},
};
use crate::{
    features::{FeatureError, FeatureResult, diagnostics, path_of_uri, projects},
    project::{
        files::path_key,
        model::{FileChange, ProjectModel},
        selection::{Selection, SelectionStore, StoredChoice},
        settings::{FormattingSettings, ServerSettings, SystemEnvironment},
    },
    workspace::{RequestToken, Workspace, WorkspaceHost, with_request},
};

/// How long to wait after the last change before looking for errors.
const DIAGNOSTICS_DELAY: Duration = Duration::from_millis(250);

/// How long a client may take to tell its settings before the projects are loaded without them.
const CONFIGURATION_TIMEOUT: Duration = Duration::from_secs(3);

/// A change which has to wait longer than this for the readers shows that a feature does not look
/// for cancellation often enough.
const SLOW_CHANGE: Duration = Duration::from_millis(100);

/// How often a request starts again after changes of other documents.
const MAXIMUM_ATTEMPTS: usize = 50;

/// After this many attempts, changes have to wait for the next one, but not longer than
/// [`INSISTENCE`]. Most requests are done by then.
const PATIENCE: usize = 10;
const INSISTENCE: Duration = Duration::from_millis(50);

const SETTINGS_SECTION: &str = "pascal";

const NOT_INITIALIZED: i64 = -32002;

const WATCHED_FILES_REGISTRATION: &str = "pascal-files";
const TOOLCHAIN_REGISTRATION: &str = "pascal-toolchain";

/// Pascal sources, everything that describes projects, and form files.
const WATCHED_EXTENSIONS: [&str; 24] = [
    "pas",
    "pp",
    "p",
    "inc",
    "lpr",
    "dpr",
    "dpk",
    "lpi",
    "lpk",
    "lps",
    "dproj",
    "groupproj",
    "bdsproj",
    "bdsgroup",
    "bpg",
    "dof",
    "cfg",
    "optset",
    "props",
    "targets",
    "lfm",
    "dfm",
    "fmx",
    "xfm",
];

pub enum Event {
    Input(Input),
    /// The client has closed its end, or its process is gone.
    Disconnected,
    RequestFinished(RequestId),
    ModelLoaded(Result<Box<LoadedModel>, String>),
    DiagnosticsFinished {
        key: PathBuf,
        version: i32,
        result: FeatureResult<Vec<Diagnostic>>,
    },
    /// Whether the units of all open documents have been read.
    WarmedUp(bool),
}

pub struct LoadedModel {
    model: ProjectModel,
    selection: Selection,
}

/// Serves one client until it says `exit` or goes away.
pub fn serve(
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    environment: SystemEnvironment,
) -> Result<()> {
    let (events, received) = mpsc::channel();
    let sender = connection::spawn_writer(output)?;
    thread::Builder::new().name("reader".to_owned()).spawn({
        let events = events.clone();
        move || {
            let deliver = |message| events.send(Event::Input(message)).is_ok();
            if let Err(error) = connection::read_messages(input, deliver) {
                log::error!("failed to read from the client: {error:#}");
            }
            if events.send(Event::Disconnected).is_err() {
                log::debug!("the server had ended before the input");
            }
        }
    })?;
    let threads = thread::available_parallelism().map_or(4, usize::from);
    let pool = WorkerPool::new(threads.clamp(4, 10)).context("failed to start threads")?;
    let mut server = Server::new(sender.clone(), events, pool, environment);
    server.run(&received);
    sender.close();
    Ok(())
}

/// Where the server is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Before `initialize`.
    Created,
    Running,
    /// After `shutdown`.
    ShutDown,
    Exited,
}

struct OpenDocument {
    uri: Uri,
    version: i32,
    diagnostics: DocumentDiagnostics,
}

#[derive(Default)]
struct DocumentDiagnostics {
    is_outdated: bool,
    running: Option<RequestToken>,
    published: Option<(i32, Vec<Diagnostic>)>,
}

/// What an answer of the client is for.
enum ClientRequest {
    Configuration,
    /// Only errors are of interest.
    Other(&'static str),
}

/// A message which has to wait for the projects.
enum Waiting {
    Request(Request),
    Notification(Notification),
}

#[derive(Default)]
struct Loading {
    is_running: bool,
    /// Something has changed since the running one started.
    is_outdated: bool,
    progress: Option<ProgressToken>,
    /// Changes the running one may have missed.
    file_changes: Vec<(PathBuf, FileChange)>,
    /// The commands which are answered at the end.
    commands: Vec<RequestId>,
}

struct Server {
    sender: MessageSender,
    events: Sender<Event>,
    pool: WorkerPool,
    environment: SystemEnvironment,
    phase: Phase,
    support: ClientSupport,
    settings: ServerSettings,
    /// Set while the client is asked for the settings before the first loading.
    configuration_deadline: Option<Instant>,
    roots: Vec<PathBuf>,
    selection_store: Option<SelectionStore>,
    selection: Selection,
    /// `None` until the projects have been loaded for the first time.
    host: Option<Arc<WorkspaceHost>>,
    loading: Loading,
    waiting: Vec<Waiting>,
    /// By [`path_key`].
    documents: FxHashMap<PathBuf, OpenDocument>,
    running: FxHashMap<RequestId, RequestToken>,
    client_requests: FxHashMap<RequestId, ClientRequest>,
    next_id: i32,
    semantic_tokens: Arc<SemanticTokensCache>,
    diagnostics_deadline: Option<Instant>,
    /// Whether the answers the client keeps are outdated for a reason it does not know.
    needs_refresh: bool,
    is_warming_up: bool,
    needs_warm_up: bool,
    shown_messages: FxHashSet<String>,
    watched_toolchain_files: Vec<PathBuf>,
}

impl Server {
    fn new(
        sender: MessageSender,
        events: Sender<Event>,
        pool: WorkerPool,
        environment: SystemEnvironment,
    ) -> Self {
        Self {
            sender,
            events,
            pool,
            selection_store: SelectionStore::from_environment(&environment),
            environment,
            phase: Phase::Created,
            support: ClientSupport::default(),
            settings: ServerSettings::default(),
            configuration_deadline: None,
            roots: Vec::new(),
            selection: Selection::default(),
            host: None,
            loading: Loading::default(),
            waiting: Vec::new(),
            documents: FxHashMap::default(),
            running: FxHashMap::default(),
            client_requests: FxHashMap::default(),
            next_id: 0,
            semantic_tokens: Arc::default(),
            diagnostics_deadline: None,
            needs_refresh: false,
            is_warming_up: false,
            needs_warm_up: false,
            shown_messages: FxHashSet::default(),
            watched_toolchain_files: Vec::new(),
        }
    }

    fn run(&mut self, received: &Receiver<Event>) {
        while self.phase != Phase::Exited {
            let deadline = [self.configuration_deadline, self.diagnostics_deadline]
                .into_iter()
                .flatten()
                .min();
            let event = match deadline {
                Some(deadline) => {
                    received.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Disconnected) | Err(RecvTimeoutError::Disconnected) => {
                    log::info!("the client is gone");
                    break;
                }
                Ok(event) => self.handle_event_safely(event),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.handle_deadlines();
        }
        for token in self.running.values() {
            token.cancel();
        }
    }

    /// An error in the server must not end it: the next message may well work.
    fn handle_event_safely(&mut self, event: Event) {
        let request = match &event {
            Event::Input(Input::Message(Message::Request(request))) => Some(request.id.clone()),
            _ => None,
        };
        if let Err(message) = catch_panic(|| self.handle_event(event)) {
            log::error!("the server failed to handle a message: {message}");
            if let Some(id) = request {
                self.respond_with_error(&id, connection::INTERNAL_ERROR, message);
            }
        }
    }

    fn handle_event(&mut self, event: Event) {
        match event {
            Event::Input(Input::Message(message)) => match message {
                Message::Request(request) => self.handle_request(request),
                Message::Notification(notification) => self.handle_notification(notification),
                Message::Response(response) => self.handle_response(response),
            },
            Event::Input(Input::Invalid(message)) => {
                log::error!("{message}");
                let error = ResponseError::new(connection::PARSE_ERROR, message);
                self.sender.respond_with_error(None, &error);
            }
            Event::Disconnected => self.phase = Phase::Exited,
            Event::RequestFinished(id) => {
                self.running.remove(&id);
            }
            Event::ModelLoaded(result) => self.finish_loading(result),
            Event::DiagnosticsFinished {
                key,
                version,
                result,
            } => self.publish_diagnostics(&key, version, result),
            Event::WarmedUp(is_complete) => {
                self.is_warming_up = false;
                if !is_complete {
                    self.needs_warm_up = true;
                    self.schedule_diagnostics();
                }
            }
        }
    }

    fn handle_deadlines(&mut self) {
        let now = Instant::now();
        if self
            .configuration_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            log::warn!("the client does not tell its settings");
            self.configuration_deadline = None;
            self.start_loading();
        }
        if self
            .diagnostics_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.diagnostics_deadline = None;
            self.start_diagnostics();
            self.start_warm_up();
            if mem::take(&mut self.needs_refresh) {
                self.refresh_client();
            }
        }
    }

    fn handle_response(&mut self, response: Response) {
        match (self.client_requests.remove(&response.id), response.result) {
            (Some(ClientRequest::Configuration), result) => {
                let settings = match result {
                    Ok(value) => value.get(0).cloned().unwrap_or_default(),
                    Err(error) => {
                        log::warn!("the client does not tell its settings: {}", error.message);
                        Value::Null
                    }
                };
                self.change_settings(&settings);
                if self.configuration_deadline.take().is_some() {
                    self.start_loading();
                }
            }
            (Some(ClientRequest::Other(method)), Err(error)) => {
                log::debug!("the client answers {method} with: {}", error.message);
            }
            (Some(ClientRequest::Other(_)), Ok(_)) => {}
            (None, _) => log::warn!("got an answer to an unknown request"),
        }
    }

    fn respond_with_error(&self, id: &RequestId, code: i64, message: impl Into<String>) {
        let error = ResponseError::new(code, message);
        self.sender.respond_with_error(Some(id), &error);
    }

    fn send_request<R: RequestKind>(&mut self, params: R::Params, purpose: ClientRequest) {
        self.next_id += 1;
        let id = RequestId::Number(self.next_id);
        self.sender.request(&id, R::METHOD, params);
        self.client_requests.insert(id, purpose);
    }

    fn show_message(&mut self, message: String) {
        log::warn!("{message}");
        if self.shown_messages.insert(message.clone()) {
            self.sender
                .notify::<notification::ShowMessage>(ShowMessageParams {
                    typ: MessageType::WARNING,
                    message,
                });
        }
    }
}

/// Requests.
impl Server {
    fn handle_request(&mut self, request: Request) {
        match (self.phase, request.method.as_str()) {
            (Phase::Created, request::Initialize::METHOD) => self.initialize(request),
            (Phase::Created, _) => {
                self.respond_with_error(&request.id, NOT_INITIALIZED, "not initialized");
            }
            (Phase::ShutDown | Phase::Exited, _) => {
                let message = "the server is shut down";
                self.respond_with_error(&request.id, connection::INVALID_REQUEST, message);
            }
            (Phase::Running, request::Initialize::METHOD) => {
                let message = "the server is initialized already";
                self.respond_with_error(&request.id, connection::INVALID_REQUEST, message);
            }
            (Phase::Running, request::Shutdown::METHOD) => {
                self.phase = Phase::ShutDown;
                for waiting in mem::take(&mut self.waiting) {
                    if let Waiting::Request(request) = waiting {
                        self.respond_with_error(
                            &request.id,
                            connection::REQUEST_CANCELLED,
                            "the server is shut down",
                        );
                    }
                }
                self.sender.respond(&request.id, Ok(()));
            }
            (Phase::Running, _) => self.dispatch(request),
        }
    }

    fn dispatch(&mut self, request: Request) {
        let Some(priority) = requests::priority(&request.method) else {
            let message = format!("unknown method {}", request.method);
            self.respond_with_error(&request.id, connection::METHOD_NOT_FOUND, message);
            return;
        };
        if request.method == request::ExecuteCommand::METHOD
            && request.params.get("command").and_then(Value::as_str) == Some(capabilities::RELOAD)
        {
            self.loading.commands.push(request.id);
            self.start_loading();
            return;
        }
        let Some(host) = self.host.clone() else {
            self.waiting.push(Waiting::Request(request));
            return;
        };
        if request.method == request::ExecuteCommand::METHOD
            && request.params.get("command").and_then(Value::as_str)
                == Some(capabilities::SELECT_PROJECT)
        {
            let result = self.select_project(&host, request.params);
            self.sender.respond(&request.id, result);
            return;
        }
        let document = requests::document_of_request(&request.params).and_then(|path| {
            let version = self.documents.get(&path_key(&path))?.version;
            Some((path, version))
        });
        let token = RequestToken::default();
        self.running.insert(request.id.clone(), token.clone());
        let task = RequestTask {
            request,
            token,
            document,
            host,
            support: self.support,
            semantic_tokens: self.semantic_tokens.clone(),
        };
        let sender = self.sender.clone();
        let events = self.events.clone();
        let dispatched = Instant::now();
        self.pool.spawn(priority, move || {
            let started = Instant::now();
            let result = task.run();
            let duration = started.elapsed();
            let id = task.request.id;
            if duration > SLOW_REQUEST {
                log::info!("{} took {duration:.1?}", task.request.method);
            } else {
                log::debug!(
                    "{} took {duration:.1?} after waiting {:.1?}",
                    task.request.method,
                    started.duration_since(dispatched)
                );
            }
            sender.respond(&id, result);
            if events.send(Event::RequestFinished(id)).is_err() {
                log::debug!("the server had ended before a request");
            }
        });
    }

    fn cancel_request(&mut self, id: &RequestId) {
        if let Some(token) = self.running.get(id) {
            token.cancel();
            return;
        }
        let position = self
            .waiting
            .iter()
            .position(|waiting| matches!(waiting, Waiting::Request(request) if request.id == *id));
        if let Some(position) = position {
            self.waiting.remove(position);
            self.respond_with_error(id, connection::REQUEST_CANCELLED, "cancelled");
        }
    }
}

/// A request on its way to a worker thread.
struct RequestTask {
    request: Request,
    token: RequestToken,
    /// The version the client had when it asked.
    document: Option<(PathBuf, i32)>,
    host: Arc<WorkspaceHost>,
    support: ClientSupport,
    semantic_tokens: Arc<SemanticTokensCache>,
}

impl RequestTask {
    fn run(&self) -> Result<Box<RawValue>, ResponseError> {
        let method = &self.request.method;
        for attempt in 1..=MAXIMUM_ATTEMPTS {
            if self.token.is_cancelled() {
                break;
            }
            let workspace = self.host.read();
            if attempt % PATIENCE == 0 {
                self.token.insist_for(INSISTENCE);
            }
            if self.document.as_ref().is_some_and(|(path, version)| {
                workspace
                    .document(path)
                    .is_none_or(|document| document.version != *version)
            }) {
                return Err(content_modified());
            }
            let context = RequestContext {
                workspace: &workspace,
                support: self.support,
                semantic_tokens: &self.semantic_tokens,
            };
            let result = catch_panic(|| {
                with_request(&self.token, || {
                    requests::handle(&context, method, self.request.params.clone())
                })
            });
            match result {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(RequestError::Response(error))) => {
                    log::warn!("{method} failed: {}", error.message);
                    return Err(error);
                }
                Ok(Err(RequestError::Cancelled)) => {}
                Err(message) => {
                    log::error!("{method} failed: {message}");
                    return Err(ResponseError::new(
                        connection::INTERNAL_ERROR,
                        format!("internal error in {method}: {message}"),
                    ));
                }
            }
            drop(workspace);
            // The change that has cancelled this attempt may not have taken the lock yet.
            thread::yield_now();
        }
        Err(if self.token.is_cancelled() {
            ResponseError::new(connection::REQUEST_CANCELLED, "cancelled")
        } else {
            content_modified()
        })
    }
}

fn content_modified() -> ResponseError {
    ResponseError::new(connection::CONTENT_MODIFIED, "the document has changed")
}

/// Startup, settings and projects.
impl Server {
    fn initialize(&mut self, request: Request) {
        let params = match InitializeParams::deserialize(request.params) {
            Ok(params) => params,
            Err(error) => {
                let message = format!("invalid parameters: {error}");
                self.respond_with_error(&request.id, connection::INVALID_PARAMS, message);
                return;
            }
        };
        match capabilities::initialize_result() {
            Ok(result) => self.sender.respond(&request.id, Ok(result)),
            Err(error) => {
                let message = error.to_string();
                self.respond_with_error(&request.id, connection::INTERNAL_ERROR, message);
                return;
            }
        }
        self.phase = Phase::Running;
        self.support = ClientSupport::new(&params.capabilities);
        if let Some(process_id) = params.process_id {
            let events = self.events.clone();
            parent_process::watch(process_id, move || {
                if events.send(Event::Disconnected).is_err() {
                    log::debug!("the server had ended before the editor");
                }
            });
        }
        #[allow(deprecated, reason = "older clients know nothing else")]
        let root = params.root_uri.as_ref().and_then(path_of_uri);
        self.roots = match params.workspace_folders {
            Some(folders) if !folders.is_empty() => folders
                .iter()
                .filter_map(|folder| path_of_uri(&folder.uri))
                .collect(),
            _ => root.into_iter().collect(),
        };
        let client = params
            .client_info
            .map_or_else(|| "a client".to_owned(), |client| client.name);
        log::info!("serving {client} in {:?}", self.roots);
        match params.initialization_options {
            Some(options) if !options.is_null() => self.read_settings(&options),
            _ => {
                // The settings decide where to look, so loading waits for them.
                if self.support.configuration {
                    self.configuration_deadline = Some(Instant::now() + CONFIGURATION_TIMEOUT);
                }
            }
        }
    }

    fn initialized(&mut self) {
        if self.support.registers_watchers {
            let watchers = WATCHED_EXTENSIONS
                .iter()
                .flat_map(|extension| {
                    // The globs of editors are case-sensitive.
                    let mut capitalized = (*extension).to_owned();
                    if let Some(first) = capitalized.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    [
                        (*extension).to_owned(),
                        extension.to_ascii_uppercase(),
                        capitalized,
                    ]
                })
                .collect::<Vec<String>>();
            let glob = format!("**/*.{{{}}}", watchers.join(","));
            self.register_watchers(WATCHED_FILES_REGISTRATION, vec![glob]);
        }
        if self.configuration_deadline.is_some() {
            self.request_configuration();
        } else {
            self.start_loading();
        }
    }

    fn register_watchers(&mut self, id: &str, globs: Vec<String>) {
        let options = DidChangeWatchedFilesRegistrationOptions {
            watchers: globs
                .into_iter()
                .map(|glob| FileSystemWatcher {
                    glob_pattern: GlobPattern::String(glob),
                    kind: None,
                })
                .collect(),
        };
        let register_options = match serde_json::to_value(options) {
            Ok(options) => options,
            Err(error) => {
                log::error!("failed to register watchers: {error}");
                return;
            }
        };
        self.send_request::<request::RegisterCapability>(
            RegistrationParams {
                registrations: vec![Registration {
                    id: id.to_owned(),
                    method: notification::DidChangeWatchedFiles::METHOD.to_owned(),
                    register_options: Some(register_options),
                }],
            },
            ClientRequest::Other(request::RegisterCapability::METHOD),
        );
    }

    /// The files of the toolchain lie outside of the workspace.
    fn watch_toolchain(&mut self, model: &ProjectModel) {
        if !self.support.registers_watchers {
            return;
        }
        let toolchain = model.toolchain();
        let configuration = toolchain.config_directory.iter().flat_map(|directory| {
            ["environmentoptions.xml", "packagefiles.xml"].map(|name| directory.join(name))
        });
        let files: Vec<PathBuf> = configuration
            .chain(toolchain.fpc_config_file.clone())
            .collect();
        if files == self.watched_toolchain_files {
            return;
        }
        if !self.watched_toolchain_files.is_empty() {
            self.send_request::<request::UnregisterCapability>(
                UnregistrationParams {
                    unregisterations: vec![Unregistration {
                        id: TOOLCHAIN_REGISTRATION.to_owned(),
                        method: notification::DidChangeWatchedFiles::METHOD.to_owned(),
                    }],
                },
                ClientRequest::Other(request::UnregisterCapability::METHOD),
            );
        }
        if !files.is_empty() {
            let globs = files
                .iter()
                .map(|file| file.to_string_lossy().replace('\\', "/"))
                .collect();
            self.register_watchers(TOOLCHAIN_REGISTRATION, globs);
        }
        self.watched_toolchain_files = files;
    }

    fn request_configuration(&mut self) {
        self.send_request::<request::WorkspaceConfiguration>(
            ConfigurationParams {
                items: vec![ConfigurationItem {
                    scope_uri: None,
                    section: Some(SETTINGS_SECTION.to_owned()),
                }],
            },
            ClientRequest::Configuration,
        );
    }

    /// The settings alone or below the key `pascal`.
    fn read_settings(&mut self, settings: &Value) {
        let settings = settings.get(SETTINGS_SECTION).unwrap_or(settings);
        let (settings, problems) = ServerSettings::from_json(settings);
        self.settings = settings;
        for problem in problems {
            self.show_message(problem);
        }
    }

    fn change_settings(&mut self, settings: &Value) {
        let old = self.settings.clone();
        self.read_settings(settings);
        // The client sends all settings whenever any of them changes.
        if old == self.settings {
            return;
        }
        let Some(host) = &self.host else {
            // Before the first loading there is nothing to repeat.
            self.loading.is_outdated |= self.loading.is_running;
            return;
        };
        if concerns_projects(&old, &self.settings) {
            log::info!("loading the projects again because of new settings");
            self.start_loading();
        } else {
            let settings = self.settings.clone();
            host.update(|workspace| {
                workspace.update_model(|model| {
                    model.settings = settings;
                    false
                })
            });
            self.invalidate_diagnostics();
        }
    }

    fn start_loading(&mut self) {
        if self.phase != Phase::Running {
            return;
        }
        if self.loading.is_running {
            self.loading.is_outdated = true;
            return;
        }
        self.loading.is_running = true;
        self.loading.is_outdated = false;
        self.loading.file_changes.clear();
        self.loading.progress = self.begin_progress("Pascal", "Loading projects");
        if let Some((store, root)) = self.selection_store.as_ref().zip(self.roots.first()) {
            self.selection = store.load(root);
        }
        let settings = self.settings.clone();
        let roots = self.roots.clone();
        let environment = self.environment.clone();
        let selection = self.selection.clone();
        let events = self.events.clone();
        let result = thread::Builder::new()
            .name("loader".to_owned())
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let start = Instant::now();
                let result = catch_panic(|| {
                    let mut model = ProjectModel::load(settings, roots, environment);
                    selection.apply(&mut model);
                    Box::new(LoadedModel { model, selection })
                });
                log::info!("loading the projects took {:.1?}", start.elapsed());
                if events.send(Event::ModelLoaded(result)).is_err() {
                    log::debug!("the server had ended before the projects were loaded");
                }
            });
        if let Err(error) = result {
            self.finish_loading(Err(error.to_string()));
        }
    }

    fn finish_loading(&mut self, result: Result<Box<LoadedModel>, String>) {
        self.loading.is_running = false;
        self.end_progress();
        let loaded = match result {
            Ok(loaded) => *loaded,
            Err(message) => {
                self.show_message(format!("Failed to load the Pascal projects: {message}"));
                // Without a model nothing would ever be answered.
                if self.host.is_some() {
                    for id in mem::take(&mut self.loading.commands) {
                        self.respond_with_error(&id, connection::REQUEST_FAILED, &*message);
                    }
                    return;
                }
                LoadedModel {
                    model: ProjectModel::load(
                        ServerSettings::default(),
                        Vec::new(),
                        SystemEnvironment::isolated(std::path::Path::new("")),
                    ),
                    selection: Selection::default(),
                }
            }
        };
        let is_outdated = mem::take(&mut self.loading.is_outdated);
        if is_outdated && self.host.is_some() {
            self.start_loading();
            return;
        }
        let LoadedModel {
            mut model,
            selection,
        } = loaded;
        let file_changes = mem::take(&mut self.loading.file_changes);
        if !file_changes.is_empty() {
            model.files_changed(&file_changes);
        }
        if selection != self.selection {
            self.selection.apply(&mut model);
        }
        self.watch_toolchain(&model);
        match &self.host {
            Some(host) => {
                host.update(|workspace| workspace.replace_model(model));
                self.needs_refresh = true;
            }
            None => {
                self.host = Some(Arc::new(WorkspaceHost::new(Workspace::new(model))));
            }
        }
        if is_outdated {
            self.start_loading();
        }
        for waiting in mem::take(&mut self.waiting) {
            match waiting {
                Waiting::Request(request) => self.dispatch(request),
                Waiting::Notification(notification) => self.handle_notification(notification),
            }
        }
        self.show_problems();
        if !is_outdated {
            self.answer_reload_commands();
        }
        self.needs_warm_up = true;
        self.invalidate_diagnostics();
    }

    fn answer_reload_commands(&mut self) {
        let commands = mem::take(&mut self.loading.commands);
        if commands.is_empty() {
            return;
        }
        let Some(host) = &self.host else {
            return;
        };
        let report = projects::projects_report(&host.read(), None);
        for id in commands {
            self.sender.respond(&id, Ok(&report));
        }
    }

    fn show_problems(&mut self) {
        let Some(host) = &self.host else {
            return;
        };
        let problems = projects::problems_of_installation(&host.read());
        for problem in problems {
            self.show_message(problem.message);
        }
    }

    fn select_project(
        &mut self,
        host: &WorkspaceHost,
        params: Value,
    ) -> Result<projects::ProjectsReport, ResponseError> {
        let invalid = |error: serde_json::Error| {
            ResponseError::new(
                connection::INVALID_PARAMS,
                format!("invalid parameters: {error}"),
            )
        };
        let params = ExecuteCommandParams::deserialize(params).map_err(invalid)?;
        let argument = params.arguments.into_iter().next().unwrap_or_default();
        let argument = SelectProject::deserialize(argument).map_err(invalid)?;
        let path = argument.uri.as_ref().and_then(path_of_uri);

        let mut selection = self.selection.clone();
        selection.project_file = argument.project_file.clone();
        let choice = StoredChoice {
            build_mode: argument.build_mode,
            target: argument.target,
        };
        let chosen_project = argument.project_file.clone().or_else(|| {
            let is_chosen = choice != StoredChoice::default();
            let path = path.as_ref().filter(|_| is_chosen)?;
            let association = host.read().model().associate(path);
            association.project.map(|project| project.file.clone())
        });
        if let Some(project_file) = &chosen_project {
            selection.choose(project_file, choice);
        }

        let previous = self.selection.clone();
        host.update(|workspace| workspace.update_model(|model| selection.apply(model)));
        if let Some(project_file) = &argument.project_file {
            let problem = {
                let workspace = host.read();
                let model = workspace.model();
                match model.selected_project() {
                    Some(project) if project.file == *project_file => None,
                    _ if model.settings.project_file.is_some() => {
                        Some("The setting `project_file` decides which project is used.".to_owned())
                    }
                    _ => Some(
                        model
                            .summaries()
                            .into_iter()
                            .find(|summary| summary.file == *project_file)
                            .and_then(|summary| summary.problems.into_iter().next())
                            .unwrap_or_else(|| {
                                format!("Failed to load the project {}", project_file.display())
                            }),
                    ),
                }
            };
            if let Some(problem) = problem {
                host.update(|workspace| workspace.update_model(|model| previous.apply(model)));
                return Err(ResponseError::new(connection::REQUEST_FAILED, problem));
            }
        }
        self.selection = selection;
        if let Some((store, root)) = self.selection_store.as_ref().zip(self.roots.first())
            && let Err(error) = store.save(root, &self.selection)
        {
            self.show_message(format!("The project is only selected for now: {error:#}"));
        }
        self.needs_refresh = true;
        self.needs_warm_up = true;
        self.invalidate_diagnostics();
        Ok(projects::projects_report(&host.read(), path.as_deref()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectProject {
    uri: Option<Uri>,
    project_file: Option<PathBuf>,
    build_mode: Option<String>,
    target: Option<String>,
}

/// Whether projects have to be loaded again, which is not the case for settings of single features.
fn concerns_projects(old: &ServerSettings, new: &ServerSettings) -> bool {
    let relevant = |settings: &ServerSettings| ServerSettings {
        max_diagnostics: 0,
        formatting: FormattingSettings::default(),
        ..settings.clone()
    };
    relevant(old) != relevant(new)
}

/// Changes of documents and files.
impl Server {
    fn handle_notification(&mut self, notification: Notification) {
        if self.phase != Phase::Running {
            if notification.method == notification::Exit::METHOD {
                self.phase = Phase::Exited;
            }
            return;
        }
        match notification.method.as_str() {
            notification::Exit::METHOD => self.phase = Phase::Exited,
            notification::Initialized::METHOD => self.initialized(),
            notification::Cancel::METHOD => {
                if let Some(params) = parse::<lsp_types::CancelParams>(&notification) {
                    self.cancel_request(&params.id);
                }
            }
            notification::DidChangeConfiguration::METHOD => {
                let Some(params) = parse::<DidChangeConfigurationParams>(&notification) else {
                    return;
                };
                let has_settings = params
                    .settings
                    .as_object()
                    .is_some_and(|settings| !settings.is_empty());
                if has_settings {
                    self.change_settings(&params.settings);
                } else if self.support.configuration {
                    self.request_configuration();
                }
            }
            notification::DidChangeWorkspaceFolders::METHOD => {
                if let Some(params) = parse::<DidChangeWorkspaceFoldersParams>(&notification) {
                    self.change_workspace_folders(&params);
                }
            }
            notification::DidOpenTextDocument::METHOD
            | notification::DidChangeTextDocument::METHOD
            | notification::DidCloseTextDocument::METHOD
                if self.host.is_none() =>
            {
                self.waiting.push(Waiting::Notification(notification));
            }
            notification::DidOpenTextDocument::METHOD => {
                if let Some(params) = parse::<DidOpenTextDocumentParams>(&notification) {
                    self.open_document(params);
                }
            }
            notification::DidChangeTextDocument::METHOD => {
                if let Some(params) = parse::<DidChangeTextDocumentParams>(&notification) {
                    self.change_document(&params);
                }
            }
            notification::DidCloseTextDocument::METHOD => {
                if let Some(params) = parse::<DidCloseTextDocumentParams>(&notification) {
                    self.close_document(&params.text_document.uri);
                }
            }
            notification::DidSaveTextDocument::METHOD => {
                // Other documents may use what has changed, and the client asks only for the one
                // that is edited.
                self.needs_refresh = true;
                self.schedule_diagnostics();
            }
            notification::DidChangeWatchedFiles::METHOD => {
                if let Some(params) = parse::<DidChangeWatchedFilesParams>(&notification) {
                    self.change_files(params);
                }
            }
            method if method.starts_with("$/") => {}
            method => log::debug!("unknown notification {method}"),
        }
    }

    fn change_workspace_folders(&mut self, params: &DidChangeWorkspaceFoldersParams) {
        let removed: Vec<PathBuf> = params
            .event
            .removed
            .iter()
            .filter_map(|folder| path_of_uri(&folder.uri))
            .collect();
        let old = self.roots.clone();
        self.roots.retain(|root| !removed.contains(root));
        for folder in &params.event.added {
            if let Some(path) = path_of_uri(&folder.uri)
                && !self.roots.contains(&path)
            {
                self.roots.push(path);
            }
        }
        if old != self.roots && self.configuration_deadline.is_none() {
            self.start_loading();
        }
    }

    fn update_workspace(&self, change: impl FnOnce(&mut Workspace)) {
        let Some(host) = &self.host else {
            return;
        };
        let start = Instant::now();
        let mut waited = Duration::ZERO;
        host.update(|workspace| {
            waited = start.elapsed();
            change(workspace);
        });
        if waited > SLOW_CHANGE {
            log::warn!("a change had to wait {waited:.1?} for running requests");
        }
    }

    fn open_document(&mut self, params: DidOpenTextDocumentParams) {
        let document = params.text_document;
        let Some(path) = path_of_uri(&document.uri) else {
            return;
        };
        self.update_workspace(|workspace| {
            workspace.open_document(&path, document.version, document.text);
        });
        self.documents.insert(
            path_key(&path),
            OpenDocument {
                uri: document.uri,
                version: document.version,
                diagnostics: DocumentDiagnostics::default(),
            },
        );
        self.needs_warm_up = true;
        self.invalidate_diagnostics();
    }

    fn change_document(&mut self, params: &DidChangeTextDocumentParams) {
        let Some(path) = path_of_uri(&params.text_document.uri) else {
            return;
        };
        let version = params.text_document.version;
        let Some(document) = self.documents.get_mut(&path_key(&path)) else {
            log::warn!("{} is changed without being open", path.display());
            return;
        };
        document.version = version;
        self.update_workspace(|workspace| {
            workspace.change_document(&path, version, &params.content_changes);
        });
        self.invalidate_diagnostics();
    }

    fn close_document(&mut self, uri: &Uri) {
        let Some(path) = path_of_uri(uri) else {
            return;
        };
        self.semantic_tokens.remove(uri);
        let Some(document) = self.documents.remove(&path_key(&path)) else {
            return;
        };
        if let Some(token) = &document.diagnostics.running {
            token.cancel();
        }
        self.update_workspace(|workspace| workspace.close_document(&path));
        if let Some((_, published)) = document.diagnostics.published
            && !published.is_empty()
        {
            self.sender
                .notify::<notification::PublishDiagnostics>(PublishDiagnosticsParams {
                    uri: document.uri,
                    diagnostics: Vec::new(),
                    version: None,
                });
        }
        self.invalidate_diagnostics();
    }

    fn change_files(&mut self, params: DidChangeWatchedFilesParams) {
        let changes: Vec<(PathBuf, FileChange)> = params
            .changes
            .iter()
            .filter_map(|event| {
                let change = match event.typ {
                    FileChangeType::CREATED => FileChange::Created,
                    FileChangeType::DELETED => FileChange::Deleted,
                    _ => FileChange::Changed,
                };
                Some((path_of_uri(&event.uri)?, change))
            })
            .collect();
        if changes.is_empty() {
            return;
        }
        if self.loading.is_running {
            self.loading.file_changes.extend(changes.iter().cloned());
        }
        let Some(host) = self.host.clone() else {
            return;
        };
        let result = host.update(|workspace| workspace.files_changed(&changes));
        if result.requires_reload {
            log::info!("loading the projects again because the toolchain has changed");
            self.start_loading();
        }
        let concerns_others = changes
            .iter()
            .any(|(path, _)| !self.documents.contains_key(&path_key(path)));
        if result.contexts_changed || concerns_others {
            self.needs_refresh = true;
            self.needs_warm_up = true;
        }
        self.invalidate_diagnostics();
    }
}

/// Work in the background.
impl Server {
    fn schedule_diagnostics(&mut self) {
        self.diagnostics_deadline = Some(Instant::now() + DIAGNOSTICS_DELAY);
    }

    /// A change of one document can cause errors in the others.
    fn invalidate_diagnostics(&mut self) {
        for document in self.documents.values_mut() {
            document.diagnostics.is_outdated = true;
        }
        self.schedule_diagnostics();
    }

    fn start_diagnostics(&mut self) {
        let Some(host) = &self.host else {
            return;
        };
        for (key, document) in &mut self.documents {
            // The running one ends early when it is outdated, and then schedules the next.
            if !document.diagnostics.is_outdated || document.diagnostics.running.is_some() {
                continue;
            }
            let token = RequestToken::default();
            document.diagnostics.is_outdated = false;
            document.diagnostics.running = Some(token.clone());
            let host = host.clone();
            let events = self.events.clone();
            let key = key.clone();
            let path = path_of_uri(&document.uri).unwrap_or_else(|| key.clone());
            let version = document.version;
            self.pool.spawn(Priority::Background, move || {
                let result = catch_panic(|| {
                    let workspace = host.read();
                    with_request(&token, || diagnostics::diagnostics(&workspace, &path))
                });
                let result = result.unwrap_or_else(|message| {
                    log::error!("the diagnostics of {} failed: {message}", key.display());
                    Err(FeatureError::Failed(message))
                });
                let event = Event::DiagnosticsFinished {
                    key,
                    version,
                    result,
                };
                if events.send(event).is_err() {
                    log::debug!("the server had ended before the diagnostics");
                }
            });
        }
    }

    fn publish_diagnostics(
        &mut self,
        key: &std::path::Path,
        version: i32,
        result: FeatureResult<Vec<Diagnostic>>,
    ) {
        let Some(document) = self.documents.get_mut(key) else {
            return;
        };
        document.diagnostics.running = None;
        let diagnostics = match result {
            Ok(diagnostics) if document.version == version => diagnostics,
            Ok(_) | Err(FeatureError::Cancelled) => {
                document.diagnostics.is_outdated = true;
                if self.diagnostics_deadline.is_none() {
                    self.schedule_diagnostics();
                }
                return;
            }
            // The next change may lead to a better result.
            Err(FeatureError::Failed(_)) => return,
        };
        if document.diagnostics.is_outdated && self.diagnostics_deadline.is_none() {
            self.schedule_diagnostics();
        }
        let Some(document) = self.documents.get_mut(key) else {
            return;
        };
        let is_known = match &document.diagnostics.published {
            Some((published_version, published)) => {
                *published == diagnostics
                    && (*published_version == version || diagnostics.is_empty())
            }
            None => diagnostics.is_empty(),
        };
        if is_known {
            return;
        }
        document.diagnostics.published = Some((version, diagnostics.clone()));
        self.sender
            .notify::<notification::PublishDiagnostics>(PublishDiagnosticsParams {
                uri: document.uri.clone(),
                diagnostics,
                version: Some(version),
            });
    }

    /// Reads all units the open documents use, so that the first request does not have to.
    fn start_warm_up(&mut self) {
        let Some(host) = self.host.clone() else {
            return;
        };
        if self.is_warming_up || self.documents.is_empty() || !mem::take(&mut self.needs_warm_up) {
            return;
        }
        self.is_warming_up = true;
        let paths: Vec<PathBuf> = self
            .documents
            .values()
            .filter_map(|document| path_of_uri(&document.uri))
            .collect();
        let events = self.events.clone();
        self.pool.spawn(Priority::Background, move || {
            let start = Instant::now();
            let result = catch_panic(|| {
                let workspace = host.read();
                let mut units = Vec::new();
                for path in &paths {
                    if let Some((unit, _)) = workspace.unit_for_file(path).first() {
                        workspace.closure(*unit)?;
                        units.push(*unit);
                    }
                }
                for unit in units {
                    workspace.index_visible_symbols(unit)?;
                }
                Ok::<(), crate::workspace::Cancelled>(())
            });
            // After a panic, trying again would only repeat it.
            let is_complete = !matches!(result, Ok(Err(_)));
            log::debug!("warming up took {:.1?}", start.elapsed());
            if events.send(Event::WarmedUp(is_complete)).is_err() {
                log::debug!("the server had ended before it was warm");
            }
        });
    }

    fn refresh_client(&mut self) {
        if self.support.semantic_tokens_refresh {
            self.send_request::<request::SemanticTokensRefresh>(
                (),
                ClientRequest::Other(request::SemanticTokensRefresh::METHOD),
            );
        }
        if self.support.inlay_hint_refresh {
            self.send_request::<request::InlayHintRefreshRequest>(
                (),
                ClientRequest::Other(request::InlayHintRefreshRequest::METHOD),
            );
        }
        if self.support.code_lens_refresh {
            self.send_request::<request::CodeLensRefresh>(
                (),
                ClientRequest::Other(request::CodeLensRefresh::METHOD),
            );
        }
    }

    fn begin_progress(&mut self, title: &str, message: &str) -> Option<ProgressToken> {
        if !self.support.work_done_progress {
            return None;
        }
        let token = ProgressToken::String(format!("pascal/loading/{}", self.next_id));
        self.send_request::<request::WorkDoneProgressCreate>(
            WorkDoneProgressCreateParams {
                token: token.clone(),
            },
            ClientRequest::Other(request::WorkDoneProgressCreate::METHOD),
        );
        self.notify_progress(
            &token,
            WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: title.to_owned(),
                cancellable: Some(false),
                message: Some(message.to_owned()),
                percentage: None,
            }),
        );
        Some(token)
    }

    fn end_progress(&mut self) {
        if let Some(token) = self.loading.progress.take() {
            self.notify_progress(
                &token,
                WorkDoneProgress::End(WorkDoneProgressEnd::default()),
            );
        }
    }

    fn notify_progress(&self, token: &ProgressToken, progress: WorkDoneProgress) {
        self.sender
            .notify::<notification::Progress>(ProgressParams {
                token: token.clone(),
                value: ProgressParamsValue::WorkDone(progress),
            });
    }
}

fn parse<T: DeserializeOwned>(notification: &Notification) -> Option<T> {
    T::deserialize(&notification.params)
        .map_err(|error| log::error!("invalid parameters of {}: {error}", notification.method))
        .ok()
}
