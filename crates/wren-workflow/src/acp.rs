use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;

const ACP_PROTOCOL_VERSION: u64 = 1;
const COMMAND_CAPACITY: usize = 64;
const WIRE_CAPACITY: usize = 256;
const EVENT_CAPACITY: usize = 512;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOOL_EVIDENCE_BYTES: usize = 128 * 1024;
const MAX_TOOL_DIFFS: usize = 32;

#[derive(Debug, Error)]
pub enum AcpCommandError {
    #[error("ACP command queue is full")]
    Busy,
    #[error("ACP process is no longer running")]
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAuthMethod {
    pub id: Box<str>,
    pub name: Box<str>,
    pub description: Option<Box<str>>,
    pub terminal_arguments: Vec<Box<str>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpInitialize {
    pub protocol_version: u64,
    pub agent_name: Box<str>,
    pub agent_title: Box<str>,
    pub agent_version: Box<str>,
    pub auth_methods: Vec<AcpAuthMethod>,
    pub capabilities: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSessionInfo {
    pub session_id: Box<str>,
    pub cwd: Option<PathBuf>,
    pub title: Option<Box<str>>,
    pub updated_at: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpLocation {
    pub path: PathBuf,
    /// ACP lines are one-based. `None` means the whole file.
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpDiffEvidence {
    pub path: PathBuf,
    pub patch: Box<str>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpToolEvidence {
    pub summary: Box<str>,
    pub diffs: Vec<AcpDiffEvidence>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpSessionUpdate {
    UserMessage {
        message_id: Option<Box<str>>,
        text: Box<str>,
    },
    AgentMessage {
        message_id: Option<Box<str>>,
        text: Box<str>,
    },
    Thought {
        message_id: Option<Box<str>>,
        text: Box<str>,
    },
    ToolCall {
        id: Box<str>,
        title: Box<str>,
        kind: Option<Box<str>>,
        status: Option<Box<str>>,
        evidence: AcpToolEvidence,
        locations: Vec<AcpLocation>,
    },
    ToolCallUpdate {
        id: Box<str>,
        title: Option<Box<str>>,
        kind: Option<Box<str>>,
        status: Option<Box<str>>,
        evidence: AcpToolEvidence,
        locations: Vec<AcpLocation>,
    },
    Plan(Value),
    SessionInfo {
        title: Option<Box<str>>,
    },
    CurrentMode {
        mode_id: Box<str>,
    },
    ConfigOptions(Value),
    AvailableCommands(Value),
    Usage(Value),
    Other(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpClientRequest {
    pub id: Value,
    pub method: Box<str>,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpEvent {
    Starting,
    Initialized(AcpInitialize),
    SessionsListed { sessions: Vec<AcpSessionInfo>, next_cursor: Option<Box<str>> },
    SessionCreated { session_id: Box<str>, config_options: Value },
    SessionLoaded { session_id: Box<str>, config_options: Value },
    SessionResumed { session_id: Box<str>, config_options: Value },
    SessionClosed { session_id: Box<str> },
    PromptFinished { session_id: Box<str>, stop_reason: Option<Box<str>> },
    SessionUpdate { session_id: Box<str>, update: AcpSessionUpdate },
    ClientRequest(AcpClientRequest),
    ProtocolError(Box<str>),
    Exited(Option<i32>),
}

#[derive(Debug)]
enum AcpCommand {
    ListSessions { cwd: Option<PathBuf>, cursor: Option<Box<str>> },
    NewSession { cwd: PathBuf },
    LoadSession { session_id: Box<str>, cwd: PathBuf },
    ResumeSession { session_id: Box<str>, cwd: PathBuf },
    Prompt { session_id: Box<str>, text: Box<str> },
    Cancel { session_id: Box<str> },
    SetConfig { session_id: Box<str>, config_id: Box<str>, value: Value },
    CloseSession { session_id: Box<str> },
    Respond { id: Value, result: Result<Value, (i64, Box<str>)> },
    Shutdown,
}

#[derive(Debug, Clone)]
enum PendingRequest {
    Initialize,
    ListSessions,
    NewSession,
    LoadSession(Box<str>),
    ResumeSession(Box<str>),
    Prompt(Box<str>),
    SetConfig,
    CloseSession(Box<str>),
}

/// A non-blocking handle to one ACP subprocess.
///
/// Process startup, newline-delimited JSON parsing and all writes happen on a
/// dedicated worker. The editor-facing methods use `try_send`, keeping a slow
/// or wedged agent off the physical-input path.
pub struct AcpClient {
    commands: SyncSender<AcpCommand>,
    events: Receiver<AcpEvent>,
}

impl AcpClient {
    pub fn start(program: impl Into<PathBuf>, arguments: Vec<Box<str>>, directory: impl Into<PathBuf>) -> io::Result<Self> {
        let (commands, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (event_tx, events) = mpsc::sync_channel(EVENT_CAPACITY);
        let program = program.into();
        let directory = directory.into();
        thread::Builder::new().name("wren-acp".to_owned()).spawn(move || run_worker(&program, &arguments, &directory, command_rx, &event_tx))?;
        Ok(Self { commands, events })
    }

    pub fn list_sessions(&self, cwd: Option<PathBuf>, cursor: Option<Box<str>>) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::ListSessions { cwd, cursor })
    }

    pub fn new_session(&self, cwd: PathBuf) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::NewSession { cwd })
    }

    pub fn load_session(&self, session_id: impl Into<Box<str>>, cwd: PathBuf) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::LoadSession { session_id: session_id.into(), cwd })
    }

    pub fn resume_session(&self, session_id: impl Into<Box<str>>, cwd: PathBuf) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::ResumeSession { session_id: session_id.into(), cwd })
    }

    pub fn prompt(&self, session_id: impl Into<Box<str>>, text: impl Into<Box<str>>) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::Prompt { session_id: session_id.into(), text: text.into() })
    }

    pub fn cancel(&self, session_id: impl Into<Box<str>>) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::Cancel { session_id: session_id.into() })
    }

    pub fn set_config(&self, session_id: impl Into<Box<str>>, config_id: impl Into<Box<str>>, value: Value) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::SetConfig { session_id: session_id.into(), config_id: config_id.into(), value })
    }

    pub fn close_session(&self, session_id: impl Into<Box<str>>) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::CloseSession { session_id: session_id.into() })
    }

    pub fn respond(&self, id: Value, result: Value) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::Respond { id, result: Ok(result) })
    }

    pub fn respond_error(&self, id: Value, code: i64, message: impl Into<Box<str>>) -> Result<(), AcpCommandError> {
        self.send(AcpCommand::Respond { id, result: Err((code, message.into())) })
    }

    pub fn try_recv(&self) -> Result<AcpEvent, TryRecvError> {
        self.events.try_recv()
    }

    fn send(&self, command: AcpCommand) -> Result<(), AcpCommandError> {
        self.commands.try_send(command).map_err(|error| match error {
            TrySendError::Full(_) => AcpCommandError::Busy,
            TrySendError::Disconnected(_) => AcpCommandError::Disconnected,
        })
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.commands.try_send(AcpCommand::Shutdown);
    }
}

fn run_worker(program: &Path, arguments: &[Box<str>], directory: &Path, commands: Receiver<AcpCommand>, events: &SyncSender<AcpEvent>) {
    let _ = events.send(AcpEvent::Starting);
    match spawn_process(program, arguments, directory) {
        Ok((mut child, stdin, output)) => {
            let (wire_tx, wire_rx) = mpsc::sync_channel(WIRE_CAPACITY);
            let reader_events = events.clone();
            let _ = thread::Builder::new().name("wren-acp-output".to_owned()).spawn(move || read_wire(output, &wire_tx, &reader_events));
            let result = protocol_loop(&mut child, BufWriter::new(stdin), commands, wire_rx, events);
            if let Err(error) = result {
                let _ = events.send(AcpEvent::ProtocolError(error.to_string().into()));
            }
            let status = child.try_wait().ok().flatten().or_else(|| {
                let _ = child.kill();
                child.wait().ok()
            });
            let _ = events.send(AcpEvent::Exited(status.and_then(|status| status.code())));
        }
        Err(error) => {
            let _ = events.send(AcpEvent::ProtocolError(format!("could not start ACP agent: {error}").into()));
            let _ = events.send(AcpEvent::Exited(None));
        }
    }
}

fn spawn_process(program: &Path, arguments: &[Box<str>], directory: &Path) -> io::Result<(Child, ChildStdin, impl Read + Send + 'static)> {
    let mut command = Command::new(program);
    command.args(arguments.iter().map(AsRef::<str>::as_ref)).current_dir(directory).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("ACP stdin pipe missing"))?;
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("ACP stdout pipe missing"))?;
    if let Some(stderr) = child.stderr.take() {
        let _ = thread::Builder::new().name("wren-acp-stderr".to_owned()).spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buffer = [0_u8; 8192];
            while reader.read(&mut buffer).is_ok_and(|read| read != 0) {}
        });
    }
    Ok((child, stdin, stdout))
}

fn protocol_loop(
    child: &mut Child,
    mut input: BufWriter<ChildStdin>,
    commands: Receiver<AcpCommand>,
    wire: Receiver<Value>,
    events: &SyncSender<AcpEvent>,
) -> io::Result<()> {
    let mut next_id = 1_u64;
    let mut pending = BTreeMap::new();
    write_request(&mut input, next_id, "initialize", initialize_params())?;
    pending.insert(next_id, PendingRequest::Initialize);
    next_id = next_id.saturating_add(1);
    loop {
        let mut progressed = false;
        for _ in 0..64 {
            match wire.try_recv() {
                Ok(message) => {
                    progressed = true;
                    handle_message(message, &mut pending, events)?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        for _ in 0..32 {
            match commands.try_recv() {
                Ok(AcpCommand::Shutdown) | Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(command) => {
                    progressed = true;
                    write_command(command, &mut input, &mut pending, &mut next_id)?;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        if !progressed {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientCapabilities": {
            "fs": { "readTextFile": true, "writeTextFile": false },
            "terminal": false,
            "auth": { "terminal": true },
            "session": { "configOptions": { "boolean": {} } }
        },
        "clientInfo": { "name": "wren", "title": "Wren Editor", "version": env!("CARGO_PKG_VERSION") }
    })
}

fn write_command(command: AcpCommand, input: &mut impl Write, pending: &mut BTreeMap<u64, PendingRequest>, next_id: &mut u64) -> io::Result<()> {
    if let AcpCommand::Respond { id, result } = command {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
        };
        return write_line(input, &message);
    }
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let (method, params, kind) = match command {
        AcpCommand::ListSessions { cwd, cursor } => {
            ("session/list", json!({ "cwd": cwd.map(|path| path.to_string_lossy().into_owned()), "cursor": cursor }), PendingRequest::ListSessions)
        }
        AcpCommand::NewSession { cwd } => ("session/new", json!({ "cwd": cwd.to_string_lossy(), "mcpServers": [] }), PendingRequest::NewSession),
        AcpCommand::LoadSession { session_id, cwd } => {
            ("session/load", json!({ "sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": [] }), PendingRequest::LoadSession(session_id))
        }
        AcpCommand::ResumeSession { session_id, cwd } => {
            ("session/resume", json!({ "sessionId": session_id, "cwd": cwd.to_string_lossy(), "mcpServers": [] }), PendingRequest::ResumeSession(session_id))
        }
        AcpCommand::Prompt { session_id, text } => {
            ("session/prompt", json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] }), PendingRequest::Prompt(session_id))
        }
        AcpCommand::Cancel { session_id } => {
            return write_line(input, &json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session_id } }));
        }
        AcpCommand::SetConfig { session_id, config_id, value } => {
            ("session/set_config_option", json!({ "sessionId": session_id, "configId": config_id, "value": value }), PendingRequest::SetConfig)
        }
        AcpCommand::CloseSession { session_id } => ("session/close", json!({ "sessionId": session_id }), PendingRequest::CloseSession(session_id)),
        AcpCommand::Respond { .. } | AcpCommand::Shutdown => return Ok(()),
    };
    write_request(input, id, method, params)?;
    pending.insert(id, kind);
    Ok(())
}

fn write_request(input: &mut impl Write, id: u64, method: &str, params: Value) -> io::Result<()> {
    write_line(input, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
}

fn write_line(input: &mut impl Write, message: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *input, message)?;
    input.write_all(b"\n")?;
    input.flush()
}

fn read_wire(output: impl Read, wire: &SyncSender<Value>, events: &SyncSender<AcpEvent>) {
    let mut reader = BufReader::new(output);
    'messages: loop {
        let mut bytes = Vec::with_capacity(4096);
        let mut overflow = false;
        loop {
            let available = match reader.fill_buf() {
                Ok(available) => available,
                Err(error) => {
                    let _ = events.send(AcpEvent::ProtocolError(format!("ACP output failed: {error}").into()));
                    return;
                }
            };
            if available.is_empty() {
                if bytes.is_empty() && !overflow {
                    return;
                }
                break;
            }
            let take = available.iter().position(|byte| *byte == b'\n').map_or(available.len(), |index| index + 1);
            if !overflow {
                let keep = take.min(MAX_LINE_BYTES.saturating_add(1).saturating_sub(bytes.len()));
                bytes.extend_from_slice(&available[..keep]);
                overflow = bytes.len() > MAX_LINE_BYTES || keep < take;
            }
            let ended = take > 0 && available[take - 1] == b'\n';
            reader.consume(take);
            if ended {
                break;
            }
        }
        if overflow {
            let _ = events.send(AcpEvent::ProtocolError("ACP message exceeds the 8 MiB limit".into()));
            continue 'messages;
        }
        match serde_json::from_slice(&bytes) {
            Ok(message) => {
                if wire.send(message).is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = events.send(AcpEvent::ProtocolError(format!("invalid ACP JSON: {error}").into()));
            }
        }
    }
}

fn handle_message(message: Value, pending: &mut BTreeMap<u64, PendingRequest>, events: &SyncSender<AcpEvent>) -> io::Result<()> {
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method == "session/update" {
            if let Some((session_id, update)) = parse_session_update(&params) {
                send_event(events, AcpEvent::SessionUpdate { session_id, update })?;
            }
        } else if let Some(id) = message.get("id").cloned() {
            send_event(events, AcpEvent::ClientRequest(AcpClientRequest { id, method: method.into(), params }))?;
        }
        return Ok(());
    }
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(kind) = pending.remove(&id) else {
        return Ok(());
    };
    if let Some(error) = message.get("error") {
        return send_event(events, AcpEvent::ProtocolError(format!("ACP request failed: {error}").into()));
    }
    let result = message.get("result").cloned().unwrap_or(Value::Null);
    let event = match kind {
        PendingRequest::Initialize => AcpEvent::Initialized(parse_initialize(&result)),
        PendingRequest::ListSessions => {
            let sessions = result.get("sessions").and_then(Value::as_array).into_iter().flatten().filter_map(parse_session_info).collect();
            let next_cursor = string_field(&result, "nextCursor");
            AcpEvent::SessionsListed { sessions, next_cursor }
        }
        PendingRequest::NewSession => AcpEvent::SessionCreated {
            session_id: string_field(&result, "sessionId").unwrap_or_else(|| "unknown".into()),
            config_options: result.get("configOptions").cloned().unwrap_or(Value::Null),
        },
        PendingRequest::LoadSession(session_id) => {
            AcpEvent::SessionLoaded { session_id, config_options: result.get("configOptions").cloned().unwrap_or(Value::Null) }
        }
        PendingRequest::ResumeSession(session_id) => {
            AcpEvent::SessionResumed { session_id, config_options: result.get("configOptions").cloned().unwrap_or(Value::Null) }
        }
        PendingRequest::Prompt(session_id) => AcpEvent::PromptFinished { session_id, stop_reason: string_field(&result, "stopReason") },
        PendingRequest::SetConfig => return Ok(()),
        PendingRequest::CloseSession(session_id) => AcpEvent::SessionClosed { session_id },
    };
    send_event(events, event)
}

fn send_event(events: &SyncSender<AcpEvent>, event: AcpEvent) -> io::Result<()> {
    events.send(event).map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "ACP event receiver closed"))
}

fn parse_initialize(value: &Value) -> AcpInitialize {
    let info = value.get("agentInfo").unwrap_or(&Value::Null);
    let auth_methods = value
        .get("authMethods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|method| {
            Some(AcpAuthMethod {
                id: string_field(method, "id")?,
                name: string_field(method, "name").unwrap_or_else(|| "Authentication".into()),
                description: string_field(method, "description"),
                terminal_arguments: method
                    .get("args")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(Box::<str>::from)
                    .collect(),
            })
        })
        .collect();
    AcpInitialize {
        protocol_version: value.get("protocolVersion").and_then(Value::as_u64).unwrap_or_default(),
        agent_name: string_field(info, "name").unwrap_or_else(|| "agent".into()),
        agent_title: string_field(info, "title").unwrap_or_else(|| "Agent".into()),
        agent_version: string_field(info, "version").unwrap_or_default(),
        auth_methods,
        capabilities: value.get("agentCapabilities").cloned().unwrap_or(Value::Null),
    }
}

fn parse_session_info(value: &Value) -> Option<AcpSessionInfo> {
    Some(AcpSessionInfo {
        session_id: string_field(value, "sessionId")?,
        cwd: string_field(value, "cwd").map(|path| PathBuf::from(path.as_ref())),
        title: string_field(value, "title"),
        updated_at: string_field(value, "updatedAt"),
    })
}

fn parse_session_update(params: &Value) -> Option<(Box<str>, AcpSessionUpdate)> {
    let session_id = string_field(params, "sessionId")?;
    let raw = params.get("update")?.clone();
    let kind = raw.get("sessionUpdate").and_then(Value::as_str).unwrap_or_default();
    let text = || content_text(raw.get("content"));
    let message_id = || string_field(&raw, "messageId");
    let update = match kind {
        "user_message_chunk" => AcpSessionUpdate::UserMessage { message_id: message_id(), text: text().into() },
        "agent_message_chunk" => AcpSessionUpdate::AgentMessage { message_id: message_id(), text: text().into() },
        "agent_thought_chunk" => AcpSessionUpdate::Thought { message_id: message_id(), text: text().into() },
        "tool_call" => AcpSessionUpdate::ToolCall {
            id: string_field(&raw, "toolCallId").unwrap_or_else(|| "tool".into()),
            title: string_field(&raw, "title").unwrap_or_else(|| "Tool".into()),
            kind: string_field(&raw, "kind"),
            status: string_field(&raw, "status"),
            evidence: parse_tool_evidence(&raw),
            locations: parse_locations(&raw),
        },
        "tool_call_update" => AcpSessionUpdate::ToolCallUpdate {
            id: string_field(&raw, "toolCallId").unwrap_or_else(|| "tool".into()),
            title: string_field(&raw, "title"),
            kind: string_field(&raw, "kind"),
            status: string_field(&raw, "status"),
            evidence: parse_tool_evidence(&raw),
            locations: parse_locations(&raw),
        },
        "plan" => AcpSessionUpdate::Plan(raw),
        "session_info_update" => AcpSessionUpdate::SessionInfo { title: string_field(&raw, "title") },
        "current_mode_update" => AcpSessionUpdate::CurrentMode { mode_id: string_field(&raw, "currentModeId").unwrap_or_default() },
        "config_option_update" => AcpSessionUpdate::ConfigOptions(raw),
        "available_commands_update" => AcpSessionUpdate::AvailableCommands(raw),
        "usage_update" => AcpSessionUpdate::Usage(raw),
        _ => AcpSessionUpdate::Other(raw),
    };
    Some((session_id, update))
}

fn parse_tool_evidence(value: &Value) -> AcpToolEvidence {
    let mut summary = String::new();
    let mut diffs = Vec::new();
    let mut evidence_bytes = 0_usize;
    for item in value.get("content").and_then(Value::as_array).into_iter().flatten() {
        match item.get("type").and_then(Value::as_str) {
            Some("content") => {
                let text = content_text(item.get("content"));
                let diff_bytes = evidence_bytes.saturating_sub(summary.len());
                append_evidence(&mut summary, &text, MAX_TOOL_EVIDENCE_BYTES.saturating_sub(diff_bytes));
                evidence_bytes = summary.len().saturating_add(diffs.iter().map(|diff: &AcpDiffEvidence| diff.patch.len()).sum::<usize>());
            }
            Some("diff") if diffs.len() < MAX_TOOL_DIFFS => {
                let Some(path) = string_field(item, "path") else { continue };
                let old_text = item.get("oldText").and_then(Value::as_str).unwrap_or_default();
                let new_text = item.get("newText").and_then(Value::as_str).unwrap_or_default();
                let remaining = MAX_TOOL_EVIDENCE_BYTES.saturating_sub(evidence_bytes);
                if remaining == 0 {
                    break;
                }
                let patch = render_diff_evidence(old_text, new_text, remaining);
                evidence_bytes = evidence_bytes.saturating_add(patch.len());
                diffs.push(AcpDiffEvidence { path: PathBuf::from(path.as_ref()), patch: patch.into() });
            }
            Some("terminal") => {
                let diff_bytes = evidence_bytes.saturating_sub(summary.len());
                append_evidence(&mut summary, "terminal output", MAX_TOOL_EVIDENCE_BYTES.saturating_sub(diff_bytes));
                evidence_bytes = summary.len().saturating_add(diffs.iter().map(|diff: &AcpDiffEvidence| diff.patch.len()).sum::<usize>());
            }
            _ => {}
        }
        if evidence_bytes >= MAX_TOOL_EVIDENCE_BYTES {
            break;
        }
    }
    AcpToolEvidence { summary: summary.into(), diffs }
}

fn render_diff_evidence(old_text: &str, new_text: &str, limit: usize) -> String {
    let old_lines = old_text.split_inclusive('\n').collect::<Vec<_>>();
    let new_lines = new_text.split_inclusive('\n').collect::<Vec<_>>();
    let mut patch = String::new();
    for hunk in crate::git_hunks(old_text, new_text) {
        let before_start = usize::try_from(hunk.before.start).unwrap_or(usize::MAX).min(old_lines.len());
        let before_end = usize::try_from(hunk.before.end).unwrap_or(usize::MAX).min(old_lines.len());
        let after_start = usize::try_from(hunk.after.start).unwrap_or(usize::MAX).min(new_lines.len());
        let after_end = usize::try_from(hunk.after.end).unwrap_or(usize::MAX).min(new_lines.len());
        append_evidence(
            &mut patch,
            &format!("@@ -{},{} +{},{} @@", before_start + 1, before_end.saturating_sub(before_start), after_start + 1, after_end.saturating_sub(after_start)),
            limit,
        );
        for line in &old_lines[before_start..before_end] {
            append_evidence(&mut patch, &format!("-{line}"), limit);
        }
        for line in &new_lines[after_start..after_end] {
            append_evidence(&mut patch, &format!("+{line}"), limit);
        }
        if patch.len() >= limit {
            break;
        }
    }
    patch
}

fn append_evidence(output: &mut String, text: &str, limit: usize) {
    const TRUNCATED: &str = "\n… truncated …";
    if text.is_empty() || output.len() >= limit {
        return;
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let available = limit.saturating_sub(output.len());
    let mut end = text.len().min(available);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&text[..end]);
    if end < text.len() && output.len().saturating_add(TRUNCATED.len()) <= limit {
        output.push_str(TRUNCATED);
    }
}

fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
        None => String::new(),
    }
}

fn parse_locations(value: &Value) -> Vec<AcpLocation> {
    value
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|location| {
            let path = string_field(location, "path")?;
            let line = location.get("line").and_then(Value::as_u64).and_then(|line| u32::try_from(line).ok());
            Some(AcpLocation { path: PathBuf::from(path.as_ref()), line })
        })
        .collect()
}

fn string_field(value: &Value, key: &str) -> Option<Box<str>> {
    value.get(key).and_then(Value::as_str).map(Box::<str>::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_follow_locations_from_tool_updates() {
        let params = json!({
            "sessionId": "one",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "edit-1",
                "title": "Edit source",
                "status": "completed",
                "locations": [
                    { "path": "/workspace/src/lib.rs", "line": 42 },
                    { "path": "/workspace/Cargo.toml" }
                ]
            }
        });
        let (_, update) = parse_session_update(&params).expect("session update");
        let AcpSessionUpdate::ToolCallUpdate { locations, .. } = update else { panic!("wrong update") };
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].line, Some(42));
        assert_eq!(locations[1].line, None);
    }

    #[test]
    fn parses_bounded_tool_text_and_semantic_diff_evidence() {
        let params = json!({
            "sessionId": "one",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "edit-1",
                "kind": "edit",
                "status": "completed",
                "content": [
                    { "type": "content", "content": { "type": "text", "text": "updated the cursor invariant" } },
                    { "type": "diff", "path": "/workspace/src/lib.rs", "oldText": "fn old() {}\n", "newText": "fn new() {}\n" }
                ]
            }
        });
        let (_, update) = parse_session_update(&params).expect("session update");
        let AcpSessionUpdate::ToolCallUpdate { kind, evidence, .. } = update else { panic!("wrong update") };
        assert_eq!(kind.as_deref(), Some("edit"));
        assert_eq!(evidence.summary.as_ref(), "updated the cursor invariant");
        assert_eq!(evidence.diffs.len(), 1);
        assert_eq!(evidence.diffs[0].path, PathBuf::from("/workspace/src/lib.rs"));
        assert!(evidence.diffs[0].patch.contains("-fn old() {}"));
        assert!(evidence.diffs[0].patch.contains("+fn new() {}"));
        assert!(evidence.summary.len() + evidence.diffs.iter().map(|diff| diff.patch.len()).sum::<usize>() <= MAX_TOOL_EVIDENCE_BYTES);
    }

    #[test]
    fn message_ids_survive_for_replay_chunk_coalescing() {
        let params = json!({
            "sessionId": "one",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "messageId": "reason-7",
                "content": { "type": "text", "text": "preserve viewport ownership" }
            }
        });
        let (_, update) = parse_session_update(&params).expect("session update");
        let AcpSessionUpdate::Thought { message_id, text } = update else { panic!("wrong update") };
        assert_eq!(message_id.as_deref(), Some("reason-7"));
        assert_eq!(text.as_ref(), "preserve viewport ownership");
    }

    #[test]
    fn unknown_updates_are_preserved_for_forward_compatibility() {
        let params = json!({ "sessionId": "one", "update": { "sessionUpdate": "future_update", "answer": 42 } });
        let (_, update) = parse_session_update(&params).expect("session update");
        let AcpSessionUpdate::Other(raw) = update else { panic!("wrong update") };
        assert_eq!(raw["answer"], 42);
    }

    #[test]
    fn initialize_advertises_only_protocol_v1_and_editor_owned_services() {
        let params = initialize_params();
        assert_eq!(params["protocolVersion"], 1);
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], true);
        assert_eq!(params["clientCapabilities"]["fs"]["writeTextFile"], false);
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert_eq!(params["clientCapabilities"]["auth"]["terminal"], true);
    }

    #[test]
    fn interleaved_session_updates_keep_their_identity() {
        let (events_tx, events_rx) = mpsc::sync_channel(4);
        let mut pending = BTreeMap::new();
        for session_id in ["alpha", "beta"] {
            handle_message(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": session_id, "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": session_id } } }
                }),
                &mut pending,
                &events_tx,
            )
            .expect("handle update");
        }
        for expected in ["alpha", "beta"] {
            let AcpEvent::SessionUpdate { session_id, update: AcpSessionUpdate::AgentMessage { text, .. } } = events_rx.recv().expect("event") else {
                panic!("wrong event")
            };
            assert_eq!(session_id.as_ref(), expected);
            assert_eq!(text.as_ref(), expected);
        }
    }

    #[test]
    fn installed_omp_negotiates_v1_and_lists_sessions_without_creating_one() {
        let Some(program) =
            std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|directory| directory.join("omp")).find(|candidate| candidate.is_file()))
        else {
            return;
        };
        let directory = tempfile::tempdir().expect("temporary workspace");
        let client = AcpClient::start(program, vec!["acp".into()], directory.path()).expect("start omp acp");
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut initialized = false;
        let mut listed = false;
        while std::time::Instant::now() < deadline && !listed {
            match client.try_recv() {
                Ok(AcpEvent::Initialized(info)) => {
                    assert_eq!(info.protocol_version, 1);
                    assert_eq!(info.agent_name.as_ref(), "oh-my-pi");
                    initialized = true;
                    client.list_sessions(Some(directory.path().to_path_buf()), None).expect("list sessions");
                }
                Ok(AcpEvent::SessionsListed { .. }) => listed = true,
                Ok(AcpEvent::ProtocolError(error)) => panic!("OMP ACP error: {error}"),
                Ok(_) | Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(2)),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        assert!(initialized, "OMP did not initialize within the ACP startup bound");
        assert!(listed, "OMP did not list sessions within the ACP startup bound");
    }

    #[test]
    fn bounded_worker_round_trips_initialize_and_list_with_a_stdio_peer() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let script = r#"
IFS= read -r initialize
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"fake","title":"Fake","version":"1"},"authMethods":[],"agentCapabilities":{"sessionCapabilities":{"list":{}}}}}'
IFS= read -r list
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"stored","cwd":"/tmp","title":"Stored"}]}}'
"#;
        let client = AcpClient::start("sh", vec!["-c".into(), script.into()], directory.path()).expect("start fake ACP peer");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut initialized = false;
        let mut listed = false;
        while std::time::Instant::now() < deadline && !listed {
            match client.try_recv() {
                Ok(AcpEvent::Initialized(info)) => {
                    assert_eq!(info.agent_name.as_ref(), "fake");
                    initialized = true;
                    client.list_sessions(None, None).expect("list sessions");
                }
                Ok(AcpEvent::SessionsListed { sessions, .. }) => {
                    assert_eq!(sessions.len(), 1);
                    assert_eq!(sessions[0].session_id.as_ref(), "stored");
                    listed = true;
                }
                Ok(AcpEvent::ProtocolError(error)) => panic!("fake ACP error: {error}"),
                Ok(_) | Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(1)),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        assert!(initialized && listed);
    }

    #[test]
    fn oversized_wire_line_is_rejected_without_entering_the_message_queue() {
        let mut input = vec![b'x'; MAX_LINE_BYTES + 1024];
        input.push(b'\n');
        let (wire_tx, wire_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::sync_channel(1);
        read_wire(std::io::Cursor::new(input), &wire_tx, &event_tx);
        assert!(matches!(wire_rx.try_recv(), Err(TryRecvError::Empty | TryRecvError::Disconnected)));
        assert!(matches!(event_rx.recv().expect("protocol error"), AcpEvent::ProtocolError(error) if error.contains("8 MiB")));
    }
}
