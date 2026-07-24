//! Shure SLP receiver telemetry (`ReceiverSource`).
//!
//! Protocol provenance: see this crate's `PROVENANCE.md`. Implemented from
//! protocol facts (message framing, `REP`/`SAMPLE` field layouts) documented
//! by the OSS reference `bitfocus/companion-module-shure-wireless`
//! <https://github.com/bitfocus/companion-module-shure-wireless> (MIT) — no
//! NDA material, no circumvention of any technical protection measure. No
//! code from that project was copied; see `PROVENANCE.md` for the full
//! entry, including the ULX/QLX RF-offset discrepancy pending hardware
//! validation.
//!
//! ## Layout
//! - Pure protocol logic (I/O-free, unit-tested): [`Framer`] incrementally
//!   frames the `< ... >`-delimited byte stream; [`parse_message`] turns one
//!   framed message into an [`SlpUpdate`]; [`apply_update`] folds an
//!   [`SlpUpdate`] into [`ReceiverState`]; [`to_samples`] converts that state
//!   into the [`TelemetrySample`]s [`ReceiverSource::poll`] returns.
//! - [`ShureSlpSource`] is a thin shell: a background thread owns the
//!   `TcpStream` and runs connect -> `GET 0 ALL` -> `SET METER_RATE` ->
//!   read loop -> heartbeat/dead-man -> reconnect-with-backoff, folding
//!   updates into a shared `Arc<Mutex<ReceiverState>>`. `poll()` only locks,
//!   snapshots, and converts — it never touches the socket.
//!
//! Channel numbering matches the wire protocol (1-based, per `REP <ch>`),
//! so `ReceiverRef::rx_channel` here is `1..=channels` rather than the
//! 0-based convention [`SourceInfo::channels`]'s doc comment describes for
//! sources in general — that doc comment predates this integration and
//! wasn't written with a naturally-1-based protocol in mind. Remapping to
//! 0-based would just add a confusing off-by-one relative to what a human
//! debugging against the receiver's own front-panel channel numbers expects.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::{ReceiverRef, ReceiverSource, SourceId, SourceInfo, SourceProtocol, TelemetrySample};

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Which Shure receiver family we're talking to. `SAMPLE` field layouts
/// differ per family, so this is required, explicit config — v1 does no
/// auto-detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlpFamily {
    /// ULX-D / QLX-D.
    UlxQlx,
    /// Axient Digital.
    Ad,
    /// SLX-D.
    Slx,
}

impl SlpFamily {
    fn label(self) -> &'static str {
        match self {
            SlpFamily::UlxQlx => "ULX-D/QLX-D",
            SlpFamily::Ad => "Axient Digital",
            SlpFamily::Slx => "SLX-D",
        }
    }
}

/// Configuration for a [`ShureSlpSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlpConfig {
    pub host: String,
    pub port: u16,
    pub family: SlpFamily,
    /// Number of receiver channels (e.g. 4 for a ULXD4Q). Channels are
    /// addressed 1-based on the wire (`REP <ch> ...`), so `poll()` reports
    /// `rx_channel` in `1..=channels`.
    pub channels: u16,
    /// Interval, in milliseconds, the receiver is asked to push `SAMPLE`
    /// lines at (`SET 0 METER_RATE <ms>`). 0 disables push metering; device
    /// minimum is ~50 ms.
    pub meter_rate_ms: u32,
}

impl SlpConfig {
    /// A config with the default port (2202) and meter rate (500 ms).
    pub fn new(host: impl Into<String>, family: SlpFamily, channels: u16) -> Self {
        Self {
            host: host.into(),
            port: 2202,
            family,
            channels,
            meter_rate_ms: 500,
        }
    }

    /// Override the TCP port (builder-style).
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Override the requested `SAMPLE` push interval (builder-style).
    pub fn with_meter_rate_ms(mut self, meter_rate_ms: u32) -> Self {
        self.meter_rate_ms = meter_rate_ms;
        self
    }
}

fn source_id_for(host: &str, port: u16) -> SourceId {
    SourceId::new(format!("shure-slp:{host}:{port}"))
}

// ---------------------------------------------------------------------------
// Pure protocol layer: framing
// ---------------------------------------------------------------------------

/// Incrementally frames the `< ... >`-delimited SLP byte stream.
///
/// Feed arbitrarily-sized chunks via [`Framer::feed`]; complete messages
/// (stripped of the leading `< ` and trailing `>`, trimmed) are returned as
/// soon as their closing `>` arrives, even if the message started in an
/// earlier chunk. Bytes preceding the first `<` in a framed segment (i.e.
/// stray garbage between messages) are silently discarded. Purely a byte
/// framer — never touches a socket.
#[derive(Debug, Default)]
pub struct Framer {
    buf: Vec<u8>,
}

impl Framer {
    /// A fresh framer with an empty internal buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes, returning every complete message now framed.
    pub fn feed(&mut self, data: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(data);
        let mut messages = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'>') {
            let segment: Vec<u8> = self.buf.drain(..=pos).collect();
            if let Some(msg) = Self::extract(&segment) {
                messages.push(msg);
            }
        }
        messages
    }

    /// Pull the framed message out of one `...>`-terminated segment: find
    /// the last `<` that opens it, drop everything before, strip the
    /// trailing `>`, trim. Returns `None` if the segment has no `<` at all
    /// (pure garbage between two `>`s).
    fn extract(segment: &[u8]) -> Option<String> {
        let text = String::from_utf8_lossy(segment);
        let start = text.find('<')?;
        let inner = &text[start + 1..];
        let inner = inner.strip_suffix('>').unwrap_or(inner);
        Some(inner.trim().to_string())
    }
}

/// Whether a framed message is a `METER_RATE` reply, used to reset the
/// dead-man timer on any heartbeat ack regardless of whether it's addressed
/// receiver- or channel-level.
pub fn is_meter_rate_reply(message: &str) -> bool {
    message
        .split_whitespace()
        .any(|token| token == "METER_RATE")
}

// ---------------------------------------------------------------------------
// Pure protocol layer: message parsing
// ---------------------------------------------------------------------------

/// One channel's `SAMPLE`-derived readings, already normalized to the units
/// [`TelemetrySample`] wants (dBm, 0-5 quality, carrier bool) — normalization
/// is family-specific and happens once, here, rather than being deferred to
/// the state->sample conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSample {
    pub channel: u16,
    pub rf_a_dbm: Option<i16>,
    pub rf_b_dbm: Option<i16>,
    pub quality: Option<u8>,
    pub carrier: bool,
}

/// One parsed SLP message, ready to fold into [`ReceiverState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlpUpdate {
    /// `REP <key> <value>` — receiver-level.
    Receiver { key: String, value: String },
    /// `REP <ch> <key> <value>` — channel-level.
    Channel {
        channel: u16,
        key: String,
        value: String,
    },
    /// `SAMPLE <ch> ALL <fields...>`, already interpreted per-family.
    Sample(ChannelSample),
}

/// Parse one already-framed message (as yielded by [`Framer::feed`]) into an
/// [`SlpUpdate`]. `family` selects how `SAMPLE` fields are interpreted.
/// Returns `None` for anything unrecognized, ignorable (e.g. AD `SLOT_*`
/// reports), or malformed — this must never panic.
pub fn parse_message(line: &str, family: SlpFamily) -> Option<SlpUpdate> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = line.split_whitespace().collect();
    match tokens.first().copied() {
        Some("REP") => parse_rep(&tokens),
        Some("SAMPLE") => parse_sample(&tokens, family).map(SlpUpdate::Sample),
        _ => {
            tracing::trace!(message = line, "shure_slp: ignoring unrecognized message");
            None
        }
    }
}

fn parse_rep(tokens: &[&str]) -> Option<SlpUpdate> {
    if tokens.len() < 2 {
        return None;
    }
    if let Ok(channel) = tokens[1].parse::<u16>() {
        let key = *tokens.get(2)?;
        if key.starts_with("SLOT_") {
            tracing::trace!(channel, key, "shure_slp: ignoring AD slot report");
            return None;
        }
        let value = extract_value(&tokens[3..]);
        Some(SlpUpdate::Channel {
            channel,
            key: key.to_string(),
            value,
        })
    } else {
        let key = tokens[1];
        let value = extract_value(&tokens[2..]);
        Some(SlpUpdate::Receiver {
            key: key.to_string(),
            value,
        })
    }
}

/// Join the remaining tokens into a value, stripping `{ ... }` braces around
/// string values (e.g. `{ MY CHAN NAME }` -> `MY CHAN NAME`).
fn extract_value(tokens: &[&str]) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    if tokens[0].starts_with('{') {
        tokens
            .join(" ")
            .trim_start_matches('{')
            .trim_end_matches('}')
            .trim()
            .to_string()
    } else {
        tokens.join(" ")
    }
}

fn parse_sample(tokens: &[&str], family: SlpFamily) -> Option<ChannelSample> {
    if tokens.len() < 3 {
        return None;
    }
    let channel: u16 = tokens[1].parse().ok()?;
    if tokens[2] != "ALL" {
        tracing::debug!(
            channel,
            kind = tokens[2],
            "shure_slp: unrecognized SAMPLE kind"
        );
        return None;
    }
    let fields = &tokens[3..];
    match family {
        SlpFamily::UlxQlx => parse_sample_ulx_qlx(channel, fields),
        SlpFamily::Ad => parse_sample_ad(channel, fields),
        SlpFamily::Slx => parse_sample_slx(channel, fields),
    }
}

/// ULX-D/QLX-D: `[0]` antenna (2 chars), `[1]` RF level raw (dBm = raw -
/// 128 — see `PROVENANCE.md` for the -120-vs-128 discrepancy pending
/// hardware validation), `[2]` audio level raw (unused).
fn parse_sample_ulx_qlx(channel: u16, fields: &[&str]) -> Option<ChannelSample> {
    if fields.len() < 2 {
        tracing::debug!(channel, "shure_slp: truncated ULX/QLX SAMPLE");
        return None;
    }
    let antenna = fields[0];
    let raw: i32 = fields[1].parse().ok()?;
    let dbm = (raw - 128) as i16;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some(dbm),
        rf_b_dbm: None,
        quality: Some(derive_quality(dbm)),
        carrier: antenna.chars().any(|c| c != 'X'),
    })
}

/// Axient Digital: `[0]` quality 0-5 (255 = unknown), `[1]` audio LED bitmap
/// (unused), `[2]` audio peak (unused), `[3]` audio RMS (unused), `[4]`
/// antenna string (2 or 4 chars if quadversity is on), `[5]` RF bitmap A
/// (unused), `[6]` RF level A raw (dBm = raw - 120), `[7]` RF bitmap B
/// (unused), `[8]` RF level B raw (dBm = raw - 120); quadversity may append
/// `[9..13]` bitmap/level C and D, parsed past but not used.
fn parse_sample_ad(channel: u16, fields: &[&str]) -> Option<ChannelSample> {
    if fields.len() < 9 {
        tracing::debug!(channel, "shure_slp: truncated AD SAMPLE");
        return None;
    }
    let quality_raw: u32 = fields[0].parse().ok()?;
    let quality = if quality_raw == 255 {
        None
    } else {
        u8::try_from(quality_raw).ok()
    };
    let antenna = fields[4];
    let level_a: i32 = fields[6].parse().ok()?;
    let level_b: i32 = fields[8].parse().ok()?;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some((level_a - 120) as i16),
        rf_b_dbm: Some((level_b - 120) as i16),
        quality,
        carrier: antenna.chars().any(|c| c != 'X'),
    })
}

/// SLX-D: `[0]` audio peak (unused), `[1]` audio RMS (unused), `[2]` RF
/// level raw (dBm = raw - 120). No antenna field, no native quality.
fn parse_sample_slx(channel: u16, fields: &[&str]) -> Option<ChannelSample> {
    if fields.len() < 3 {
        tracing::debug!(channel, "shure_slp: truncated SLX SAMPLE");
        return None;
    }
    let raw: i32 = fields[2].parse().ok()?;
    let dbm = (raw - 120) as i16;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some(dbm),
        rf_b_dbm: None,
        quality: Some(derive_quality(dbm)),
        carrier: dbm > -90,
    })
}

/// Derive a 0-5 quality bar from an RF dBm reading, for families (ULX/QLX,
/// SLX) that don't report quality natively — the same thresholds the
/// reference implementation uses for its 5-bar RF display.
pub fn derive_quality(dbm: i16) -> u8 {
    if dbm >= -25 {
        5
    } else if dbm >= -70 {
        4
    } else if dbm >= -77 {
        3
    } else if dbm >= -83 {
        2
    } else if dbm >= -90 {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Pure protocol layer: state fold + conversion
// ---------------------------------------------------------------------------

/// Per-channel state accumulated from `REP`/`SAMPLE` updates.
#[derive(Clone, Debug, Default)]
pub struct ChannelState {
    /// Last known `CHAN_NAME`, if reported.
    pub name: Option<String>,
    pub batt_charge: Option<u8>,
    pub batt_bars: Option<u8>,
    /// `RF_INT_DET`/`INTERFERENCE_STATUS`: `true` if interference is
    /// currently flagged. Not surfaced on [`TelemetrySample`] yet — kept for
    /// future RF-correlation fusion (M5.6).
    pub interference: Option<bool>,
    /// Most recent `SAMPLE` reading, `None` until the first one arrives.
    pub sample: Option<ChannelSample>,
}

/// Receiver-wide state accumulated from `REP`/`SAMPLE` updates, shared
/// between the connection thread and [`ShureSlpSource::poll`].
#[derive(Clone, Debug, Default)]
pub struct ReceiverState {
    pub device_id: Option<String>,
    pub fw_ver: Option<String>,
    pub quadversity_mode: Option<bool>,
    pub channels: BTreeMap<u16, ChannelState>,
}

/// Fold one [`SlpUpdate`] into `state`.
pub fn apply_update(state: &mut ReceiverState, update: SlpUpdate) {
    match update {
        SlpUpdate::Receiver { key, value } => apply_receiver_kv(state, &key, &value),
        SlpUpdate::Channel {
            channel,
            key,
            value,
        } => {
            apply_channel_kv(state.channels.entry(channel).or_default(), &key, &value);
        }
        SlpUpdate::Sample(sample) => {
            state.channels.entry(sample.channel).or_default().sample = Some(sample);
        }
    }
}

fn apply_receiver_kv(state: &mut ReceiverState, key: &str, value: &str) {
    match key {
        "DEVICE_ID" => state.device_id = Some(value.to_string()),
        "FW_VER" => state.fw_ver = Some(value.to_string()),
        "QUADVERSITY_MODE" => state.quadversity_mode = Some(value == "ON"),
        _ => tracing::trace!(key, value, "shure_slp: ignoring unhandled receiver key"),
    }
}

fn apply_channel_kv(state: &mut ChannelState, key: &str, value: &str) {
    match key {
        "TX_BATT_CHARGE_PERCENT" | "BATT_CHARGE" => state.batt_charge = parse_known_u8(value, 255),
        "TX_BATT_BARS" | "BATT_BARS" => state.batt_bars = parse_known_u8(value, 255),
        "RF_INT_DET" => {
            state.interference = match value {
                "NONE" => Some(false),
                "CRITICAL" => Some(true),
                _ => state.interference,
            };
        }
        "INTERFERENCE_STATUS" => {
            state.interference = match value {
                "NONE" => Some(false),
                "DETECTED" => Some(true),
                _ => state.interference,
            };
        }
        "CHAN_NAME" => state.name = Some(value.to_string()),
        _ => tracing::trace!(key, value, "shure_slp: ignoring unhandled channel key"),
    }
}

/// Parse a small numeric field with a "known unknown" sentinel value and
/// `UNKN`/`UNKNOWN` string forms, both mapping to `None`. Never panics on
/// malformed input.
fn parse_known_u8(value: &str, unknown: u32) -> Option<u8> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("unkn") || trimmed.eq_ignore_ascii_case("unknown") {
        return None;
    }
    let parsed: u32 = trimmed.parse().ok()?;
    if parsed == unknown {
        return None;
    }
    u8::try_from(parsed).ok()
}

/// Convert accumulated [`ReceiverState`] into one [`TelemetrySample`] per
/// channel in `1..=channel_count`. Channels with no `SAMPLE` seen yet report
/// `battery`/name state from whatever `REP`s have arrived, `rf_*`/`quality`
/// `None`, and `carrier: false`.
pub fn to_samples(
    source_id: &SourceId,
    channel_count: u16,
    state: &ReceiverState,
) -> Vec<TelemetrySample> {
    let empty = ChannelState::default();
    (1..=channel_count)
        .map(|channel| {
            let channel_state = state.channels.get(&channel).unwrap_or(&empty);
            let battery = battery_percent(channel_state);
            let (rf_a_dbm, rf_b_dbm, quality, carrier) = match &channel_state.sample {
                Some(sample) => (
                    sample.rf_a_dbm,
                    sample.rf_b_dbm,
                    sample.quality,
                    sample.carrier,
                ),
                None => (None, None, None, false),
            };
            TelemetrySample {
                receiver: ReceiverRef {
                    source_id: source_id.clone(),
                    rx_channel: channel,
                },
                battery,
                rf_a_dbm,
                rf_b_dbm,
                quality,
                carrier,
            }
        })
        .collect()
}

fn battery_percent(state: &ChannelState) -> Option<u8> {
    if let Some(pct) = state.batt_charge {
        return Some(pct);
    }
    state
        .batt_bars
        .map(|bars| (u16::from(bars) * 20).min(100) as u8)
}

// ---------------------------------------------------------------------------
// I/O shell
// ---------------------------------------------------------------------------

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const DEAD_MAN_TIMEOUT: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_millis(500);
const BACKOFF_STEP: Duration = Duration::from_millis(100);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// A [`ReceiverSource`] speaking Shure's SLP protocol over TCP :2202.
///
/// Owns a background thread that runs the connect -> `GET 0 ALL` ->
/// `SET METER_RATE` -> read loop -> heartbeat/dead-man ->
/// reconnect-with-backoff state machine and folds parsed updates into
/// shared state. [`ReceiverSource::poll`] only locks, snapshots, and
/// converts — never touches the socket — and returns an empty `Vec` while
/// disconnected rather than reporting stale values.
pub struct ShureSlpSource {
    id: SourceId,
    label: String,
    channels: u16,
    state: Arc<Mutex<ReceiverState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ShureSlpSource {
    /// Start connecting to the receiver described by `config`. Connection
    /// happens on a background thread; `poll()` returns an empty `Vec`
    /// until it succeeds.
    pub fn new(config: SlpConfig) -> Self {
        let id = source_id_for(&config.host, config.port);
        let label = format!(
            "Shure {} @ {}:{}",
            config.family.label(),
            config.host,
            config.port
        );
        let channels = config.channels;
        let state = Arc::new(Mutex::new(ReceiverState::default()));
        let connected = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));

        let worker = {
            let state = Arc::clone(&state);
            let connected = Arc::clone(&connected);
            let shutdown = Arc::clone(&shutdown);
            let thread_name = format!("shure-slp:{}:{}", config.host, config.port);
            thread::Builder::new()
                .name(thread_name)
                .spawn(move || connection_loop(config, state, connected, shutdown))
        };
        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::error!(%error, "shure_slp: failed to spawn connection thread");
                None
            }
        };

        Self {
            id,
            label,
            channels,
            state,
            connected,
            shutdown,
            worker,
        }
    }

    /// The last known human-readable name for `rx_channel` (1-based), if the
    /// receiver has reported one via `CHAN_NAME`. Private-state getter for
    /// M5.4's binding UI, per this module's design.
    pub fn channel_name(&self, rx_channel: u16) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.channels.get(&rx_channel).and_then(|c| c.name.clone())
    }
}

impl ReceiverSource for ShureSlpSource {
    fn poll(&mut self) -> Vec<TelemetrySample> {
        if !self.connected.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        to_samples(&self.id, self.channels, &state)
    }

    fn describe(&self) -> SourceInfo {
        SourceInfo {
            id: self.id.clone(),
            label: self.label.clone(),
            protocol: SourceProtocol::ShureSlp,
            channels: self.channels,
        }
    }
}

impl Drop for ShureSlpSource {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn connection_loop(
    config: SlpConfig,
    state: Arc<Mutex<ReceiverState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    let mut backoff = INITIAL_BACKOFF;
    while !shutdown.load(Ordering::Relaxed) {
        if let Err(error) = run_connection(&config, &state, &connected, &shutdown) {
            tracing::warn!(host = %config.host, port = config.port, %error, "shure_slp: connection lost");
        }
        connected.store(false, Ordering::Relaxed);
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        tracing::info!(
            host = %config.host,
            port = config.port,
            backoff_ms = backoff.as_millis() as u64,
            "shure_slp: reconnecting"
        );
        let mut waited = Duration::ZERO;
        while waited < backoff && !shutdown.load(Ordering::Relaxed) {
            thread::sleep(BACKOFF_STEP);
            waited += BACKOFF_STEP;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

fn run_connection(
    config: &SlpConfig,
    state: &Arc<Mutex<ReceiverState>>,
    connected: &Arc<AtomicBool>,
    shutdown: &Arc<AtomicBool>,
) -> io::Result<()> {
    let addr = format!("{}:{}", config.host, config.port);
    let mut stream = TcpStream::connect(&addr)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    tracing::info!(%addr, "shure_slp: connected");

    write_message(&mut stream, "GET 0 ALL")?;
    write_message(
        &mut stream,
        &format!("SET 0 METER_RATE {}", config.meter_rate_ms),
    )?;
    connected.store(true, Ordering::Relaxed);

    let mut framer = Framer::new();
    let mut buf = [0u8; 4096];
    let mut last_heartbeat_sent = Instant::now();
    let mut last_heartbeat_ack = Instant::now();

    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }

        if last_heartbeat_sent.elapsed() >= HEARTBEAT_INTERVAL {
            write_message(&mut stream, "GET 1 METER_RATE")?;
            last_heartbeat_sent = Instant::now();
        }
        if last_heartbeat_ack.elapsed() >= DEAD_MAN_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "shure_slp: dead-man timer expired",
            ));
        }

        match stream.read(&mut buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "shure_slp: peer closed connection",
                ));
            }
            Ok(n) => {
                for msg in framer.feed(&buf[..n]) {
                    if is_meter_rate_reply(&msg) {
                        last_heartbeat_ack = Instant::now();
                    }
                    match parse_message(&msg, config.family) {
                        Some(update) => {
                            let mut guard = state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            apply_update(&mut guard, update);
                        }
                        None if !msg.is_empty() => {
                            tracing::debug!(message = %msg, "shure_slp: ignored/unparsed message");
                        }
                        None => {}
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
    }
}

fn write_message(stream: &mut TcpStream, body: &str) -> io::Result<()> {
    let framed = format!("< {body} >");
    stream.write_all(framed.as_bytes())?;
    stream.flush()
}

// ---------------------------------------------------------------------------
// Tests — pure protocol logic only (framer / parser / fold / convert). The
// I/O shell (connection_loop/run_connection) needs real hardware or a mock
// TCP server to exercise meaningfully and is covered by the ⛔ HUMAN
// hardware-validation half of M5.2, plus the manual `examples/slp_probe.rs`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Framer ----

    #[test]
    fn framer_yields_messages_split_across_chunk_boundaries() {
        let mut framer = Framer::new();
        assert!(framer.feed(b"< GET 0 AL").is_empty());
        let messages = framer.feed(b"L >< REP 1 BATT_CHARGE 80 >");
        assert_eq!(
            messages,
            vec!["GET 0 ALL".to_string(), "REP 1 BATT_CHARGE 80".to_string()]
        );
    }

    #[test]
    fn framer_discards_garbage_between_frames() {
        let mut framer = Framer::new();
        let messages = framer.feed(b"garbage-before>< REP 1 BATT_CHARGE 80 >trailing-garbage");
        assert_eq!(messages, vec!["REP 1 BATT_CHARGE 80".to_string()]);
    }

    #[test]
    fn framer_handles_empty_frames_without_panicking() {
        let mut framer = Framer::new();
        let messages = framer.feed(b"<><  >< REP 1 BATT_CHARGE 80 >");
        let parsed: Vec<SlpUpdate> = messages
            .iter()
            .filter_map(|m| parse_message(m, SlpFamily::UlxQlx))
            .collect();
        assert_eq!(
            parsed,
            vec![SlpUpdate::Channel {
                channel: 1,
                key: "BATT_CHARGE".to_string(),
                value: "80".to_string(),
            }]
        );
    }

    #[test]
    fn framer_feeds_single_byte_at_a_time() {
        let mut framer = Framer::new();
        let mut all = Vec::new();
        for byte in b"< REP DEVICE_ID { RACK A } >" {
            all.extend(framer.feed(&[*byte]));
        }
        assert_eq!(all, vec!["REP DEVICE_ID { RACK A }".to_string()]);
    }

    // ---- REP parsing ----

    #[test]
    fn parses_receiver_level_kv() {
        let update = parse_message("REP DEVICE_ID { RACK A }", SlpFamily::UlxQlx).unwrap();
        assert_eq!(
            update,
            SlpUpdate::Receiver {
                key: "DEVICE_ID".into(),
                value: "RACK A".into(),
            }
        );
    }

    #[test]
    fn parses_channel_level_kv() {
        let update = parse_message("REP 3 CHAN_NAME { LEAD VOCAL }", SlpFamily::UlxQlx).unwrap();
        assert_eq!(
            update,
            SlpUpdate::Channel {
                channel: 3,
                key: "CHAN_NAME".into(),
                value: "LEAD VOCAL".into(),
            }
        );
    }

    #[test]
    fn ignores_slot_reports() {
        assert_eq!(
            parse_message("REP 1 SLOT_BATT_TYPE 1 ALKALINE", SlpFamily::Ad),
            None
        );
    }

    #[test]
    fn batt_charge_255_is_unknown() {
        let mut state = ReceiverState::default();
        apply_update(
            &mut state,
            SlpUpdate::Channel {
                channel: 1,
                key: "BATT_CHARGE".into(),
                value: "255".into(),
            },
        );
        assert_eq!(state.channels[&1].batt_charge, None);
    }

    #[test]
    fn battery_falls_back_to_bars_when_charge_unknown() {
        let mut state = ReceiverState::default();
        apply_update(
            &mut state,
            SlpUpdate::Channel {
                channel: 1,
                key: "TX_BATT_BARS".into(),
                value: "3".into(),
            },
        );
        let samples = to_samples(&SourceId::new("shure-slp:x:2202"), 1, &state);
        assert_eq!(samples[0].battery, Some(60));
    }

    #[test]
    fn unkn_value_is_treated_as_unknown() {
        let mut state = ReceiverState::default();
        apply_update(
            &mut state,
            SlpUpdate::Channel {
                channel: 1,
                key: "BATT_CHARGE".into(),
                value: "UNKN".into(),
            },
        );
        assert_eq!(state.channels[&1].batt_charge, None);
    }

    // ---- SAMPLE parsing ----

    #[test]
    fn ulx_sample_computes_rf_and_carrier() {
        let update = parse_message("SAMPLE 1 ALL XB 083 025", SlpFamily::UlxQlx).unwrap();
        match update {
            SlpUpdate::Sample(sample) => {
                assert_eq!(sample.rf_a_dbm, Some(-45));
                assert_eq!(sample.rf_b_dbm, None);
                assert!(sample.carrier);
            }
            other => panic!("expected Sample, got {other:?}"),
        }

        let update = parse_message("SAMPLE 1 ALL XX 083 025", SlpFamily::UlxQlx).unwrap();
        match update {
            SlpUpdate::Sample(sample) => assert!(!sample.carrier),
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn ad_sample_parses_quality_and_both_rf_levels() {
        let update =
            parse_message("SAMPLE 2 ALL 255 00 100 095 BR 0 100 0 095", SlpFamily::Ad).unwrap();
        match update {
            SlpUpdate::Sample(sample) => {
                assert_eq!(sample.quality, None);
                assert_eq!(sample.rf_a_dbm, Some(100 - 120));
                assert_eq!(sample.rf_b_dbm, Some(95 - 120));
                assert!(sample.carrier);
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn ad_sample_with_quadversity_fields_parses_without_panicking() {
        let update = parse_message(
            "SAMPLE 2 ALL 4 00 100 095 BRBR 0 100 0 095 0 090 0 088",
            SlpFamily::Ad,
        );
        assert!(update.is_some());
    }

    #[test]
    fn slx_sample_uses_threshold_carrier() {
        let update = parse_message("SAMPLE 1 ALL 050 048 038", SlpFamily::Slx).unwrap();
        match update {
            SlpUpdate::Sample(sample) => {
                assert_eq!(sample.rf_a_dbm, Some(-82));
                assert!(sample.carrier);
            }
            other => panic!("expected Sample, got {other:?}"),
        }

        let update = parse_message("SAMPLE 1 ALL 050 048 020", SlpFamily::Slx).unwrap();
        match update {
            SlpUpdate::Sample(sample) => assert!(!sample.carrier),
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    // ---- quality thresholds ----

    #[test]
    fn quality_threshold_boundaries() {
        assert_eq!(derive_quality(-25), 5);
        assert_eq!(derive_quality(-26), 4);
        assert_eq!(derive_quality(-70), 4);
        assert_eq!(derive_quality(-71), 3);
        assert_eq!(derive_quality(-77), 3);
        assert_eq!(derive_quality(-78), 2);
        assert_eq!(derive_quality(-83), 2);
        assert_eq!(derive_quality(-84), 1);
        assert_eq!(derive_quality(-90), 1);
        assert_eq!(derive_quality(-91), 0);
    }

    // ---- end-to-end pure path ----

    #[test]
    fn end_to_end_burst_produces_expected_samples() {
        let mut framer = Framer::new();
        let mut state = ReceiverState::default();
        let burst: &[u8] = b"< REP DEVICE_ID { RACK A } >< REP QUADVERSITY_MODE OFF >< REP 1 CHAN_NAME { VOCAL 1 } >< REP 1 BATT_CHARGE 80 >< REP 2 BATT_CHARGE 255 >< REP 2 TX_BATT_BARS 4 >< SAMPLE 1 ALL AB 083 025 >< SAMPLE 2 ALL XX 040 025 >";

        for msg in framer.feed(burst) {
            if let Some(update) = parse_message(&msg, SlpFamily::UlxQlx) {
                apply_update(&mut state, update);
            }
        }

        let source_id = SourceId::new("shure-slp:10.0.0.5:2202");
        let samples = to_samples(&source_id, 2, &state);
        assert_eq!(samples.len(), 2);

        assert_eq!(samples[0].receiver.rx_channel, 1);
        assert_eq!(samples[0].battery, Some(80));
        assert_eq!(samples[0].rf_a_dbm, Some(-45));
        assert!(samples[0].carrier);

        assert_eq!(samples[1].receiver.rx_channel, 2);
        assert_eq!(samples[1].battery, Some(80)); // bars 4 * 20
        assert_eq!(samples[1].rf_a_dbm, Some(-88));
        assert!(!samples[1].carrier);

        assert_eq!(state.device_id.as_deref(), Some("RACK A"));
        assert_eq!(state.quadversity_mode, Some(false));
        assert_eq!(state.channels[&1].name.as_deref(), Some("VOCAL 1"));
    }

    #[test]
    fn channels_never_sampled_report_carrier_false_and_no_rf() {
        let state = ReceiverState::default();
        let samples = to_samples(&SourceId::new("shure-slp:x:2202"), 2, &state);
        assert_eq!(samples.len(), 2);
        for sample in &samples {
            assert_eq!(sample.rf_a_dbm, None);
            assert_eq!(sample.rf_b_dbm, None);
            assert_eq!(sample.quality, None);
            assert_eq!(sample.battery, None);
            assert!(!sample.carrier);
        }
    }

    // ---- malformed input never panics ----

    #[test]
    fn malformed_input_never_panics() {
        let inputs = [
            "SAMPLE",
            "SAMPLE 1",
            "SAMPLE 1 ALL",
            "SAMPLE abc ALL XB 083 025",
            "SAMPLE 1 ALL XB notanumber 025",
            "REP",
            "REP 1",
            "REP nonnumeric_key_but_no_value",
            "",
            "   ",
            "GARBAGE < > < >",
            "SAMPLE 1 NOTALL XB 083 025",
        ];
        for input in inputs {
            for family in [SlpFamily::UlxQlx, SlpFamily::Ad, SlpFamily::Slx] {
                let _ = parse_message(input, family);
            }
        }
    }

    #[test]
    fn framer_never_panics_on_arbitrary_bytes() {
        let mut framer = Framer::new();
        let inputs: [&[u8]; 4] = [b"\xff\xfe\xfd>", b">>>>", b"< incomplete", b"< >< >< >"];
        for input in inputs {
            let _ = framer.feed(input);
        }
    }
}
