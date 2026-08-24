#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::time::Duration;

#[cfg(any(test, feature = "benchmarking"))]
use std::io::Read;
#[cfg(any(test, feature = "benchmarking"))]
use std::os::unix::net::UnixStream;
#[cfg(any(test, feature = "benchmarking"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
#[cfg(any(test, feature = "benchmarking"))]
use std::thread;

use base64::Engine as _;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use termina::escape::csi::{Csi, Keyboard, KittyKeyboardFlags};
use termina::escape::osc::{Osc, Selection};
use termina::event::{KeyCode as TermKeyCode, KeyEventKind, Modifiers as TermModifiers, MouseButton, MouseEventKind};
use termina::{Event, Parser, PlatformTerminal, Terminal};
use thiserror::Error;
use wren_types::Modifiers;
pub use wren_types::{KeyCode as TerminalKeyCode, KeyEvent as TerminalKey};
use wren_view::{CellColor, CellRow, CellStyle, RasterLayer, RasterQuad, TerminalUpdate};

pub trait TerminalBackend {
    type Error;

    fn submit(&mut self, update: &TerminalUpdate) -> Result<(), Self::Error>;

    /// Optional terminal-control operation. Presentation owns the terminal
    /// writer, so callers enqueue controls instead of acquiring a writer lock
    /// from the physical-input path.
    fn copy_osc52(&mut self, _selection: ClipboardSelection, _text: &str) -> Result<(), String> {
        Err("terminal backend does not support OSC 52 clipboard writes".to_owned())
    }
}

/// Benchmark writer whose successful writes have crossed into an OS socket
/// buffer. A drain thread prevents the synthetic peer from introducing
/// artificial backpressure. This deliberately stops at the kernel-write
/// boundary; terminal-emulator parsing and display are measured only by the
/// physical key-to-photon rig.
#[cfg(any(test, feature = "benchmarking"))]
pub struct KernelTerminalWriter {
    stream: UnixStream,
    accepted_bytes: Arc<AtomicU64>,
}

#[cfg(any(test, feature = "benchmarking"))]
#[derive(Clone)]
pub struct KernelTerminalWriteProbe {
    accepted_bytes: Arc<AtomicU64>,
}

#[cfg(any(test, feature = "benchmarking"))]
impl KernelTerminalWriter {
    pub fn open() -> io::Result<(Self, KernelTerminalWriteProbe)> {
        let (stream, mut drain) = UnixStream::pair()?;
        let accepted_bytes = Arc::new(AtomicU64::new(0));
        let probe = KernelTerminalWriteProbe { accepted_bytes: Arc::clone(&accepted_bytes) };
        let worker = thread::Builder::new().name("wren-terminal-benchmark-drain".to_owned()).spawn(move || {
            // The peer stands in for an interactive terminal emulator. It
            // only drains the socket and must stay responsive enough that the
            // measured kernel-write boundary does not include synthetic peer
            // starvation under host load.
            let _ = qos_threads::set_current_thread(qos_threads::Qos::High);
            let mut buffer = [0_u8; 64 * 1_024];
            while let Ok(count) = drain.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                std::hint::black_box(&buffer[..count]);
            }
        })?;
        drop(worker);
        Ok((Self { stream, accepted_bytes }, probe))
    }
}

#[cfg(any(test, feature = "benchmarking"))]
impl KernelTerminalWriteProbe {
    #[must_use]
    pub fn accepted_bytes(&self) -> u64 {
        self.accepted_bytes.load(Ordering::Relaxed)
    }
}

#[cfg(any(test, feature = "benchmarking"))]
impl Write for KernelTerminalWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        std::hint::black_box(buffer);
        let written = self.stream.write(buffer)?;
        self.accepted_bytes.fetch_add(u64::try_from(written).unwrap_or(u64::MAX), Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalInput {
    Key(TerminalKey),
    Paste(String),
    Resized(TerminalDimensions),
    Mouse { action: MouseAction, column: usize, row: usize },
    Ignored,
}

/// Cell and pixel dimensions reported by the terminal for one viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalDimensions {
    pub columns: usize,
    pub rows: usize,
    pub pixel_width: Option<usize>,
    pub pixel_height: Option<usize>,
}

impl TerminalDimensions {
    #[must_use]
    pub fn cell_height_to_width(self) -> Option<f64> {
        let pixel_width = self.pixel_width.filter(|width| *width > 0)? as f64;
        let pixel_height = self.pixel_height.filter(|height| *height > 0)? as f64;
        let columns = self.columns.max(1) as f64;
        let rows = self.rows.max(1) as f64;
        Some((pixel_height * columns) / (pixel_width * rows))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    /// Negative scrolls toward earlier lines; positive toward later lines.
    Scroll(isize),
    Click,
    Drag,
    Release,
}

impl TerminalInput {
    pub const fn scroll(lines: isize, column: usize, row: usize) -> Self {
        Self::Mouse { action: MouseAction::Scroll(lines), column, row }
    }

    pub const fn click(column: usize, row: usize) -> Self {
        Self::Mouse { action: MouseAction::Click, column, row }
    }

    pub const fn drag(column: usize, row: usize) -> Self {
        Self::Mouse { action: MouseAction::Drag, column, row }
    }

    pub const fn release(column: usize, row: usize) -> Self {
        Self::Mouse { action: MouseAction::Release, column, row }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardSelection {
    Clipboard,
    Primary,
}

impl ClipboardSelection {
    const fn termina(self) -> Selection {
        [Selection::CLIPBOARD, Selection::PRIMARY][self as usize]
    }
}

#[derive(Debug, Error)]
pub enum TerminalError {
    #[error("terminal initialization failed: {0}")]
    Initialize(String),
    #[error("terminal rendering failed: {0}")]
    Render(String),
    #[error("terminal input failed: {0}")]
    Input(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Interactive Termina terminal. Wren owns application protocol modes while
/// Termina owns the platform raw/cooked mode and input parser.
pub struct SystemTerminalBackend {
    terminal: PlatformTerminal,
    renderer: Renderer,
    deferred_parser: Parser,
    deferred_input: VecDeque<TerminalInput>,
}

impl SystemTerminalBackend {
    pub fn open() -> Result<Self, TerminalError> {
        let mut terminal = PlatformTerminal::new().map_err(|error| TerminalError::Initialize(error.to_string()))?;
        terminal.enter_raw_mode().map_err(|error| TerminalError::Initialize(error.to_string()))?;
        if let Err(error) = initialize_terminal(&mut terminal) {
            let _ = cleanup_terminal(&mut terminal);
            let _ = terminal.enter_cooked_mode();
            return Err(TerminalError::Initialize(error.to_string()));
        }
        terminal.set_panic_hook(|output| {
            let _ = cleanup_terminal(output);
            let _ = output.flush();
        });
        Ok(Self { terminal, renderer: Renderer::new(), deferred_parser: Parser::default(), deferred_input: VecDeque::new() })
    }

    pub fn size(&mut self) -> Result<TerminalDimensions, TerminalError> {
        self.terminal.get_dimensions().map(terminal_dimensions).map_err(|error| TerminalError::Input(error.to_string()))
    }

    pub fn poll_input(&mut self, timeout: Option<Duration>) -> Result<Option<TerminalInput>, TerminalError> {
        if let Some(input) = self.deferred_input.pop_front() {
            return Ok(Some(input));
        }
        let available = self.terminal.poll(|_| true, timeout).map_err(|error| TerminalError::Input(error.to_string()))?;
        if !available {
            return Ok(None);
        }
        self.terminal.read(|_| true).map(map_input).map(Some).map_err(|error| TerminalError::Input(error.to_string()))
    }

    /// Reads a clipboard selection from the client terminal using OSC 52.
    /// This deliberately operates on `/dev/tty`: stdout may be forwarded over
    /// SSH, while the terminal device remains the client-services boundary.
    /// Bytes typed during the bounded query are parsed and replayed afterward.
    pub fn paste_osc52(&mut self, selection: ClipboardSelection, timeout: Duration) -> Result<Option<String>, TerminalError> {
        use std::fs::OpenOptions;
        use std::io::{ErrorKind, Read};
        use std::thread;
        use std::time::Instant;

        const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024 / 3 + 64;
        let Ok(mut tty) = OpenOptions::new().read(true).open("/dev/tty") else {
            return Ok(None);
        };
        let flags = rustix::fs::fcntl_getfl(&tty).map_err(|error| TerminalError::Input(error.to_string()))?;
        rustix::fs::fcntl_setfl(&tty, flags | rustix::fs::OFlags::NONBLOCK).map_err(|error| TerminalError::Input(error.to_string()))?;
        write!(self.terminal, "{}", Osc::QuerySelection(selection.termina()))?;
        self.terminal.flush()?;

        let started = Instant::now();
        let mut response = Vec::with_capacity(1024);
        let mut chunk = [0_u8; 4096];
        while started.elapsed() < timeout {
            match tty.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    response.extend_from_slice(&chunk[..read]);
                    if response.len() > MAX_RESPONSE_BYTES {
                        return Err(TerminalError::Input("OSC 52 clipboard response exceeds 1 MiB".to_owned()));
                    }
                    if let Some((text, range)) = decode_osc52_response(&response, selection)? {
                        self.defer_terminal_bytes(&response[..range.start]);
                        self.defer_terminal_bytes(&response[range.end..]);
                        return Ok(Some(text));
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(TerminalError::Io(error)),
            }
        }
        self.defer_terminal_bytes(&response);
        Ok(None)
    }

    fn defer_terminal_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.deferred_parser.parse(bytes, false);
        while let Some(event) = self.deferred_parser.pop() {
            let input = map_input(event);
            if input != TerminalInput::Ignored {
                self.deferred_input.push_back(input);
            }
        }
    }
}

fn decode_osc52_response(bytes: &[u8], wanted: ClipboardSelection) -> Result<Option<(String, std::ops::Range<usize>)>, TerminalError> {
    const PREFIX: &[u8] = b"\x1b]52;";
    let Some(start) = bytes.windows(PREFIX.len()).position(|window| window == PREFIX) else {
        return Ok(None);
    };
    let fields = start + PREFIX.len();
    let Some(selection_end) = bytes[fields..].iter().position(|byte| *byte == b';') else {
        return Ok(None);
    };
    let selection_end = fields + selection_end;
    let wanted = match wanted {
        ClipboardSelection::Clipboard => b'c',
        ClipboardSelection::Primary => b'p',
    };
    if !bytes[fields..selection_end].contains(&wanted) {
        return Ok(None);
    }
    let payload_start = selection_end + 1;
    let terminator = bytes[payload_start..]
        .iter()
        .position(|byte| *byte == 0x07)
        .map(|offset| (payload_start + offset, 1))
        .or_else(|| bytes[payload_start..].windows(2).position(|window| window == b"\x1b\\").map(|offset| (payload_start + offset, 2)));
    let Some((payload_end, terminator_len)) = terminator else {
        return Ok(None);
    };
    let payload = &bytes[payload_start..payload_end];
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload))
        .map_err(|error| TerminalError::Input(format!("invalid OSC 52 clipboard response: {error}")))?;
    let text = String::from_utf8(decoded).map_err(|error| TerminalError::Input(format!("OSC 52 clipboard is not UTF-8: {error}")))?;
    Ok(Some((text, start..payload_end + terminator_len)))
}

impl Drop for SystemTerminalBackend {
    fn drop(&mut self) {
        let _ = cleanup_terminal(&mut self.terminal);
        let _ = self.terminal.flush();
        let _ = self.terminal.enter_cooked_mode();
    }
}

impl TerminalBackend for SystemTerminalBackend {
    type Error = TerminalError;

    fn submit(&mut self, update: &TerminalUpdate) -> Result<(), Self::Error> {
        self.renderer.submit(&mut self.terminal, update)
    }
}

/// Termina-backed renderer. Termina types do not escape this crate.
pub struct TerminaBackend<W> {
    writer: W,
    renderer: Renderer,
}

impl<W: Write> TerminaBackend<W> {
    pub fn new(writer: W) -> Self {
        Self { writer, renderer: Renderer::new() }
    }

    /// Copies through the client terminal, so workspace-side code never gains
    /// access to the local clipboard. OSC 52 is bounded to avoid turning a
    /// register into an unbounded terminal escape.
    pub fn copy_osc52(&mut self, selection: ClipboardSelection, text: &str) -> Result<(), TerminalError> {
        const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(TerminalError::Io(io::Error::new(io::ErrorKind::InvalidInput, "clipboard register exceeds the 1 MiB OSC 52 limit")));
        }
        write!(self.writer, "{}", Osc::SetSelection(selection.termina(), text))?;
        self.writer.flush()?;
        Ok(())
    }
}

impl<W: Write> TerminalBackend for TerminaBackend<W> {
    type Error = TerminalError;

    fn submit(&mut self, update: &TerminalUpdate) -> Result<(), Self::Error> {
        self.renderer.submit(&mut self.writer, update)
    }

    fn copy_osc52(&mut self, selection: ClipboardSelection, text: &str) -> Result<(), String> {
        Self::copy_osc52(self, selection, text).map_err(|error| error.to_string())
    }
}

struct Renderer {
    buffer: Vec<u8>,
    style_cache: StyleCache,
    row_cache: TerminalRowCache,
}

impl Renderer {
    fn new() -> Self {
        Self { buffer: Vec::with_capacity(64 * 1024), style_cache: StyleCache::default(), row_cache: TerminalRowCache::default() }
    }

    fn submit(&mut self, writer: &mut impl Write, update: &TerminalUpdate) -> Result<(), TerminalError> {
        self.buffer.clear();
        self.buffer.extend_from_slice(SYNCHRONIZED_OUTPUT_BEGIN);
        render_update(&mut self.buffer, update, &mut self.style_cache, &mut self.row_cache)?;
        self.buffer.extend_from_slice(SYNCHRONIZED_OUTPUT_END);
        writer.write_all(&self.buffer)?;
        writer.flush().map_err(|error| TerminalError::Render(error.to_string()))
    }
}

const SYNCHRONIZED_OUTPUT_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNCHRONIZED_OUTPUT_END: &[u8] = b"\x1b[?2026l";
const TERMINAL_MODES_ON: &[u8] = b"\x1b[?1049h\x1b[?2004h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2027h";
const TERMINAL_MODES_OFF: &[u8] = b"\x1b[?2027l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1049l";

fn initialize_terminal(output: &mut impl Write) -> io::Result<()> {
    // Button-event tracking reports motion only while a button is held. That
    // is enough for selection without the unbounded idle pointer stream from
    // any-event mode 1003.
    output.write_all(TERMINAL_MODES_ON)?;
    write!(output, "{}", Csi::Keyboard(Keyboard::PushFlags(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS)),)?;
    output.flush()
}

fn cleanup_terminal(output: &mut impl Write) -> io::Result<()> {
    delete_kitty_raster_layer(output, TerminalRasterPlane::Background)?;
    delete_kitty_raster_layer(output, TerminalRasterPlane::Foreground)?;
    output.write_all(b"\x1b[m\x1b[?2026l\x1b[?25h\x1b[<1u")?;
    output.write_all(TERMINAL_MODES_OFF)
}

fn render_update(
    output: &mut impl Write,
    update: &TerminalUpdate,
    style_cache: &mut StyleCache,
    row_cache: &mut TerminalRowCache,
) -> Result<(), TerminalError> {
    output.write_all(b"\x1b[?25l")?;
    if update.clear {
        output.write_all(b"\x1b[m\x1b[2J")?;
    }
    if let Some(layer) = &update.raster_layers.background {
        write_kitty_raster_layer_update(output, layer, TerminalRasterPlane::Background)?;
    }
    for (row, cells) in &update.rows {
        write!(output, "\x1b[{};1H", row.saturating_add(1))?;
        write_terminal_row(output, cells, style_cache, row_cache)?;
    }
    if let Some(layer) = &update.raster_layers.foreground {
        write_kitty_raster_layer_update(output, layer, TerminalRasterPlane::Foreground)?;
    }
    write!(output, "\x1b[{};{}H\x1b[?25h", update.cursor.1.saturating_add(1), update.cursor.0.saturating_add(1))?;
    Ok(())
}

struct CachedTerminalRow {
    row: Weak<CellRow>,
    bytes: Box<[u8]>,
}

type TerminalRowCache = HashMap<usize, CachedTerminalRow>;

fn write_terminal_row(output: &mut impl Write, row: &Arc<CellRow>, style_cache: &mut StyleCache, row_cache: &mut TerminalRowCache) -> io::Result<()> {
    let key = Arc::as_ptr(row) as usize;
    if let Some(cached) = row_cache.get(&key)
        && cached.row.as_ptr() == Arc::as_ptr(row)
        && cached.row.strong_count() > 0
    {
        return output.write_all(&cached.bytes);
    }

    let mut bytes = Vec::with_capacity(row.cells.len().saturating_mul(2).max(32));
    let mut active_style = None;
    for cell in &row.cells {
        write_style_if_changed(&mut bytes, cell.style, &mut active_style, style_cache)?;
        bytes.write_all(cell.grapheme.as_bytes())?;
    }
    let clear_style = row.cells.last().map_or_else(CellStyle::default, |cell| cell.style);
    write_style_if_changed(&mut bytes, clear_style, &mut active_style, style_cache)?;
    bytes.write_all(b"\x1b[K")?;
    output.write_all(&bytes)?;

    const TERMINAL_ROW_CACHE_CAPACITY: usize = 2_048;
    if row_cache.len() >= TERMINAL_ROW_CACHE_CAPACITY {
        row_cache.retain(|_, cached| cached.row.strong_count() > 0);
        if row_cache.len() >= TERMINAL_ROW_CACHE_CAPACITY {
            row_cache.clear();
        }
    }
    row_cache.insert(key, CachedTerminalRow { row: Arc::downgrade(row), bytes: bytes.into_boxed_slice() });
    Ok(())
}

const KITTY_BACKGROUND_RASTER_IMAGE_ID: u32 = 0x5752_454e;
const KITTY_FOREGROUND_RASTER_IMAGE_ID: u32 = 0x5752_454f;
const KITTY_PAYLOAD_CHUNK_BYTES: usize = 4096;

#[derive(Clone, Copy)]
enum TerminalRasterPlane {
    Background,
    Foreground,
}

impl TerminalRasterPlane {
    const fn image_id(self) -> u32 {
        match self {
            Self::Background => KITTY_BACKGROUND_RASTER_IMAGE_ID,
            Self::Foreground => KITTY_FOREGROUND_RASTER_IMAGE_ID,
        }
    }

    const fn z_index(self) -> i8 {
        match self {
            Self::Background => -1,
            Self::Foreground => 1,
        }
    }
}

fn write_kitty_raster_layer_update(output: &mut impl Write, layer: &Option<Arc<RasterLayer>>, plane: TerminalRasterPlane) -> Result<(), TerminalError> {
    match layer {
        Some(layer) => write_kitty_raster_layer(output, layer, plane),
        None => delete_kitty_raster_layer(output, plane).map_err(TerminalError::Io),
    }
}

fn delete_kitty_raster_layer(output: &mut impl Write, plane: TerminalRasterPlane) -> io::Result<()> {
    write!(output, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", plane.image_id())
}

fn write_kitty_raster_layer(output: &mut impl Write, layer: &RasterLayer, plane: TerminalRasterPlane) -> Result<(), TerminalError> {
    let rgb = rasterize_quads(layer.width, layer.height, layer.background, &layer.quads)?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&rgb)?;
    let payload = encoder.finish()?;
    output.write_all(b"\x1b[1;1H")?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
    let mut chunks = encoded.as_bytes().chunks(KITTY_PAYLOAD_CHUNK_BYTES).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = usize::from(chunks.peek().is_some());
        if first {
            write!(
                output,
                "\x1b_Ga=T,f=24,o=z,s={},v={},i={},p=1,c={},r={},C=1,z={},q=2,m={more};",
                layer.width,
                layer.height,
                plane.image_id(),
                layer.columns,
                layer.rows,
                plane.z_index(),
            )?;
            first = false;
        } else {
            write!(output, "\x1b_Gm={more};")?;
        }
        output.write_all(chunk)?;
        output.write_all(b"\x1b\\")?;
    }
    Ok(())
}

fn rasterize_quads(width: usize, height: usize, background: wren_view::RgbColor, quads: &[RasterQuad]) -> Result<Vec<u8>, TerminalError> {
    let byte_count = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| TerminalError::Render("raster overlay dimensions overflow".to_owned()))?;
    let mut rgb = vec![0; byte_count];
    for pixel in rgb.chunks_exact_mut(3) {
        pixel.copy_from_slice(&[background.red, background.green, background.blue]);
    }
    for quad in quads {
        if quad.vertices.iter().flatten().any(|coordinate| !coordinate.is_finite())
            || quad.border.is_some_and(|border| !border.width.is_finite() || border.width < 0.0)
        {
            return Err(TerminalError::Render("raster overlay contains a non-finite quad".to_owned()));
        }
        let inverse_edge_lengths = std::array::from_fn(|edge| {
            let start = quad.vertices[edge];
            let end = quad.vertices[(edge + 1) % 4];
            (end[0] - start[0]).hypot(end[1] - start[1]).max(f32::EPSILON).recip()
        });
        let min_x = quad.vertices.iter().map(|point| point[0]).fold(f32::INFINITY, f32::min).floor().clamp(0.0, width as f32) as usize;
        let max_x = quad.vertices.iter().map(|point| point[0]).fold(f32::NEG_INFINITY, f32::max).ceil().clamp(0.0, width as f32) as usize;
        let min_y = quad.vertices.iter().map(|point| point[1]).fold(f32::INFINITY, f32::min).floor().clamp(0.0, height as f32) as usize;
        let max_y = quad.vertices.iter().map(|point| point[1]).fold(f32::NEG_INFINITY, f32::max).ceil().clamp(0.0, height as f32) as usize;
        for row in min_y..max_y {
            for column in min_x..max_x {
                let point = [column as f32 + 0.5, row as f32 + 0.5];
                let Some(edge_distance) = point_in_quad(point, quad.vertices, inverse_edge_lengths) else {
                    continue;
                };
                let color = quad.border.filter(|border| edge_distance <= border.width).map_or(quad.color, |border| border.color);
                let offset = (row * width + column) * 3;
                rgb[offset..offset + 3].copy_from_slice(&[color.red, color.green, color.blue]);
            }
        }
    }
    Ok(rgb)
}

#[inline]
fn point_in_quad(point: [f32; 2], vertices: [[f32; 2]; 4], inverse_edge_lengths: [f32; 4]) -> Option<f32> {
    let mut has_positive = false;
    let mut has_negative = false;
    let mut edge_distance = f32::INFINITY;
    for edge in 0..4 {
        let start = vertices[edge];
        let end = vertices[(edge + 1) % 4];
        let cross = (end[0] - start[0]) * (point[1] - start[1]) - (end[1] - start[1]) * (point[0] - start[0]);
        has_positive |= cross > 0.0;
        has_negative |= cross < 0.0;
        if has_positive && has_negative {
            return None;
        }
        edge_distance = edge_distance.min(cross.abs() * inverse_edge_lengths[edge]);
    }
    Some(edge_distance)
}

fn write_style_if_changed(output: &mut impl Write, style: CellStyle, active_style: &mut Option<CellStyle>, cache: &mut StyleCache) -> io::Result<()> {
    if *active_style == Some(style) {
        return Ok(());
    }
    *active_style = Some(style);
    let key = style_key(style);
    if let Some(bytes) = cache.get(&key) {
        return output.write_all(bytes);
    }
    let mut bytes = Vec::with_capacity(48);
    write_style(&mut bytes, style)?;
    output.write_all(&bytes)?;
    if cache.len() < STYLE_CACHE_CAPACITY {
        cache.insert(key, bytes.into_boxed_slice());
    }
    Ok(())
}

const STYLE_CACHE_CAPACITY: usize = 65_536;

type StyleCache = HashMap<u128, Box<[u8]>>;

fn style_key(style: CellStyle) -> u128 {
    u128::from(style.attributes) | (u128::from(color_key(style.foreground)) << 8) | (u128::from(color_key(style.background)) << 40)
}

const fn color_key(color: Option<CellColor>) -> u32 {
    match color {
        None => 0,
        Some(CellColor::Theme(_)) => 3,
        Some(CellColor::Palette(index)) => 1 | (index as u32) << 2,
        Some(CellColor::Rgb(color)) => 2 | (color.red as u32) << 2 | (color.green as u32) << 10 | (color.blue as u32) << 18,
    }
}

fn write_style(output: &mut impl Write, style: CellStyle) -> io::Result<()> {
    output.write_all(b"\x1b[0")?;
    for (enabled, code) in [(style.bold(), 1), (style.italic(), 3), (style.underline(), 4), (style.reverse(), 7), (style.strikethrough(), 9)] {
        if enabled {
            write!(output, ";{code}")?;
        }
    }
    write_color(output, 38, style.foreground)?;
    write_color(output, 48, style.background)?;
    output.write_all(b"m")
}

fn write_color(output: &mut impl Write, channel: u8, color: Option<CellColor>) -> io::Result<()> {
    match color {
        None => Ok(()),
        Some(CellColor::Theme(_)) => Err(io::Error::new(io::ErrorKind::InvalidData, "editor theme color reached the terminal before resolution")),
        Some(CellColor::Palette(index)) => write!(output, ";{channel};5;{index}"),
        Some(CellColor::Rgb(color)) => write!(output, ";{channel};2;{};{};{}", color.red, color.green, color.blue),
    }
}

fn map_input(input: Event) -> TerminalInput {
    match input {
        Event::Key(event) if event.kind != KeyEventKind::Release => {
            let Some((code, forced_shift)) = map_key_code(event.code) else {
                return TerminalInput::Ignored;
            };
            let printable = matches!(code, TerminalKeyCode::Char(_));
            let mut modifiers = Modifiers::empty();
            modifiers.set(Modifiers::SHIFT, forced_shift || (!printable && event.modifiers.contains(TermModifiers::SHIFT)));
            modifiers.set(Modifiers::CONTROL, event.modifiers.contains(TermModifiers::CONTROL));
            modifiers.set(Modifiers::ALT, event.modifiers.contains(TermModifiers::ALT));
            modifiers.set(Modifiers::SUPER, event.modifiers.contains(TermModifiers::SUPER));
            TerminalInput::Key(TerminalKey::modified(code, modifiers))
        }
        Event::Paste(text) => TerminalInput::Paste(text),
        Event::WindowResized(size) => TerminalInput::Resized(terminal_dimensions(size)),
        Event::Mouse(event) => match event.kind {
            MouseEventKind::Down(MouseButton::Left) => TerminalInput::click(usize::from(event.column), usize::from(event.row)),
            MouseEventKind::Drag(MouseButton::Left) => TerminalInput::drag(usize::from(event.column), usize::from(event.row)),
            MouseEventKind::Up(MouseButton::Left) => TerminalInput::release(usize::from(event.column), usize::from(event.row)),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                TerminalInput::scroll(if event.kind == MouseEventKind::ScrollUp { -3 } else { 3 }, usize::from(event.column), usize::from(event.row))
            }
            _ => TerminalInput::Ignored,
        },
        Event::Key(_) | Event::FocusIn | Event::FocusOut | Event::Csi(_) | Event::Osc(_) | Event::Dcs(_) => TerminalInput::Ignored,
    }
}

fn terminal_dimensions(size: termina::WindowSize) -> TerminalDimensions {
    TerminalDimensions {
        columns: usize::from(size.cols.max(1)),
        rows: usize::from(size.rows.max(1)),
        pixel_width: size.pixel_width.filter(|width| *width > 0).map(usize::from),
        pixel_height: size.pixel_height.filter(|height| *height > 0).map(usize::from),
    }
}

fn map_key_code(code: TermKeyCode) -> Option<(TerminalKeyCode, bool)> {
    Some(match code {
        TermKeyCode::Char(character) => (TerminalKeyCode::Char(character), false),
        TermKeyCode::Escape => (TerminalKeyCode::Escape, false),
        TermKeyCode::Enter => (TerminalKeyCode::Enter, false),
        TermKeyCode::Tab => (TerminalKeyCode::Tab, false),
        TermKeyCode::BackTab => (TerminalKeyCode::Tab, true),
        TermKeyCode::Backspace => (TerminalKeyCode::Backspace, false),
        TermKeyCode::Delete => (TerminalKeyCode::Delete, false),
        TermKeyCode::Insert => (TerminalKeyCode::Insert, false),
        TermKeyCode::Home => (TerminalKeyCode::Home, false),
        TermKeyCode::End => (TerminalKeyCode::End, false),
        TermKeyCode::PageUp => (TerminalKeyCode::PageUp, false),
        TermKeyCode::PageDown => (TerminalKeyCode::PageDown, false),
        TermKeyCode::Left => (TerminalKeyCode::Left, false),
        TermKeyCode::Right => (TerminalKeyCode::Right, false),
        TermKeyCode::Up => (TerminalKeyCode::Up, false),
        TermKeyCode::Down => (TerminalKeyCode::Down, false),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct CountingSink {
        writes: usize,
        flushes: usize,
        bytes: Vec<u8>,
    }

    impl Write for CountingSink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    fn parse_one(bytes: &[u8]) -> TerminalInput {
        let mut parser = Parser::default();
        parser.parse(bytes, false);
        map_input(parser.pop().expect("parsed event"))
    }

    #[test]
    fn termina_submits_each_complete_patch_set_with_one_writer_call() {
        let mut sink = CountingSink::default();
        TerminaBackend::new(&mut sink).submit(&TerminalUpdate { cursor: (2, 3), ..TerminalUpdate::default() }).expect("submit update");
        assert_eq!(sink.writes, 1);
        assert_eq!(sink.flushes, 1);
        assert!(sink.bytes.starts_with(SYNCHRONIZED_OUTPUT_BEGIN));
        assert!(sink.bytes.ends_with(SYNCHRONIZED_OUTPUT_END));
        assert_eq!(SYNCHRONIZED_OUTPUT_BEGIN, b"\x1b[?2026h");
        assert_eq!(SYNCHRONIZED_OUTPUT_END, b"\x1b[?2026l");
    }

    #[test]
    fn retained_terminal_rows_reuse_encoding_without_surviving_arc_replacement() {
        let style = CellStyle::rgb(wren_view::RgbColor::new(1, 2, 3), wren_view::RgbColor::new(4, 5, 6));
        let mut row = Arc::new(CellRow { cells: vec![wren_view::Cell { grapheme: "a".into(), width: 1, style }] });
        let mut styles = StyleCache::default();
        let mut rows = TerminalRowCache::default();
        let mut first = Vec::new();
        render_update(&mut first, &TerminalUpdate { rows: vec![(0, Arc::clone(&row))], ..TerminalUpdate::default() }, &mut styles, &mut rows)
            .expect("first retained row");
        let mut second = Vec::new();
        render_update(&mut second, &TerminalUpdate { rows: vec![(0, Arc::clone(&row))], ..TerminalUpdate::default() }, &mut styles, &mut rows)
            .expect("cached retained row");
        Arc::make_mut(&mut row).cells[0].grapheme = "b".into();
        let mut replaced = Vec::new();
        render_update(&mut replaced, &TerminalUpdate { rows: vec![(0, row)], ..TerminalUpdate::default() }, &mut styles, &mut rows)
            .expect("replaced retained row");
        assert_eq!(first, second);
        assert!(first.contains(&b'a'));
        assert!(replaced.contains(&b'b'));
        assert!(!replaced.contains(&b'a'));
    }

    #[test]
    fn benchmark_terminal_completion_crosses_an_os_write_boundary() {
        let (writer, probe) = KernelTerminalWriter::open().expect("kernel-backed terminal writer");
        let mut terminal = TerminaBackend::new(writer);
        terminal.submit(&TerminalUpdate { cursor: (2, 3), ..TerminalUpdate::default() }).expect("submit through OS socket");
        assert!(probe.accepted_bytes() >= u64::try_from(SYNCHRONIZED_OUTPUT_BEGIN.len() + SYNCHRONIZED_OUTPUT_END.len()).expect("boundary byte count"));
    }

    #[test]
    fn osc52_copy_is_local_bounded_and_base64_encoded() {
        let mut output = Vec::new();
        {
            let mut backend = TerminaBackend::new(&mut output);
            backend.copy_osc52(ClipboardSelection::Clipboard, "wren β").expect("clipboard copy");
        }
        assert_eq!(output, b"\x1b]52;c;d3JlbiDOsg==\x1b\\");
    }

    #[test]
    fn termina_mouse_wheel_maps_to_three_editor_lines() {
        assert_eq!(parse_one(b"\x1b[<64;15;10M"), TerminalInput::scroll(-3, 14, 9));
        assert_eq!(parse_one(b"\x1b[<65;4;5M"), TerminalInput::scroll(3, 3, 4));
    }

    #[test]
    fn termina_left_click_maps_to_zero_based_editor_coordinates() {
        assert_eq!(parse_one(b"\x1b[<0;15;10M"), TerminalInput::click(14, 9));
        assert_eq!(parse_one(b"\x1b[<32;17;11M"), TerminalInput::drag(16, 10));
        assert_eq!(parse_one(b"\x1b[<0;17;11m"), TerminalInput::release(16, 10));
    }

    #[test]
    fn osc52_primary_copy_targets_the_star_register_selection() {
        let mut output = Vec::new();
        {
            let mut backend = TerminaBackend::new(&mut output);
            backend.copy_osc52(ClipboardSelection::Primary, "primary").expect("primary clipboard copy");
        }
        assert_eq!(output, b"\x1b]52;p;cHJpbWFyeQ==\x1b\\");
    }

    #[test]
    fn osc52_clipboard_responses_decode_bel_st_and_wrapped_streams() {
        assert_eq!(
            decode_osc52_response(b"\x1b]52;c;d3JlbiDOsg==\x1b\\", ClipboardSelection::Clipboard).expect("valid response").map(|(text, _)| text),
            Some("wren β".to_owned())
        );
        assert_eq!(
            decode_osc52_response(b"prefix\x1b]52;p;cHJpbWFyeQ==\x07suffix", ClipboardSelection::Primary).expect("valid primary response"),
            Some(("primary".to_owned(), 6..26))
        );
        assert_eq!(decode_osc52_response(b"\x1b]52;p;cHJpbWFyeQ==\x1b\\", ClipboardSelection::Clipboard).expect("different selection"), None);
    }

    #[test]
    fn termina_mouse_wheel_bursts_never_degrade_into_key_input() {
        let mut parser = Parser::default();
        let bytes = b"\x1b[<65;4;5M".repeat(2_048);
        parser.parse(&bytes, false);
        let mut count = 0;
        while let Some(event) = parser.pop() {
            assert_eq!(map_input(event), TerminalInput::scroll(3, 3, 4));
            count += 1;
        }
        assert_eq!(count, 2_048);
    }

    #[test]
    fn resize_events_preserve_terminal_pixel_dimensions() {
        let input = map_input(Event::WindowResized(termina::WindowSize { cols: 83, rows: 27, pixel_width: Some(913), pixel_height: Some(621) }));
        let TerminalInput::Resized(dimensions) = input else { panic!("resize event") };
        assert_eq!(dimensions.columns, 83);
        assert_eq!(dimensions.rows, 27);
        assert_eq!((dimensions.pixel_width, dimensions.pixel_height), (Some(913), Some(621)));
        let expected = (621.0 * 83.0) / (913.0 * 27.0);
        assert!((dimensions.cell_height_to_width().expect("cell aspect") - expected).abs() < f64::EPSILON);

        let without_pixels = terminal_dimensions(termina::WindowSize { cols: 0, rows: 0, pixel_width: Some(0), pixel_height: Some(0) });
        assert_eq!((without_pixels.columns, without_pixels.rows), (1, 1));
        assert_eq!(without_pixels.cell_height_to_width(), None);
    }

    #[test]
    fn control_d_is_a_key_in_raw_and_enhanced_protocols() {
        let expected = TerminalInput::Key(TerminalKey::modified(TerminalKeyCode::Char('d'), Modifiers::CONTROL));
        assert_eq!(parse_one(b"\x04"), expected);
        assert_eq!(parse_one(b"\x1b[100;5u"), expected);
    }

    #[test]
    fn slash_and_question_mark_survive_raw_and_kitty_keyboard_input() {
        let slash = TerminalInput::Key(TerminalKey::character('/'));
        let question = TerminalInput::Key(TerminalKey::character('?'));
        assert_eq!(parse_one(b"/"), slash);
        assert_eq!(parse_one(b"\x1b[47u"), slash);
        assert_eq!(parse_one(b"\x1b[47:63;2u"), question);
    }

    #[test]
    fn bracketed_paste_and_shifted_k_keep_editor_meaning() {
        assert_eq!(parse_one(b"\x1b[200~fn main() {}\x1b[201~"), TerminalInput::Paste("fn main() {}".to_owned()));
        let hover_key = TerminalInput::Key(TerminalKey::character('K'));
        assert_eq!(parse_one(b"K"), hover_key);
        assert_eq!(parse_one(b"\x1b[107:75;2u"), hover_key);
    }

    #[test]
    fn application_modes_are_typed_and_balanced() {
        let mut output = Vec::new();
        initialize_terminal(&mut output).expect("initialize");
        cleanup_terminal(&mut output).expect("cleanup");
        assert_eq!(
            output,
            b"\x1b[?1049h\x1b[?2004h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2027h\x1b[>5u\x1b_Ga=d,d=I,i=1465009486,q=2\x1b\\\x1b_Ga=d,d=I,i=1465009487,q=2\x1b\\\x1b[m\x1b[?2026l\x1b[?25h\x1b[<1u\x1b[?2027l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1049l"
        );
    }

    #[test]
    fn renderer_uses_typed_clear_and_cursor_sequences() {
        let mut output = Vec::new();
        render_update(
            &mut output,
            &TerminalUpdate { clear: true, cursor: (4, 2), ..TerminalUpdate::default() },
            &mut StyleCache::default(),
            &mut TerminalRowCache::default(),
        )
        .expect("render");
        assert_eq!(output, b"\x1b[?25l\x1b[m\x1b[2J\x1b[3;5H\x1b[?25h");
    }

    #[test]
    fn quad_rasterizer_clips_exact_geometry_to_image_bounds() {
        let quad = RasterQuad { vertices: [[-1.0, -1.0], [1.0, -1.0], [1.0, 3.0], [-1.0, 3.0]], color: wren_view::RgbColor::new(200, 210, 220), border: None };
        let pixels = rasterize_quads(2, 2, wren_view::RgbColor::new(10, 20, 30), &[quad]).expect("rasterize");
        assert_eq!(pixels, vec![200, 210, 220, 10, 20, 30, 200, 210, 220, 10, 20, 30]);
    }

    #[test]
    fn quad_rasterizer_draws_a_subpixel_border_without_insetting_geometry() {
        let border = wren_view::RgbColor::new(1, 2, 3);
        let fill = wren_view::RgbColor::new(200, 210, 220);
        let quad = RasterQuad {
            vertices: [[0.0, 0.0], [3.0, 0.0], [3.0, 3.0], [0.0, 3.0]],
            color: fill,
            border: Some(wren_view::RasterBorder { color: border, width: 0.75 }),
        };
        let pixels = rasterize_quads(3, 3, wren_view::RgbColor::new(10, 20, 30), &[quad]).expect("rasterize");
        let colors = pixels.chunks_exact(3).map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect::<Vec<_>>();
        assert_eq!(colors[4], [fill.red, fill.green, fill.blue]);
        for index in [0, 1, 2, 3, 5, 6, 7, 8] {
            assert_eq!(colors[index], [border.red, border.green, border.blue]);
        }
    }

    #[test]
    fn kitty_raster_layer_uses_compressed_high_resolution_pixels() {
        let layer = std::sync::Arc::new(wren_view::RasterLayer {
            frame_id: 2,
            width: 12,
            height: 12,
            columns: 2,
            rows: 1,
            background: wren_view::RgbColor::new(10, 20, 30),
            quads: std::sync::Arc::new(Vec::new()),
        });
        let mut output = Vec::new();
        render_update(
            &mut output,
            &TerminalUpdate {
                raster_layers: wren_view::RasterLayerUpdates { background: Some(Some(layer)), ..wren_view::RasterLayerUpdates::default() },
                ..TerminalUpdate::default()
            },
            &mut StyleCache::default(),
            &mut TerminalRowCache::default(),
        )
        .expect("render raster layer");
        assert!(output.windows(b"f=24,o=z,s=12,v=12".len()).any(|window| window == b"f=24,o=z,s=12,v=12"));
    }

    #[test]
    fn explicit_raster_planes_surround_terminal_cells() {
        let layer = std::sync::Arc::new(wren_view::RasterLayer {
            frame_id: 3,
            width: 6,
            height: 12,
            columns: 1,
            rows: 1,
            background: wren_view::RgbColor::new(10, 20, 30),
            quads: std::sync::Arc::new(Vec::new()),
        });
        let row = Arc::new(CellRow {
            cells: vec![wren_view::Cell {
                grapheme: "A".into(),
                width: 1,
                style: CellStyle::rgb(wren_view::RgbColor::new(220, 220, 220), wren_view::RgbColor::new(10, 20, 30)),
            }],
        });
        let mut output = Vec::new();
        render_update(
            &mut output,
            &TerminalUpdate {
                rows: vec![(0, row)],
                raster_layers: wren_view::RasterLayerUpdates { background: Some(Some(Arc::clone(&layer))), foreground: Some(Some(layer)) },
                ..TerminalUpdate::default()
            },
            &mut StyleCache::default(),
            &mut TerminalRowCache::default(),
        )
        .expect("render explicit planes");

        let background = output.windows(b"z=-1".len()).position(|window| window == b"z=-1").expect("background raster plane");
        let cell_cursor = output[background..]
            .windows(b"\x1b[1;1H".len())
            .position(|window| window == b"\x1b[1;1H")
            .map(|position| background + position)
            .expect("cell-plane cursor");
        let text = output[cell_cursor..].iter().position(|byte| *byte == b'A').map(|position| cell_cursor + position).expect("cell-plane text");
        let foreground = output.windows(b"z=1".len()).position(|window| window == b"z=1").expect("foreground raster plane");
        assert!(
            background < cell_cursor && cell_cursor <= text && text < foreground,
            "the renderer must serialize background, cells, and foreground in plane order"
        );
    }
}
