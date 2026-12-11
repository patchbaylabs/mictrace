//! Shure SLP receiver telemetry (`ReceiverSource`).
//!
//! Protocol provenance: see this crate's `PROVENANCE.md`. Message framing,
//! `REP`/`SAMPLE` field layouts, and the `RX_RF_LVL`/`RF_ANTENNA`/
//! `METER_RATE` semantics this module relies on come from Shure's own
//! published ULX-D command-strings reference
//! <https://www.shure.com/en-US/docs/commandstrings/ULXD>, cross-checked
//! against the OSS reference `bitfocus/companion-module-shure-wireless`
//! <https://github.com/bitfocus/companion-module-shure-wireless> (MIT) — no
//! NDA material, no circumvention of any technical protection measure, no
//! code copied from either. The first-party doc resolves the ULX/QLX RF
//! offset ("the actual value = the reported value - 128"); the -120 offset
//! used for AD/SLX below is still reference-derived and unvalidated.
//!
//! ## Never writes
//!
//! Every byte this module puts on the wire is a `GET` query — see
//! [`bytes_ever_sent`], which exists so that property is a test rather than
//! a comment. mictrace is routinely pointed at house or rental racks the
//! operator does not own, so it must never change a device setting.
//!
//! In particular `METER_RATE` is never written **in either direction**: not
//! a rate (that would enable push `SAMPLE` metering on someone else's
//! receiver) and not `00000` (that would *disable* metering some other tool
//! on the same rack may depend on). RF instead comes from polling the two
//! metered properties directly, which the doc explicitly supports: "You can
//! still use GET to discover a value when necessary."
//!
//! ## Layout
//! - Pure protocol logic (I/O-free, unit-tested): [`Framer`] incrementally
//!   frames the `< ... >`-delimited byte stream; [`parse_message`] turns one
//!   framed message into an [`SlpUpdate`]; [`apply_update`] folds an
//!   [`SlpUpdate`] into [`ReceiverState`]; [`to_samples`] converts that state
//!   into the [`TelemetrySample`]s [`ReceiverSource::poll`] returns.
//! - [`ShureSlpSource`] is a thin shell: a background thread owns the
//!   `TcpStream` and runs connect -> `GET 0 ALL` -> timed RF `GET`s ->
//!   read loop -> stale/dead-man -> reconnect-with-backoff, folding
//!   updates into a shared `Arc<Mutex<ReceiverState>>`. `poll()` only locks,
//!   snapshots, and converts — it never touches the socket.
//!
//! ## Where RF comes from
//!
//! Two paths feed the same [`ChannelState`], merged field-wise by
//! [`to_samples`]:
//! - **Polled** (what mictrace actually solicits): `< GET 0 RX_RF_LVL >` and
//!   `< GET 0 RF_ANTENNA >` on a timer, answered with one `REP` per channel.
//!   Both are "metered properties" — they do not auto-report on change, but
//!   they are readable with `GET`. Every property that *does* auto-report
//!   (battery, names, frequency) needs no polling at all.
//! - **Pushed** `SAMPLE` lines, which arrive only if some *other* control
//!   system has enabled metering on the receiver. Still parsed, because it
//!   costs nothing and it is the only source of Axient Digital's second
//!   diversity antenna and receiver-reported quality.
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

use crate::{
    Antennas, ReceiverRef, ReceiverSource, SourceId, SourceInfo, SourceProtocol, TelemetrySample,
};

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
    /// How often, in milliseconds, the connection thread issues the two RF
    /// `GET`s ([`RF_LEVEL_POLL_MESSAGE`] / [`RF_ANTENNA_POLL_MESSAGE`]).
    /// Clamped to at least [`MIN_RF_POLL_INTERVAL_MS`] at the use site, so a
    /// config of 0 can't spin the socket. See
    /// [`DEFAULT_RF_POLL_INTERVAL_MS`] for why the default is what it is.
    pub rf_poll_interval_ms: u32,
    /// The [`SourceId`] this source stamps on every sample, when the caller
    /// has one to impose. `None` falls back to [`source_id_for`]'s
    /// `shure-slp:<host>:<port>`.
    ///
    /// Identity belongs to whoever configured the source, not to this
    /// struct's connection details: a discovered receiver's id is derived
    /// from its hardware key so a DHCP lease change can't orphan the
    /// bindings in a show file (spec/04 §4.5.1). Minting an address-derived
    /// id here regardless would quietly undo that — the sample would carry
    /// `shure-slp:10.249.2.39:2202` while the binding table holds
    /// `shure-slp:DDA1C0DD`, and `channel_for` would match neither, so
    /// every scan-created source polled a healthy receiver and resolved
    /// nothing. See `mictrace_server::net::telemetry_poller::build_source`,
    /// the caller this exists for.
    pub source_id: Option<SourceId>,
}

impl SlpConfig {
    /// A config with the default port (2202) and RF poll interval
    /// ([`DEFAULT_RF_POLL_INTERVAL_MS`]).
    pub fn new(host: impl Into<String>, family: SlpFamily, channels: u16) -> Self {
        Self {
            host: host.into(),
            port: 2202,
            family,
            channels,
            rf_poll_interval_ms: DEFAULT_RF_POLL_INTERVAL_MS,
            source_id: None,
        }
    }

    /// Override the TCP port (builder-style).
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Override the RF `GET` cadence (builder-style).
    pub fn with_rf_poll_interval_ms(mut self, rf_poll_interval_ms: u32) -> Self {
        self.rf_poll_interval_ms = rf_poll_interval_ms;
        self
    }

    /// Stamp samples with a caller-supplied [`SourceId`] (builder-style) —
    /// see [`SlpConfig::source_id`] for why the caller's id has to win.
    pub fn with_source_id(mut self, source_id: impl Into<SourceId>) -> Self {
        self.source_id = Some(source_id.into());
        self
    }
}

/// Default RF `GET` cadence, in milliseconds.
///
/// The server's T3 telemetry thread calls [`ReceiverSource::poll`] at 1-4 Hz
/// and only *snapshots* already-folded state, so polling the socket faster
/// than ~1 Hz buys no resolution anything downstream can consume — it just
/// puts more traffic on a rack we may be sharing with a real control system.
/// (Shure documents no rate limit for `GET`s; 1 Hz is an order of magnitude
/// under the 10 Hz `METER_RATE` floor the device is designed to sustain.)
pub const DEFAULT_RF_POLL_INTERVAL_MS: u32 = 1000;

/// Floor for [`SlpConfig::rf_poll_interval_ms`], so a zero or absurdly small
/// configured value can't turn the read loop into a send loop.
pub const MIN_RF_POLL_INTERVAL_MS: u32 = 250;

fn source_id_for(host: &str, port: u16) -> SourceId {
    SourceId::new(format!("shure-slp:{host}:{port}"))
}

/// The id a source built from `config` stamps on its samples: the caller's
/// if it supplied one, else [`source_id_for`]'s host/port derivation.
///
/// Split out of [`ShureSlpSource::new`] so the precedence is testable
/// without opening a socket — `new` spawns a real connection thread, and
/// this crate's tests stay pure (see this module's test-module comment).
fn resolve_source_id(config: &SlpConfig) -> SourceId {
    config
        .source_id
        .clone()
        .unwrap_or_else(|| source_id_for(&config.host, config.port))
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

// ---------------------------------------------------------------------------
// The complete outbound vocabulary
// ---------------------------------------------------------------------------

/// Sent once, immediately after connecting: asks the receiver to report
/// every device- and channel-level property it has, including the metered
/// ones. A query.
pub const CONNECT_MESSAGE: &str = "< GET 0 ALL >";

/// Half of the RF poll: channel `0` means "all channels", so one message
/// draws one `REP <ch> RX_RF_LVL <rssi>` per channel. A query.
pub const RF_LEVEL_POLL_MESSAGE: &str = "< GET 0 RX_RF_LVL >";

/// The other half of the RF poll, drawing one `REP <ch> RF_ANTENNA <nn>` per
/// channel. Sent back-to-back with [`RF_LEVEL_POLL_MESSAGE`] so level and
/// antenna land in the same read burst and carrier can't flicker between
/// them. A query.
pub const RF_ANTENNA_POLL_MESSAGE: &str = "< GET 0 RF_ANTENNA >";

/// Every byte [`ShureSlpSource`] will ever put on the wire, verbatim.
///
/// Exposed so this module's "Never writes" guarantee is testable rather than
/// asserted in prose — mirrors `discovery::confirm::probe_bytes_sent`. If
/// you add an outbound message, add it here; the regression test in this
/// module's `tests` scans these for `SET`.
pub fn bytes_ever_sent() -> [&'static str; 3] {
    [
        CONNECT_MESSAGE,
        RF_LEVEL_POLL_MESSAGE,
        RF_ANTENNA_POLL_MESSAGE,
    ]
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
    /// The A/B pair from this family's antenna status field, or `None` for a
    /// family that reports no antenna at all (SLX-D).
    pub antennas: Option<Antennas>,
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

/// dBm = `raw + rf_offset(family)` for every raw RF level this module sees,
/// from either the `SAMPLE` or the polled `RX_RF_LVL` path.
///
/// ULX-D/QLX-D's -128 is first-party documented ("The actual value = the
/// reported value - 128", range 000-255 -> -128..127 dBm). AD/SLX's -120 is
/// reference-derived and unvalidated — see `PROVENANCE.md`. Both paths go
/// through here so they can never drift apart.
fn rf_offset(family: SlpFamily) -> i16 {
    match family {
        SlpFamily::UlxQlx => -128,
        SlpFamily::Ad | SlpFamily::Slx => -120,
    }
}

/// Whether an `RF_ANTENNA`-style status string indicates a carrier.
///
/// Values are `AX` / `XB` / `AB` (the last not possible on a 1-channel
/// ULXD4) / `XX`; `X` means that antenna is off, so all-`X` means no
/// carrier. Note the inverse is *not* usable: `RX_RF_LVL` is non-zero even
/// with every transmitter off (it's the noise floor), so carrier must never
/// be inferred from level on a family that reports an antenna.
fn antenna_has_carrier(antenna: &str) -> bool {
    antenna.chars().any(|c| c != 'X' && c != 'x')
}

/// Split an `RF_ANTENNA` status string into the A/B pair the card shows.
///
/// The value is position-encoded, one character per antenna: slot 0 is A,
/// slot 1 is B, and `X` means that antenna is not the one selected. So `AX`
/// is "on A", `XB` is "on B", `AB` is both (diversity holding two), and `XX`
/// is no transmitter at all — which is [`Antennas::NONE`], a real answer
/// rather than a missing one.
///
/// Read positionally rather than by looking for the letters `A`/`B`
/// anywhere in the string: a quadversity value like `XXCX` must not be
/// mistaken for antenna A being active just because some slot is occupied.
/// C/D are deliberately not surfaced — see [`Antennas`].
fn antennas_from_status(antenna: &str) -> Antennas {
    let mut chars = antenna.chars();
    let active = |c: Option<char>| c.is_some_and(|c| c != 'X' && c != 'x');
    Antennas {
        a: active(chars.next()),
        b: active(chars.next()),
    }
}

/// ULX-D/QLX-D: `[0]` antenna (2 chars), `[1]` RF level raw (see
/// [`rf_offset`]), `[2]` audio level raw (unused).
fn parse_sample_ulx_qlx(channel: u16, fields: &[&str]) -> Option<ChannelSample> {
    if fields.len() < 2 {
        tracing::debug!(channel, "shure_slp: truncated ULX/QLX SAMPLE");
        return None;
    }
    let antenna = fields[0];
    let raw: i32 = fields[1].parse().ok()?;
    let dbm = (raw + i32::from(rf_offset(SlpFamily::UlxQlx))) as i16;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some(dbm),
        rf_b_dbm: None,
        quality: Some(derive_quality(dbm)),
        antennas: Some(antennas_from_status(antenna)),
        carrier: antenna_has_carrier(antenna),
    })
}

/// Axient Digital: `[0]` quality 0-5 (255 = unknown), `[1]` audio LED bitmap
/// (unused), `[2]` audio peak (unused), `[3]` audio RMS (unused), `[4]`
/// antenna string (2 or 4 chars if quadversity is on), `[5]` RF bitmap A
/// (unused), `[6]` RF level A raw, `[7]` RF bitmap B (unused), `[8]` RF
/// level B raw (both via [`rf_offset`]); quadversity may append `[9..13]`
/// bitmap/level C and D, parsed past but not used.
///
/// This is the *only* source of a second diversity antenna and of a
/// receiver-reported (rather than derived) quality, and it only arrives if
/// another control system has enabled metering — see [`to_samples`].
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
    let offset = i32::from(rf_offset(SlpFamily::Ad));
    let level_a: i32 = fields[6].parse().ok()?;
    let level_b: i32 = fields[8].parse().ok()?;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some((level_a + offset) as i16),
        rf_b_dbm: Some((level_b + offset) as i16),
        quality,
        antennas: Some(antennas_from_status(antenna)),
        carrier: antenna_has_carrier(antenna),
    })
}

/// SLX-D: `[0]` audio peak (unused), `[1]` audio RMS (unused), `[2]` RF
/// level raw (see [`rf_offset`]). No antenna field, no native quality, so
/// carrier falls back to the [`CARRIER_DBM_THRESHOLD`] inference.
fn parse_sample_slx(channel: u16, fields: &[&str]) -> Option<ChannelSample> {
    if fields.len() < 3 {
        tracing::debug!(channel, "shure_slp: truncated SLX SAMPLE");
        return None;
    }
    let raw: i32 = fields[2].parse().ok()?;
    let dbm = (raw + i32::from(rf_offset(SlpFamily::Slx))) as i16;
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some(dbm),
        rf_b_dbm: None,
        quality: Some(derive_quality(dbm)),
        antennas: None,
        carrier: dbm > CARRIER_DBM_THRESHOLD,
    })
}

/// Carrier inference of last resort, for SLX-D, which reports no antenna
/// status at all. Anything at or below this is indistinguishable from the
/// noise floor. Never used for a family that reports `RF_ANTENNA`.
const CARRIER_DBM_THRESHOLD: i16 = -90;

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
    /// currently flagged. Surfaced as [`TelemetrySample::interference`],
    /// which drives the Interference alert and RF-correlation fusion.
    pub interference: Option<bool>,
    /// Most recent raw `RX_RF_LVL` (000-255 as reported; the family's
    /// [`rf_offset`] is applied later), from the RF poll. This is the
    /// primary RF path — see the module doc.
    pub rf_level_raw: Option<u8>,
    /// Most recent `RF_ANTENNA` status (`AX`/`XB`/`AB`/`XX`), from the RF
    /// poll. Uppercased on the way in.
    pub rf_antenna: Option<String>,
    /// Most recent `SAMPLE` reading, `None` unless some other control system
    /// has push metering enabled on this receiver. Retained (rather than
    /// replaced by the polled fields) because it is the only source of AD's
    /// second diversity antenna and native quality.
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
            if channel == 0 {
                // Channel 0 is an *address* meaning "all channels" in a GET;
                // hardware answers with per-channel REPs and never echoes 0
                // back. If one ever shows up it would land in a ChannelState
                // `to_samples` (which walks 1..=channels) never reads, so say
                // so rather than swallowing the reading silently.
                tracing::debug!(key, value, "shure_slp: REP addressed to channel 0");
            }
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
        // The two metered properties the RF poll asks for. Both are parsed
        // defensively: a `REP ERR`, a truncated reply, or an out-of-range
        // oddity leaves the last good reading in place rather than clobbering
        // it with nothing.
        "RX_RF_LVL" => {
            if let Some(raw) = parse_rf_level(value) {
                state.rf_level_raw = Some(raw);
            } else {
                tracing::debug!(value, "shure_slp: unparseable RX_RF_LVL, keeping last");
            }
        }
        "RF_ANTENNA" => {
            if let Some(antenna) = parse_rf_antenna(value) {
                state.rf_antenna = Some(antenna);
            } else {
                tracing::debug!(value, "shure_slp: unparseable RF_ANTENNA, keeping last");
            }
        }
        _ => tracing::trace!(key, value, "shure_slp: ignoring unhandled channel key"),
    }
}

/// `REP <ch> RX_RF_LVL <rssi>`: zero-padded 3-digit 000-255. Anything else
/// (empty, non-numeric, out of range) is rejected.
fn parse_rf_level(value: &str) -> Option<u8> {
    value.trim().parse::<u8>().ok()
}

/// `REP <ch> RF_ANTENNA <nn>`: a short all-alphabetic status like `AX`,
/// `XB`, `AB`, `XX` (or a 4-char form under AD quadversity). Anything with a
/// non-alphabetic character — including the digits a `REP ERR` or a
/// misparsed field might carry — is rejected.
fn parse_rf_antenna(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 4 || !trimmed.chars().all(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    Some(trimmed.to_ascii_uppercase())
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

/// The RF reading implied by the polled `RX_RF_LVL`/`RF_ANTENNA` fields, or
/// `None` if this family hasn't reported enough to say anything yet.
///
/// ULX-D/QLX-D deliberately requires **both** fields: `RX_RF_LVL` alone
/// would have to be published with `carrier: false`, and a real level next
/// to a false carrier is exactly the shape that fabricates a `LowRf` alert
/// and poisons `mic_inventory`'s "qualified audio" gate. Since both `GET`s
/// go out back-to-back their replies land in the same read burst, so the
/// window this guards is one poll at startup, not a steady-state flicker.
///
/// AD's second diversity antenna and receiver-reported quality have no
/// polled equivalent — they exist only on the `SAMPLE` path.
fn polled_reading(family: SlpFamily, channel: u16, state: &ChannelState) -> Option<ChannelSample> {
    let raw = state.rf_level_raw?;
    let dbm = i16::from(raw) + rf_offset(family);
    let carrier = match (family, state.rf_antenna.as_deref()) {
        // Antenna status is authoritative wherever it's reported.
        (_, Some(antenna)) => antenna_has_carrier(antenna),
        // ULX-D/QLX-D and AD both report an antenna; wait for it rather than
        // guess. Inferring carrier from level on a family that has an antenna
        // field would *change* its semantics: `parse_sample_ad` takes AD's
        // carrier only from the antenna string, and at AD's -120 offset a bare
        // noise floor (raw 026-034 on the lab rig) already clears
        // `CARRIER_DBM_THRESHOLD` — every idle AD channel would read as
        // carrier-present.
        (SlpFamily::UlxQlx | SlpFamily::Ad, None) => return None,
        // SLX-D genuinely has no RF_ANTENNA property, so the threshold is the
        // only signal available — the same inference `parse_sample_slx` makes.
        (SlpFamily::Slx, None) => dbm > CARRIER_DBM_THRESHOLD,
    };
    Some(ChannelSample {
        channel,
        rf_a_dbm: Some(dbm),
        rf_b_dbm: None,
        quality: Some(derive_quality(dbm)),
        // The same `RF_ANTENNA` reply `carrier` was just derived from. `None`
        // only for SLX-D, which reports no antenna at all.
        antennas: state.rf_antenna.as_deref().map(antennas_from_status),
        carrier,
    })
}

/// Whether a family reports quality itself rather than having it derived
/// from dBm — only Axient Digital does, and only over `SAMPLE`.
fn reports_native_quality(family: SlpFamily) -> bool {
    matches!(family, SlpFamily::Ad)
}

/// Combine the polled and `SAMPLE` readings **field-wise** rather than
/// picking a winner, so a rig where another tool has metering on keeps
/// everything it gets today while a rig with metering off (the normal case)
/// still gets RF.
///
/// - `rf_a`/`carrier`: polled if available, else `SAMPLE`.
/// - `rf_b`: `SAMPLE` only — nothing else reports it.
/// - `quality`: the receiver's own value on families that report one, else
///   derived from whichever `rf_a` won.
/// - `antennas`: polled if available, else `SAMPLE` — both read the same
///   receiver field, so either is equally authoritative.
fn merge_reading(family: SlpFamily, channel: u16, state: &ChannelState) -> MergedReading {
    let polled = polled_reading(family, channel, state);
    let sample = state.sample.as_ref();

    let rf_a_dbm = polled
        .and_then(|p| p.rf_a_dbm)
        .or_else(|| sample.and_then(|s| s.rf_a_dbm));
    let rf_b_dbm = sample.and_then(|s| s.rf_b_dbm);
    let quality = match sample {
        Some(sample) if reports_native_quality(family) => sample.quality,
        _ => polled
            .and_then(|p| p.quality)
            .or_else(|| sample.and_then(|s| s.quality)),
    };
    let antennas = polled
        .and_then(|p| p.antennas)
        .or_else(|| sample.and_then(|s| s.antennas));
    let carrier = match (polled, sample) {
        (Some(polled), _) => polled.carrier,
        (None, Some(sample)) => sample.carrier,
        (None, None) => false,
    };
    MergedReading {
        rf_a_dbm,
        rf_b_dbm,
        quality,
        antennas,
        carrier,
    }
}

/// What [`merge_reading`] resolved for one channel. A struct rather than the
/// tuple this used to return: at five fields, three of them `Option`, the
/// positional form was one reordered binding away from silently swapping
/// `quality` and `antennas` at the call site.
struct MergedReading {
    rf_a_dbm: Option<i16>,
    rf_b_dbm: Option<i16>,
    quality: Option<u8>,
    antennas: Option<Antennas>,
    carrier: bool,
}

/// Convert accumulated [`ReceiverState`] into one [`TelemetrySample`] per
/// channel in `1..=channel_count`, merging the polled and `SAMPLE` RF paths
/// per [`merge_reading`]. Channels with no RF reading yet report
/// `battery`/name state from whatever `REP`s have arrived, `rf_*`/`quality`
/// `None`, and `carrier: false`.
///
/// `family` is needed because the wire carries a raw RF level with no units:
/// the dBm offset and the carrier rule are both family-specific.
pub fn to_samples(
    source_id: &SourceId,
    channel_count: u16,
    family: SlpFamily,
    state: &ReceiverState,
) -> Vec<TelemetrySample> {
    let empty = ChannelState::default();
    (1..=channel_count)
        .map(|channel| {
            let channel_state = state.channels.get(&channel).unwrap_or(&empty);
            let battery = battery_percent(channel_state);
            let merged = merge_reading(family, channel, channel_state);
            TelemetrySample {
                receiver: ReceiverRef {
                    source_id: source_id.clone(),
                    rx_channel: channel,
                },
                battery,
                rf_a_dbm: merged.rf_a_dbm,
                rf_b_dbm: merged.rf_b_dbm,
                quality: merged.quality,
                antennas: merged.antennas,
                carrier: merged.carrier,
                interference: channel_state.interference,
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

/// Drop every RF reading (polled and `SAMPLE`) while keeping names, battery
/// and interference.
///
/// Called on each (re)connect: RF is the one part of the state that goes
/// stale the instant the socket does, and with a field-wise merge a
/// `SAMPLE` captured before someone else turned metering off would otherwise
/// pin `rf_b`/quality forever while the polled `rf_a` moved underneath it.
pub fn clear_rf_readings(state: &mut ReceiverState) {
    for channel in state.channels.values_mut() {
        channel.rf_level_raw = None;
        channel.rf_antenna = None;
        channel.sample = None;
    }
}

// ---------------------------------------------------------------------------
// I/O shell
// ---------------------------------------------------------------------------

/// How long without *any* framed message before `poll()` stops publishing.
///
/// The RF poll guarantees a healthy receiver produces a frame every
/// `rf_poll_interval_ms`, so silence this long means the values we'd report
/// are stale even though the socket is still nominally open. Deliberately
/// shorter than [`DEAD_MAN_TIMEOUT`]: going quiet should stop the lying
/// before it costs a reconnect.
const STALE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an RF reading may go un-refreshed before it is discarded.
///
/// [`STALE_TIMEOUT`] guards the *connection*, which isn't enough: a device
/// that keeps auto-reporting non-metered properties (battery, names) while
/// silently ignoring the RF polls would look perfectly alive and keep
/// republishing frozen RF as current. The same applies to a `SAMPLE` captured
/// before some other control system turned metering off — without a TTL its
/// `rf_b`/`quality` would stay pinned while polled `rf_a` moved on, and
/// `alerts.rs` takes `min()` across both antennas, so a stale low reading
/// would latch LowRf forever. Generous enough (three poll cycles) that one
/// dropped reply doesn't blank the display.
const RF_READING_TTL: Duration = Duration::from_secs(4);

/// How long without any framed message before the connection is torn down
/// and rebuilt. A TCP socket to a wedged receiver stays readable-but-silent
/// forever, so this is the only way out.
///
/// Note this counts *any* frame, not RF replies specifically: a battery
/// charger, or a family that doesn't implement `RX_RF_LVL`, would otherwise
/// be reconnected in perpetuity despite a perfectly healthy connection.
const DEAD_MAN_TIMEOUT: Duration = Duration::from_secs(10);

/// After this many RF polls with no `RX_RF_LVL` reply, warn once — the
/// device probably doesn't implement the property (an SBRC charger, or
/// possibly an unvalidated AD/SLX box) and its channels will show no RF.
const NO_RF_REPLY_WARN_AFTER_POLLS: u32 = 5;

const READ_TIMEOUT: Duration = Duration::from_millis(500);
const BACKOFF_STEP: Duration = Duration::from_millis(100);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// A [`ReceiverSource`] speaking Shure's SLP protocol over TCP :2202.
///
/// Owns a background thread that runs the connect -> `GET 0 ALL` -> timed
/// RF `GET`s -> read loop -> stale/dead-man -> reconnect-with-backoff state
/// machine and folds parsed updates into shared state. Read-only: see this
/// module's "Never writes" note. [`ReceiverSource::poll`] only locks,
/// snapshots, and converts — never touches the socket — and returns an
/// empty `Vec` while disconnected rather than reporting stale values.
pub struct ShureSlpSource {
    id: SourceId,
    label: String,
    channels: u16,
    family: SlpFamily,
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
        let id = resolve_source_id(&config);
        let label = format!(
            "Shure {} @ {}:{}",
            config.family.label(),
            config.host,
            config.port
        );
        let channels = config.channels;
        let family = config.family;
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
            family,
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
        to_samples(&self.id, self.channels, self.family, &state)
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

    // Whatever RF we had belongs to the previous connection. Names and
    // battery survive; RF does not.
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clear_rf_readings(&mut guard);
    }

    // The one message that isn't part of the RF poll. `GET 0 ALL` also
    // answers with the metered properties, so it doubles as the first RF
    // read and the poll timer starts armed.
    write_framed(&mut stream, CONNECT_MESSAGE)?;
    // Deliberately NOT `connected = true` yet. `clear_rf_readings` just wiped
    // RF, so publishing now would emit `carrier: false` with no RF for every
    // channel — which `alerts.rs`'s `if !telemetry.carrier` branch treats as a
    // genuine carrier loss and records a LowRf alert against. Staying
    // disconnected until the device actually answers keeps this module's
    // "empty rather than stale, and never fabricated" contract across every
    // reconnect.

    let poll_interval = Duration::from_millis(u64::from(
        config.rf_poll_interval_ms.max(MIN_RF_POLL_INTERVAL_MS),
    ));
    let mut framer = Framer::new();
    let mut buf = [0u8; 4096];
    let mut last_poll_sent = Instant::now();
    let mut last_frame_at = Instant::now();
    let mut polls_sent: u32 = 0;
    // Distinct from `last_frame_at`, which starts at connect time so the
    // dead-man gets a grace period: this stays false until the device has
    // actually said something, gating `connected` above.
    let mut first_frame_seen = false;
    let mut saw_rf_reply = false;
    let mut last_rf_at = Instant::now();
    let mut warned_no_rf = false;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }

        if last_poll_sent.elapsed() >= poll_interval {
            // Back-to-back so both replies land in the same read burst —
            // see `polled_reading` on why a level without an antenna is
            // worse than no reading at all.
            write_framed(&mut stream, RF_LEVEL_POLL_MESSAGE)?;
            write_framed(&mut stream, RF_ANTENNA_POLL_MESSAGE)?;
            last_poll_sent = Instant::now();
            polls_sent = polls_sent.saturating_add(1);

            if !saw_rf_reply && !warned_no_rf && polls_sent >= NO_RF_REPLY_WARN_AFTER_POLLS {
                warned_no_rf = true;
                tracing::warn!(
                    %addr,
                    polls = polls_sent,
                    "shure_slp: device answers but never reports RX_RF_LVL; \
                     it likely doesn't implement the property (charger?) — \
                     its channels will report no RF"
                );
            }
        }

        if last_frame_at.elapsed() >= DEAD_MAN_TIMEOUT {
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
                    // Liveness is "the socket produced a well-formed frame",
                    // not "the socket answered our RF poll" — see
                    // DEAD_MAN_TIMEOUT.
                    last_frame_at = Instant::now();
                    first_frame_seen = true;
                    match parse_message(&msg, config.family) {
                        Some(update) => {
                            if is_rf_bearing(&update) {
                                last_rf_at = Instant::now();
                            }
                            if matches!(&update, SlpUpdate::Channel { key, .. } if key == "RX_RF_LVL")
                            {
                                saw_rf_reply = true;
                            }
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

        // Stop publishing before the dead-man fires: an open-but-silent
        // socket should show as "no data", not as frozen RF.
        // Expire RF that has stopped refreshing even though the connection
        // is otherwise alive — see RF_READING_TTL.
        if saw_rf_reply && last_rf_at.elapsed() >= RF_READING_TTL {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            clear_rf_readings(&mut guard);
            drop(guard);
            last_rf_at = Instant::now();
            tracing::warn!(
                %addr,
                ttl_s = RF_READING_TTL.as_secs(),
                "shure_slp: RF readings went stale while connected; dropping them \
                 rather than republishing frozen values"
            );
        }

        let fresh = first_frame_seen && last_frame_at.elapsed() < STALE_TIMEOUT;
        if connected.swap(fresh, Ordering::Relaxed) != fresh {
            if fresh {
                tracing::info!(%addr, "shure_slp: receiving replies");
            } else {
                tracing::warn!(
                    %addr,
                    stale_after_s = STALE_TIMEOUT.as_secs(),
                    "shure_slp: no reply, marking disconnected"
                );
            }
        }
    }
}

/// Whether this update carries RF that should refresh the RF TTL. `SAMPLE`
/// counts: a device pushing metering (because another control system enabled
/// it) is a live RF source even though we never asked for it.
fn is_rf_bearing(update: &SlpUpdate) -> bool {
    match update {
        SlpUpdate::Sample(_) => true,
        SlpUpdate::Channel { key, .. } => key == "RX_RF_LVL" || key == "RF_ANTENNA",
        SlpUpdate::Receiver { .. } => false,
    }
}

/// Write one already-framed message verbatim. Callers pass a
/// [`bytes_ever_sent`] constant, so the framing lives next to the message
/// text the no-`SET` test scans rather than being reassembled here.
fn write_framed(stream: &mut TcpStream, framed: &str) -> io::Result<()> {
    stream.write_all(framed.as_bytes())?;
    stream.flush()
}

// ---------------------------------------------------------------------------
// Tests — pure protocol logic (framer / parser / fold / convert), plus the
// read-only guarantee via [`bytes_ever_sent`]. The rest of the I/O shell
// (connection_loop/run_connection timing) needs real hardware or a mock TCP
// server to exercise meaningfully and is covered by the ⛔ HUMAN
// hardware-validation half of M5.2, plus the manual `examples/slp_probe.rs`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Source identity ----

    /// A caller-supplied id wins over the host/port derivation. This is what
    /// keeps a *discovered* receiver's hardware-derived id (spec/04 §4.5.1)
    /// intact all the way to the sample, so a show file's bindings survive a
    /// DHCP lease change instead of resolving against an address that moved.
    #[test]
    fn a_configured_source_id_overrides_the_address_derived_one() {
        let config = SlpConfig::new("10.249.2.39", SlpFamily::UlxQlx, 4)
            .with_port(2202)
            .with_source_id("shure-slp:DDA1C0DD");
        assert_eq!(resolve_source_id(&config).as_str(), "shure-slp:DDA1C0DD");
    }

    /// Without one, the derivation stands — standalone use (the examples,
    /// a manually-added source) has no other id to offer.
    #[test]
    fn without_a_configured_id_the_address_derivation_still_applies() {
        let config = SlpConfig::new("10.249.2.39", SlpFamily::UlxQlx, 4).with_port(2202);
        assert_eq!(
            resolve_source_id(&config).as_str(),
            "shure-slp:10.249.2.39:2202"
        );
    }

    // ---- Diversity antenna ----

    /// The position encoding is the whole contract: slot 0 is A, slot 1 is
    /// B, `X` means "not this one". Values verified against the lab ULX-D
    /// rack, where the one channel with a pack on it reported `AX` and every
    /// empty channel reported `XX`.
    #[test]
    fn antenna_status_splits_into_the_a_b_pair() {
        assert_eq!(antennas_from_status("AX"), Antennas::new(true, false));
        assert_eq!(antennas_from_status("XB"), Antennas::new(false, true));
        assert_eq!(antennas_from_status("AB"), Antennas::new(true, true));
        assert_eq!(antennas_from_status("XX"), Antennas::NONE);
    }

    /// Read by position, never by searching for the letters. A quadversity
    /// value with only C active must not light up A just because slot 2 is
    /// occupied — `antenna_has_carrier` still sees the lock, so carrier and
    /// the A/B display disagree here on purpose.
    #[test]
    fn a_quadversity_value_does_not_light_up_a_or_b() {
        assert_eq!(antennas_from_status("XXCX"), Antennas::NONE);
        assert!(
            antenna_has_carrier("XXCX"),
            "carrier still sees C, even though the card shows neither A nor B"
        );
        assert_eq!(antennas_from_status("ABCD"), Antennas::new(true, true));
    }

    /// `XX` is a real answer ("no transmitter"), not a missing one — the
    /// card draws two hollow circles rather than falling back to its
    /// nothing-bound baseline.
    #[test]
    fn no_transmitter_is_reported_rather_than_absent() {
        let none = Antennas::NONE;
        assert!(!none.any());
        assert_ne!(Some(none), None::<Antennas>);
    }

    /// A short or empty status can't panic or read past its end.
    #[test]
    fn a_truncated_status_yields_no_active_antenna() {
        assert_eq!(antennas_from_status(""), Antennas::NONE);
        assert_eq!(antennas_from_status("A"), Antennas::new(true, false));
    }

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
        let samples = to_samples(
            &SourceId::new("shure-slp:x:2202"),
            1,
            SlpFamily::UlxQlx,
            &state,
        );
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
        let samples = to_samples(&source_id, 2, SlpFamily::UlxQlx, &state);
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
    fn channels_with_no_rf_reading_report_carrier_false_and_no_rf() {
        let state = ReceiverState::default();
        let samples = to_samples(
            &SourceId::new("shure-slp:x:2202"),
            2,
            SlpFamily::UlxQlx,
            &state,
        );
        assert_eq!(samples.len(), 2);
        for sample in &samples {
            assert_eq!(sample.rf_a_dbm, None);
            assert_eq!(sample.rf_b_dbm, None);
            assert_eq!(sample.quality, None);
            assert_eq!(sample.battery, None);
            assert!(!sample.carrier);
        }
    }

    // ---- polled RF (RX_RF_LVL / RF_ANTENNA) ----

    /// Fold a `< ... >`-framed wire burst the way the connection thread
    /// does, so these tests exercise framer -> parse -> apply, not a
    /// hand-built `ReceiverState`.
    fn fold(wire: &str, family: SlpFamily) -> ReceiverState {
        let mut framer = Framer::new();
        let mut state = ReceiverState::default();
        for msg in framer.feed(wire.as_bytes()) {
            if let Some(update) = parse_message(&msg, family) {
                apply_update(&mut state, update);
            }
        }
        state
    }

    fn first(state: &ReceiverState, family: SlpFamily) -> TelemetrySample {
        to_samples(&SourceId::new("shure-slp:x:2202"), 1, family, state)
            .into_iter()
            .next()
            .expect("one channel requested")
    }

    #[test]
    fn interference_reports_reach_the_sample_for_both_spellings() {
        assert_eq!(
            first(&ReceiverState::default(), SlpFamily::UlxQlx).interference,
            None
        );

        let ulx = fold("< REP 1 RF_INT_DET CRITICAL >", SlpFamily::UlxQlx);
        assert_eq!(first(&ulx, SlpFamily::UlxQlx).interference, Some(true));
        let ulx = fold(
            "< REP 1 RF_INT_DET CRITICAL >< REP 1 RF_INT_DET NONE >",
            SlpFamily::UlxQlx,
        );
        assert_eq!(first(&ulx, SlpFamily::UlxQlx).interference, Some(false));

        let ad = fold("< REP 1 INTERFERENCE_STATUS DETECTED >", SlpFamily::Ad);
        assert_eq!(first(&ad, SlpFamily::Ad).interference, Some(true));
    }

    #[test]
    fn polled_rf_level_folds_to_dbm() {
        let state = fold(
            "< REP 1 RX_RF_LVL 034 >< REP 1 RF_ANTENNA XX >",
            SlpFamily::UlxQlx,
        );
        assert_eq!(state.channels[&1].rf_level_raw, Some(34));

        // The first-party doc: "The actual value = the reported value - 128".
        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, Some(-94));
        assert_eq!(sample.quality, Some(0));
        assert_eq!(sample.rf_b_dbm, None);
    }

    #[test]
    fn polled_rf_antenna_decides_carrier() {
        // XX — both antennas off — is the only no-carrier value, and it
        // holds even at a level that would clear the SLX threshold.
        let state = fold(
            "< REP 1 RX_RF_LVL 083 >< REP 1 RF_ANTENNA XX >",
            SlpFamily::UlxQlx,
        );
        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert!(
            !sample.carrier,
            "RF_ANTENNA XX means no carrier regardless of level"
        );

        for antenna in ["AX", "XB", "AB"] {
            let state = fold(
                &format!("< REP 1 RX_RF_LVL 083 >< REP 1 RF_ANTENNA {antenna} >"),
                SlpFamily::UlxQlx,
            );
            assert!(
                first(&state, SlpFamily::UlxQlx).carrier,
                "{antenna} means at least one antenna is on"
            );
        }
    }

    /// Axient Digital reports an antenna field in `SAMPLE`, so its carrier
    /// has never been level-inferred. The polled path must not start doing so
    /// on the family's behalf: at AD's -120 offset the lab rig's own noise
    /// floor (raw 026-034) already clears `CARRIER_DBM_THRESHOLD`, so every
    /// idle AD channel would read carrier-present and silently suppress the
    /// `!carrier` LowRf branch.
    #[test]
    fn ad_never_infers_carrier_from_level() {
        let state = fold("< REP 1 RX_RF_LVL 034 >", SlpFamily::Ad);
        let sample = first(&state, SlpFamily::Ad);
        assert_eq!(
            sample.rf_a_dbm, None,
            "AD must wait for RF_ANTENNA rather than publish a level alone"
        );
        assert!(!sample.carrier);

        // With the antenna present it behaves exactly like ULX-D.
        let state = fold(
            "< REP 1 RX_RF_LVL 034 >< REP 1 RF_ANTENNA XX >",
            SlpFamily::Ad,
        );
        assert!(!first(&state, SlpFamily::Ad).carrier);
        let state = fold(
            "< REP 1 RX_RF_LVL 034 >< REP 1 RF_ANTENNA AX >",
            SlpFamily::Ad,
        );
        assert!(first(&state, SlpFamily::Ad).carrier);
    }

    /// SLX-D genuinely has no `RF_ANTENNA` property, so the level threshold
    /// is all it has — the one family where the inference is correct.
    #[test]
    fn slx_still_infers_carrier_from_level() {
        let strong = fold("< REP 1 RX_RF_LVL 083 >", SlpFamily::Slx);
        assert!(first(&strong, SlpFamily::Slx).carrier);
        let weak = fold("< REP 1 RX_RF_LVL 010 >", SlpFamily::Slx);
        assert!(!first(&weak, SlpFamily::Slx).carrier);
    }

    #[test]
    fn ulx_level_without_antenna_publishes_no_rf_at_all() {
        // The anti-flicker guard: a real level next to `carrier: false` is
        // the exact shape that fabricates a LowRf alert.
        let state = fold("< REP 1 RX_RF_LVL 083 >", SlpFamily::UlxQlx);
        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, None);
        assert_eq!(sample.quality, None);
        assert!(!sample.carrier);

        // ...and it resolves as soon as the sibling reply lands.
        let state = fold(
            "< REP 1 RX_RF_LVL 083 >< REP 1 RF_ANTENNA AX >",
            SlpFamily::UlxQlx,
        );
        assert_eq!(first(&state, SlpFamily::UlxQlx).rf_a_dbm, Some(-45));
    }

    #[test]
    fn slx_polls_without_antenna_and_uses_the_threshold() {
        // SLX-D has no RF_ANTENNA property, so the level alone must publish.
        let state = fold("< REP 1 RX_RF_LVL 060 >", SlpFamily::Slx);
        let sample = first(&state, SlpFamily::Slx);
        assert_eq!(sample.rf_a_dbm, Some(-60));
        assert!(sample.carrier);

        let state = fold("< REP 1 RX_RF_LVL 020 >", SlpFamily::Slx);
        assert!(!first(&state, SlpFamily::Slx).carrier);
    }

    #[test]
    fn polled_rf_wins_over_sample_but_ad_keeps_its_extras() {
        // An AD rig where some other tool has metering on: the poll supplies
        // rf_a/carrier, the SAMPLE keeps supplying what polling can't.
        let state = fold(
            "< SAMPLE 1 ALL 4 00 100 095 BR 0 100 0 095 >< REP 1 RX_RF_LVL 060 >< REP 1 RF_ANTENNA AB >",
            SlpFamily::Ad,
        );
        let sample = first(&state, SlpFamily::Ad);
        assert_eq!(sample.rf_a_dbm, Some(-60), "polled level wins");
        assert_eq!(sample.rf_b_dbm, Some(-25), "diversity B is SAMPLE-only");
        assert_eq!(sample.quality, Some(4), "AD reports quality natively");
        assert!(sample.carrier);
    }

    #[test]
    fn sample_still_works_when_nothing_is_polled() {
        // A ULX rig where another tool enabled metering but the device never
        // answered our GETs: SAMPLE alone must still produce RF.
        let state = fold("< SAMPLE 1 ALL AB 083 025 >", SlpFamily::UlxQlx);
        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert_eq!(sample.quality, Some(4));
        assert!(sample.carrier);
    }

    #[test]
    fn reconnect_clears_rf_but_keeps_names_and_battery() {
        let mut state = fold(
            "< REP 1 CHAN_NAME { VOCAL 1 } >< REP 1 BATT_CHARGE 80 >< REP 1 RX_RF_LVL 083 >< REP 1 RF_ANTENNA AB >< SAMPLE 1 ALL AB 083 025 >",
            SlpFamily::UlxQlx,
        );
        clear_rf_readings(&mut state);

        let channel = &state.channels[&1];
        assert_eq!(channel.rf_level_raw, None);
        assert_eq!(channel.rf_antenna, None);
        assert!(channel.sample.is_none());

        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, None);
        assert!(!sample.carrier);
        assert_eq!(sample.battery, Some(80));
        assert_eq!(channel.name.as_deref(), Some("VOCAL 1"));
    }

    #[test]
    fn malformed_rf_replies_keep_the_last_good_reading() {
        let state = fold(
            "< REP 1 RX_RF_LVL 083 >< REP 1 RF_ANTENNA AB >\
             < REP 1 RX_RF_LVL 999 >< REP 1 RX_RF_LVL >< REP 1 RX_RF_LVL notanumber >\
             < REP 1 RF_ANTENNA >< REP 1 RF_ANTENNA 12 >< REP 1 RF_ANTENNA TOOLONGHERE >",
            SlpFamily::UlxQlx,
        );
        let sample = first(&state, SlpFamily::UlxQlx);
        assert_eq!(sample.rf_a_dbm, Some(-45));
        assert!(sample.carrier);
    }

    /// A real `< GET 0 ALL >` reply captured off a ULXD4Q with every
    /// transmitter powered off and `METER_RATE 00000` (i.e. no `SAMPLE`
    /// lines anywhere in it) — exactly the rig the polled path exists for.
    #[test]
    fn hardware_capture_yields_noise_floor_rf_and_no_carrier() {
        const ULXD4Q: &str = include_str!("../fixtures/confirm/y005_ulxd4q.txt");
        assert!(
            !ULXD4Q.contains("SAMPLE"),
            "fixture must exercise the polled path, not the SAMPLE path"
        );

        let state = fold(ULXD4Q, SlpFamily::UlxQlx);
        let samples = to_samples(
            &SourceId::new("shure-slp:10.249.2.39:2202"),
            4,
            SlpFamily::UlxQlx,
            &state,
        );
        assert_eq!(samples.len(), 4);
        // RX_RF_LVL 034/032/032/026 -> the noise floor, well under -90 dBm.
        assert_eq!(samples[0].rf_a_dbm, Some(-94));
        assert_eq!(samples[3].rf_a_dbm, Some(-102));
        for sample in &samples {
            assert_eq!(sample.quality, Some(0));
            assert!(
                !sample.carrier,
                "RF_ANTENNA XX: a non-zero level is the noise floor, not a carrier"
            );
        }
    }

    // ---- read-only guarantee ----

    /// The regression guard this module's "Never writes" note exists for:
    /// mictrace is pointed at racks the operator doesn't own, so every byte
    /// it sends must be a query. Mirrors
    /// `discovery::confirm::the_probe_never_writes_to_the_device`.
    #[test]
    fn the_source_never_writes_to_the_device() {
        for message in bytes_ever_sent() {
            assert!(
                !message.contains("SET"),
                "{message} is a write — this source must never send SET"
            );
            assert!(
                message.starts_with("< GET ") && message.ends_with(" >"),
                "{message} is not a framed GET query"
            );
        }
        assert_eq!(
            bytes_ever_sent(),
            [
                "< GET 0 ALL >",
                "< GET 0 RX_RF_LVL >",
                "< GET 0 RF_ANTENNA >",
            ]
        );
    }

    /// METER_RATE specifically, in either direction: setting a rate enables
    /// push metering on gear we don't own, and setting `00000` would disable
    /// metering another control system may be relying on.
    #[test]
    fn the_source_never_touches_meter_rate() {
        for message in bytes_ever_sent() {
            assert!(
                !message.contains("METER_RATE"),
                "{message} touches METER_RATE"
            );
        }
    }

    #[test]
    fn rf_poll_interval_defaults_to_one_hz_and_has_a_floor() {
        let config = SlpConfig::new("10.0.0.5", SlpFamily::UlxQlx, 4);
        assert_eq!(config.rf_poll_interval_ms, DEFAULT_RF_POLL_INTERVAL_MS);
        assert_eq!(config.rf_poll_interval_ms, 1000);
        // The clamp the connection thread applies to a config of 0.
        assert_eq!(
            config
                .with_rf_poll_interval_ms(0)
                .rf_poll_interval_ms
                .max(MIN_RF_POLL_INTERVAL_MS),
            MIN_RF_POLL_INTERVAL_MS
        );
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
            "REP 1 RX_RF_LVL",
            "REP 1 RX_RF_LVL notanumber",
            "REP 1 RX_RF_LVL 999",
            "REP 1 RX_RF_LVL -1",
            "REP 1 RF_ANTENNA",
            "REP 0 RX_RF_LVL 083",
            "REP 0 RF_ANTENNA XX",
            "REP ERR",
        ];
        for input in inputs {
            for family in [SlpFamily::UlxQlx, SlpFamily::Ad, SlpFamily::Slx] {
                let mut state = ReceiverState::default();
                if let Some(update) = parse_message(input, family) {
                    apply_update(&mut state, update);
                }
                let _ = to_samples(&SourceId::new("shure-slp:x:2202"), 4, family, &state);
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
