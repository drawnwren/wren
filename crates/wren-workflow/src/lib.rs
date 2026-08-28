#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod acp;

pub use acp::{
    AcpAuthMethod, AcpClient, AcpClientRequest, AcpCommandError, AcpDiffEvidence, AcpEvent, AcpInitialize, AcpLocation, AcpSessionInfo, AcpSessionUpdate,
    AcpToolEvidence,
};

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

use imara_diff::{Algorithm, Diff, InternedInput};
pub use ls_types::{Position as LspPosition, Range as LspRange, TextEdit as LspTextEdit};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
#[cfg(test)]
use serde::{Deserialize, Serialize};
use thiserror::Error;
pub use vt100::{Color as TerminalColor, Screen as TerminalSurface};
use wren_position::utf16_position_to_byte;
#[cfg(test)]
use wren_types::{Bias, DocumentMutation, ExpectedTarget, FileIdentity, LeaseEpoch, ResourceOp, SemanticGroupId, SemanticGroupKind, WorkspaceTransaction};
use wren_types::{DocumentId, DocumentRevision, Edit, Transaction};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub program: PathBuf,
    pub arguments: Vec<Box<str>>,
    pub environment: BTreeMap<Box<str>, Box<str>>,
    pub max_output_bytes: usize,
}

impl TaskSpec {
    #[must_use]
    pub fn persisted(program: impl Into<PathBuf>, arguments: Vec<Box<str>>, environment: BTreeMap<Box<str>, Box<str>>, max_output_bytes: usize) -> Self {
        Self { program: program.into(), arguments, environment, max_output_bytes }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutput {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub cancelled: bool,
}

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("workflow I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("PTY operation failed: {0}")]
    Pty(String),
    #[cfg(test)]
    #[error("DAP frame is malformed: {0}")]
    Dap(Box<str>),
    #[error("JSON protocol failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("provider result targets revision {actual:?}, expected {expected:?}")]
    StaleRevision { expected: DocumentRevision, actual: DocumentRevision },
    #[error("structural or AI edit could not be mapped through intervening changes")]
    Unmappable,
    #[error("task program is not trusted or executable")]
    UntrustedTask,
    #[error("invalid semantic transaction: {0}")]
    Transaction(Box<str>),
    #[cfg(test)]
    #[error("structural search failed: {0}")]
    Structural(Box<str>),
    #[error("workflow process exited unsuccessfully: {0}")]
    ProcessFailed(Box<str>),
    #[error("workflow process was cancelled")]
    Cancelled,
    #[error("LSP position {line}:{character} is outside the document")]
    InvalidLspPosition { line: u32, character: u32 },
}

pub struct TaskSupervisor {
    trusted: bool,
}

fn task_command(spec: &TaskSpec) -> Command {
    let mut command = Command::new(&spec.program);
    command
        .args(spec.arguments.iter().map(AsRef::<str>::as_ref))
        .env_clear()
        .envs(spec.environment.iter().map(|(name, value)| (name.as_ref(), value.as_ref())));
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    command
}

impl TaskSupervisor {
    #[must_use]
    pub const fn new(trusted: bool) -> Self {
        Self { trusted }
    }

    #[cfg(test)]
    fn run(&self, spec: &TaskSpec) -> Result<TaskOutput, WorkflowError> {
        self.run_until_cancelled(spec, || false)
    }

    pub fn run_until_cancelled(&self, spec: &TaskSpec, is_cancelled: impl Fn() -> bool) -> Result<TaskOutput, WorkflowError> {
        self.run_captured(spec, None, is_cancelled)
    }

    fn run_captured(&self, spec: &TaskSpec, input: Option<&[u8]>, is_cancelled: impl Fn() -> bool) -> Result<TaskOutput, WorkflowError> {
        if !self.trusted {
            return Err(WorkflowError::UntrustedTask);
        }
        let mut command = task_command(spec);
        command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let input_writer = input
            .map(|input| {
                let mut stdin = child.stdin.take().ok_or_else(|| io::Error::other("task stdin pipe missing"))?;
                let input = input.to_vec();
                Ok::<_, io::Error>(thread::spawn(move || -> io::Result<()> {
                    stdin.write_all(&input)?;
                    stdin.flush()
                }))
            })
            .transpose()?;
        let limit = spec.max_output_bytes.max(1);
        let stdout = child.stdout.take().ok_or_else(|| io::Error::other("task stdout pipe missing"))?;
        let stderr = child.stderr.take().ok_or_else(|| io::Error::other("task stderr pipe missing"))?;
        let stdout_reader = thread::spawn(move || read_bounded(stdout, limit));
        let stderr_reader = thread::spawn(move || read_bounded(stderr, limit));
        let mut cancelled = false;
        let mut terminated_at = None;
        let status = loop {
            if is_cancelled() && !cancelled {
                cancelled = true;
                signal_process_group(&mut child, false)?;
                terminated_at = Some(Instant::now());
            }
            if terminated_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(250)) {
                signal_process_group(&mut child, true)?;
                terminated_at = None;
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let (stdout, stdout_truncated) = stdout_reader.join().map_err(|_| io::Error::other("task stdout reader panicked"))??;
        let (stderr, stderr_truncated) = stderr_reader.join().map_err(|_| io::Error::other("task stderr reader panicked"))??;
        if let Some(writer) = input_writer {
            writer.join().map_err(|_| io::Error::other("task input writer panicked"))??;
        }
        Ok(TaskOutput { status: status.code(), stdout, stderr, truncated: stdout_truncated || stderr_truncated, cancelled })
    }
}

fn read_bounded(mut reader: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0_u8; 8 * 1024];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(kept.len());
        let take = read.min(remaining);
        kept.extend_from_slice(&buffer[..take]);
        truncated |= take < read;
    }
    Ok((kept, truncated))
}

fn signal_process_group(child: &mut std::process::Child, force: bool) -> io::Result<()> {
    signal_process_group_id(child.id(), force)
}

fn signal_process_group_id(process_group: u32, force: bool) -> io::Result<()> {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let process_group = i32::try_from(process_group).map(Pid::from_raw).map_err(|_| io::Error::other("task process ID exceeds platform range"))?;
    let signal = if force { Signal::SIGKILL } else { Signal::SIGTERM };
    match killpg(process_group, signal) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Live PTY session. Output is drained continuously on a background thread,
/// then applied to the vt100 surface only when the client polls it.
const PTY_SCROLLBACK_ROWS: usize = 1_000;

pub struct PtySession {
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    output: mpsc::Receiver<Vec<u8>>,
    terminal: vt100::Parser,
    bytes_read: usize,
    pending_exit_code: Option<u32>,
    exit_code: Option<u32>,
}

impl PtySession {
    pub fn spawn_in(program: &str, arguments: &[&str], rows: u16, columns: u16, directory: &Path) -> Result<Self, WorkflowError> {
        Self::spawn_with_directory(program, arguments, rows, columns, Some(directory), None)
    }

    pub fn spawn_in_with_environment(
        program: &str,
        arguments: &[&str],
        rows: u16,
        columns: u16,
        directory: &Path,
        environment: &BTreeMap<Box<str>, Box<str>>,
    ) -> Result<Self, WorkflowError> {
        Self::spawn_with_directory(program, arguments, rows, columns, Some(directory), Some(environment))
    }

    fn spawn_with_directory(
        program: &str,
        arguments: &[&str],
        rows: u16,
        columns: u16,
        directory: Option<&Path>,
        environment: Option<&BTreeMap<Box<str>, Box<str>>>,
    ) -> Result<Self, WorkflowError> {
        let pair = native_pty_system()
            .openpty(PtySize { rows, cols: columns, pixel_width: 0, pixel_height: 0 })
            .map_err(|error| WorkflowError::Pty(format!("open failed: {error}")))?;
        let mut command = CommandBuilder::new(resolve_pty_program(program));
        command.args(arguments);
        if std::env::var_os("TERM").is_none() {
            command.env("TERM", "xterm-256color");
        }
        if let Some(environment) = environment {
            for (name, value) in environment {
                command.env(name.as_ref(), value.as_ref());
            }
        }
        if let Some(directory) = directory {
            command.cwd(directory);
        }
        let child = pair.slave.spawn_command(command).map_err(|error| WorkflowError::Pty(format!("spawn failed: {error}")))?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|error| WorkflowError::Pty(error.to_string()))?;
        let writer = pair.master.take_writer().map_err(|error| WorkflowError::Pty(error.to_string()))?;
        let (sender, output) = mpsc::sync_channel(32);
        thread::Builder::new()
            .name("wren-pty-output".to_owned())
            .spawn(move || {
                let mut buffer = [0_u8; 8 * 1024];
                while let Ok(read) = reader.read(&mut buffer) {
                    if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            })
            .map_err(WorkflowError::Io)?;
        Ok(Self {
            master: pair.master,
            writer,
            child,
            output,
            terminal: vt100::Parser::new(rows, columns, PTY_SCROLLBACK_ROWS),
            bytes_read: 0,
            pending_exit_code: None,
            exit_code: None,
        })
    }

    pub fn send_input(&mut self, bytes: &[u8]) -> Result<(), WorkflowError> {
        self.writer.write_all(bytes)?;
        self.writer.flush()?;
        Ok(())
    }
    /// Moves the rendered terminal viewport through retained primary-screen
    /// history. Negative lines scroll toward older output; positive lines
    /// return toward the live screen.
    pub fn scroll_viewport(&mut self, lines: isize) -> bool {
        let current = self.terminal.screen().scrollback();
        let requested = if lines.is_negative() { current.saturating_add(lines.unsigned_abs()) } else { current.saturating_sub(lines.unsigned_abs()) };
        self.terminal.screen_mut().set_scrollback(requested);
        self.terminal.screen().scrollback() != current
    }

    pub fn return_viewport_to_live(&mut self) -> bool {
        let changed = self.terminal.screen().scrollback() != 0;
        self.terminal.screen_mut().set_scrollback(0);
        changed
    }

    pub fn resize(&mut self, rows: u16, columns: u16) -> Result<(), WorkflowError> {
        self.master.resize(PtySize { rows, cols: columns, pixel_width: 0, pixel_height: 0 }).map_err(|error| WorkflowError::Pty(error.to_string()))?;
        self.terminal.screen_mut().set_size(rows, columns);
        Ok(())
    }

    pub fn poll(&mut self) -> Result<bool, WorkflowError> {
        let mut changed = false;
        let output_closed = loop {
            match self.output.try_recv() {
                Ok(bytes) => {
                    self.bytes_read = self.bytes_read.saturating_add(bytes.len());
                    self.terminal.process(&bytes);
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => break false,
                Err(mpsc::TryRecvError::Disconnected) => break true,
            }
        };
        if self.pending_exit_code.is_none()
            && let Some(status) = self.child.try_wait()?
        {
            self.pending_exit_code = Some(status.exit_code());
        }
        if output_closed
            && self.exit_code.is_none()
            && let Some(code) = self.pending_exit_code.take()
        {
            self.exit_code = Some(code);
            changed = true;
        }
        Ok(changed)
    }

    #[must_use]
    pub fn surface(&self) -> &TerminalSurface {
        self.terminal.screen()
    }

    #[must_use]
    pub const fn bytes_read(&self) -> usize {
        self.bytes_read
    }

    pub const fn exit_code(&self) -> Option<u32> {
        self.exit_code
    }

    #[cfg(test)]
    pub fn terminate(&mut self) -> Result<(), WorkflowError> {
        self.child.kill()?;
        Ok(())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.exit_code.is_none() {
            let _ = self.child.kill();
        }
    }
}

fn resolve_pty_program(program: &str) -> PathBuf {
    let direct = PathBuf::from(program);
    if Path::new(program).is_absolute() || program.contains(std::path::MAIN_SEPARATOR) {
        return direct;
    }
    std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|directory| directory.join(program)).find(|candidate| is_executable_file(candidate)))
        .unwrap_or(direct)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DapMessage {
    pub seq: u64,
    #[serde(flatten)]
    pub body: serde_json::Value,
}

struct FramedProcess {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    max_frame_bytes: usize,
    cancellation: Option<ProcessCancellation>,
}

struct ProcessCancellation {
    stopped: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl ProcessCancellation {
    fn start(process_group: u32, cancelled: Arc<AtomicBool>) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_stopped = Arc::clone(&stopped);
        let join = thread::spawn(move || {
            while !thread_stopped.load(Ordering::Acquire) {
                if cancelled.load(Ordering::Acquire) {
                    let _ = signal_process_group_id(process_group, true);
                    return;
                }
                thread::park_timeout(Duration::from_millis(2));
            }
        });
        Self { stopped, join: Some(join) }
    }

    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            join.thread().unpark();
            let _ = join.join();
        }
    }
}

impl FramedProcess {
    fn spawn(spec: &TaskSpec, trusted: bool, protocol: &str, limit: usize) -> Result<Self, WorkflowError> {
        Self::spawn_with_cancellation(spec, trusted, protocol, limit, None)
    }

    fn spawn_with_cancellation(
        spec: &TaskSpec,
        trusted: bool,
        protocol: &str,
        limit: usize,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<Self, WorkflowError> {
        if !trusted {
            return Err(WorkflowError::UntrustedTask);
        }
        let mut command = background_protocol_command(spec);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let input = child.stdin.take().ok_or_else(|| io::Error::other(format!("{protocol} stdin pipe missing")))?;
        let output = child.stdout.take().ok_or_else(|| io::Error::other(format!("{protocol} stdout pipe missing")))?;
        if let Some(stderr) = child.stderr.take() {
            thread::Builder::new().name(format!("wren-{}-stderr", protocol.to_ascii_lowercase())).spawn(move || {
                let _ = read_bounded(stderr, 1024 * 1024);
            })?;
        }
        let cancellation = cancelled.map(|cancelled| ProcessCancellation::start(child.id(), cancelled));
        Ok(Self { child, input: BufWriter::new(input), output: BufReader::new(output), max_frame_bytes: limit.max(1), cancellation })
    }

    fn write_body(&mut self, body: &[u8], error: impl FnOnce(&'static str) -> WorkflowError) -> Result<(), WorkflowError> {
        if body.len() > self.max_frame_bytes {
            return Err(error("outbound frame exceeds limit"));
        }
        write!(self.input, "Content-Length: {}\r\n\r\n", body.len())?;
        self.input.write_all(body)?;
        self.input.flush()?;
        Ok(())
    }

    fn read_body(&mut self, error: impl Fn(&'static str) -> WorkflowError) -> Result<Vec<u8>, WorkflowError> {
        let mut content_length = None;
        let mut header_bytes = 0_usize;
        loop {
            let mut line = String::new();
            if self.output.read_line(&mut line)? == 0 {
                return Err(error("peer closed its output"));
            }
            header_bytes = header_bytes.saturating_add(line.len());
            if header_bytes > 16 * 1024 {
                return Err(error("header exceeds limit"));
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some(value) = line.trim_end_matches(['\r', '\n']).strip_prefix("Content-Length:") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
        let length = content_length.ok_or_else(|| error("missing Content-Length"))?;
        if length > self.max_frame_bytes {
            return Err(error("inbound frame exceeds limit"));
        }
        let mut body = vec![0_u8; length];
        self.output.read_exact(&mut body)?;
        Ok(body)
    }

    #[cfg(test)]
    fn terminate(&mut self) -> Result<(), WorkflowError> {
        signal_process_group(&mut self.child, true)?;
        let _ = self.child.wait()?;
        Ok(())
    }
}

fn background_protocol_command(spec: &TaskSpec) -> Command {
    // Language servers and debug adapters are throughput-oriented derived
    // work. Lower the process (and therefore its descendants) independently of
    // the spawning thread so server startup cannot preempt interactive frames.
    for nice in [Path::new("/usr/bin/nice"), Path::new("/bin/nice")] {
        if nice.is_file() {
            let mut command = Command::new(nice);
            command
                .args(["-n", "19"])
                .arg(&spec.program)
                .args(spec.arguments.iter().map(AsRef::<str>::as_ref))
                .env_clear()
                .envs(spec.environment.iter().map(|(name, value)| (name.as_ref(), value.as_ref())));
            use std::os::unix::process::CommandExt;
            command.process_group(0);
            return command;
        }
    }
    task_command(spec)
}

impl Drop for FramedProcess {
    fn drop(&mut self) {
        if let Some(cancellation) = &mut self.cancellation {
            cancellation.stop();
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = signal_process_group(&mut self.child, true);
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
pub struct DapClient {
    process: FramedProcess,
}

#[cfg(test)]
impl DapClient {
    pub fn spawn(spec: &TaskSpec, trusted: bool, max_frame_bytes: usize) -> Result<Self, WorkflowError> {
        Ok(Self { process: FramedProcess::spawn(spec, trusted, "DAP", max_frame_bytes)? })
    }

    pub fn send(&mut self, message: &DapMessage) -> Result<(), WorkflowError> {
        let body = serde_json::to_vec(message)?;
        self.process.write_body(&body, |message| WorkflowError::Dap(message.into()))
    }

    pub fn receive(&mut self) -> Result<DapMessage, WorkflowError> {
        let body = self.process.read_body(|message| WorkflowError::Dap(message.into()))?;
        Ok(serde_json::from_slice(&body)?)
    }

    pub fn request(&mut self, message: &DapMessage) -> Result<DapMessage, WorkflowError> {
        self.send(message)?;
        self.receive()
    }

    pub fn terminate(&mut self) -> Result<(), WorkflowError> {
        self.process.terminate()
    }
}

pub fn lower_lsp_text_edits(
    document_id: DocumentId,
    base_revision: DocumentRevision,
    current_revision: DocumentRevision,
    text: &str,
    edits: Vec<LspTextEdit>,
) -> Result<RevisionedEdits, WorkflowError> {
    if base_revision != current_revision {
        return Err(WorkflowError::StaleRevision { expected: base_revision, actual: current_revision });
    }
    let line_starts = std::iter::once(0).chain(text.match_indices('\n').map(|(byte, _)| byte + 1)).collect::<Vec<_>>();
    let edits = edits
        .into_iter()
        .map(|edit| {
            let start = lsp_position_to_byte(text, &line_starts, edit.range.start)?;
            let end = lsp_position_to_byte(text, &line_starts, edit.range.end)?;
            if start > end {
                return Err(WorkflowError::InvalidLspPosition { line: edit.range.end.line, character: edit.range.end.character });
            }
            Ok(Edit::new(start..end, edit.new_text))
        })
        .collect::<Result<Vec<_>, WorkflowError>>()?;
    Transaction::new(base_revision, edits.clone()).map_err(|error| WorkflowError::Transaction(error.to_string().into()))?;
    Ok(RevisionedEdits { document_id, base_revision, edits })
}

fn lsp_position_to_byte(text: &str, line_starts: &[usize], position: LspPosition) -> Result<usize, WorkflowError> {
    let line = usize::try_from(position.line).map_err(|_| WorkflowError::InvalidLspPosition { line: position.line, character: position.character })?;
    let column = usize::try_from(position.character).map_err(|_| WorkflowError::InvalidLspPosition { line: position.line, character: position.character })?;
    utf16_position_to_byte(text, line_starts, line, column)
        .map_err(|_| WorkflowError::InvalidLspPosition { line: position.line, character: position.character })
}

pub struct LspClient {
    process: FramedProcess,
    next_request_id: u64,
}

impl LspClient {
    pub fn spawn(spec: &TaskSpec, trusted: bool, max_frame_bytes: usize) -> Result<Self, WorkflowError> {
        Ok(Self { process: FramedProcess::spawn(spec, trusted, "LSP", max_frame_bytes)?, next_request_id: 1 })
    }

    pub fn spawn_cancellable(spec: &TaskSpec, trusted: bool, max_frame_bytes: usize, cancelled: Arc<AtomicBool>) -> Result<Self, WorkflowError> {
        Ok(Self { process: FramedProcess::spawn_with_cancellation(spec, trusted, "LSP", max_frame_bytes, Some(cancelled))?, next_request_id: 1 })
    }

    pub fn notify(&mut self, method: &str, parameters: serde_json::Value) -> Result<(), WorkflowError> {
        self.write_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": parameters,
        }))
    }

    pub fn request(&mut self, method: &str, parameters: serde_json::Value) -> Result<serde_json::Value, WorkflowError> {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.write_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": parameters,
        }))?;
        loop {
            let message = self.read_message()?;
            if message.get("method").is_some() && message.get("id").is_some() {
                self.answer_server_request(&message)?;
                continue;
            }
            if message.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(WorkflowError::ProcessFailed(error.to_string().into()));
            }
            return Ok(message.get("result").cloned().unwrap_or(serde_json::Value::Null));
        }
    }

    fn answer_server_request(&mut self, request: &serde_json::Value) -> Result<(), WorkflowError> {
        let Some(id) = request.get("id").cloned() else {
            return Ok(());
        };
        let result = match request.get("method").and_then(serde_json::Value::as_str).unwrap_or_default() {
            "workspace/configuration" => request
                .pointer("/params/items")
                .and_then(serde_json::Value::as_array)
                .map_or_else(|| serde_json::json!([]), |items| serde_json::Value::Array(vec![serde_json::Value::Null; items.len()])),
            "workspace/workspaceFolders" => serde_json::json!([]),
            "workspace/applyEdit" => serde_json::json!({
                "applied": false,
                "failureReason": "workspace edits are applied through Wren's revision bridge"
            }),
            _ => serde_json::Value::Null,
        };
        self.write_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
    }

    pub fn initialize_with_options(
        &mut self,
        root_uri: &str,
        capabilities: serde_json::Value,
        initialization_options: serde_json::Value,
    ) -> Result<serde_json::Value, WorkflowError> {
        let result = self.request(
            "initialize",
            serde_json::json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": capabilities,
                "initializationOptions": initialization_options,
            }),
        )?;
        self.notify("initialized", serde_json::json!({}))?;
        Ok(result)
    }

    pub fn did_open(&mut self, uri: &str, language_id: &str, version: i64, text: &str) -> Result<(), WorkflowError> {
        self.notify(
            "textDocument/didOpen",
            serde_json::json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text,
                }
            }),
        )
    }

    pub fn did_change_full(&mut self, uri: &str, version: i64, text: &str) -> Result<(), WorkflowError> {
        self.notify(
            "textDocument/didChange",
            serde_json::json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        )
    }

    fn write_message(&mut self, message: &serde_json::Value) -> Result<(), WorkflowError> {
        let body = serde_json::to_vec(message)?;
        self.process.write_body(&body, |message| WorkflowError::ProcessFailed(format!("LSP {message}").into()))
    }

    fn read_message(&mut self) -> Result<serde_json::Value, WorkflowError> {
        let body = self.process.read_body(|message| WorkflowError::ProcessFailed(format!("LSP {message}").into()))?;
        Ok(serde_json::from_slice(&body)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionedEdits {
    pub document_id: DocumentId,
    pub base_revision: DocumentRevision,
    pub edits: Vec<Edit>,
}

pub fn formatter_edits(
    document_id: DocumentId,
    base_revision: DocumentRevision,
    current_revision: DocumentRevision,
    before: &str,
    formatted: &str,
) -> Result<RevisionedEdits, WorkflowError> {
    if current_revision != base_revision {
        return Err(WorkflowError::StaleRevision { expected: base_revision, actual: current_revision });
    }
    let edits = if before == formatted { Vec::new() } else { vec![Edit::new(0..before.len(), formatted)] };
    Ok(RevisionedEdits { document_id, base_revision, edits })
}

#[cfg(test)]
fn run_formatter_process(
    spec: &TaskSpec,
    trusted: bool,
    document_id: DocumentId,
    base_revision: DocumentRevision,
    current_revision: DocumentRevision,
    input: &str,
) -> Result<RevisionedEdits, WorkflowError> {
    run_formatter_until_cancelled(spec, trusted, document_id, base_revision, current_revision, input, || false)
}

pub fn run_formatter_until_cancelled(
    spec: &TaskSpec,
    trusted: bool,
    document_id: DocumentId,
    base_revision: DocumentRevision,
    current_revision: DocumentRevision,
    input: &str,
    is_cancelled: impl Fn() -> bool,
) -> Result<RevisionedEdits, WorkflowError> {
    if !trusted {
        return Err(WorkflowError::UntrustedTask);
    }
    if current_revision != base_revision {
        return Err(WorkflowError::StaleRevision { expected: base_revision, actual: current_revision });
    }
    let output = TaskSupervisor::new(trusted).run_captured(spec, Some(input.as_bytes()), is_cancelled)?;
    if output.cancelled {
        return Err(WorkflowError::Cancelled);
    }
    if output.status != Some(0) {
        return Err(WorkflowError::ProcessFailed(String::from_utf8_lossy(&output.stderr).trim().to_owned().into()));
    }
    if output.truncated {
        return Err(WorkflowError::ProcessFailed("formatter output exceeded its declared bound".into()));
    }
    let formatted = String::from_utf8(output.stdout).map_err(|error| WorkflowError::ProcessFailed(error.to_string().into()))?;
    formatter_edits(document_id, base_revision, current_revision, input, &formatted)
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDocumentEdit {
    pub document_id: DocumentId,
    pub lease_epoch: LeaseEpoch,
    pub base_revision: DocumentRevision,
    pub edits: Vec<Edit>,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspResourceEdit {
    Create { path: PathBuf, expected_absent: bool },
    Rename { from: PathBuf, to: PathBuf, expected_source_identity: FileIdentity, expected_target: Option<FileIdentity> },
    Delete { path: PathBuf, expected_identity: FileIdentity },
}

#[cfg(test)]
pub fn lower_lsp_workspace_edit(
    group_id: SemanticGroupId,
    documents: Vec<LspDocumentEdit>,
    resources: Vec<LspResourceEdit>,
) -> Result<WorkspaceTransaction, WorkflowError> {
    let document_edits = documents
        .into_iter()
        .map(|document| {
            let transaction = Transaction::new(document.base_revision, document.edits).map_err(|error| WorkflowError::Transaction(error.to_string().into()))?;
            Ok(DocumentMutation {
                document_id: document.document_id,
                lease_epoch: document.lease_epoch,
                base_revision: document.base_revision,
                semantic_group_id: group_id,
                semantic_group_kind: SemanticGroupKind::WorkspaceRefactor,
                undo_parent: None,
                transactions: vec![transaction],
            })
        })
        .collect::<Result<Vec<_>, WorkflowError>>()?;
    let resource_ops = resources
        .into_iter()
        .map(|resource| match resource {
            LspResourceEdit::Create { path, expected_absent } => {
                ResourceOp::Create { path: path.to_string_lossy().into_owned().into_boxed_str(), expected_absent }
            }
            LspResourceEdit::Rename { from, to, expected_source_identity, expected_target } => ResourceOp::Rename {
                from: from.to_string_lossy().into_owned().into_boxed_str(),
                to: to.to_string_lossy().into_owned().into_boxed_str(),
                expected_source_identity,
                expected_target: expected_target.map_or(ExpectedTarget::Absent, ExpectedTarget::Identity),
            },
            LspResourceEdit::Delete { path, expected_identity } => {
                ResourceOp::Delete { path: path.to_string_lossy().into_owned().into_boxed_str(), expected_identity }
            }
        })
        .collect();
    Ok(WorkspaceTransaction { document_edits, resource_ops })
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub document_id: DocumentId,
    pub source_range: Range<usize>,
    pub text: Box<str>,
    pub base_revision: DocumentRevision,
    pub lease_epoch: LeaseEpoch,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExcerptBuffer {
    pub excerpts: Vec<Excerpt>,
}

#[cfg(test)]
impl ExcerptBuffer {
    pub fn commit(&self, group_id: SemanticGroupId, replacements: &BTreeMap<DocumentId, Vec<Edit>>) -> Result<WorkspaceTransaction, WorkflowError> {
        let mut grouped: BTreeMap<DocumentId, (LeaseEpoch, DocumentRevision)> = BTreeMap::new();
        for excerpt in &self.excerpts {
            if !replacements.contains_key(&excerpt.document_id) {
                continue;
            }
            let entry = grouped.entry(excerpt.document_id).or_insert((excerpt.lease_epoch, excerpt.base_revision));
            if entry.0 != excerpt.lease_epoch || entry.1 != excerpt.base_revision {
                return Err(WorkflowError::StaleRevision { expected: entry.1, actual: excerpt.base_revision });
            }
        }
        let mut document_edits = Vec::with_capacity(grouped.len());
        for (document_id, (lease_epoch, base_revision)) in grouped {
            let edits = replacements.get(&document_id).cloned().unwrap_or_default();
            let transaction = Transaction::new(base_revision, edits).map_err(|error| WorkflowError::Transaction(error.to_string().into()))?;
            document_edits.push(DocumentMutation {
                document_id,
                lease_epoch,
                base_revision,
                semantic_group_id: group_id,
                semantic_group_kind: SemanticGroupKind::WorkspaceRefactor,
                undo_parent: None,
                transactions: vec![transaction],
            });
        }
        Ok(WorkspaceTransaction { document_edits, resource_ops: Vec::new() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHunk {
    pub before: Range<u32>,
    pub after: Range<u32>,
}

#[must_use]
pub fn git_hunks(before: &str, after: &str) -> Vec<GitHunk> {
    // The editor deliberately debounces buffer diffs. Insert/backspace pairs
    // commonly return to the index contents before the worker runs; avoid
    // interning and histogram-diffing the whole file in that case.
    if before == after {
        return Vec::new();
    }
    let input = InternedInput::new(before, after);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks().map(|hunk| GitHunk { before: hunk.before, after: hunk.after }).collect()
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralMatch {
    pub range: Range<usize>,
    pub metavariables: BTreeMap<Box<str>, Range<usize>>,
}

#[cfg(test)]
pub fn structural_search(language: &str, text: &str, pattern: &str, max_matches: usize) -> Result<Vec<StructuralMatch>, WorkflowError> {
    use ast_grep_core::Pattern;
    use ast_grep_core::meta_var::MetaVariable;
    use ast_grep_language::{LanguageExt, SupportLang};

    let language = language.parse::<SupportLang>().map_err(|error| WorkflowError::Structural(error.to_string().into()))?;
    let pattern = Pattern::try_new(pattern, language).map_err(|error| WorkflowError::Structural(error.to_string().into()))?;
    let document = language.ast_grep(text);
    Ok(document
        .root()
        .find_all(pattern)
        .take(max_matches)
        .map(|matched| {
            let metavariables = matched
                .get_env()
                .get_matched_variables()
                .filter_map(|variable| match variable {
                    MetaVariable::Capture(name, _) => matched.get_env().get_match(&name).map(|node| (name.into_boxed_str(), node.range())),
                    MetaVariable::MultiCapture(name) => {
                        let nodes = matched.get_env().get_multiple_matches(&name);
                        nodes.first().zip(nodes.last()).map(|(first, last)| (name.into_boxed_str(), first.range().start..last.range().end))
                    }
                    MetaVariable::Dropped(_) | MetaVariable::Multiple => None,
                })
                .collect();
            StructuralMatch { range: matched.range(), metavariables }
        })
        .collect())
}

#[cfg(test)]
pub fn structural_rewrite(language: &str, text: &str, pattern: &str, replacement: &str, max_edits: usize) -> Result<Vec<Edit>, WorkflowError> {
    use ast_grep_core::Pattern;
    use ast_grep_language::{LanguageExt, SupportLang};

    let language = language.parse::<SupportLang>().map_err(|error| WorkflowError::Structural(error.to_string().into()))?;
    let pattern = Pattern::try_new(pattern, language).map_err(|error| WorkflowError::Structural(error.to_string().into()))?;
    let document = language.ast_grep(text);
    let mut edits = document
        .root()
        .find_all(&pattern)
        .take(max_edits)
        .map(|matched| {
            let edit = matched.replace_by(replacement);
            let insert = String::from_utf8(edit.inserted_text).map_err(|error| WorkflowError::Structural(error.to_string().into()))?;
            Ok(Edit::new(edit.position..edit.position.saturating_add(edit.deleted_length), insert))
        })
        .collect::<Result<Vec<_>, WorkflowError>>()?;
    edits.sort_by_key(|edit| edit.range.start);
    Ok(edits)
}

#[cfg(test)]
impl RevisionedEdits {
    pub fn accept(&self, selected: &[usize], current_revision: DocumentRevision, intervening: &[Transaction]) -> Result<Transaction, WorkflowError> {
        let mut expected_revision = self.base_revision;
        for transaction in intervening {
            if transaction.base_revision() != expected_revision {
                return Err(WorkflowError::Unmappable);
            }
            expected_revision = expected_revision.next().ok_or(WorkflowError::Unmappable)?;
        }
        if expected_revision != current_revision {
            return Err(WorkflowError::Unmappable);
        }
        let mut edits = Vec::new();
        for index in selected {
            let mut edit = self.edits.get(*index).cloned().ok_or(WorkflowError::Unmappable)?;
            for transaction in intervening {
                edit.range.start = transaction.map_offset(edit.range.start, Bias::Left).map_err(|_| WorkflowError::Unmappable)?;
                edit.range.end = transaction.map_offset(edit.range.end, Bias::Right).map_err(|_| WorkflowError::Unmappable)?;
            }
            edits.push(edit);
        }
        edits.sort_by_key(|edit| edit.range.start);
        Transaction::new(current_revision, edits).map_err(|error| WorkflowError::Transaction(error.to_string().into()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn inherited_path_environment() -> BTreeMap<Box<str>, Box<str>> {
        let mut environment = BTreeMap::new();
        if let Ok(path) = std::env::var("PATH") {
            environment.insert("PATH".into(), path.into());
        }
        environment
    }

    fn task(program: &str, arguments: Vec<Box<str>>, max_output_bytes: usize) -> TaskSpec {
        TaskSpec::persisted(resolve_pty_program(program), arguments, BTreeMap::new(), max_output_bytes)
    }

    fn path_task(program: &str, arguments: Vec<Box<str>>, max_output_bytes: usize) -> TaskSpec {
        TaskSpec::persisted(resolve_pty_program(program), arguments, inherited_path_environment(), max_output_bytes)
    }

    #[test]
    fn task_output_is_bounded() {
        let supervisor = TaskSupervisor::new(true);
        let output = supervisor
            .run(&TaskSpec {
                program: resolve_pty_program("sh"),
                arguments: vec!["-c".into(), "printf 123456".into()],
                environment: BTreeMap::new(),
                max_output_bytes: 4,
            })
            .expect("task");
        assert_eq!(output.stdout, b"1234");
        assert!(output.truncated);
        assert!(TaskSupervisor::new(false).run(&task("true", Vec::new(), 1)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn task_cancellation_terminates_the_whole_process_group() {
        let (cancel, cancelled) = mpsc::channel();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let _ = cancel.send(());
        });
        let started = Instant::now();
        let output = TaskSupervisor::new(true)
            .run_until_cancelled(&path_task("sh", vec!["-c".into(), "sleep 5 & wait".into()], 16), || cancelled.try_recv().is_ok())
            .expect("cancel task");
        canceller.join().expect("canceller");
        assert!(output.cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn task_cancellation_escalates_when_sigterm_is_ignored() {
        let (cancel, cancelled) = mpsc::channel();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let _ = cancel.send(());
        });
        let started = Instant::now();
        let output = TaskSupervisor::new(true)
            .run_until_cancelled(&path_task("sh", vec!["-c".into(), "trap '' TERM; while :; do sleep 1; done".into()], 16), || cancelled.try_recv().is_ok())
            .expect("force cancel task");
        canceller.join().expect("canceller");
        assert!(output.cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn pty_output_is_emulated_into_a_terminal_surface() {
        let mut session =
            PtySession::spawn_in("sh", &["-c", "printf '\\033[1;31;44mRED\\033[0m\\033[?1000h\\033[?1006h'"], 4, 20, Path::new(".")).expect("pty");
        while session.exit_code().is_none() {
            session.poll().expect("poll");
        }
        assert_eq!(session.surface().contents(), "RED");
        let cell = session.surface().cell(0, 0).expect("styled terminal cell");
        assert_eq!(cell.contents(), "R");
        assert_eq!(cell.fgcolor(), TerminalColor::Idx(1));
        assert_eq!(cell.bgcolor(), TerminalColor::Idx(4));
        assert!(cell.bold());
        assert_ne!(session.surface().mouse_protocol_mode(), vt100::MouseProtocolMode::None);
        assert_eq!(session.surface().mouse_protocol_encoding(), vt100::MouseProtocolEncoding::Sgr);
    }

    #[cfg(unix)]
    #[test]
    fn live_pty_surface_scrolls_through_retained_output_and_returns_to_live() {
        let script = "i=0; while [ \"$i\" -lt 20 ]; do printf 'line%02d\\r\\n' \"$i\"; i=$((i + 1)); done";
        let mut session = PtySession::spawn_in("sh", &["-c", script], 4, 20, Path::new(".")).expect("scrollback PTY");
        while session.exit_code().is_none() {
            session.poll().expect("poll");
        }
        let live = session.surface().contents();
        assert!(session.scroll_viewport(-3));
        let older = session.surface().contents();
        assert_ne!(older, live);
        assert!(session.return_viewport_to_live());
        assert_eq!(session.surface().contents(), live);
    }

    #[cfg(unix)]
    #[test]
    fn live_pty_accepts_input_and_streams_a_resizable_surface() {
        let mut session = PtySession::spawn_in("sh", &["-c", "IFS= read -r line; printf 'got:%s' \"$line\""], 4, 20, Path::new(".")).expect("spawn live pty");
        session.resize(5, 30).expect("resize");
        session.send_input(b"hello\n").expect("input");
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.exit_code().is_none() && Instant::now() < deadline {
            session.poll().expect("poll");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(session.exit_code(), Some(0));
        assert!(session.surface().contents().contains("got:hello"));
        assert!(session.bytes_read() > 0);
    }

    #[cfg(unix)]
    #[test]
    fn live_pty_can_start_in_an_explicit_workspace() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let mut session = PtySession::spawn_in("sh", &["-c", "printf '%s' \"$PWD\""], 4, 80, directory.path()).expect("spawn PTY in workspace");
        let deadline = Instant::now() + Duration::from_secs(2);
        while session.exit_code().is_none() && Instant::now() < deadline {
            session.poll().expect("poll");
            thread::yield_now();
        }
        session.poll().expect("final poll");
        assert_eq!(session.exit_code(), Some(0));
        assert_eq!(
            Path::new(session.surface().contents().trim()).canonicalize().expect("canonical PTY directory"),
            directory.path().canonicalize().expect("canonical workspace")
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_dap_client_spawns_adapter_and_exchanges_framed_messages() {
        let response = r#"{"seq":5,"type":"response","request_seq":4,"success":true}"#;
        let script = format!(
            "while IFS= read -r line; do [ \"$line\" = \"$(printf '\\r')\" ] && break; done; printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'",
            response.len(),
            response
        );
        let mut client = DapClient::spawn(&task("sh", vec!["-c".into(), script.into()], 1024), true, 1024).expect("spawn adapter");
        let request = DapMessage { seq: 4, body: json!({"type":"request","command":"continue"}) };
        let received = client.request(&request).expect("DAP exchange");
        assert_eq!(received.seq, 5);
        assert_eq!(received.body["success"], true);
    }

    #[test]
    fn lsp_utf16_edits_lower_to_validated_utf8_byte_transactions() {
        let lowered = lower_lsp_text_edits(
            DocumentId::new(2),
            DocumentRevision::new(3),
            DocumentRevision::new(3),
            "a😀b\n",
            vec![LspTextEdit {
                range: LspRange { start: LspPosition { line: 0, character: 1 }, end: LspPosition { line: 0, character: 3 } },
                new_text: "X".into(),
            }],
        )
        .expect("lower UTF-16 edit");
        assert_eq!(lowered.edits[0].range, 1..5);
        assert!(matches!(
            lower_lsp_text_edits(
                DocumentId::new(2),
                DocumentRevision::new(3),
                DocumentRevision::new(3),
                "😀",
                vec![LspTextEdit {
                    range: LspRange { start: LspPosition { line: 0, character: 1 }, end: LspPosition { line: 0, character: 2 } },
                    new_text: "x".into(),
                }],
            ),
            Err(WorkflowError::InvalidLspPosition { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn native_lsp_client_spawns_and_correlates_json_rpc_responses() {
        let response = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
        let script = format!(
            "while IFS= read -r line; do [ \"$line\" = \"$(printf '\\r')\" ] && break; done; printf 'Content-Length: {}\\r\\n\\r\\n%s' '{}'",
            response.len(),
            response
        );
        let mut client = LspClient::spawn(&task("sh", vec!["-c".into(), script.into()], 1024), true, 1024).expect("spawn language server");
        let result = client.request("initialize", serde_json::json!({"capabilities": {}})).expect("LSP request");
        assert!(result.get("capabilities").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_lsp_client_kills_a_blocked_server_process_group() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let client_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            let mut client = LspClient::spawn_cancellable(&task("sh", vec!["-c".into(), "sleep 30".into()], 1024), true, 1024, client_cancelled)
                .expect("spawn blocked language server");
            client.request("initialize", serde_json::json!({"capabilities": {}}))
        });
        thread::sleep(Duration::from_millis(20));
        let started = Instant::now();
        cancelled.store(true, Ordering::Release);
        assert!(worker.join().expect("join cancelled LSP request").is_err());
        assert!(started.elapsed() < Duration::from_secs(1), "cancelling a blocked LSP request must bound editor shutdown");
    }

    #[test]
    fn formatter_lsp_excerpt_and_ai_edits_stay_revisioned() {
        assert!(matches!(
            formatter_edits(DocumentId::new(1), DocumentRevision::new(1), DocumentRevision::new(2), "a", "b"),
            Err(WorkflowError::StaleRevision { .. })
        ));
        let transaction = lower_lsp_workspace_edit(
            SemanticGroupId::new(1),
            vec![LspDocumentEdit {
                document_id: DocumentId::new(1),
                lease_epoch: LeaseEpoch::new(1),
                base_revision: DocumentRevision::new(1),
                edits: vec![Edit::new(0..1, "b")],
            }],
            Vec::new(),
        )
        .expect("LSP edit");
        assert_eq!(transaction.document_edits.len(), 1);

        let branch = RevisionedEdits { document_id: DocumentId::new(1), base_revision: DocumentRevision::new(1), edits: vec![Edit::new(2..3, "AI")] };
        let mapped = branch
            .accept(&[0], DocumentRevision::new(2), &[Transaction::new(DocumentRevision::new(1), vec![Edit::new(0..0, "xx")]).expect("intervening")])
            .expect("partial accept");
        assert_eq!(mapped.edits()[0].range, 4..5);
    }

    #[cfg(unix)]
    #[test]
    fn formatter_process_is_bounded_and_revision_validated() {
        let formatted = run_formatter_process(
            &task("tr", vec!["a-z".into(), "A-Z".into()], 1024),
            true,
            DocumentId::new(1),
            DocumentRevision::new(2),
            DocumentRevision::new(2),
            "let value\n",
        )
        .expect("format");
        assert_eq!(formatted.edits[0].insert.as_ref(), "LET VALUE\n");
        assert!(matches!(
            run_formatter_process(
                &task("tr", vec!["a-z".into(), "A-Z".into()], 1024),
                true,
                DocumentId::new(1),
                DocumentRevision::new(2),
                DocumentRevision::new(3),
                "x",
            ),
            Err(WorkflowError::StaleRevision { .. })
        ));
    }

    #[test]
    fn git_and_structural_results_are_native_and_bounded() {
        let hunks = git_hunks("one\ntwo\n", "one\nchanged\n");
        assert_eq!(hunks.len(), 1);
        let matches = structural_search("rust", "fn one() { Some(1); Some(2); }", "Some($A)", 1).expect("ast-grep search");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].metavariables.contains_key("A"));
        let edits = structural_rewrite("rust", "fn one() { Some(1); }", "Some($A)", "Ok($A)", 8).expect("ast-grep rewrite");
        let rewritten =
            Transaction::new(DocumentRevision::new(1), edits).expect("rewrite transaction").apply_to_string("fn one() { Some(1); }").expect("apply rewrite");
        assert_eq!(rewritten, "fn one() { Ok(1); }");
    }
}
