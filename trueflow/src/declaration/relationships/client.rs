use std::collections::{HashMap, VecDeque};
use std::env;
use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::task::{Context, Poll};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use async_lsp::concurrency::ConcurrencyLayer;
use async_lsp::lsp_types::notification::{
    DidCloseTextDocument, DidOpenTextDocument, LogMessage, PublishDiagnostics, ShowMessage,
};
use async_lsp::lsp_types::request::{
    ApplyWorkspaceEdit, CallHierarchyIncomingCalls, CallHierarchyOutgoingCalls,
    CallHierarchyPrepare, GotoDeclaration, GotoDefinition, GotoTypeDefinition, References,
    WorkspaceConfiguration, WorkspaceFoldersRequest,
};
use async_lsp::lsp_types::{
    ApplyWorkspaceEditResponse, CallHierarchyIncomingCall, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyPrepareParams, CallHierarchyServerCapability,
    ClientCapabilities, ClientInfo, DeclarationCapability, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DynamicRegistrationClientCapabilities, GeneralClientCapabilities,
    GotoCapability, GotoDefinitionParams, GotoDefinitionResponse, InitializeParams,
    InitializedParams, Location, OneOf, PartialResultParams, Position, PositionEncodingKind,
    PublishDiagnosticsParams, ReferenceClientCapabilities, TextDocumentClientCapabilities,
    TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, TypeDefinitionProviderCapability, Url,
    WorkDoneProgressParams, WorkspaceClientCapabilities, WorkspaceFolder,
};
use async_lsp::router::Router;
use async_lsp::{Error, ErrorCode, MainLoop, ResponseError, ServerSocket};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::process::{Child, Command};
use tokio::runtime::Builder;
use tokio::sync::mpsc;
use tokio::task::JoinHandle as TokioJoinHandle;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;
use tower::ServiceBuilder;

use crate::analysis::Language;

use super::{
    DocumentHash, LaunchError, LspServerLauncher, LspServerProfile, PositionEncoding,
    RelationshipBackend, RelationshipCapability, RelationshipMethod, RelationshipRequest,
    RelationshipRequestKey, WorkspaceTrust, incoming_calls_params, outgoing_calls_params,
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_secs(7);
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_DOCUMENTS: usize = 32;
const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PREPARED_ITEMS: usize = 64;
const MAX_HIERARCHY_ITEMS: usize = 50_000;
const MAX_DIAGNOSTIC_DOCUMENTS: usize = 64;
const MAX_MESSAGES: usize = 128;
const MAX_MESSAGE_TEXT_BYTES: usize = 4 * 1024;
const COMMAND_QUEUE_DEPTH: usize = 8;
const INCOMING_REQUEST_LIMIT: NonZeroUsize = match NonZeroUsize::new(4) {
    Some(limit) => limit,
    None => NonZeroUsize::MIN,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDocumentSync {
    pub open_close: bool,
    pub change: TextDocumentSyncKind,
}

impl TextDocumentSync {
    fn negotiate(capability: Option<TextDocumentSyncCapability>) -> Self {
        match capability {
            Some(TextDocumentSyncCapability::Kind(change)) => Self {
                open_close: change != TextDocumentSyncKind::NONE,
                change,
            },
            Some(TextDocumentSyncCapability::Options(options)) => Self {
                open_close: options.open_close.unwrap_or(false),
                change: options.change.unwrap_or(TextDocumentSyncKind::NONE),
            },
            None => Self {
                open_close: false,
                change: TextDocumentSyncKind::NONE,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSnapshot {
    pub uri: Url,
    pub version: i32,
    pub language: Language,
    pub text: String,
}

impl DocumentSnapshot {
    pub fn new(uri: Url, version: i32, language: Language, text: impl Into<String>) -> Self {
        Self {
            uri,
            version,
            language,
            text: text.into(),
        }
    }

    pub fn hash(&self) -> DocumentHash {
        DocumentHash::from_bytes(self.text.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallHierarchyBundle {
    pub key: RelationshipRequestKey,
    pub prepared: Vec<CallHierarchyItem>,
    pub incoming: Vec<CallHierarchyIncomingCall>,
    pub outgoing: Vec<CallHierarchyOutgoingCall>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderCallHierarchyState {
    Ready(CallHierarchyBundle),
    Partial {
        bundle: CallHierarchyBundle,
        diagnostics: Vec<String>,
    },
    Unsupported {
        key: RelationshipRequestKey,
        capability: RelationshipCapability,
    },
    Stale {
        expected: RelationshipRequestKey,
        received: RelationshipRequestKey,
    },
    Failed {
        key: RelationshipRequestKey,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    Untrusted,
    ProfileLanguageMismatch,
    ExecutableNotFound(String),
    InvalidWorkspace(String),
    InvalidDocument(String),
    DocumentSynchronizationUnsupported,
    SessionReplacementRequired,
    ResourceLimit(String),
    SessionClosed,
    Timeout,
    Protocol(String),
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Untrusted => formatter.write_str("workspace is not trusted for this invocation"),
            Self::ProfileLanguageMismatch => {
                formatter.write_str("the fixed LSP profile does not support this language")
            }
            Self::ExecutableNotFound(executable) => {
                write!(
                    formatter,
                    "trusted LSP executable {executable:?} was not found"
                )
            }
            Self::InvalidWorkspace(message) | Self::InvalidDocument(message) => {
                formatter.write_str(message)
            }
            Self::DocumentSynchronizationUnsupported => formatter
                .write_str("the server does not support exact document open/close synchronization"),
            Self::SessionReplacementRequired => formatter
                .write_str("the immutable document changed; start a replacement snapshot session"),
            Self::ResourceLimit(message) => formatter.write_str(message),
            Self::SessionClosed => formatter.write_str("the LSP session is closed"),
            Self::Timeout => formatter.write_str("the LSP operation timed out"),
            Self::Protocol(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ProviderError {}

pub struct AsyncLspLauncher {
    trust: WorkspaceTrust,
    provider: Option<RelationshipProvider>,
}

impl AsyncLspLauncher {
    pub const fn new(trust: WorkspaceTrust) -> Self {
        Self {
            trust,
            provider: None,
        }
    }

    pub fn provider(&self) -> Option<&RelationshipProvider> {
        self.provider.as_ref()
    }

    pub fn provider_mut(&mut self) -> Option<&mut RelationshipProvider> {
        self.provider.as_mut()
    }

    pub fn take_provider(&mut self) -> Option<RelationshipProvider> {
        self.provider.take()
    }

    pub fn shutdown(&mut self) -> Result<(), ProviderError> {
        if let Some(mut provider) = self.provider.take() {
            provider.shutdown()
        } else {
            Ok(())
        }
    }
}

impl Default for AsyncLspLauncher {
    fn default() -> Self {
        Self::new(WorkspaceTrust::Untrusted)
    }
}

impl LspServerLauncher for AsyncLspLauncher {
    fn spawn(
        &mut self,
        profile: LspServerProfile,
        language: Language,
        workspace_root: &Path,
    ) -> Result<(), LaunchError> {
        if self.provider.is_some() {
            return Err(LaunchError::new("an LSP provider is already active"));
        }

        let provider = RelationshipProvider::launch(
            profile,
            language,
            workspace_root,
            self.trust,
            &ProviderKillSwitch::default(),
        )
        .map_err(|error| LaunchError::new(error.to_string()))?;
        self.provider = Some(provider);
        Ok(())
    }
}

/// Kills every language server launched with it, including one that is still
/// initializing or answering a request. Graceful shutdown stays the normal
/// path; this bounds it.
#[derive(Debug, Clone, Default)]
pub struct ProviderKillSwitch(CancellationToken);

impl ProviderKillSwitch {
    pub fn kill(&self) {
        self.0.cancel();
    }

    pub fn is_killed(&self) -> bool {
        self.0.is_cancelled()
    }
}

#[derive(Clone, Copy)]
struct ProviderCapabilities {
    call_hierarchy: bool,
    declaration: bool,
    definition: bool,
    type_definition: bool,
    references: bool,
    document_synchronization: bool,
}

impl ProviderCapabilities {
    const fn supports(self, capability: RelationshipCapability) -> bool {
        match capability {
            RelationshipCapability::PrepareCallHierarchy
            | RelationshipCapability::IncomingCalls
            | RelationshipCapability::OutgoingCalls => self.call_hierarchy,
            RelationshipCapability::Declaration => self.declaration,
            RelationshipCapability::Definition => self.definition,
            RelationshipCapability::TypeDefinition => self.type_definition,
            RelationshipCapability::References => self.references,
            RelationshipCapability::DocumentSynchronization => self.document_synchronization,
        }
    }
}

pub struct RelationshipProvider {
    profile: LspServerProfile,
    language: Language,
    position_encoding: PositionEncoding,
    text_sync: TextDocumentSync,
    capabilities: ProviderCapabilities,
    command_tx: mpsc::Sender<WorkerCommand>,
    healthy: AtomicBool,
    thread: Option<JoinHandle<()>>,
    kill_switch: ProviderKillSwitch,
    closed: bool,
}

impl RelationshipProvider {
    pub fn launch(
        profile: LspServerProfile,
        language: Language,
        workspace_root: &Path,
        trust: WorkspaceTrust,
        kill_switch: &ProviderKillSwitch,
    ) -> Result<Self, ProviderError> {
        if trust != WorkspaceTrust::TrustedForInvocation {
            return Err(ProviderError::Untrusted);
        }

        if LspServerProfile::for_language(language) != Some(profile)
            || profile.language_id(language).is_none()
        {
            return Err(ProviderError::ProfileLanguageMismatch);
        }

        let root = workspace_root.canonicalize().map_err(|error| {
            ProviderError::InvalidWorkspace(format!(
                "cannot resolve workspace {}: {error}",
                workspace_root.display()
            ))
        })?;

        if !root.is_dir() {
            return Err(ProviderError::InvalidWorkspace(format!(
                "workspace {} is not a directory",
                root.display()
            )));
        }

        let executable = resolve_fixed_executable(profile, &root)?;
        Self::launch_executable(profile, language, root, executable, kill_switch)
    }

    fn launch_executable(
        profile: LspServerProfile,
        language: Language,
        root: PathBuf,
        executable: PathBuf,
        kill_switch: &ProviderKillSwitch,
    ) -> Result<Self, ProviderError> {
        let (command_tx, command_rx) = mpsc::channel(COMMAND_QUEUE_DEPTH);
        let (startup_tx, startup_rx) = std_mpsc::sync_channel(1);
        let worker_kill_switch = kill_switch.clone();
        let thread = thread::Builder::new()
            .name(format!("trueflow-lsp-{profile:?}"))
            .spawn(move || {
                let runtime = match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = startup_tx.send(Err(ProviderError::Protocol(format!(
                            "cannot create Tokio runtime: {error}"
                        ))));
                        return;
                    }
                };
                // Killing drops the session mid-await; its child was spawned
                // with `kill_on_drop`, so the server process is killed with it.
                runtime.block_on(worker_kill_switch.0.run_until_cancelled(worker_main(
                    profile, language, root, executable, command_rx, startup_tx,
                )));
            })
            .map_err(|error| {
                ProviderError::Protocol(format!("cannot start LSP worker: {error}"))
            })?;

        let startup = startup_rx
            .recv_timeout(INITIALIZE_TIMEOUT + SHUTDOWN_TIMEOUT)
            .map_err(|_error| ProviderError::Timeout)?;
        let (position_encoding, text_sync, capabilities) = match startup {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = thread.join();
                return Err(error);
            }
        };

        Ok(Self {
            profile,
            language,
            position_encoding,
            text_sync,
            capabilities,
            command_tx,
            healthy: AtomicBool::new(true),
            thread: Some(thread),
            kill_switch: kill_switch.clone(),
            closed: false,
        })
    }

    pub const fn profile(&self) -> LspServerProfile {
        self.profile
    }

    pub const fn language(&self) -> Language {
        self.language
    }

    pub const fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub const fn text_document_sync(&self) -> TextDocumentSync {
        self.text_sync
    }

    pub(crate) fn session_available(&self) -> bool {
        !self.closed && self.healthy.load(Ordering::Acquire) && !self.command_tx.is_closed()
    }

    pub fn synchronize_document(
        &mut self,
        document: DocumentSnapshot,
    ) -> Result<(), ProviderError> {
        self.worker_request(|reply| WorkerCommand::Synchronize { document, reply })?
    }

    pub fn close_document(&mut self, uri: Url) -> Result<(), ProviderError> {
        self.worker_request(|reply| WorkerCommand::CloseDocument { uri, reply })?
    }

    pub fn call_hierarchy(
        &mut self,
        key: RelationshipRequestKey,
        position: Position,
    ) -> ProviderCallHierarchyState {
        let failure_key = key.clone();

        match self.worker_request(|reply| WorkerCommand::CallHierarchy {
            key,
            position,
            reply,
        }) {
            Ok(state) => state,
            Err(error) => ProviderCallHierarchyState::Failed {
                key: failure_key,
                message: error.to_string(),
            },
        }
    }

    pub fn shutdown(&mut self) -> Result<(), ProviderError> {
        if self.closed {
            return Ok(());
        }

        self.closed = true;

        if self.kill_switch.is_killed() {
            // The worker dropped the session, killing its server; only the
            // thread remains.
            return match self.thread.take().map(JoinHandle::join) {
                Some(Err(_)) => Err(ProviderError::Protocol("LSP worker panicked".to_owned())),
                Some(Ok(())) | None => Ok(()),
            };
        }

        let reply = self.request_even_if_closing(|reply| WorkerCommand::Shutdown { reply });
        let should_join =
            reply.is_ok() || self.thread.as_ref().is_some_and(JoinHandle::is_finished);
        let join_result = if should_join {
            self.thread.take().map(JoinHandle::join)
        } else {
            None
        };

        if let Some(Err(_)) = join_result {
            return Err(ProviderError::Protocol("LSP worker panicked".to_owned()));
        }

        reply?
    }

    fn worker_request<T>(
        &self,
        command: impl FnOnce(std_mpsc::SyncSender<T>) -> WorkerCommand,
    ) -> Result<T, ProviderError> {
        if self.closed || !self.healthy.load(Ordering::Acquire) {
            return Err(ProviderError::SessionClosed);
        }

        self.request_even_if_closing(command)
    }

    fn request_even_if_closing<T>(
        &self,
        command: impl FnOnce(std_mpsc::SyncSender<T>) -> WorkerCommand,
    ) -> Result<T, ProviderError> {
        let (reply_tx, reply_rx) = std_mpsc::sync_channel(1);

        if self.command_tx.blocking_send(command(reply_tx)).is_err() {
            self.healthy.store(false, Ordering::Release);
            return Err(ProviderError::SessionClosed);
        }

        match reply_rx.recv_timeout(COMMAND_REPLY_TIMEOUT) {
            Ok(reply) => Ok(reply),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                self.healthy.store(false, Ordering::Release);
                Err(ProviderError::Timeout)
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                self.healthy.store(false, Ordering::Release);
                Err(ProviderError::SessionClosed)
            }
        }
    }
}
impl RelationshipBackend for RelationshipProvider {
    fn supports(&self, capability: RelationshipCapability) -> bool {
        self.capabilities.supports(capability)
    }

    fn request(&mut self, request: RelationshipRequest) -> Result<Vec<Location>, ProviderError> {
        let capability = relationship_request_capability(&request);

        if !self.supports(capability) {
            return Err(ProviderError::Protocol(format!(
                "LSP server does not advertise {capability:?} support"
            )));
        }

        self.worker_request(|reply| WorkerCommand::Relationship { request, reply })?
    }
}

impl Drop for RelationshipProvider {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("relationship provider shutdown failed: {error}");
        }
    }
}

enum WorkerCommand {
    Synchronize {
        document: DocumentSnapshot,
        reply: std_mpsc::SyncSender<Result<(), ProviderError>>,
    },
    CloseDocument {
        uri: Url,
        reply: std_mpsc::SyncSender<Result<(), ProviderError>>,
    },
    CallHierarchy {
        key: RelationshipRequestKey,
        position: Position,
        reply: std_mpsc::SyncSender<ProviderCallHierarchyState>,
    },
    Relationship {
        request: RelationshipRequest,
        reply: std_mpsc::SyncSender<Result<Vec<Location>, ProviderError>>,
    },
    Shutdown {
        reply: std_mpsc::SyncSender<Result<(), ProviderError>>,
    },
}

#[derive(Clone)]
struct OpenDocument {
    version: i32,
    hash: DocumentHash,
    byte_len: usize,
}

struct WorkerSession {
    profile: LspServerProfile,
    language: Language,
    root: PathBuf,
    server: ServerSocket,
    child: Child,
    mainloop: TokioJoinHandle<async_lsp::Result<()>>,
    stderr_drain: TokioJoinHandle<()>,
    position_encoding: PositionEncoding,
    text_sync: TextDocumentSync,
    capabilities: ProviderCapabilities,
    documents: HashMap<Url, OpenDocument>,
    document_bytes: usize,
}

#[derive(Default)]
struct RouterState {
    diagnostics: VecDeque<DiagnosticSummary>,
    messages: VecDeque<String>,
    workspace_folder: Option<WorkspaceFolder>,
}

struct DiagnosticSummary {
    #[allow(dead_code)]
    uri: Url,
    #[allow(dead_code)]
    version: Option<i32>,
    #[allow(dead_code)]
    count: usize,
}

async fn worker_main(
    profile: LspServerProfile,
    language: Language,
    root: PathBuf,
    executable: PathBuf,
    mut command_rx: mpsc::Receiver<WorkerCommand>,
    startup_tx: std_mpsc::SyncSender<
        Result<(PositionEncoding, TextDocumentSync, ProviderCapabilities), ProviderError>,
    >,
) {
    let mut session = match start_worker_session(profile, language, root, executable).await {
        Ok(session) => session,
        Err(error) => {
            let _ = startup_tx.send(Err(error));
            return;
        }
    };
    let _ = startup_tx.send(Ok((
        session.position_encoding,
        session.text_sync,
        session.capabilities,
    )));

    while let Some(command) = command_rx.recv().await {
        match command {
            WorkerCommand::Synchronize { document, reply } => {
                let _ = reply.send(session.synchronize_document(document));
            }
            WorkerCommand::CloseDocument { uri, reply } => {
                let _ = reply.send(session.close_document(&uri));
            }
            WorkerCommand::CallHierarchy {
                key,
                position,
                reply,
            } => {
                let execution = session.call_hierarchy(key, position).await;
                let poison = execution.poison_session;
                let _ = reply.send(execution.state);

                if poison {
                    break;
                }
            }
            WorkerCommand::Relationship { request, reply } => {
                let execution = session.relationship(request).await;
                let poison = execution.poison_session;
                let _ = reply.send(execution.result);

                if poison {
                    break;
                }
            }
            WorkerCommand::Shutdown { reply } => {
                let result = session.stop().await;
                let _ = reply.send(result);
                return;
            }
        }
    }

    let _ = session.stop().await;
}

async fn start_worker_session(
    profile: LspServerProfile,
    language: Language,
    root: PathBuf,
    executable: PathBuf,
) -> Result<WorkerSession, ProviderError> {
    let initialize = build_initialize_params(&root)?;
    let router_folder = initialize
        .workspace_folders
        .as_ref()
        .and_then(|folders| folders.first())
        .cloned()
        .ok_or_else(|| {
            ProviderError::Protocol("initialize params omitted the workspace folder".to_owned())
        })?;

    let mut command = Command::new(executable);
    command
        .args(profile.argv())
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| ProviderError::Protocol(format!("cannot spawn LSP server: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ProviderError::Protocol("LSP stdout pipe is unavailable".to_owned()))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ProviderError::Protocol("LSP stdin pipe is unavailable".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ProviderError::Protocol("LSP stderr pipe is unavailable".to_owned()))?;

    let (mainloop, server) = MainLoop::new_client(move |_server| {
        let mut router = Router::new(RouterState {
            workspace_folder: Some(router_folder),
            ..RouterState::default()
        });
        router
            .request::<ApplyWorkspaceEdit, _>(|_, _| async {
                Ok(ApplyWorkspaceEditResponse {
                    applied: false,
                    failure_reason: Some(
                        "trueflow never applies language-server workspace edits".to_owned(),
                    ),
                    failed_change: None,
                })
            })
            .request::<WorkspaceConfiguration, _>(|_, params| async move {
                Ok(vec![Value::Null; params.items.len()])
            })
            .request::<WorkspaceFoldersRequest, _>(|state, ()| {
                let folders = state.workspace_folder.clone().map(|folder| vec![folder]);
                async move { Ok(folders) }
            })
            .notification::<PublishDiagnostics>(|state, params| {
                record_diagnostics(state, params);
                std::ops::ControlFlow::Continue(())
            })
            .notification::<ShowMessage>(|state, params| {
                record_message(state, params.message);
                std::ops::ControlFlow::Continue(())
            })
            .notification::<LogMessage>(|state, params| {
                record_message(state, params.message);
                std::ops::ControlFlow::Continue(())
            })
            .unhandled_request(|_, request| async move {
                Err(ResponseError::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    format!("server request {} is not permitted", request.method),
                ))
            })
            .unhandled_notification(|_, _| std::ops::ControlFlow::Continue(()));

        ServiceBuilder::new()
            .layer(ConcurrencyLayer::new(INCOMING_REQUEST_LIMIT))
            .service(router)
    });

    let bounded_stdout = BoundedLspReader::new(stdout);
    let mainloop =
        tokio::spawn(mainloop.run_buffered(bounded_stdout.compat(), stdin.compat_write()));
    let stderr_buffer = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_BYTES)));
    let stderr_drain = tokio::spawn(drain_stderr(stderr, Arc::clone(&stderr_buffer)));

    let initialized = match timeout(
        INITIALIZE_TIMEOUT,
        server.request::<async_lsp::lsp_types::request::Initialize>(initialize),
    )
    .await
    {
        Ok(Ok(initialized)) => initialized,
        Ok(Err(error)) => {
            let context =
                terminate_uninitialized(&mut child, mainloop, stderr_drain, stderr_buffer).await;
            return Err(ProviderError::Protocol(format!(
                "LSP initialize failed: {error}{context}"
            )));
        }
        Err(_) => {
            terminate_uninitialized(&mut child, mainloop, stderr_drain, stderr_buffer).await;
            return Err(ProviderError::Timeout);
        }
    };

    let position_encoding = match initialized.capabilities.position_encoding {
        Some(kind) if kind == PositionEncodingKind::UTF8 => PositionEncoding::Utf8,
        Some(kind) if kind == PositionEncodingKind::UTF16 => PositionEncoding::Utf16,
        Some(kind) => {
            terminate_uninitialized(&mut child, mainloop, stderr_drain, stderr_buffer).await;
            return Err(ProviderError::Protocol(format!(
                "server selected unadvertised position encoding {kind:?}"
            )));
        }
        None => PositionEncoding::Utf16,
    };
    let text_sync = TextDocumentSync::negotiate(initialized.capabilities.text_document_sync);
    let capabilities = ProviderCapabilities {
        call_hierarchy: matches!(
            initialized.capabilities.call_hierarchy_provider,
            Some(CallHierarchyServerCapability::Simple(true))
                | Some(CallHierarchyServerCapability::Options(_))
        ),
        declaration: matches!(
            initialized.capabilities.declaration_provider,
            Some(DeclarationCapability::Simple(true))
                | Some(DeclarationCapability::RegistrationOptions(_))
                | Some(DeclarationCapability::Options(_))
        ),
        definition: matches!(
            initialized.capabilities.definition_provider,
            Some(OneOf::Left(true)) | Some(OneOf::Right(_))
        ),
        type_definition: matches!(
            initialized.capabilities.type_definition_provider,
            Some(TypeDefinitionProviderCapability::Simple(true))
                | Some(TypeDefinitionProviderCapability::Options(_))
        ),
        references: matches!(
            initialized.capabilities.references_provider,
            Some(OneOf::Left(true)) | Some(OneOf::Right(_))
        ),
        document_synchronization: text_sync.open_close,
    };
    server
        .notify::<async_lsp::lsp_types::notification::Initialized>(InitializedParams {})
        .map_err(|error| ProviderError::Protocol(format!("cannot send initialized: {error}")))?;

    Ok(WorkerSession {
        profile,
        language,
        root,
        server,
        child,
        mainloop,
        stderr_drain,
        position_encoding,
        text_sync,
        capabilities,
        documents: HashMap::new(),
        document_bytes: 0,
    })
}

impl WorkerSession {
    fn synchronize_document(&mut self, document: DocumentSnapshot) -> Result<(), ProviderError> {
        if !self.text_sync.open_close {
            return Err(ProviderError::DocumentSynchronizationUnsupported);
        }

        if document.language != self.language
            || self.profile.language_id(document.language).is_none()
        {
            return Err(ProviderError::ProfileLanguageMismatch);
        }

        validate_document_uri(&self.root, &document.uri)?;

        if document.text.len() > MAX_DOCUMENT_BYTES {
            return Err(ProviderError::ResourceLimit(format!(
                "document exceeds the {MAX_DOCUMENT_BYTES}-byte synchronization limit"
            )));
        }

        let hash = document.hash();

        if let Some(open) = self.documents.get(&document.uri) {
            if open.version == document.version && open.hash == hash {
                return Ok(());
            }

            return Err(ProviderError::SessionReplacementRequired);
        }

        if self.documents.len() >= MAX_DOCUMENTS {
            return Err(ProviderError::ResourceLimit(format!(
                "session already has the maximum {MAX_DOCUMENTS} open documents"
            )));
        }

        let new_total = self
            .document_bytes
            .checked_add(document.text.len())
            .ok_or_else(|| {
                ProviderError::ResourceLimit("document byte count overflow".to_owned())
            })?;

        if new_total > MAX_DOCUMENT_BYTES {
            return Err(ProviderError::ResourceLimit(format!(
                "open documents exceed the {MAX_DOCUMENT_BYTES}-byte session limit"
            )));
        }

        let language_id = self
            .profile
            .language_id(document.language)
            .ok_or(ProviderError::ProfileLanguageMismatch)?;
        self.server
            .notify::<DidOpenTextDocument>(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: document.uri.clone(),
                    language_id: language_id.to_owned(),
                    version: document.version,
                    text: document.text,
                },
            })
            .map_err(|error| ProviderError::Protocol(format!("cannot send didOpen: {error}")))?;
        self.documents.insert(
            document.uri,
            OpenDocument {
                version: document.version,
                hash,
                byte_len: new_total - self.document_bytes,
            },
        );
        self.document_bytes = new_total;
        Ok(())
    }

    fn close_document(&mut self, uri: &Url) -> Result<(), ProviderError> {
        if let Some(open) = self.documents.remove(uri) {
            self.server
                .notify::<DidCloseTextDocument>(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                })
                .map_err(|error| {
                    ProviderError::Protocol(format!("cannot send didClose: {error}"))
                })?;
            self.document_bytes = self.document_bytes.saturating_sub(open.byte_len);
        }

        Ok(())
    }

    async fn call_hierarchy(
        &self,
        key: RelationshipRequestKey,
        position: Position,
    ) -> QueryExecution {
        if key.server_profile != self.profile || key.document_uri.scheme() != "file" {
            return QueryExecution::failed(key, "request key does not belong to this LSP session");
        }

        let Some(document) = self.documents.get(&key.document_uri) else {
            return QueryExecution::failed(key, "the exact request document is not synchronized");
        };

        if document.version != key.document_version || document.hash != key.document_hash {
            let received = RelationshipRequestKey {
                document_version: document.version,
                document_hash: document.hash.clone(),
                ..key.clone()
            };
            return QueryExecution {
                state: ProviderCallHierarchyState::Stale {
                    expected: key,
                    received,
                },
                poison_session: false,
            };
        }

        if !self.capabilities.call_hierarchy {
            return QueryExecution {
                state: ProviderCallHierarchyState::Unsupported {
                    key,
                    capability: RelationshipCapability::PrepareCallHierarchy,
                },
                poison_session: false,
            };
        }

        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let prepare_params = CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: key.document_uri.clone(),
                },
                position,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        };
        let mut prepared = loop {
            match timeout_at(
                deadline,
                self.server
                    .request::<CallHierarchyPrepare>(prepare_params.clone()),
            )
            .await
            {
                Ok(Ok(items)) => break items.unwrap_or_default(),
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::CONTENT_MODIFIED =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::METHOD_NOT_FOUND =>
                {
                    return QueryExecution::unsupported(
                        key,
                        RelationshipCapability::PrepareCallHierarchy,
                    );
                }
                Ok(Err(error)) => {
                    return QueryExecution::failed(
                        key,
                        format!("prepareCallHierarchy failed: {error}"),
                    );
                }
                Err(_) => return QueryExecution::timed_out(key),
            }
        };

        if prepared.len() > MAX_PREPARED_ITEMS {
            prepared.truncate(MAX_PREPARED_ITEMS);
            return QueryExecution::partial(
                key,
                prepared,
                Vec::new(),
                Vec::new(),
                format!("server returned more than {MAX_PREPARED_ITEMS} prepared items"),
            );
        }

        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();

        for index in 0..prepared.len() {
            let item = prepared[index].clone();
            let incoming_result = timeout_at(
                deadline,
                self.server
                    .request::<CallHierarchyIncomingCalls>(incoming_calls_params(item.clone())),
            )
            .await;

            match incoming_result {
                Ok(Ok(calls)) => incoming.extend(calls.unwrap_or_default()),
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::METHOD_NOT_FOUND =>
                {
                    return QueryExecution::unsupported(key, RelationshipCapability::IncomingCalls);
                }
                Ok(Err(error)) => {
                    return QueryExecution::failed(
                        key,
                        format!("callHierarchy/incomingCalls failed: {error}"),
                    );
                }
                Err(_) => return QueryExecution::timed_out(key),
            }

            if incoming.len() > MAX_HIERARCHY_ITEMS {
                incoming.truncate(MAX_HIERARCHY_ITEMS);
                return QueryExecution::partial(
                    key,
                    prepared,
                    incoming,
                    outgoing,
                    format!("incoming calls exceeded the {MAX_HIERARCHY_ITEMS}-item limit"),
                );
            }

            let outgoing_result = timeout_at(
                deadline,
                self.server
                    .request::<CallHierarchyOutgoingCalls>(outgoing_calls_params(item)),
            )
            .await;

            match outgoing_result {
                Ok(Ok(calls)) => outgoing.extend(calls.unwrap_or_default()),
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::METHOD_NOT_FOUND =>
                {
                    return QueryExecution::unsupported(key, RelationshipCapability::OutgoingCalls);
                }
                Ok(Err(error)) => {
                    return QueryExecution::failed(
                        key,
                        format!("callHierarchy/outgoingCalls failed: {error}"),
                    );
                }
                Err(_) => return QueryExecution::timed_out(key),
            }

            if outgoing.len() > MAX_HIERARCHY_ITEMS {
                outgoing.truncate(MAX_HIERARCHY_ITEMS);
                return QueryExecution::partial(
                    key,
                    prepared,
                    incoming,
                    outgoing,
                    format!("outgoing calls exceeded the {MAX_HIERARCHY_ITEMS}-item limit"),
                );
            }
        }

        QueryExecution {
            state: ProviderCallHierarchyState::Ready(CallHierarchyBundle {
                key,
                prepared,
                incoming,
                outgoing,
            }),
            poison_session: false,
        }
    }

    async fn relationship(&self, request: RelationshipRequest) -> RelationshipQueryExecution {
        let capability = relationship_request_capability(&request);

        if !self.capabilities.supports(capability) {
            return RelationshipQueryExecution::failed(ProviderError::Protocol(format!(
                "LSP server does not advertise {capability:?} support"
            )));
        }

        let document_uri = relationship_request_uri(&request);

        if document_uri.scheme() != "file" || !self.documents.contains_key(document_uri) {
            return RelationshipQueryExecution::failed(ProviderError::InvalidDocument(
                "the exact relationship request document is not synchronized".to_owned(),
            ));
        }

        match request {
            RelationshipRequest::Resolve { method, params } => {
                let params = GotoDefinitionParams {
                    text_document_position_params: params,
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                };

                match method {
                    RelationshipMethod::Declaration => {
                        self.goto_relationship::<GotoDeclaration>(params, method)
                            .await
                    }
                    RelationshipMethod::Definition => {
                        self.goto_relationship::<GotoDefinition>(params, method)
                            .await
                    }
                    RelationshipMethod::TypeDefinition => {
                        self.goto_relationship::<GotoTypeDefinition>(params, method)
                            .await
                    }
                    RelationshipMethod::References => {
                        RelationshipQueryExecution::failed(ProviderError::Protocol(
                            "References must use a relationship references request".to_owned(),
                        ))
                    }
                }
            }
            RelationshipRequest::References(params) => self.references(params).await,
        }
    }

    async fn goto_relationship<R>(
        &self,
        params: GotoDefinitionParams,
        method: RelationshipMethod,
    ) -> RelationshipQueryExecution
    where
        R: async_lsp::lsp_types::request::Request<
                Params = GotoDefinitionParams,
                Result = Option<GotoDefinitionResponse>,
            >,
    {
        let deadline = Instant::now() + REQUEST_TIMEOUT;

        loop {
            match timeout_at(deadline, self.server.request::<R>(params.clone())).await {
                Ok(Ok(response)) => {
                    return RelationshipQueryExecution::locations(goto_locations(response));
                }
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::CONTENT_MODIFIED =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(Err(error)) => {
                    return RelationshipQueryExecution::failed(ProviderError::Protocol(format!(
                        "{method:?} relationship request failed: {error}"
                    )));
                }
                Err(_) => return RelationshipQueryExecution::timed_out(),
            }
        }
    }

    async fn references(
        &self,
        params: async_lsp::lsp_types::ReferenceParams,
    ) -> RelationshipQueryExecution {
        let deadline = Instant::now() + REQUEST_TIMEOUT;

        loop {
            match timeout_at(deadline, self.server.request::<References>(params.clone())).await {
                Ok(Ok(locations)) => {
                    return RelationshipQueryExecution::locations(locations.unwrap_or_default());
                }
                Ok(Err(Error::Response(response)))
                    if response.code == ErrorCode::CONTENT_MODIFIED =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(Err(error)) => {
                    return RelationshipQueryExecution::failed(ProviderError::Protocol(format!(
                        "References relationship request failed: {error}"
                    )));
                }
                Err(_) => return RelationshipQueryExecution::timed_out(),
            }
        }
    }

    async fn stop(&mut self) -> Result<(), ProviderError> {
        let mut cleanup_failures = Vec::new();
        let uris: Vec<_> = self.documents.keys().cloned().collect();

        for uri in uris {
            if let Err(error) = self.close_document(&uri) {
                cleanup_failures.push(error.to_string());
            }
        }

        let shutdown_result = timeout(
            SHUTDOWN_TIMEOUT,
            self.server
                .request::<async_lsp::lsp_types::request::Shutdown>(()),
        )
        .await;

        if matches!(&shutdown_result, Ok(Ok(())))
            && let Err(error) = self
                .server
                .notify::<async_lsp::lsp_types::notification::Exit>(())
        {
            cleanup_failures.push(format!("cannot send LSP exit notification: {error}"));
        }

        match timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                cleanup_failures.push(format!("cannot wait for LSP child: {error}"));
            }
            Err(_) => match self.child.kill().await {
                Ok(()) => match timeout(SHUTDOWN_TIMEOUT, self.child.wait()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        cleanup_failures.push(format!("cannot reap killed LSP child: {error}"));
                    }
                    Err(_) => {
                        cleanup_failures
                            .push("timed out while reaping killed LSP child".to_owned());
                    }
                },
                Err(error) => {
                    cleanup_failures.push(format!("cannot kill LSP child: {error}"));
                }
            },
        }

        match timeout(SHUTDOWN_TIMEOUT, &mut self.mainloop).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => {
                cleanup_failures.push(format!("LSP main loop failed: {error}"));
            }
            Ok(Err(error)) => cleanup_failures.push(format!("LSP worker join failed: {error}")),
            Err(_) => {
                self.mainloop.abort();

                if timeout(SHUTDOWN_TIMEOUT, &mut self.mainloop).await.is_err() {
                    cleanup_failures.push("timed out while aborting the LSP main loop".to_owned());
                }
            }
        }

        self.stderr_drain.abort();

        if timeout(SHUTDOWN_TIMEOUT, &mut self.stderr_drain)
            .await
            .is_err()
        {
            cleanup_failures.push("timed out while aborting the LSP stderr drain".to_owned());
        }

        match shutdown_result {
            Err(_) => Err(ProviderError::Timeout),
            Ok(Err(error)) => Err(ProviderError::Protocol(format!(
                "LSP shutdown failed: {error}"
            ))),
            Ok(Ok(())) if cleanup_failures.is_empty() => Ok(()),
            Ok(Ok(())) => Err(ProviderError::Protocol(cleanup_failures.join("; "))),
        }
    }
}

struct RelationshipQueryExecution {
    result: Result<Vec<Location>, ProviderError>,
    poison_session: bool,
}

impl RelationshipQueryExecution {
    fn locations(locations: Vec<Location>) -> Self {
        let result = if locations.len() > MAX_HIERARCHY_ITEMS {
            Err(ProviderError::ResourceLimit(format!(
                "relationship response exceeded the {MAX_HIERARCHY_ITEMS}-location limit"
            )))
        } else {
            Ok(locations)
        };

        Self {
            result,
            poison_session: false,
        }
    }

    fn failed(error: ProviderError) -> Self {
        Self {
            result: Err(error),
            poison_session: false,
        }
    }

    fn timed_out() -> Self {
        Self {
            result: Err(ProviderError::Timeout),
            poison_session: true,
        }
    }
}

const fn relationship_request_capability(request: &RelationshipRequest) -> RelationshipCapability {
    match request {
        RelationshipRequest::Resolve { method, .. } => match method {
            RelationshipMethod::Declaration => RelationshipCapability::Declaration,
            RelationshipMethod::Definition => RelationshipCapability::Definition,
            RelationshipMethod::TypeDefinition => RelationshipCapability::TypeDefinition,
            RelationshipMethod::References => RelationshipCapability::References,
        },
        RelationshipRequest::References(_) => RelationshipCapability::References,
    }
}

fn relationship_request_uri(request: &RelationshipRequest) -> &Url {
    match request {
        RelationshipRequest::Resolve { params, .. } => &params.text_document.uri,
        RelationshipRequest::References(params) => &params.text_document_position.text_document.uri,
    }
}

fn goto_locations(response: Option<GotoDefinitionResponse>) -> Vec<Location> {
    match response {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
        Some(GotoDefinitionResponse::Array(locations)) => locations,
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    }
}

struct QueryExecution {
    state: ProviderCallHierarchyState,
    poison_session: bool,
}

impl QueryExecution {
    fn failed(key: RelationshipRequestKey, message: impl Into<String>) -> Self {
        Self {
            state: ProviderCallHierarchyState::Failed {
                key,
                message: message.into(),
            },
            poison_session: false,
        }
    }

    fn unsupported(key: RelationshipRequestKey, capability: RelationshipCapability) -> Self {
        Self {
            state: ProviderCallHierarchyState::Unsupported { key, capability },
            poison_session: false,
        }
    }

    fn timed_out(key: RelationshipRequestKey) -> Self {
        Self {
            state: ProviderCallHierarchyState::Failed {
                key,
                message: "call hierarchy request timed out; the session was cancelled".to_owned(),
            },
            poison_session: true,
        }
    }

    fn partial(
        key: RelationshipRequestKey,
        prepared: Vec<CallHierarchyItem>,
        incoming: Vec<CallHierarchyIncomingCall>,
        outgoing: Vec<CallHierarchyOutgoingCall>,
        diagnostic: String,
    ) -> Self {
        Self {
            state: ProviderCallHierarchyState::Partial {
                bundle: CallHierarchyBundle {
                    key,
                    prepared,
                    incoming,
                    outgoing,
                },
                diagnostics: vec![diagnostic],
            },
            poison_session: false,
        }
    }
}

fn resolve_fixed_executable(
    profile: LspServerProfile,
    workspace_root: &Path,
) -> Result<PathBuf, ProviderError> {
    let executable = profile.executable();

    let Some(path) = env::var_os("PATH") else {
        return Err(ProviderError::ExecutableNotFound(executable.to_owned()));
    };

    let search_directories = env::split_paths(&path).collect::<Vec<_>>();
    resolve_fixed_executable_from_search_directories(profile, workspace_root, &search_directories)
}

fn resolve_fixed_executable_from_search_directories(
    profile: LspServerProfile,
    workspace_root: &Path,
    search_directories: &[PathBuf],
) -> Result<PathBuf, ProviderError> {
    let executable = profile.executable();

    if !workspace_root.is_absolute() {
        return Err(ProviderError::ExecutableNotFound(executable.to_owned()));
    }

    let Ok(canonical_workspace_root) = workspace_root.canonicalize() else {
        return Err(ProviderError::ExecutableNotFound(executable.to_owned()));
    };

    if !canonical_workspace_root.is_dir() {
        return Err(ProviderError::ExecutableNotFound(executable.to_owned()));
    }

    for directory in search_directories {
        if !directory.is_absolute() || directory.components().any(|part| part == Component::CurDir)
        {
            continue;
        }

        let candidate = directory.join(executable);

        if candidate.starts_with(workspace_root) {
            continue;
        }

        let Ok(resolved) = candidate.canonicalize() else {
            continue;
        };

        if !resolved.is_file() || resolved.starts_with(&canonical_workspace_root) {
            continue;
        }

        return Ok(resolved);
    }

    Err(ProviderError::ExecutableNotFound(executable.to_owned()))
}

#[allow(deprecated)]
fn build_initialize_params(workspace_root: &Path) -> Result<InitializeParams, ProviderError> {
    let root = workspace_root.canonicalize().map_err(|error| {
        ProviderError::InvalidWorkspace(format!(
            "cannot resolve workspace {}: {error}",
            workspace_root.display()
        ))
    })?;

    if !root.is_dir() {
        return Err(ProviderError::InvalidWorkspace(format!(
            "workspace {} is not a directory",
            root.display()
        )));
    }

    let workspace_uri = Url::from_directory_path(&root).map_err(|_error| {
        ProviderError::InvalidWorkspace(format!("workspace {} is not a file URI", root.display()))
    })?;
    let workspace_folder = WorkspaceFolder {
        uri: workspace_uri.clone(),
        name: root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_owned(),
    };
    let capabilities = ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            workspace_folders: Some(true),
            ..WorkspaceClientCapabilities::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..GeneralClientCapabilities::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            call_hierarchy: Some(DynamicRegistrationClientCapabilities {
                dynamic_registration: Some(false),
            }),
            declaration: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            definition: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            type_definition: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            references: Some(ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            ..TextDocumentClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    };

    Ok(InitializeParams {
        root_uri: Some(workspace_uri),
        capabilities,
        workspace_folders: Some(vec![workspace_folder]),
        client_info: Some(ClientInfo {
            name: "trueflow".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
        ..InitializeParams::default()
    })
}

fn validate_document_uri(root: &Path, uri: &Url) -> Result<(), ProviderError> {
    if uri.scheme() != "file" {
        return Err(ProviderError::InvalidDocument(
            "only file: document URIs are accepted".to_owned(),
        ));
    }

    let path = uri.to_file_path().map_err(|_error| {
        ProviderError::InvalidDocument(format!("document URI {uri} is not a local file"))
    })?;

    if path
        .components()
        .any(|component| component == Component::ParentDir)
        || !path.starts_with(root)
    {
        return Err(ProviderError::InvalidDocument(format!(
            "document URI {uri} is outside the trusted workspace"
        )));
    }

    Ok(())
}

fn record_diagnostics(state: &mut RouterState, params: PublishDiagnosticsParams) {
    if let Some(existing) = state
        .diagnostics
        .iter_mut()
        .find(|existing| existing.uri == params.uri)
    {
        existing.version = params.version;
        existing.count = params.diagnostics.len();
        return;
    }

    if state.diagnostics.len() == MAX_DIAGNOSTIC_DOCUMENTS {
        state.diagnostics.pop_front();
    }

    state.diagnostics.push_back(DiagnosticSummary {
        uri: params.uri,
        version: params.version,
        count: params.diagnostics.len(),
    });
}

fn record_message(state: &mut RouterState, mut message: String) {
    if message.len() > MAX_MESSAGE_TEXT_BYTES {
        let mut boundary = MAX_MESSAGE_TEXT_BYTES;

        while !message.is_char_boundary(boundary) {
            boundary -= 1;
        }

        message.truncate(boundary);
    }

    if state.messages.len() == MAX_MESSAGES {
        state.messages.pop_front();
    }

    state.messages.push_back(message);
}

async fn terminate_uninitialized(
    child: &mut Child,
    mut mainloop: TokioJoinHandle<async_lsp::Result<()>>,
    stderr_drain: TokioJoinHandle<()>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
) -> String {
    let _ = child.kill().await;
    let _ = timeout(SHUTDOWN_TIMEOUT, child.wait()).await;
    let mainloop_failure = match timeout(SHUTDOWN_TIMEOUT, &mut mainloop).await {
        Ok(Ok(Err(error))) => Some(error.to_string()),
        Ok(Err(error)) => Some(format!("worker join failed: {error}")),
        Ok(Ok(Ok(()))) => None,
        Err(_) => {
            mainloop.abort();
            Some("protocol worker did not stop".to_owned())
        }
    };
    stderr_drain.abort();
    let stderr = stderr
        .lock()
        .ok()
        .map(|mut bytes| {
            String::from_utf8_lossy(bytes.make_contiguous())
                .trim()
                .to_owned()
        })
        .filter(|message| !message.is_empty());

    match (mainloop_failure, stderr) {
        (None, None) => String::new(),
        (Some(protocol), None) => format!("; protocol worker: {protocol}"),
        (None, Some(stderr)) => format!("; server stderr: {stderr}"),
        (Some(protocol), Some(stderr)) => {
            format!("; protocol worker: {protocol}; server stderr: {stderr}")
        }
    }
}

async fn drain_stderr(mut stderr: tokio::process::ChildStderr, buffer: Arc<Mutex<VecDeque<u8>>>) {
    let mut chunk = [0u8; 4096];

    loop {
        let count = match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(count) => count,
        };

        let Ok(mut buffer) = buffer.lock() else {
            return;
        };

        for byte in &chunk[..count] {
            if buffer.len() == MAX_STDERR_BYTES {
                buffer.pop_front();
            }

            buffer.push_back(*byte);
        }
    }
}

struct BoundedLspReader<R> {
    inner: R,
    ready: VecDeque<u8>,
    header: Vec<u8>,
    body_remaining: usize,
}

impl<R> BoundedLspReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            ready: VecDeque::new(),
            header: Vec::new(),
            body_remaining: 0,
        }
    }

    fn consume(&mut self, bytes: &[u8]) -> io::Result<()> {
        for byte in bytes {
            if self.body_remaining > 0 {
                self.ready.push_back(*byte);
                self.body_remaining -= 1;
                continue;
            }

            self.header.push(*byte);

            if self.header.len() > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "LSP header exceeds the configured limit",
                ));
            }

            if self.header.ends_with(b"\r\n\r\n") {
                let content_length = parse_content_length(&self.header)?;

                if content_length > MAX_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LSP message exceeds the configured limit",
                    ));
                }

                self.ready.extend(self.header.drain(..));
                self.body_remaining = content_length;
            }
        }

        Ok(())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for BoundedLspReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            while output.remaining() > 0 {
                let Some(byte) = self.ready.pop_front() else {
                    break;
                };

                output.put_slice(&[byte]);
            }

            if !output.filled().is_empty() {
                return Poll::Ready(Ok(()));
            }

            let mut storage = [0u8; 8192];
            let mut input = ReadBuf::new(&mut storage);

            match Pin::new(&mut self.inner).poll_read(context, &mut input) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) if input.filled().is_empty() => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(())) => {
                    if let Err(error) = self.consume(input.filled()) {
                        return Poll::Ready(Err(error));
                    }
                }
            }
        }
    }
}

fn parse_content_length(header: &[u8]) -> io::Result<usize> {
    let header = std::str::from_utf8(header).map_err(|_error| {
        io::Error::new(io::ErrorKind::InvalidData, "LSP header is not valid UTF-8")
    })?;
    let mut content_length = None;

    for line in header.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };

        if name.eq_ignore_ascii_case("Content-Length") {
            if content_length.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate LSP Content-Length header",
                ));
            }

            content_length = Some(value.trim().parse::<usize>().map_err(|_error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid LSP Content-Length header",
                )
            })?);
        }
    }

    content_length.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing LSP Content-Length header",
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    struct TestDirectory {
        path: PathBuf,
    }

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path = env::temp_dir()
                .join("trueflow_tests")
                .join(format!("{name}_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap_or_else(|error| {
                panic!("create test directory {}: {error}", path.display())
            });

            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    #[test]
    fn executable_resolution_rejects_workspace_owned_paths_and_returns_canonical_external_identity()
    {
        let fixture = TestDirectory::new("lsp_executable_resolution_boundaries");
        let workspace = fixture.path().join("workspace");
        let workspace_bin = workspace.join(".bin");
        let workspace_toolchain = workspace.join("toolchain");
        let external_target_dir = fixture.path().join("external-target");
        let external_selector_dir = fixture.path().join("external-selector");
        let vetted_external_dir = fixture.path().join("vetted-external");

        for directory in [
            &workspace_bin,
            &workspace_toolchain,
            &external_target_dir,
            &external_selector_dir,
            &vetted_external_dir,
        ] {
            fs::create_dir_all(directory).unwrap_or_else(|error| {
                panic!("create fixture directory {}: {error}", directory.display())
            });
        }

        let external_target = external_target_dir.join("actual-rust-analyzer");
        let workspace_target = workspace_toolchain.join("actual-rust-analyzer");
        let vetted_external = vetted_external_dir.join("rust-analyzer");

        for executable in [&external_target, &workspace_target, &vetted_external] {
            fs::write(executable, "#!/bin/sh\nexit 0\n").unwrap_or_else(|error| {
                panic!("write fixture executable {}: {error}", executable.display())
            });
            let mut permissions = fs::metadata(executable)
                .unwrap_or_else(|error| {
                    panic!("read fixture metadata {}: {error}", executable.display())
                })
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(executable, permissions).unwrap_or_else(|error| {
                panic!(
                    "make fixture executable {} executable: {error}",
                    executable.display()
                )
            });
        }

        symlink(&external_target, workspace_bin.join("rust-analyzer"))
            .unwrap_or_else(|error| panic!("create workspace selector symlink: {error}"));
        symlink(
            &workspace_target,
            external_selector_dir.join("rust-analyzer"),
        )
        .unwrap_or_else(|error| panic!("create external selector symlink: {error}"));

        let profile = LspServerProfile::RustAnalyzer;
        let workspace_selector = resolve_fixed_executable_from_search_directories(
            profile,
            &workspace,
            std::slice::from_ref(&workspace_bin),
        );
        assert!(
            matches!(
                workspace_selector,
                Err(ProviderError::ExecutableNotFound(name)) if name == "rust-analyzer"
            ),
            "a lexical selector owned by the workspace must be rejected even when its target is external"
        );

        let workspace_target = resolve_fixed_executable_from_search_directories(
            profile,
            &workspace,
            std::slice::from_ref(&external_selector_dir),
        );
        assert!(
            matches!(
                workspace_target,
                Err(ProviderError::ExecutableNotFound(name)) if name == "rust-analyzer"
            ),
            "an external lexical selector must be rejected when its canonical target is workspace-owned"
        );

        let resolved = resolve_fixed_executable_from_search_directories(
            profile,
            &workspace,
            std::slice::from_ref(&vetted_external_dir),
        )
        .unwrap_or_else(|error| panic!("resolve vetted external executable: {error}"));
        assert_eq!(
            resolved,
            vetted_external
                .canonicalize()
                .unwrap_or_else(|error| panic!("canonicalize vetted executable: {error}")),
            "the launched identity must be the canonical path that passed validation"
        );
    }

    #[allow(deprecated)]
    #[test]
    fn initialize_params_advertise_workspace_folders_and_identify_root() {
        let fixture = TestDirectory::new("lsp_initialize_workspace_identity");
        let workspace = fixture.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap_or_else(|error| {
            panic!(
                "create workspace directory {}: {error}",
                workspace.display()
            )
        });
        let expected_uri = Url::from_directory_path(
            workspace
                .canonicalize()
                .unwrap_or_else(|error| panic!("canonicalize workspace: {error}")),
        )
        .unwrap_or_else(|()| panic!("workspace {} is not a file URI", workspace.display()));

        let initialize = build_initialize_params(&workspace)
            .unwrap_or_else(|error| panic!("build initialize params: {error}"));

        assert_eq!(
            initialize
                .capabilities
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.workspace_folders),
            Some(true),
            "non-null workspaceFolders require the matching advertised client capability"
        );
        assert_eq!(
            initialize.root_uri.as_ref(),
            Some(&expected_uri),
            "initialize must identify the same workspace root sent in workspaceFolders"
        );
        let folder_uris = initialize.workspace_folders.as_deref().map(|folders| {
            folders
                .iter()
                .map(|folder| folder.uri.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            folder_uris,
            Some(vec![expected_uri]),
            "workspaceFolders must be non-null and contain exactly the identified root"
        );
    }

    #[cfg(unix)]
    fn process_is_running(pid: &str) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .is_ok_and(|output| {
                let state = String::from_utf8_lossy(&output.stdout);

                output.status.success()
                    && !state.trim().is_empty()
                    && !state.trim().starts_with('Z')
            })
    }

    #[cfg(unix)]
    #[test]
    fn kill_switch_stops_a_server_that_never_answers() {
        let fixture = TestDirectory::new("lsp_kill_switch_hung_server");
        let workspace = fixture.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap_or_else(|error| panic!("create workspace: {error}"));
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|error| panic!("canonical workspace: {error}"));
        let pid_file = fixture.path().join("server.pid");
        let server = fixture.path().join("hung-server");
        fs::write(
            &server,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap_or_else(|error| panic!("write hung server: {error}"));
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|error| panic!("mark hung server executable: {error}"));

        let kill_switch = ProviderKillSwitch::default();
        let killer = {
            let kill_switch = kill_switch.clone();
            let pid_file = pid_file.clone();

            thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);

                while fs::read_to_string(&pid_file).map_or(true, |pid| !pid.ends_with('\n'))
                    && std::time::Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }

                kill_switch.kill();
            })
        };
        let started = std::time::Instant::now();
        let launched = RelationshipProvider::launch_executable(
            LspServerProfile::RustAnalyzer,
            Language::Rust,
            workspace,
            server,
            &kill_switch,
        );
        killer
            .join()
            .unwrap_or_else(|_| panic!("kill switch thread panicked"));

        assert!(
            launched.is_err(),
            "a killed server must not become a session"
        );
        assert!(
            started.elapsed() < INITIALIZE_TIMEOUT,
            "the kill switch must interrupt a hung server instead of waiting for its timeout"
        );
        let pid = fs::read_to_string(&pid_file)
            .unwrap_or_else(|error| panic!("read server pid: {error}"));
        assert!(
            !process_is_running(pid.trim()),
            "the killed language server process {} is still running",
            pid.trim()
        );
    }
}
