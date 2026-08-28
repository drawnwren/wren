use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use wren_benchmark_support::{
    CommonArguments, SampleSeries, bare_metal_declared, distribution, elapsed_nanos, emit_report, isolated_child_report, pin_requested_cpu,
    require_bare_metal_cpu, ten_percent_cut,
};
use wren_command::{TaskResult, TaskRunner};
use wren_engine::Editor;
use wren_grammar::KeyEvent;
use wren_presenter::{PresentationObserver, Presenter, PresenterStats};
use wren_provider::{CompletionCandidate, CompletionSession};
use wren_term::{KernelTerminalWriter, TerminaBackend, TerminalBackend, TerminalError};
use wren_text::{DefaultText, TextStore};
use wren_tui::{AgentPerformanceReport, ProductionLatencyReport};
use wren_types::{BufferId, CommandTask, CommandTaskId, DocumentId, Effects};
use wren_view::{ClientViewModel, TerminalUpdate, ViewportLayout};

const REALTIME_AGGREGATE_P99_GATE_NANOS: u64 = ten_percent_cut(86_283);
const REALTIME_MAX_GATE_NANOS: u64 = 100_000;
const LARGE_FILE_OPEN_MAX_GATE_NANOS: u64 = 500_000_000;
const LARGE_FILE_FIRST_FRAME_MAX_GATE_NANOS: u64 = 5_000_000;
const LARGE_FILE_OPEN_TO_TERMINAL_MAX_GATE_NANOS: u64 = 600_000_000;
const LSP_START_MAX_GATE_NANOS: u64 = 1_000_000_000;
const ACP_START_MAX_GATE_NANOS: u64 = 1_000_000_000;
const AGENT_SWITCH_P99_GATE_NANOS: u64 = 500_000;
const AGENT_SWITCH_MAX_GATE_NANOS: u64 = 1_000_000;
const TASK_YIELD_P99_GATE_NANOS: u64 = ten_percent_cut(69_176);
const TASK_YIELD_MAX_GATE_NANOS: u64 = ten_percent_cut(71_077);
const TERMINAL_WRITE_P99_GATE_NANOS: u64 = ten_percent_cut(115_141);

type Arguments = CommonArguments;

fn validate_gate_environment(arguments: &Arguments, pinned: bool) -> Result<()> {
    require_bare_metal_cpu(arguments.gate, arguments.cpu, pinned, "--gate")
}

fn run_production_probe_child(arguments: &[String]) -> Result<()> {
    let iterations =
        arguments.first().context("production probe child requires an iteration count")?.parse::<u64>().context("invalid production probe iteration count")?;
    let report = wren_tui::run_production_latency_probe(iterations)?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    Ok(())
}

fn read_lsp_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(value) = line.trim_end_matches(['\r', '\n']).strip_prefix("Content-Length:") {
            content_length = Some(value.trim().parse::<usize>().context("invalid benchmark LSP content length")?);
        }
    }
    let length = content_length.context("benchmark LSP message omitted Content-Length")?;
    anyhow::ensure!(length <= 16 * 1024 * 1024, "benchmark LSP message exceeded frame limit");
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

fn write_lsp_message(writer: &mut impl Write, message: &Value) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

fn run_internal_lsp_host() -> Result<()> {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut writer = BufWriter::new(io::stdout().lock());
    while let Some(message) = read_lsp_message(&mut reader)? {
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = if message.get("method").and_then(Value::as_str) == Some("initialize") { json!({"capabilities": {}}) } else { Value::Null };
        write_lsp_message(&mut writer, &json!({"jsonrpc": "2.0", "id": id, "result": result}))?;
    }
    Ok(())
}

fn run_internal_acp_host() -> Result<()> {
    let reader = BufReader::new(io::stdin().lock());
    let mut writer = BufWriter::new(io::stdout().lock());
    for line in reader.lines() {
        let message: Value = serde_json::from_str(&line?)?;
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let result = match message.get("method").and_then(Value::as_str) {
            Some("initialize") => json!({
                "protocolVersion": 1,
                "agentInfo": { "name": "wren-benchmark-agent", "title": "Wren Benchmark Agent", "version": "1" },
                "authMethods": [],
                "agentCapabilities": { "sessionCapabilities": { "list": {} } }
            }),
            Some("session/list") => json!({ "sessions": [] }),
            _ => Value::Null,
        };
        serde_json::to_writer(&mut writer, &json!({ "jsonrpc": "2.0", "id": id, "result": result }))?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    Ok(())
}

fn run_agent_probe_child(arguments: &[String]) -> Result<()> {
    let iterations =
        arguments.first().context("agent probe child requires an iteration count")?.parse::<u64>().context("invalid agent probe iteration count")?;
    let executable = env::current_exe().context("locate benchmark ACP host")?;
    let report = wren_tui::run_agent_performance_probe(iterations, &executable, vec!["--internal-acp-host".into()])?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    Ok(())
}

fn agent_probe(iterations: u64) -> Result<AgentPerformanceReport> {
    let report: AgentPerformanceReport = isolated_child_report("--agent-probe-child", iterations, "native agent latency probe")?;
    anyhow::ensure!(report.schema == 1, "unsupported agent probe schema");
    anyhow::ensure!(report.requested_iterations == iterations.max(1), "agent probe iteration count changed");
    anyhow::ensure!(!report.samples.is_empty(), "agent probe returned no samples");
    Ok(report)
}

fn production_probe(iterations: u64) -> Result<ProductionLatencyReport> {
    let report: ProductionLatencyReport = isolated_child_report("--production-probe-child", iterations, "full-production latency probe")?;
    anyhow::ensure!(report.schema == 5, "unsupported production probe schema");
    anyhow::ensure!(!report.samples.is_empty(), "production probe returned no samples");
    Ok(report)
}

#[derive(Debug, Deserialize)]
struct KeyToPhotonMeasurement {
    schema: u64,
    rig_id: Box<str>,
    samples: u64,
    baseline_p99_nanos: u64,
    measured_p99_nanos: u64,
}

fn key_to_photon_report() -> (Value, bool) {
    key_to_photon_report_from_path(env::var_os("WREN_KEY_TO_PHOTON_JSON").map(PathBuf::from))
}

fn key_to_photon_report_from_path(path: Option<PathBuf>) -> (Value, bool) {
    let Some(path) = path else {
        return (
            json!({
                "available": false,
                "hard_gate": true,
                "passed": false,
                "reason": "hard gate requires WREN_KEY_TO_PHOTON_JSON from the physical rig",
            }),
            false,
        );
    };
    match fs::read_to_string(&path).ok().and_then(|source| serde_json::from_str::<KeyToPhotonMeasurement>(&source).ok()) {
        Some(measurement) if measurement.schema == 1 && measurement.samples > 0 && measurement.baseline_p99_nanos > 0 => {
            let gate_nanos = ten_percent_cut(ten_percent_cut(measurement.baseline_p99_nanos));
            let passed = measurement.measured_p99_nanos < gate_nanos;
            (
                json!({
                    "available": true,
                    "hard_gate": true,
                    "passed": passed,
                    "source": path,
                    "rig_id": measurement.rig_id,
                    "samples": measurement.samples,
                    "baseline_p99_nanos": measurement.baseline_p99_nanos,
                    "p99_gate_nanos": gate_nanos,
                    "measured_p99_nanos": measurement.measured_p99_nanos,
                }),
                passed,
            )
        }
        _ => (
            json!({
                "available": false,
                "hard_gate": true,
                "passed": false,
                "source": path,
                "reason": "hardware-rig report must be schema 1 with rig_id, samples, baseline_p99_nanos, and measured_p99_nanos",
            }),
            false,
        ),
    }
}

struct MeasuringBackend {
    terminal: TerminaBackend<KernelTerminalWriter>,
    stats: Arc<BackendStats>,
}

#[derive(Default)]
struct BackendStats {
    writes: AtomicU64,
    patches: AtomicU64,
}

impl MeasuringBackend {
    fn new(stats: Arc<BackendStats>) -> Result<Self> {
        let (writer, _probe) = KernelTerminalWriter::open()?;
        Ok(Self { terminal: TerminaBackend::new(writer), stats })
    }
}

impl TerminalBackend for MeasuringBackend {
    type Error = TerminalError;

    fn submit(&mut self, update: &TerminalUpdate) -> Result<(), Self::Error> {
        self.stats.writes.fetch_add(1, Ordering::Relaxed);
        self.stats.patches.fetch_add(u64::try_from(terminal_update_operations(update)).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.terminal.submit(update)
    }
}

fn terminal_update_operations(update: &TerminalUpdate) -> usize {
    2 + update.rows.len()
        + usize::from(update.clear)
        + usize::from(update.raster_layers.background.is_some())
        + usize::from(update.raster_layers.foreground.is_some())
}

struct TerminalLatency {
    starts: Mutex<BTreeMap<u64, Instant>>,
    samples: Mutex<SampleSeries>,
}

impl TerminalLatency {
    fn new() -> Result<Self> {
        Ok(Self { starts: Mutex::new(BTreeMap::new()), samples: Mutex::new(SampleSeries::new()?) })
    }

    fn begin(&self, epoch: u64, started: Instant) {
        self.starts.lock().insert(epoch, started);
    }

    fn completed(&self, epoch: u64) {
        if let Some(started) = self.starts.lock().remove(&epoch) {
            let mut samples = self.samples.lock();
            let _ = samples.record(elapsed_nanos(started));
        }
    }

    fn measurements(&self) -> Result<SampleSeries> {
        Ok(self.samples.lock().clone())
    }
}

fn wait_result(runner: &TaskRunner) -> Result<TaskResult> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(result) = runner.try_result() {
            return Ok(result);
        }
        anyhow::ensure!(Instant::now() < deadline, "TaskCommand benchmark timed out");
        thread::yield_now();
    }
}

fn task_metrics(samples: u64) -> Result<(SampleSeries, SampleSeries)> {
    let runner = TaskRunner::new(1, 2)?;
    let mut yields = SampleSeries::new()?;
    let mut cancellations = SampleSeries::new()?;
    for sample in 0..samples.max(1) {
        runner.submit(
            CommandTask {
                task_id: CommandTaskId::new(sample.saturating_mul(2).saturating_add(1)),
                affected_documents: vec![DocumentId::new(1)],
                label: "yield benchmark".into(),
            },
            |context| {
                for _ in 0..1_024 {
                    for value in 0..128_u64 {
                        std::hint::black_box(value.wrapping_mul(17));
                    }
                    context.checkpoint()?;
                }
                Ok(Effects::default())
            },
        )?;
        let result = wait_result(&runner)?;
        anyhow::ensure!(result.outcome.is_ok(), "yield benchmark task failed");
        yields.record(u64::try_from(result.max_checkpoint_gap.as_nanos()).unwrap_or(u64::MAX).max(1))?;

        let (started_sender, started_receiver) = mpsc::channel();
        let cancellation = runner.submit(
            CommandTask {
                task_id: CommandTaskId::new(sample.saturating_mul(2).saturating_add(2)),
                affected_documents: vec![DocumentId::new(1)],
                label: "cancellation benchmark".into(),
            },
            move |context| {
                started_sender.send(()).map_err(|_| wren_command::TaskFailure::Failed("start channel closed".into()))?;
                loop {
                    for value in 0..128_u64 {
                        std::hint::black_box(value.wrapping_mul(31));
                    }
                    context.checkpoint()?;
                }
            },
        )?;
        started_receiver.recv_timeout(Duration::from_secs(2)).context("cancellation task did not start")?;
        let cancelled_at = Instant::now();
        cancellation.cancel();
        let result = wait_result(&runner)?;
        anyhow::ensure!(matches!(result.outcome, Err(wren_command::TaskFailure::Cancelled)), "cancellation benchmark task did not cancel");
        cancellations.record(elapsed_nanos(cancelled_at))?;
    }
    Ok((yields, cancellations))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RealtimeAction {
    Key(char),
    Viewport,
    Completion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RealtimeCase {
    name: &'static str,
    p99_gate_nanos: u64,
    preparation: Option<char>,
    action: RealtimeAction,
}

const REALTIME_CASES: [RealtimeCase; 7] = [
    RealtimeCase { name: "insert_character", p99_gate_nanos: ten_percent_cut(98_667), preparation: Some('i'), action: RealtimeAction::Key('x') },
    RealtimeCase { name: "delete_character", p99_gate_nanos: ten_percent_cut(87_263), preparation: None, action: RealtimeAction::Key('x') },
    RealtimeCase { name: "local_motion", p99_gate_nanos: ten_percent_cut(87_378), preparation: None, action: RealtimeAction::Key('l') },
    RealtimeCase { name: "bounded_operator", p99_gate_nanos: ten_percent_cut(86_629), preparation: Some('d'), action: RealtimeAction::Key('w') },
    RealtimeCase { name: "selection_change", p99_gate_nanos: ten_percent_cut(84_440), preparation: Some('v'), action: RealtimeAction::Key('l') },
    RealtimeCase { name: "viewport_navigation", p99_gate_nanos: ten_percent_cut(73_093), preparation: None, action: RealtimeAction::Viewport },
    RealtimeCase { name: "completion_acceptance", p99_gate_nanos: ten_percent_cut(86_283), preparation: None, action: RealtimeAction::Completion },
];

fn fixture_editor() -> Result<Editor> {
    let source = (0..256).map(|line| format!("fn item_{line}() {{ let value = {line}; }}\n")).collect::<String>();
    let text = DefaultText::from_reader(Cursor::new(source)).context("build realtime fixture")?;
    Ok(Editor::new(text))
}

struct PreparedRealtimeCase {
    editor: Editor,
    layout: ViewportLayout,
    model: ClientViewModel,
    buffer_id: BufferId,
    completion: Option<CompletionSession>,
    baseline: wren_view::DesiredGrid,
}

fn prepare_realtime_case(case: RealtimeCase) -> Result<PreparedRealtimeCase> {
    let mut editor = fixture_editor()?;
    if let Some(key) = case.preparation {
        editor.handle_key(KeyEvent::character(key)).context("prepare realtime scenario")?;
    }
    let completion = (case.action == RealtimeAction::Completion).then(|| {
        CompletionSession::merge(
            editor.revision(),
            0..2,
            vec![CompletionCandidate {
                label: "function".into(),
                insert: "function".into(),
                source: "benchmark".into(),
                detail: "fixed completion".into(),
                documentation: "".into(),
                replace: None,
                snippet: None,
            }],
            Vec::new(),
        )
    });
    let mut layout = ViewportLayout::new(120, 40);
    layout.configure_dotfile_profile();
    let model = ClientViewModel::initial();
    let buffer_id = model.active_buffer();
    // Physical input begins from an already presented editor. Prime retained
    // production workspace state before the clock starts instead of
    // benchmarking a cold first frame for every key.
    let frames = [(buffer_id, editor.frame())];
    let baseline = layout.desired_workspace_grid(&model, &frames, "NORMAL", None);
    Ok(PreparedRealtimeCase { editor, layout, model, buffer_id, completion, baseline })
}

fn run_realtime_case(case: RealtimeCase, prepared: &mut PreparedRealtimeCase) -> Result<()> {
    match case.action {
        RealtimeAction::Key(key) => {
            prepared.editor.handle_key(KeyEvent::character(key)).context("run realtime key scenario")?;
        }
        RealtimeAction::Viewport => {
            let top_line = prepared.model.active_window().top_line;
            prepared.model.active_window_mut().top_line = top_line.saturating_add(1);
        }
        RealtimeAction::Completion => {
            let session = prepared.completion.as_ref().context("completion scenario was not prepared")?;
            if let Some(transaction) = session.accept(prepared.editor.revision(), 0).context("accept fixed completion")? {
                prepared.editor.apply_transaction(transaction).context("apply completion transaction")?;
            }
        }
    }
    Ok(())
}

struct RealtimeMetrics {
    commit: SampleSeries,
    frame_snapshot: SampleSeries,
    grid_build: SampleSeries,
    desired_grid: SampleSeries,
    cases: BTreeMap<RealtimeCase, SampleSeries>,
    terminal: SampleSeries,
    presenter: PresenterStats,
    backend_writes: u64,
    terminal_patches: u64,
}

struct ProductionMetrics {
    report: ProductionLatencyReport,
    input: SampleSeries,
    app_poll: SampleSeries,
    viewport_sync: SampleSeries,
    provider_schedule: SampleSeries,
    frame: SampleSeries,
    desired: SampleSeries,
    terminal: SampleSeries,
    cases: BTreeMap<Box<str>, SampleSeries>,
}

struct AgentMetrics {
    report: AgentPerformanceReport,
    input: SampleSeries,
    frame: SampleSeries,
    total: SampleSeries,
}

fn agent_metrics(iterations: u64) -> Result<AgentMetrics> {
    let report = agent_probe(iterations)?;
    let mut input = SampleSeries::new()?;
    let mut frame = SampleSeries::new()?;
    let mut total = SampleSeries::new()?;
    for sample in &report.samples {
        input.record(sample.input_nanos)?;
        frame.record(sample.desired_frame_nanos)?;
        total.record(sample.input_to_desired_frame_nanos)?;
    }
    Ok(AgentMetrics { report, input, frame, total })
}

fn production_metrics(iterations: u64) -> Result<ProductionMetrics> {
    let report = production_probe(iterations)?;
    let mut input = SampleSeries::new()?;
    let mut app_poll = SampleSeries::new()?;
    let mut viewport_sync = SampleSeries::new()?;
    let mut provider_schedule = SampleSeries::new()?;
    let mut frame = SampleSeries::new()?;
    let mut desired = SampleSeries::new()?;
    let mut terminal = SampleSeries::new()?;
    let mut cases = BTreeMap::<Box<str>, SampleSeries>::new();
    for sample in &report.samples {
        input.record(sample.input_nanos)?;
        app_poll.record(sample.app_poll_nanos)?;
        viewport_sync.record(sample.viewport_sync_nanos)?;
        provider_schedule.record(sample.provider_schedule_nanos)?;
        frame.record(sample.desired_frame_nanos)?;
        desired.record(sample.input_to_desired_frame_nanos)?;
        terminal.record(sample.input_to_terminal_write_nanos)?;
        cases.entry(sample.scenario.clone()).or_insert(SampleSeries::new()?).record(sample.input_to_desired_frame_nanos)?;
    }
    Ok(ProductionMetrics { report, input, app_poll, viewport_sync, provider_schedule, frame, desired, terminal, cases })
}

fn realtime_metrics(iterations: u64) -> Result<RealtimeMetrics> {
    let backend = Arc::new(BackendStats::default());
    let terminal_latency = Arc::new(TerminalLatency::new()?);
    let observer_latency = Arc::clone(&terminal_latency);
    let (presented_sender, presented_receiver) = mpsc::sync_channel(1);
    let observer: PresentationObserver = Arc::new(move |epoch| {
        observer_latency.completed(epoch);
        let _ = presented_sender.send(epoch);
    });
    let presenter = Presenter::start_observed(MeasuringBackend::new(Arc::clone(&backend))?, Some(observer))?;

    let mut commit = SampleSeries::new()?;
    let mut frame_snapshot = SampleSeries::new()?;
    let mut grid_build = SampleSeries::new()?;
    let mut desired_grid = SampleSeries::new()?;
    let mut cases = REALTIME_CASES.iter().map(|case| Ok((*case, SampleSeries::new()?))).collect::<Result<BTreeMap<_, _>>>()?;
    for iteration in 0..iterations {
        let case = REALTIME_CASES[(iteration as usize) % REALTIME_CASES.len()];
        let mut prepared = prepare_realtime_case(case)?;
        let baseline_epoch = prepared.baseline.epoch;
        presenter.publish(prepared.baseline.clone())?;
        let presented_epoch = presented_receiver.recv_timeout(Duration::from_secs(1)).context("presenter did not complete the scenario baseline")?;
        anyhow::ensure!(presented_epoch == baseline_epoch, "presenter completed an unexpected scenario baseline");
        let started = Instant::now();
        run_realtime_case(case, &mut prepared)?;
        let committed = Instant::now();
        let frame = prepared.editor.frame();
        let frame_ready = Instant::now();
        let frames = [(prepared.buffer_id, frame)];
        let desired = prepared.layout.desired_workspace_grid(&prepared.model, &frames, "NORMAL", None);
        let desired_ready = Instant::now();
        let commit_elapsed = duration_nanos(committed.duration_since(started));
        let frame_elapsed = duration_nanos(frame_ready.duration_since(committed));
        let grid_elapsed = duration_nanos(desired_ready.duration_since(frame_ready));
        let desired_elapsed = duration_nanos(desired_ready.duration_since(started));
        commit.record(commit_elapsed)?;
        frame_snapshot.record(frame_elapsed)?;
        grid_build.record(grid_elapsed)?;
        desired_grid.record(desired_elapsed)?;
        cases.get_mut(&case).context("realtime case histogram missing")?.record(desired_elapsed)?;
        terminal_latency.begin(desired.epoch, started);
        let desired_epoch = desired.epoch;
        presenter.publish(desired)?;
        let presented_epoch = presented_receiver.recv_timeout(Duration::from_secs(1)).context("presenter did not complete the physical-input frame")?;
        anyhow::ensure!(presented_epoch == desired_epoch, "presenter completed an unexpected frame epoch");
    }
    let presenter = presenter.finish()?;
    let backend_writes = backend.writes.load(Ordering::Relaxed);
    let terminal_patches = backend.patches.load(Ordering::Relaxed);
    let terminal = terminal_latency.measurements()?;
    Ok(RealtimeMetrics { commit, frame_snapshot, grid_build, desired_grid, cases, terminal, presenter, backend_writes, terminal_patches })
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX).max(1)
}

struct GateResults {
    large_file_open: bool,
    large_file_first_frame: bool,
    large_file_open_to_terminal: bool,
    lsp_start: bool,
    lsp_ready: bool,
    acp_start: bool,
    agent_switch: LatencyGate,
    production_desired: LatencyGate,
    production_cases: LatencyGate,
    production_terminal_write: bool,
    aggregate_realtime: LatencyGate,
    realtime_cases: LatencyGate,
    task_yield: LatencyGate,
    terminal_write: bool,
    hardware_key_to_photon: bool,
}

#[derive(Clone, Copy)]
struct LatencyGate {
    p99: bool,
    maximum: bool,
}

impl LatencyGate {
    fn measure(samples: &SampleSeries, p99_limit: u64, maximum_limit: u64) -> Self {
        Self { p99: samples.value_at_quantile(0.99) < p99_limit, maximum: samples.maximum() < maximum_limit }
    }

    const fn passed(self) -> bool {
        self.p99 && self.maximum
    }
}

fn case_gates<K: Ord>(cases: &BTreeMap<K, SampleSeries>, p99_limit: impl Fn(&K) -> u64) -> LatencyGate {
    LatencyGate {
        p99: cases.iter().all(|(case, samples)| samples.value_at_quantile(0.99) < p99_limit(case)),
        maximum: cases.values().all(|samples| samples.maximum() <= REALTIME_MAX_GATE_NANOS),
    }
}

impl GateResults {
    fn evaluate(
        production: &ProductionMetrics,
        agent: &AgentMetrics,
        realtime: &RealtimeMetrics,
        task_yields: &SampleSeries,
        iterations: u64,
        hardware_key_to_photon: bool,
    ) -> Self {
        let production_terminal_write = production.terminal.value_at_quantile(0.99) < TERMINAL_WRITE_P99_GATE_NANOS
            && production.report.dropped_frames == 0
            && production.report.presented_frames == production.report.published_frames;
        Self {
            large_file_open: production.report.open_nanos < LARGE_FILE_OPEN_MAX_GATE_NANOS,
            large_file_first_frame: production.report.first_desired_frame_nanos < LARGE_FILE_FIRST_FRAME_MAX_GATE_NANOS,
            large_file_open_to_terminal: production.report.open_to_first_terminal_write_nanos < LARGE_FILE_OPEN_TO_TERMINAL_MAX_GATE_NANOS,
            lsp_start: production.report.lsp_start_nanos < LSP_START_MAX_GATE_NANOS,
            lsp_ready: production.report.lsp_ready_nanos < LSP_START_MAX_GATE_NANOS,
            acp_start: production.report.acp_start_nanos < ACP_START_MAX_GATE_NANOS
                && production.report.acp_ready_nanos < ACP_START_MAX_GATE_NANOS
                && production.report.acp_list_ready_nanos < ACP_START_MAX_GATE_NANOS
                && agent.report.acp_observer_start_nanos < ACP_START_MAX_GATE_NANOS
                && agent.report.acp_initialize_nanos < ACP_START_MAX_GATE_NANOS
                && agent.report.acp_list_ready_nanos < ACP_START_MAX_GATE_NANOS,
            agent_switch: LatencyGate::measure(&agent.total, AGENT_SWITCH_P99_GATE_NANOS, AGENT_SWITCH_MAX_GATE_NANOS),
            production_desired: LatencyGate::measure(&production.desired, REALTIME_AGGREGATE_P99_GATE_NANOS, REALTIME_MAX_GATE_NANOS.saturating_add(1)),
            production_cases: case_gates(&production.cases, |case| production_case_p99_gate(case)),
            production_terminal_write,
            aggregate_realtime: LatencyGate::measure(&realtime.desired_grid, REALTIME_AGGREGATE_P99_GATE_NANOS, REALTIME_MAX_GATE_NANOS.saturating_add(1)),
            realtime_cases: case_gates(&realtime.cases, |case| case.p99_gate_nanos),
            task_yield: LatencyGate::measure(task_yields, TASK_YIELD_P99_GATE_NANOS, TASK_YIELD_MAX_GATE_NANOS),
            terminal_write: realtime.terminal.value_at_quantile(0.99) < TERMINAL_WRITE_P99_GATE_NANOS
                && realtime.presenter.dropped_frames == 0
                && realtime.terminal.len() == iterations,
            hardware_key_to_photon,
        }
    }

    const fn full_production_desired_frame(&self) -> bool {
        self.production_desired.passed() && self.production_cases.passed()
    }

    const fn realtime(&self) -> bool {
        self.aggregate_realtime.passed() && self.realtime_cases.passed()
    }

    const fn software_passed(&self) -> bool {
        self.large_file_open
            && self.large_file_first_frame
            && self.large_file_open_to_terminal
            && self.lsp_start
            && self.lsp_ready
            && self.acp_start
            && self.agent_switch.passed()
            && self.full_production_desired_frame()
            && self.realtime()
            && self.task_yield.passed()
            && self.terminal_write
            && self.production_terminal_write
    }

    const fn passed(&self, require_hardware_key_to_photon: bool) -> bool {
        self.software_passed() && (!require_hardware_key_to_photon || self.hardware_key_to_photon)
    }

    fn enforce(&self) -> Result<()> {
        for (passed, message) in [
            (self.large_file_open, "14,000-line Rust file open exceeded its 500 millisecond maximum gate"),
            (self.large_file_first_frame, "14,000-line Rust first desired frame exceeded its 5 millisecond maximum gate"),
            (self.large_file_open_to_terminal, "14,000-line Rust open-to-terminal-write exceeded its 600 millisecond maximum gate"),
            (self.lsp_start, "automatic language-server process start exceeded its 1 second maximum gate"),
            (self.lsp_ready, "automatic language-server initialization exceeded its 1 second maximum gate"),
            (self.acp_start, "automatic ACP process initialization or session listing exceeded its 1 second maximum gate"),
            (self.agent_switch.p99, "native agent switch-to-desired-frame p99 exceeded 500 microseconds"),
            (self.agent_switch.maximum, "native agent switch-to-desired-frame exceeded 1 millisecond"),
            (self.full_production_desired_frame(), "full TUI App desired-frame latency exceeded its p99 or 100 microsecond maximum gate"),
            (self.aggregate_realtime.p99 && self.realtime_cases.p99, "RealtimeCommand p99 exceeded its additionally tightened gate"),
            (self.aggregate_realtime.maximum && self.realtime_cases.maximum, "desired-frame worst observed latency exceeded 100 microseconds"),
            (self.task_yield.p99, "TaskCommand checkpoint-gap p99 exceeded its additionally tightened gate"),
            (self.task_yield.maximum, "TaskCommand checkpoint gap exceeded its additionally tightened maximum gate"),
            (self.terminal_write, "workspace-component terminal-write p99 exceeded its tightened gate"),
            (self.production_terminal_write, "full TUI App terminal-write-completed p99 exceeded its tightened gate"),
            (self.hardware_key_to_photon, "hardware key-to-photon hard gate failed or was unavailable"),
        ] {
            anyhow::ensure!(passed, message);
        }
        Ok(())
    }
}

fn production_case_p99_gate(case: &str) -> u64 {
    const ALIASES: [(&[&str], usize); 5] = [
        (&["insert_character", "enter_insert"], 0),
        (&["delete_character"], 1),
        (&["local_motion", "bottom_navigation", "cold_bottom_navigation", "leave_insert"], 2),
        (&["selection_change", "enter_visual"], 4),
        (&["viewport_navigation"], 5),
    ];
    ALIASES.iter().find(|(names, _)| names.contains(&case)).map_or(REALTIME_AGGREGATE_P99_GATE_NANOS, |(_, index)| REALTIME_CASES[*index].p99_gate_nanos)
}

fn case_report<K: Ord>(cases: &BTreeMap<K, SampleSeries>, gate: impl Fn(&K) -> u64, name: impl Fn(&K) -> String) -> serde_json::Map<String, Value> {
    cases
        .iter()
        .map(|(case, histogram)| {
            let gate_nanos = gate(case);
            let p99_passed = histogram.value_at_quantile(0.99) < gate_nanos;
            let observed_maximum = histogram.maximum();
            let maximum_passed = observed_maximum <= REALTIME_MAX_GATE_NANOS;
            (
                name(case),
                json!({
                    "hard_gate": true,
                    "p99_gate_nanos": gate_nanos,
                    "maximum_gate_nanos": REALTIME_MAX_GATE_NANOS,
                    "p99_passed": p99_passed,
                    "maximum_passed": maximum_passed,
                    "observed_maximum_nanos": observed_maximum,
                    "passed": p99_passed && maximum_passed,
                    "distribution": distribution(histogram),
                }),
            )
        })
        .collect()
}

fn realtime_case_report(metrics: &RealtimeMetrics) -> serde_json::Map<String, Value> {
    case_report(&metrics.cases, |case| case.p99_gate_nanos, |case| case.name.to_owned())
}

fn production_case_report(metrics: &ProductionMetrics) -> serde_json::Map<String, Value> {
    case_report(&metrics.cases, |case| production_case_p99_gate(case), ToString::to_string)
}

struct ReportInputs<'a> {
    arguments: &'a Arguments,
    pinned: bool,
    production: &'a ProductionMetrics,
    agent: &'a AgentMetrics,
    realtime: &'a RealtimeMetrics,
    task_yields: &'a SampleSeries,
    task_cancellations: &'a SampleSeries,
    hardware_key_to_photon: Value,
    gates: &'a GateResults,
}

fn production_workload_report(production: &ProductionMetrics, gates: &GateResults) -> Value {
    json!({
        "name": production.report.workload,
        "width": production.report.width,
        "height": production.report.height,
        "syntax_spans": production.report.syntax_spans,
        "synthetic_semantic_spans": production.report.synthetic_semantic_spans,
        "search_highlight_active": production.report.search_highlight_active,
        "diagnostic_count": production.report.diagnostic_count,
        "git_baseline_active": production.report.git_baseline_active,
        "setup_presentations": production.report.setup_presentations,
        "large_file_open": {
            "hard_gate": true,
            "maximum_gate_nanos": LARGE_FILE_OPEN_MAX_GATE_NANOS,
            "observed_nanos": production.report.open_nanos,
            "passed": gates.large_file_open,
        },
        "large_file_first_desired_frame": {
            "hard_gate": true,
            "maximum_gate_nanos": LARGE_FILE_FIRST_FRAME_MAX_GATE_NANOS,
            "observed_nanos": production.report.first_desired_frame_nanos,
            "passed": gates.large_file_first_frame,
        },
        "large_file_open_to_first_terminal_write": {
            "hard_gate": true,
            "maximum_gate_nanos": LARGE_FILE_OPEN_TO_TERMINAL_MAX_GATE_NANOS,
            "observed_nanos": production.report.open_to_first_terminal_write_nanos,
            "passed": gates.large_file_open_to_terminal,
        },
        "language_server_startup": {
            "coverage": "automatic_app_schedule_process_spawn_initialize_and_did_open",
            "hard_gate": true,
            "maximum_gate_nanos": LSP_START_MAX_GATE_NANOS,
            "process_started_nanos": production.report.lsp_start_nanos,
            "ready_nanos": production.report.lsp_ready_nanos,
            "process_started_passed": gates.lsp_start,
            "ready_passed": gates.lsp_ready,
            "passed": gates.lsp_start && gates.lsp_ready,
        },
        "agent_protocol_startup": {
            "coverage": "automatic_buffer_open_process_spawn_acp_v1_initialize_and_session_list",
            "hard_gate": true,
            "maximum_gate_nanos": ACP_START_MAX_GATE_NANOS,
            "process_started_nanos": production.report.acp_start_nanos,
            "ready_nanos": production.report.acp_ready_nanos,
            "session_list_ready_nanos": production.report.acp_list_ready_nanos,
            "passed": gates.acp_start,
        },
    })
}

fn component_grid_report(realtime: &RealtimeMetrics, gates: &GateResults) -> Value {
    json!({
        "coverage": "engine_and_workspace_composer_component_only",
        "omitted_production_stages": [
            "TUI App transaction side effects",
            "syntax and semantic decoration selection",
            "search, Git, diagnostic, and selection decorations",
            "editor overlays"
        ],
        "hard_gate": true,
        "p99_gate_nanos": REALTIME_AGGREGATE_P99_GATE_NANOS,
        "maximum_gate_nanos": REALTIME_MAX_GATE_NANOS,
        "p99_passed": gates.aggregate_realtime.p99,
        "maximum_passed": gates.aggregate_realtime.maximum,
        "observed_maximum_nanos": realtime.desired_grid.maximum(),
        "aggregate_passed": gates.aggregate_realtime.passed(),
        "passed": gates.realtime(),
        "distribution": distribution(&realtime.desired_grid),
        "realtime_commands": realtime_case_report(realtime),
    })
}

fn production_frame_report(production: &ProductionMetrics, gates: &GateResults) -> Value {
    json!({
        "coverage": "full_tui_app_decorations_overlays_and_workspace_renderer",
        "hard_gate": true,
        "p99_gate_nanos": REALTIME_AGGREGATE_P99_GATE_NANOS,
        "maximum_gate_nanos": REALTIME_MAX_GATE_NANOS,
        "p99_passed": gates.production_desired.p99,
        "maximum_passed": gates.production_desired.maximum,
        "case_p99_passed": gates.production_cases.p99,
        "case_maximum_passed": gates.production_cases.maximum,
        "observed_maximum_nanos": production.desired.maximum(),
        "passed": gates.full_production_desired_frame(),
        "distribution": distribution(&production.desired),
        "realtime_commands": production_case_report(production),
        "stage_distributions": {
            "input_dispatch": distribution(&production.input),
            "app_background_poll": distribution(&production.app_poll),
            "viewport_synchronization": distribution(&production.viewport_sync),
            "post_publication_provider_scheduling": distribution(&production.provider_schedule),
            "desired_frame_construction": distribution(&production.frame),
        },
        "workload": production_workload_report(production, gates),
    })
}

fn report(inputs: ReportInputs<'_>) -> Value {
    let ReportInputs { arguments, pinned, production, agent, realtime, task_yields, task_cancellations, hardware_key_to_photon, gates } = inputs;
    json!({
        "schema": 5,
        "unit": "nanoseconds",
        "iterations": arguments.iterations,
        "cpu_requested": arguments.cpu,
        "cpu_pinned": pinned,
        "software_passed": gates.software_passed(),
        "passed": gates.passed(arguments.gate),
        "physical_input_to_transaction_commit": distribution(&realtime.commit),
        "frame_snapshot_materialization": {
            "observed_maximum_nanos": realtime.frame_snapshot.maximum(),
            "distribution": distribution(&realtime.frame_snapshot),
        },
        "desired_grid_construction": {
            "observed_maximum_nanos": realtime.grid_build.maximum(),
            "distribution": distribution(&realtime.grid_build),
        },
        "component_physical_input_to_workspace_grid_ready": component_grid_report(realtime, gates),
        "physical_input_to_desired_frame_ready": production_frame_report(production, gates),
        "native_agent_interface": {
            "workload": agent.report.workload,
            "hard_gate": true,
            "live_agents": agent.report.live_agents,
            "transcript_lines_per_agent": agent.report.transcript_lines_per_agent,
            "replay_steps_per_agent": agent.report.replay_steps_per_agent,
            "acp_startup": {
                "coverage": "bounded_worker_process_spawn_acp_v1_initialize_and_session_list",
                "maximum_gate_nanos": ACP_START_MAX_GATE_NANOS,
                "handle_returned_nanos": agent.report.acp_handle_start_nanos,
                "interactive_observer_ready_nanos": agent.report.acp_observer_start_nanos,
                "initialized_nanos": agent.report.acp_initialize_nanos,
                "session_list_ready_nanos": agent.report.acp_list_ready_nanos,
                "passed": gates.acp_start,
            },
            "switch_to_desired_frame": {
                "iterations": agent.report.requested_iterations,
                "p99_gate_nanos": AGENT_SWITCH_P99_GATE_NANOS,
                "maximum_gate_nanos": AGENT_SWITCH_MAX_GATE_NANOS,
                "p99_passed": gates.agent_switch.p99,
                "maximum_passed": gates.agent_switch.maximum,
                "passed": gates.agent_switch.passed(),
                "distribution": distribution(&agent.total),
                "input_dispatch": distribution(&agent.input),
                "desired_frame": distribution(&agent.frame),
            },
            "passed": gates.acp_start && gates.agent_switch.passed(),
        },
        "task_command_yield_to_ui": {
            "hard_gate": true,
            "passed": gates.task_yield.passed(),
            "p99_gate_nanos": TASK_YIELD_P99_GATE_NANOS,
            "maximum_gate_nanos": TASK_YIELD_MAX_GATE_NANOS,
            "p99_passed": gates.task_yield.p99,
            "maximum_passed": gates.task_yield.maximum,
            "distribution": distribution(task_yields),
        },
        "task_command_cancellation_latency": distribution(task_cancellations),
        "component_input_to_terminal_write_completed": {
            "boundary": "termina serialization plus successful OS Unix-socket write; excludes terminal-emulator parsing and display",
            "hard_gate": true,
            "p99_gate_nanos": TERMINAL_WRITE_P99_GATE_NANOS,
            "passed": gates.terminal_write,
            "distribution": distribution(&realtime.terminal),
        },
        "input_to_terminal_write_completed": {
            "coverage": "full_tui_app_termina_and_os_write",
            "boundary": production.report.terminal_write_boundary,
            "hard_gate": true,
            "p99_gate_nanos": TERMINAL_WRITE_P99_GATE_NANOS,
            "passed": gates.production_terminal_write,
            "distribution": distribution(&production.terminal),
        },
        "component_terminal_backpressure": {
            "published_frames": realtime.presenter.published_frames,
            "scenario_baseline_presentations": arguments.iterations,
            "measured_presentations": arguments.iterations,
            "dropped_frames": realtime.presenter.dropped_frames,
            "presented_frames": realtime.presenter.presented_frames,
            "backend_writes": realtime.backend_writes,
            "terminal_patches": realtime.terminal_patches,
        },
        "terminal_backpressure": {
            "published_frames": production.report.published_frames,
            "scenario_setup_presentations": production.report.setup_presentations,
            "dropped_frames": production.report.dropped_frames,
            "presented_frames": production.report.presented_frames,
        },
        "physical_input_only": true,
        "macro_replay_keys_included": false,
        "hardware_key_to_photon": hardware_key_to_photon,
        "runner_contract": {
            "bare_metal_declared": bare_metal_declared(),
            "fixed_workloads": true,
            "render_path": "full_tui_app_dotfile_profile_termina_and_os_write_plus_component_breakdown",
            "full_production_desired_frame_covered": true,
            "gate_authoritative": arguments.gate,
        },
    })
}

fn main() -> Result<()> {
    let process_arguments = env::args().skip(1).collect::<Vec<_>>();
    if process_arguments.first().map(String::as_str) == Some("--internal-provider-host") {
        wren_provider::serve(io::stdin().lock(), io::stdout().lock())?;
        return Ok(());
    }
    if process_arguments.first().map(String::as_str) == Some("--internal-lsp-host") {
        return run_internal_lsp_host();
    }
    if process_arguments.first().map(String::as_str) == Some("--internal-acp-host") {
        return run_internal_acp_host();
    }
    if process_arguments.first().map(String::as_str) == Some("--production-probe-child") {
        return run_production_probe_child(&process_arguments[1..]);
    }
    if process_arguments.first().map(String::as_str) == Some("--agent-probe-child") {
        return run_agent_probe_child(&process_arguments[1..]);
    }
    // Component probes model the same latency-sensitive UI ownership thread
    // as the production App child and therefore use the identical scheduling
    // class. Background task/provider lanes install their own lower class.
    wren_scheduling::mark_interactive();
    let arguments = Arguments::parse(10_000)?;
    let pinned = pin_requested_cpu(arguments.cpu);
    validate_gate_environment(&arguments, pinned)?;
    let production = production_metrics(arguments.iterations)?;
    let agent = agent_metrics(arguments.iterations)?;
    let realtime = realtime_metrics(arguments.iterations)?;

    let task_samples = arguments.iterations.clamp(1, 100);
    let (task_yields, task_cancellations) = task_metrics(task_samples)?;
    let (hardware_key_to_photon, hardware_key_to_photon_pass) = key_to_photon_report();
    let gates = GateResults::evaluate(&production, &agent, &realtime, &task_yields, arguments.iterations, hardware_key_to_photon_pass);
    let report = report(ReportInputs {
        arguments: &arguments,
        pinned,
        production: &production,
        agent: &agent,
        realtime: &realtime,
        task_yields: &task_yields,
        task_cancellations: &task_cancellations,
        hardware_key_to_photon,
        gates: &gates,
    });
    emit_report(&report, arguments.output.as_deref())?;
    if arguments.gate {
        gates.enforce()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desired_frame_worst_observed_boundary_is_one_hundred_microseconds() {
        const { assert!(REALTIME_MAX_GATE_NANOS == 100_000) }
    }

    #[test]
    fn physical_rig_gate_requires_a_second_strict_ten_percent_improvement() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let report_path = directory.path().join("photon.json");
        let write_report = |measured_p99_nanos| {
            fs::write(
                &report_path,
                serde_json::to_vec(&json!({
                    "schema": 1,
                    "rig_id": "test-photodiode",
                    "samples": 10_000,
                    "baseline_p99_nanos": 1_000,
                    "measured_p99_nanos": measured_p99_nanos,
                }))
                .expect("serialize rig report"),
            )
            .expect("write rig report");
        };

        write_report(809);
        let (passing, passed) = key_to_photon_report_from_path(Some(report_path.clone()));
        assert!(passed);
        assert_eq!(passing["p99_gate_nanos"], 810);
        assert_eq!(passing["hard_gate"], true);

        write_report(810);
        let (failing, passed) = key_to_photon_report_from_path(Some(report_path));
        assert!(!passed);
        assert_eq!(failing["passed"], false);
    }

    #[test]
    fn missing_physical_rig_report_is_a_hard_failure() {
        let (report, passed) = key_to_photon_report_from_path(None);
        assert!(!passed);
        assert_eq!(report["hard_gate"], true);
        assert_eq!(report["passed"], false);
    }
}
