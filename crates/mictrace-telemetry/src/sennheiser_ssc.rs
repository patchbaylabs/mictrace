//! Sennheiser SSC receiver telemetry (`ReceiverSource`).
//!
//! Protocol provenance: see this crate's `PROVENANCE.md`. Implemented from
//! two official, publicly downloadable Sennheiser developer guides for the
//! Sound Control Protocol (SSC) — no NDA material, no circumvention of any
//! technical protection measure. See `PROVENANCE.md` for exact document
//! titles/versions/URLs and the fields flagged pending hardware validation.
//!
//! ## Two protocol families, one wire format
//!
//! SSC's transport and JSON message syntax are identical across Sennheiser's
//! digital-wireless line (JSON-over-UDP :45, OSC-style hierarchical
//! addressing, `null`-argument getters), but the *address tree* that EW-DX
//! and Digital 6000 actually expose for receiver telemetry differs enough
//! that a single parser can't cover both:
//!
//! - **EW-DX** (`SscFamily::EwDx`, e.g. EW-DX EM 2): numeric RF metering
//!   under `/m/rx<n>/{rssi,rsqi,divi}`, a numeric transmitter battery
//!   percentage at `/mates/tx<n>/battery/gauge`, and warning arrays at
//!   `/rx<n>/warnings` and `/mates/tx<n>/warnings`.
//! - **Digital 6000** (`SscFamily::Digital6000`, e.g. EM 6000): no numeric
//!   RF metering is exposed in the public dev guide at all — only
//!   `/rx<n>/active_warnings`, `/rx<n>/active_status` (sync state), and a
//!   coarse 4-value transmitter battery bucket at `/rx<n>/skx/battery`
//!   (`"100%"`/`"70%"`/`"30%"`/`"low"`, plus a runtime estimate we don't
//!   use). `quality`/`rf_a_dbm`/`rf_b_dbm` are therefore always `None` for
//!   this family — there is nothing numeric to report.
//!
//! This mirrors `shure_slp`'s `SlpFamily` split: the underlying wire
//! encoding is shared, but the field layout is family-specific, so `poll()`
//! needs to know which one it's talking to. v1 does no auto-detection —
//! `SscConfig::family` is required, explicit config, matching `SlpFamily`'s
//! rationale.
//!
//! ## Layout
//! - [`json`] — a minimal, defensive, hand-rolled JSON *parser* (object,
//!   array, string, number, bool, null); no serializer, since every request
//!   this source ever sends is one of a handful of fixed shapes formatted
//!   directly as strings. Never panics on malformed input; bounds a
//!   recursion depth so pathological nesting can't blow the stack. Kept
//!   in-module rather than pulling in `serde_json`, per this crate's
//!   dependency-light mandate (`AGENTS.md`).
//! - Pure protocol logic (I/O-free, unit-tested): [`build_query`] formats
//!   the combined read-only query datagram for a channel count/family;
//!   [`parse_reply`] turns one received datagram into a `Vec<SscUpdate>`;
//!   [`apply_update`] folds updates into [`ReceiverState`]; [`to_samples`]
//!   converts that state into the [`TelemetrySample`]s `poll()` returns.
//! - [`SennheiserSscSource`] is a thin shell: a background thread owns a
//!   connected `UdpSocket`, sends the query datagram every
//!   `poll_interval_ms`, and folds parsed replies into a shared
//!   `Arc<Mutex<ReceiverState>>`. UDP is connectionless, so there's no
//!   connect/reconnect state machine to run — "connected" is a dead-man
//!   flag: true iff a reply was received within the last 5 s. `poll()` only
//!   locks, snapshots, and converts — it never touches the socket — and
//!   returns an empty `Vec` while disconnected.
//!
//! Channel numbering matches the wire protocol (1-based, `rx1`/`rx2`/…), so
//! `ReceiverRef::rx_channel` here is `1..=channels`, same convention as
//! `shure_slp`.

use std::collections::BTreeMap;
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::{ReceiverRef, ReceiverSource, SourceId, SourceInfo, SourceProtocol, TelemetrySample};

// ---------------------------------------------------------------------------
// Minimal JSON parser
// ---------------------------------------------------------------------------

/// A tiny, allocation-sane, defensive JSON *parser* — no serializer. Built
/// in-module to keep this crate dependency-light (`AGENTS.md`); SSC only
/// requires reading a handful of known leaf paths out of small UDP
/// datagrams, so a hand-rolled recursive-descent parser is cheap and keeps
/// `serde_json` out of the dependency graph.
///
/// Every entry point returns `Option`/empty rather than panicking: malformed
/// JSON, truncated datagrams, wrong-typed leaves, and deeply nested garbage
/// (bounded recursion depth) are all just "no value here", never a crash —
/// required for anything parsing untrusted network input on the T3 polling
/// path.
mod json {
    const MAX_DEPTH: u32 = 64;

    #[derive(Clone, Debug, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Number(f64),
        String(String),
        Array(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        /// Look up `key` if this value is an object; `None` otherwise
        /// (including "key not present").
        pub fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }

        pub fn as_object(&self) -> Option<&[(String, Value)]> {
            match self {
                Value::Object(entries) => Some(entries),
                _ => None,
            }
        }

        pub fn as_str(&self) -> Option<&str> {
            match self {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub fn as_f64(&self) -> Option<f64> {
            match self {
                Value::Number(n) => Some(*n),
                _ => None,
            }
        }

        pub fn as_array(&self) -> Option<&[Value]> {
            match self {
                Value::Array(items) => Some(items),
                _ => None,
            }
        }

        /// Every string element of this value if it's an array; non-string
        /// elements are silently skipped, and `None`/non-array values yield
        /// an empty `Vec` rather than an error.
        pub fn as_string_array(&self) -> Vec<String> {
            self.as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    /// Parse `input` into a single [`Value`]. Trailing whitespace after the
    /// value is tolerated; anything else malformed, truncated, or over the
    /// recursion depth bound returns `None`. Never panics.
    pub fn parse(input: &str) -> Option<Value> {
        let bytes = input.as_bytes();
        let mut pos = 0usize;
        skip_ws(bytes, &mut pos);
        let value = parse_value(bytes, &mut pos, 0)?;
        Some(value)
    }

    fn skip_ws(bytes: &[u8], pos: &mut usize) {
        while matches!(bytes.get(*pos), Some(b) if b.is_ascii_whitespace()) {
            *pos += 1;
        }
    }

    fn parse_value(bytes: &[u8], pos: &mut usize, depth: u32) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        skip_ws(bytes, pos);
        match *bytes.get(*pos)? {
            b'{' => parse_object(bytes, pos, depth + 1),
            b'[' => parse_array(bytes, pos, depth + 1),
            b'"' => parse_string(bytes, pos).map(Value::String),
            b't' => parse_literal(bytes, pos, b"true", Value::Bool(true)),
            b'f' => parse_literal(bytes, pos, b"false", Value::Bool(false)),
            b'n' => parse_literal(bytes, pos, b"null", Value::Null),
            b'-' | b'0'..=b'9' => parse_number(bytes, pos),
            _ => None,
        }
    }

    fn parse_literal(bytes: &[u8], pos: &mut usize, literal: &[u8], value: Value) -> Option<Value> {
        let end = pos.checked_add(literal.len())?;
        if bytes.get(*pos..end)? == literal {
            *pos = end;
            Some(value)
        } else {
            None
        }
    }

    fn parse_number(bytes: &[u8], pos: &mut usize) -> Option<Value> {
        let start = *pos;
        if bytes.get(*pos) == Some(&b'-') {
            *pos += 1;
        }
        if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos = start;
            return None;
        }
        while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
            *pos += 1;
        }
        if bytes.get(*pos) == Some(&b'.') {
            *pos += 1;
            if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos = start;
                return None;
            }
            while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos += 1;
            }
        }
        if matches!(bytes.get(*pos), Some(b'e') | Some(b'E')) {
            *pos += 1;
            if matches!(bytes.get(*pos), Some(b'+') | Some(b'-')) {
                *pos += 1;
            }
            if !matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos = start;
                return None;
            }
            while matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                *pos += 1;
            }
        }
        let text = std::str::from_utf8(bytes.get(start..*pos)?).ok()?;
        text.parse::<f64>().ok().map(Value::Number)
    }

    fn parse_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
        if bytes.get(*pos)? != &b'"' {
            return None;
        }
        *pos += 1;
        let mut out = String::new();
        loop {
            let b = *bytes.get(*pos)?;
            match b {
                b'"' => {
                    *pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    *pos += 1;
                    let esc = *bytes.get(*pos)?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            let hex = bytes.get(pos.checked_add(1)?..pos.checked_add(5)?)?;
                            let hex_str = std::str::from_utf8(hex).ok()?;
                            let code = u32::from_str_radix(hex_str, 16).ok()?;
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                            *pos += 4;
                        }
                        _ => return None,
                    }
                    *pos += 1;
                }
                // Unescaped control characters are not valid JSON string
                // content.
                0x00..=0x1F => return None,
                _ => {
                    // Multi-byte UTF-8: decode one char from the remaining
                    // (guaranteed-valid, since it came from a Rust &str)
                    // bytes and advance by its width.
                    let rest = std::str::from_utf8(bytes.get(*pos..)?).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    *pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_object(bytes: &[u8], pos: &mut usize, depth: u32) -> Option<Value> {
        *pos += 1; // consume '{'
        let mut entries = Vec::new();
        skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b'}') {
            *pos += 1;
            return Some(Value::Object(entries));
        }
        loop {
            skip_ws(bytes, pos);
            let key = parse_string(bytes, pos)?;
            skip_ws(bytes, pos);
            if bytes.get(*pos)? != &b':' {
                return None;
            }
            *pos += 1;
            let value = parse_value(bytes, pos, depth)?;
            entries.push((key, value));
            skip_ws(bytes, pos);
            match bytes.get(*pos)? {
                b',' => *pos += 1,
                b'}' => {
                    *pos += 1;
                    return Some(Value::Object(entries));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(bytes: &[u8], pos: &mut usize, depth: u32) -> Option<Value> {
        *pos += 1; // consume '['
        let mut items = Vec::new();
        skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b']') {
            *pos += 1;
            return Some(Value::Array(items));
        }
        loop {
            let value = parse_value(bytes, pos, depth)?;
            items.push(value);
            skip_ws(bytes, pos);
            match bytes.get(*pos)? {
                b',' => *pos += 1,
                b']' => {
                    *pos += 1;
                    return Some(Value::Array(items));
                }
                _ => return None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Which Sennheiser SSC address tree we're talking to — the two families'
/// telemetry fields differ enough that this can't be auto-detected in v1
/// (see the module doc for the exact field differences).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SscFamily {
    /// EW-DX (e.g. EW-DX EM 2): numeric RSSI/RSQI/diversity metering,
    /// numeric transmitter battery percentage.
    EwDx,
    /// Digital 6000 (e.g. EM 6000): no numeric RF metering in the public
    /// dev guide — carrier/warnings/sync-status plus a 4-tier transmitter
    /// battery bucket only.
    Digital6000,
}

impl SscFamily {
    fn label(self) -> &'static str {
        match self {
            SscFamily::EwDx => "EW-DX",
            SscFamily::Digital6000 => "Digital 6000",
        }
    }
}

/// Configuration for a [`SennheiserSscSource`].
#[derive(Clone, Debug, PartialEq)]
pub struct SscConfig {
    pub host: String,
    pub port: u16,
    /// Deviation from the literal `SscConfig` shape sketched for this task:
    /// an explicit `family` field, mirroring `shure_slp::SlpFamily`. It
    /// turned out to be unavoidable once the public docs were in hand — see
    /// the module doc's "Two protocol families" section for why EW-DX and
    /// Digital 6000 can't share one field-parsing path.
    pub family: SscFamily,
    /// Number of receiver channels (e.g. 2 for an EW-DX EM 2). Channels are
    /// addressed 1-based on the wire (`rx1`, `rx2`, …), so `poll()` reports
    /// `rx_channel` in `1..=channels`.
    pub channels: u16,
    /// How often, in milliseconds, the background thread re-sends the query
    /// datagram.
    pub poll_interval_ms: u32,
    /// The [`SourceId`] this source stamps on every sample, when the caller
    /// has one to impose. `None` falls back to [`source_id_for`]'s
    /// `sennheiser-ssc:<host>:<port>`. Same rationale as
    /// [`crate::shure_slp::SlpConfig::source_id`] — identity belongs to
    /// whoever configured the source, not to its current address.
    pub source_id: Option<SourceId>,
}

impl SscConfig {
    /// A config with the default port (45) and poll interval (500 ms).
    pub fn new(host: impl Into<String>, family: SscFamily, channels: u16) -> Self {
        Self {
            host: host.into(),
            port: 45,
            family,
            channels,
            poll_interval_ms: 500,
            source_id: None,
        }
    }

    /// Override the UDP port (builder-style).
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Override the poll interval (builder-style).
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: u32) -> Self {
        self.poll_interval_ms = poll_interval_ms;
        self
    }

    /// Stamp samples with a caller-supplied [`SourceId`] (builder-style) —
    /// see [`SscConfig::source_id`] for why the caller's id has to win.
    pub fn with_source_id(mut self, source_id: impl Into<SourceId>) -> Self {
        self.source_id = Some(source_id.into());
        self
    }
}

fn source_id_for(host: &str, port: u16) -> SourceId {
    SourceId::new(format!("sennheiser-ssc:{host}:{port}"))
}

/// The id a source built from `config` stamps on its samples: the caller's
/// if it supplied one, else [`source_id_for`]'s host/port derivation. Split
/// out of [`SennheiserSscSource::new`] for the same "testable without a
/// socket" reason as `shure_slp`'s twin.
fn resolve_source_id(config: &SscConfig) -> SourceId {
    config
        .source_id
        .clone()
        .unwrap_or_else(|| source_id_for(&config.host, config.port))
}

// ---------------------------------------------------------------------------
// Pure protocol layer: request building
// ---------------------------------------------------------------------------

/// Build the combined, read-only query datagram for `channels` channels of
/// `family` — a single JSON object with `null` leaves at every telemetry
/// path this source reads, per SSC's getter convention (§4.2 of the EW-DX
/// dev guide: a `null` argument means "read the current value"). One
/// datagram covers every channel so a full poll is a single send/recv pair.
pub fn build_query(channels: u16, family: SscFamily) -> String {
    match family {
        SscFamily::EwDx => build_query_ewdx(channels),
        SscFamily::Digital6000 => build_query_d6000(channels),
    }
}

fn build_query_ewdx(channels: u16) -> String {
    let mut rx_parts = Vec::new();
    let mut m_parts = Vec::new();
    let mut mates_parts = Vec::new();
    for ch in 1..=channels {
        rx_parts.push(format!("\"rx{ch}\":{{\"warnings\":null,\"name\":null}}"));
        m_parts.push(format!(
            "\"rx{ch}\":{{\"rssi\":null,\"rsqi\":null,\"divi\":null}}"
        ));
        mates_parts.push(format!(
            "\"tx{ch}\":{{\"battery\":{{\"gauge\":null}},\"warnings\":null}}"
        ));
    }
    // Top-level parts, joined without ever leaving a leading/trailing comma
    // (matters for `channels == 0`, which must still produce valid JSON).
    let top_parts = [
        rx_parts.join(","),
        format!("\"m\":{{{}}}", m_parts.join(",")),
        format!("\"mates\":{{{}}}", mates_parts.join(",")),
    ];
    format!(
        "{{{}}}",
        top_parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn build_query_d6000(channels: u16) -> String {
    let mut rx_parts = Vec::new();
    for ch in 1..=channels {
        rx_parts.push(format!(
            "\"rx{ch}\":{{\"name\":null,\"active_warnings\":null,\"active_status\":null,\"skx\":{{\"battery\":null}}}}"
        ));
    }
    format!("{{{}}}", rx_parts.join(","))
}

// ---------------------------------------------------------------------------
// Pure protocol layer: reply parsing
// ---------------------------------------------------------------------------

/// One leaf update parsed out of a reply datagram, ready to fold into
/// [`ReceiverState`]. Field names track the SSC address that produced them.
#[derive(Clone, Debug, PartialEq)]
pub enum SscUpdate {
    /// EW-DX `/rx<n>/warnings` or Digital 6000 `/rx<n>/active_warnings`.
    ChannelWarnings { channel: u16, warnings: Vec<String> },
    /// `/rx<n>/name` (both families).
    ChannelName { channel: u16, name: String },
    /// Digital 6000 `/rx<n>/active_status` (first array element only — the
    /// main state; the substate is not surfaced on [`TelemetrySample`]).
    ChannelStatus { channel: u16, status: String },
    /// EW-DX `/m/rx<n>/rssi`, dBm.
    Rssi { channel: u16, dbm: f32 },
    /// EW-DX `/m/rx<n>/rsqi`, percent.
    Rsqi { channel: u16, percent: u8 },
    /// EW-DX `/m/rx<n>/divi` — 0 none, 1 antenna A, 2 antenna B. Tracked in
    /// state but not surfaced on [`TelemetrySample`] (no antenna-indicator
    /// field in that schema).
    Divi { channel: u16, antenna: u8 },
    /// EW-DX `/mates/tx<n>/battery/gauge`, percent.
    MateBatteryGauge { channel: u16, percent: u8 },
    /// EW-DX `/mates/tx<n>/warnings`.
    MateWarnings { channel: u16, warnings: Vec<String> },
    /// Digital 6000 `/rx<n>/skx/battery` — first array element only (the
    /// bucket string; the runtime-remaining estimate is not used).
    MateBatteryBucket { channel: u16, bucket: String },
}

impl SscUpdate {
    fn channel(&self) -> u16 {
        match self {
            SscUpdate::ChannelWarnings { channel, .. }
            | SscUpdate::ChannelName { channel, .. }
            | SscUpdate::ChannelStatus { channel, .. }
            | SscUpdate::Rssi { channel, .. }
            | SscUpdate::Rsqi { channel, .. }
            | SscUpdate::Divi { channel, .. }
            | SscUpdate::MateBatteryGauge { channel, .. }
            | SscUpdate::MateWarnings { channel, .. }
            | SscUpdate::MateBatteryBucket { channel, .. } => *channel,
        }
    }
}

/// Parse one received UDP datagram (already `&str`-decoded, e.g. via
/// `String::from_utf8_lossy`) into every [`SscUpdate`] it contains.
/// Malformed JSON, truncated datagrams, missing fields, and wrong-typed
/// leaves all just yield fewer (possibly zero) updates — never panics.
pub fn parse_reply(text: &str, family: SscFamily) -> Vec<SscUpdate> {
    let Some(root) = json::parse(text) else {
        tracing::debug!("sennheiser_ssc: unparseable/truncated datagram");
        return Vec::new();
    };
    match family {
        SscFamily::EwDx => parse_reply_ewdx(&root),
        SscFamily::Digital6000 => parse_reply_d6000(&root),
    }
}

fn channel_index(key: &str, prefix: &str) -> Option<u16> {
    key.strip_prefix(prefix)?.parse::<u16>().ok()
}

/// Clamp a JSON number to a `u8`, rejecting NaN/infinite/out-of-range
/// values rather than truncating them into something misleading.
fn as_clamped_u8(value: f64) -> Option<u8> {
    if value.is_finite() && (0.0..=255.0).contains(&value) {
        Some(value.round() as u8)
    } else {
        None
    }
}

fn parse_reply_ewdx(root: &json::Value) -> Vec<SscUpdate> {
    let mut updates = Vec::new();
    let Some(entries) = root.as_object() else {
        return updates;
    };
    for (key, value) in entries {
        if let Some(channel) = channel_index(key, "rx") {
            if let Some(warnings) = value.get("warnings") {
                updates.push(SscUpdate::ChannelWarnings {
                    channel,
                    warnings: warnings.as_string_array(),
                });
            }
            if let Some(name) = value.get("name").and_then(json::Value::as_str) {
                updates.push(SscUpdate::ChannelName {
                    channel,
                    name: name.to_string(),
                });
            }
        } else if key == "m" {
            for (mkey, mvalue) in value.as_object().unwrap_or(&[]) {
                let Some(channel) = channel_index(mkey, "rx") else {
                    continue;
                };
                if let Some(rssi) = mvalue.get("rssi").and_then(json::Value::as_f64) {
                    if rssi.is_finite() {
                        updates.push(SscUpdate::Rssi {
                            channel,
                            dbm: rssi as f32,
                        });
                    }
                }
                if let Some(percent) = mvalue
                    .get("rsqi")
                    .and_then(json::Value::as_f64)
                    .and_then(as_clamped_u8)
                {
                    updates.push(SscUpdate::Rsqi { channel, percent });
                }
                if let Some(antenna) = mvalue
                    .get("divi")
                    .and_then(json::Value::as_f64)
                    .and_then(as_clamped_u8)
                {
                    updates.push(SscUpdate::Divi { channel, antenna });
                }
            }
        } else if key == "mates" {
            for (tkey, tvalue) in value.as_object().unwrap_or(&[]) {
                let Some(channel) = channel_index(tkey, "tx") else {
                    continue;
                };
                if let Some(percent) = tvalue
                    .get("battery")
                    .and_then(|b| b.get("gauge"))
                    .and_then(json::Value::as_f64)
                    .and_then(as_clamped_u8)
                {
                    updates.push(SscUpdate::MateBatteryGauge { channel, percent });
                }
                if let Some(warnings) = tvalue.get("warnings") {
                    updates.push(SscUpdate::MateWarnings {
                        channel,
                        warnings: warnings.as_string_array(),
                    });
                }
            }
        }
    }
    updates
}

fn parse_reply_d6000(root: &json::Value) -> Vec<SscUpdate> {
    let mut updates = Vec::new();
    let Some(entries) = root.as_object() else {
        return updates;
    };
    for (key, value) in entries {
        let Some(channel) = channel_index(key, "rx") else {
            continue;
        };
        if let Some(name) = value.get("name").and_then(json::Value::as_str) {
            updates.push(SscUpdate::ChannelName {
                channel,
                name: name.to_string(),
            });
        }
        if let Some(warnings) = value.get("active_warnings") {
            updates.push(SscUpdate::ChannelWarnings {
                channel,
                warnings: warnings.as_string_array(),
            });
        }
        if let Some(status) = value
            .get("active_status")
            .and_then(json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(json::Value::as_str)
        {
            updates.push(SscUpdate::ChannelStatus {
                channel,
                status: status.to_string(),
            });
        }
        if let Some(bucket) = value
            .get("skx")
            .and_then(|skx| skx.get("battery"))
            .and_then(json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(json::Value::as_str)
        {
            updates.push(SscUpdate::MateBatteryBucket {
                channel,
                bucket: bucket.to_string(),
            });
        }
    }
    updates
}

// ---------------------------------------------------------------------------
// Pure protocol layer: state fold + conversion
// ---------------------------------------------------------------------------

/// Per-channel state accumulated from parsed replies.
#[derive(Clone, Debug, Default)]
pub struct ChannelState {
    /// Set as soon as any update for this channel has been folded in —
    /// distinguishes "we've never heard from this channel" (carrier is
    /// always reported `false`) from "we heard from it and it's fine".
    pub heard: bool,
    pub name: Option<String>,
    /// EW-DX `rx<n>/warnings` or Digital 6000 `rx<n>/active_warnings`.
    pub warnings: Vec<String>,
    /// Digital 6000 `rx<n>/active_status[0]` only; unused for EW-DX.
    pub status: Option<String>,
    /// EW-DX `m/rx<n>/rssi`, dBm; unused for Digital 6000 (not exposed).
    pub rssi_dbm: Option<f32>,
    /// EW-DX `m/rx<n>/rsqi`, percent; unused for Digital 6000.
    pub rsqi_pct: Option<u8>,
    /// EW-DX `m/rx<n>/divi`; unused for Digital 6000.
    pub divi: Option<u8>,
    /// EW-DX `mates/tx<n>/warnings`; unused for Digital 6000.
    pub mate_warnings: Vec<String>,
    /// Resolved transmitter battery percent, regardless of which family's
    /// wire representation produced it (EW-DX's direct `gauge` percent, or
    /// Digital 6000's bucket mapped via [`d6000_battery_percent`]).
    pub battery_pct: Option<u8>,
}

/// Receiver-wide state accumulated from parsed replies, shared between the
/// UDP polling thread and [`SennheiserSscSource::poll`].
#[derive(Clone, Debug, Default)]
pub struct ReceiverState {
    pub channels: BTreeMap<u16, ChannelState>,
}

/// Fold one [`SscUpdate`] into `state`.
pub fn apply_update(state: &mut ReceiverState, update: SscUpdate) {
    let channel = update.channel();
    let cs = state.channels.entry(channel).or_default();
    cs.heard = true;
    match update {
        SscUpdate::ChannelWarnings { warnings, .. } => cs.warnings = warnings,
        SscUpdate::ChannelName { name, .. } => cs.name = Some(name),
        SscUpdate::ChannelStatus { status, .. } => cs.status = Some(status),
        SscUpdate::Rssi { dbm, .. } => cs.rssi_dbm = Some(dbm),
        SscUpdate::Rsqi { percent, .. } => cs.rsqi_pct = Some(percent),
        SscUpdate::Divi { antenna, .. } => cs.divi = Some(antenna),
        SscUpdate::MateBatteryGauge { percent, .. } => cs.battery_pct = Some(percent),
        SscUpdate::MateWarnings { warnings, .. } => cs.mate_warnings = warnings,
        SscUpdate::MateBatteryBucket { bucket, .. } => {
            cs.battery_pct = d6000_battery_percent(&bucket);
        }
    }
}

/// Map Digital 6000's 4-value transmitter battery bucket
/// (`"100%"`/`"70%"`/`"30%"`/`"low"`, per `/rx<n>/skx/battery`) to a percent.
/// The first three are literal wire values; `"low"` has no percent
/// equivalent in the public dev guide, so it's mapped to an assumed 10% —
/// flagged in `PROVENANCE.md` as pending hardware validation. Any other
/// string (including future/undocumented values) maps to `None` rather than
/// guessing.
pub fn d6000_battery_percent(bucket: &str) -> Option<u8> {
    match bucket {
        "100%" => Some(100),
        "70%" => Some(70),
        "30%" => Some(30),
        "low" => Some(10),
        _ => None,
    }
}

/// Derive a 0-5 quality bar from EW-DX's `rsqi` percent (0-100), rounding
/// `pct / 20` to the nearest integer (round-half-up), clamped to 5. Digital
/// 6000 has no equivalent numeric field, so it never calls this — its
/// `quality` is always `None` (see the module doc).
pub fn quality_from_rsqi_percent(pct: u8) -> u8 {
    (((u32::from(pct) + 10) / 20) as u8).min(5)
}

/// Convert accumulated [`ReceiverState`] into one [`TelemetrySample`] per
/// channel in `1..=channel_count`. Channels never heard from report
/// `carrier: false` and every other field `None`, same convention as
/// `shure_slp::to_samples`.
pub fn to_samples(
    source_id: &SourceId,
    channel_count: u16,
    family: SscFamily,
    state: &ReceiverState,
) -> Vec<TelemetrySample> {
    let empty = ChannelState::default();
    (1..=channel_count)
        .map(|channel| {
            let cs = state.channels.get(&channel).unwrap_or(&empty);
            let (battery, rf_a_dbm, rf_b_dbm, quality, carrier) = match family {
                SscFamily::EwDx => {
                    let no_link = cs.warnings.iter().any(|w| w == "NoLink");
                    (
                        cs.battery_pct,
                        cs.rssi_dbm.map(|dbm| dbm.round() as i16),
                        None,
                        cs.rsqi_pct.map(quality_from_rsqi_percent),
                        cs.heard && !no_link,
                    )
                }
                SscFamily::Digital6000 => (
                    cs.battery_pct,
                    None,
                    None,
                    None,
                    cs.heard && cs.status.as_deref() == Some("SyncOK"),
                ),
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
                // Neither EW-DX nor Digital 6000 exposes which diversity
                // antenna is selected in the SSC tree this reads, so this is
                // "not reported" rather than `Antennas::NONE`.
                antennas: None,
                carrier,
                // Neither family's SSC tree, as read here, carries an
                // interference flag.
                interference: None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// I/O shell
// ---------------------------------------------------------------------------

const READ_TIMEOUT: Duration = Duration::from_millis(200);
const DEAD_MAN_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_RETRY_STEP: Duration = Duration::from_millis(100);
const SOCKET_RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// A [`ReceiverSource`] speaking Sennheiser's SSC protocol over UDP :45.
///
/// Owns a background thread that opens a connected `UdpSocket` (retrying on
/// a fixed backoff if the initial connect fails, e.g. DNS not resolvable
/// yet), then loops: send the combined query datagram every
/// `poll_interval_ms`, non-blockingly drain replies, fold parsed updates
/// into shared state. UDP is connectionless, so there's no reconnect state
/// machine — the send loop just keeps going regardless of whether replies
/// are arriving; "connected" is a dead-man flag (a reply within the last
/// 5 s), and its transitions are logged via `tracing`.
/// [`ReceiverSource::poll`] only locks, snapshots, and converts — never
/// touches the socket — and returns an empty `Vec` while disconnected
/// rather than reporting stale values.
pub struct SennheiserSscSource {
    id: SourceId,
    label: String,
    channels: u16,
    family: SscFamily,
    state: Arc<Mutex<ReceiverState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl SennheiserSscSource {
    /// Start polling the receiver described by `config`. Polling happens on
    /// a background thread; `poll()` returns an empty `Vec` until the first
    /// reply arrives.
    pub fn new(config: SscConfig) -> Self {
        let id = resolve_source_id(&config);
        let label = format!(
            "Sennheiser {} @ {}:{}",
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
            let thread_name = format!("sennheiser-ssc:{}:{}", config.host, config.port);
            thread::Builder::new()
                .name(thread_name)
                .spawn(move || run_udp_loop(config, state, connected, shutdown))
        };
        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::error!(%error, "sennheiser_ssc: failed to spawn polling thread");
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
    /// receiver has reported one via `name`. Private-state getter for
    /// M5.4's binding UI, mirroring `ShureSlpSource::channel_name`.
    pub fn channel_name(&self, rx_channel: u16) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.channels.get(&rx_channel).and_then(|c| c.name.clone())
    }
}

impl ReceiverSource for SennheiserSscSource {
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
            protocol: SourceProtocol::SennheiserSsc,
            channels: self.channels,
        }
    }
}

impl Drop for SennheiserSscSource {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_udp_loop(
    config: SscConfig,
    state: Arc<Mutex<ReceiverState>>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    let socket = loop {
        if shutdown.load(Ordering::Relaxed) {
            return;
        }
        match open_socket(&config) {
            Ok(socket) => break socket,
            Err(error) => {
                tracing::warn!(
                    host = %config.host,
                    port = config.port,
                    %error,
                    "sennheiser_ssc: failed to open socket, retrying"
                );
                sleep_in_steps(SOCKET_RETRY_BACKOFF, &shutdown);
            }
        }
    };
    tracing::info!(host = %config.host, port = config.port, "sennheiser_ssc: socket ready, polling");

    let query = build_query(config.channels, config.family);
    let poll_interval = Duration::from_millis(u64::from(config.poll_interval_ms.max(1)));
    let mut last_sent = Instant::now()
        .checked_sub(poll_interval)
        .unwrap_or_else(Instant::now);
    let mut last_reply: Option<Instant> = None;
    let mut buf = [0u8; 4096];

    while !shutdown.load(Ordering::Relaxed) {
        if last_sent.elapsed() >= poll_interval {
            if let Err(error) = socket.send(query.as_bytes()) {
                tracing::debug!(%error, "sennheiser_ssc: send failed");
            }
            last_sent = Instant::now();
        }

        match socket.recv(&mut buf) {
            Ok(n) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let updates = parse_reply(&text, config.family);
                if !updates.is_empty() {
                    let mut guard = state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for update in updates {
                        apply_update(&mut guard, update);
                    }
                }
                last_reply = Some(Instant::now());
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => {
                tracing::debug!(%error, "sennheiser_ssc: recv error");
            }
        }

        let now_connected = last_reply.is_some_and(|t| t.elapsed() < DEAD_MAN_TIMEOUT);
        if connected.swap(now_connected, Ordering::Relaxed) != now_connected {
            if now_connected {
                tracing::info!(host = %config.host, port = config.port, "sennheiser_ssc: receiving replies");
            } else {
                tracing::warn!(host = %config.host, port = config.port, "sennheiser_ssc: no reply in 5s, marking disconnected");
            }
        }
    }
}

fn open_socket(config: &SscConfig) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect((config.host.as_str(), config.port))?;
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(socket)
}

fn sleep_in_steps(total: Duration, shutdown: &AtomicBool) {
    let mut waited = Duration::ZERO;
    while waited < total && !shutdown.load(Ordering::Relaxed) {
        thread::sleep(SOCKET_RETRY_STEP);
        waited += SOCKET_RETRY_STEP;
    }
}

// ---------------------------------------------------------------------------
// Tests — pure protocol logic only (parser / request builder / reply parser
// / fold / convert). The I/O shell (run_udp_loop/open_socket) needs real
// hardware or a mock UDP peer to exercise meaningfully and is covered by the
// ⛔ HUMAN hardware-validation half of M5.3, plus the manual
// `examples/ssc_probe.rs`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Source identity ----

    /// Same precedence rule as `shure_slp`'s twin — the caller's id wins, so
    /// a configured source's bindings resolve against what it was configured
    /// under rather than its current address.
    #[test]
    fn a_configured_source_id_overrides_the_address_derived_one() {
        let config = SscConfig::new("10.0.0.9", SscFamily::EwDx, 2)
            .with_port(45)
            .with_source_id("sennheiser-ssc:AABBCCDD");
        assert_eq!(
            resolve_source_id(&config).as_str(),
            "sennheiser-ssc:AABBCCDD"
        );
    }

    #[test]
    fn without_a_configured_id_the_address_derivation_still_applies() {
        let config = SscConfig::new("10.0.0.9", SscFamily::EwDx, 2).with_port(45);
        assert_eq!(
            resolve_source_id(&config).as_str(),
            "sennheiser-ssc:10.0.0.9:45"
        );
    }

    // ---- JSON parser ----

    #[test]
    fn json_parses_nested_object() {
        let value = json::parse(r#"{"rx1":{"warnings":["A","B"],"name":"X"}}"#).unwrap();
        let rx1 = value.get("rx1").unwrap();
        assert_eq!(
            rx1.get("warnings").unwrap().as_string_array(),
            vec!["A".to_string(), "B".to_string()]
        );
        assert_eq!(rx1.get("name").unwrap().as_str(), Some("X"));
    }

    #[test]
    fn json_parses_numbers_including_negative_and_decimal() {
        assert_eq!(json::parse("-45.5"), Some(json::Value::Number(-45.5)));
        assert_eq!(json::parse("0"), Some(json::Value::Number(0.0)));
        assert_eq!(json::parse("100"), Some(json::Value::Number(100.0)));
        assert_eq!(json::parse("1e2"), Some(json::Value::Number(100.0)));
    }

    #[test]
    fn json_parses_null_true_false() {
        assert_eq!(json::parse("null"), Some(json::Value::Null));
        assert_eq!(json::parse("true"), Some(json::Value::Bool(true)));
        assert_eq!(json::parse("false"), Some(json::Value::Bool(false)));
    }

    #[test]
    fn json_never_panics_on_malformed_input() {
        let inputs = [
            "",
            "   ",
            "{",
            "}",
            "{\"a\":}",
            "{\"a\":1,}",
            "[1,2,",
            "{\"a\":\"unterminated",
            "\"unterminated",
            "nul",
            "tru",
            "-",
            "-.",
            "1.",
            "{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{",
            "\u{0}\u{1}\u{2}",
            "[",
            "{\"a\"}",
            "{\"a\":1 \"b\":2}",
        ];
        for input in inputs {
            let _ = json::parse(input);
        }
    }

    #[test]
    fn json_object_get_on_non_object_is_none() {
        let value = json::Value::Number(1.0);
        assert_eq!(value.get("x"), None);
        assert_eq!(value.as_object(), None);
        assert_eq!(value.as_string_array(), Vec::<String>::new());
    }

    #[test]
    fn json_tolerates_trailing_whitespace() {
        assert_eq!(json::parse("  {\"a\":1}  "), json::parse("{\"a\":1}"));
    }

    // ---- request builder ----

    #[test]
    fn build_query_ewdx_two_channels() {
        let query = build_query(2, SscFamily::EwDx);
        assert_eq!(
            query,
            "{\"rx1\":{\"warnings\":null,\"name\":null},\"rx2\":{\"warnings\":null,\"name\":null},\
             \"m\":{\"rx1\":{\"rssi\":null,\"rsqi\":null,\"divi\":null},\"rx2\":{\"rssi\":null,\"rsqi\":null,\"divi\":null}},\
             \"mates\":{\"tx1\":{\"battery\":{\"gauge\":null},\"warnings\":null},\"tx2\":{\"battery\":{\"gauge\":null},\"warnings\":null}}}"
        );
        // Round-trips through our own parser too.
        assert!(json::parse(&query).is_some());
    }

    #[test]
    fn build_query_d6000_one_channel() {
        let query = build_query(1, SscFamily::Digital6000);
        assert_eq!(
            query,
            "{\"rx1\":{\"name\":null,\"active_warnings\":null,\"active_status\":null,\"skx\":{\"battery\":null}}}"
        );
        assert!(json::parse(&query).is_some());
    }

    #[test]
    fn build_query_zero_channels_is_still_valid_json() {
        assert!(json::parse(&build_query(0, SscFamily::EwDx)).is_some());
        assert!(json::parse(&build_query(0, SscFamily::Digital6000)).is_some());
    }

    // ---- reply parsing: EW-DX, doc examples ----

    #[test]
    fn ewdx_parses_channel_warnings() {
        // From EW-DX SSC dev guide §8.61 example.
        let updates = parse_reply(
            r#"{"rx1":{"warnings":["Aes256Error","RfPeak"]}}"#,
            SscFamily::EwDx,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelWarnings {
                channel: 1,
                warnings: vec!["Aes256Error".to_string(), "RfPeak".to_string()],
            }]
        );
    }

    #[test]
    fn ewdx_parses_rssi_rsqi_divi() {
        // Leaf shape (bare number under {"m":{"rxN":{...}}}) per §8.96-8.98;
        // the dev guide only shows the TX/query form for these particular
        // leaves, so the RX values here are constructed within the
        // documented ranges/types (rssi: double, -107..0 dBm; rsqi: 0..100%;
        // divi: 0/1/2) using the general TX/RX symmetry shown in §4.2.
        let updates = parse_reply(
            r#"{"m":{"rx1":{"rssi":-45.5,"rsqi":80,"divi":1}}}"#,
            SscFamily::EwDx,
        );
        assert_eq!(
            updates,
            vec![
                SscUpdate::Rssi {
                    channel: 1,
                    dbm: -45.5
                },
                SscUpdate::Rsqi {
                    channel: 1,
                    percent: 80
                },
                SscUpdate::Divi {
                    channel: 1,
                    antenna: 1
                },
            ]
        );
    }

    #[test]
    fn ewdx_parses_mate_battery_gauge() {
        // From EW-DX SSC dev guide §8.106 example.
        let updates = parse_reply(
            r#"{"mates":{"tx1":{"battery":{"gauge":65}}}}"#,
            SscFamily::EwDx,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::MateBatteryGauge {
                channel: 1,
                percent: 65
            }]
        );
    }

    #[test]
    fn ewdx_parses_mate_warnings() {
        // From EW-DX SSC dev guide §8.107 example.
        let updates = parse_reply(
            r#"{"mates":{"tx1":{"warnings":["LowBattery","AfPeak"]}}}"#,
            SscFamily::EwDx,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::MateWarnings {
                channel: 1,
                warnings: vec!["LowBattery".to_string(), "AfPeak".to_string()],
            }]
        );
    }

    #[test]
    fn ewdx_parses_channel_name() {
        let updates = parse_reply(r#"{"rx1":{"name":"VOCAL 1"}}"#, SscFamily::EwDx);
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelName {
                channel: 1,
                name: "VOCAL 1".to_string(),
            }]
        );
    }

    #[test]
    fn ewdx_parses_multi_channel_bundle() {
        let updates = parse_reply(
            r#"{"m":{"rx1":{"rssi":-40},"rx2":{"rssi":-60}}}"#,
            SscFamily::EwDx,
        );
        assert_eq!(
            updates,
            vec![
                SscUpdate::Rssi {
                    channel: 1,
                    dbm: -40.0
                },
                SscUpdate::Rssi {
                    channel: 2,
                    dbm: -60.0
                },
            ]
        );
    }

    // ---- reply parsing: Digital 6000, doc examples ----

    #[test]
    fn d6000_parses_active_warnings() {
        // From Digital 6000 SSC dev guide §8.46 example.
        let updates = parse_reply(
            r#"{"rx1":{"active_warnings":["RFPeak","AFPeak"]}}"#,
            SscFamily::Digital6000,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelWarnings {
                channel: 1,
                warnings: vec!["RFPeak".to_string(), "AFPeak".to_string()],
            }]
        );
    }

    #[test]
    fn d6000_parses_active_status_sync_fail() {
        // From Digital 6000 SSC dev guide §8.47 example.
        let updates = parse_reply(
            r#"{"rx1":{"active_status":["SyncFail","SyncResultTimeout"]}}"#,
            SscFamily::Digital6000,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelStatus {
                channel: 1,
                status: "SyncFail".to_string(),
            }]
        );
    }

    #[test]
    fn d6000_parses_active_status_sync_ok() {
        let updates = parse_reply(
            r#"{"rx1":{"active_status":["SyncOK","None"]}}"#,
            SscFamily::Digital6000,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelStatus {
                channel: 1,
                status: "SyncOK".to_string(),
            }]
        );
    }

    #[test]
    fn d6000_parses_skx_battery_bucket() {
        // From Digital 6000 SSC dev guide §8.27 example.
        let updates = parse_reply(
            r#"{"rx1":{"skx":{"battery":["70%","5:12"]}}}"#,
            SscFamily::Digital6000,
        );
        assert_eq!(
            updates,
            vec![SscUpdate::MateBatteryBucket {
                channel: 1,
                bucket: "70%".to_string(),
            }]
        );
    }

    #[test]
    fn d6000_empty_battery_array_means_no_transmitter_present() {
        // From Digital 6000 SSC dev guide §8.27 example ("An empty array
        // indicates that the transmitter is not present").
        let updates = parse_reply(r#"{"rx1":{"skx":{"battery":[]}}}"#, SscFamily::Digital6000);
        assert_eq!(updates, Vec::new());
    }

    #[test]
    fn d6000_parses_name() {
        // From Digital 6000 SSC dev guide §8.44 example.
        let updates = parse_reply(r#"{"rx1":{"name":"D-6000"}}"#, SscFamily::Digital6000);
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelName {
                channel: 1,
                name: "D-6000".to_string(),
            }]
        );
    }

    // ---- unknown/missing/wrong-typed fields never panic ----

    #[test]
    fn unknown_top_level_keys_are_ignored() {
        let updates = parse_reply(r#"{"osc":{"xid":1},"unrelated":true}"#, SscFamily::EwDx);
        assert_eq!(updates, Vec::new());
    }

    #[test]
    fn wrong_typed_leaves_are_skipped_not_panicking() {
        // rssi as a string, rsqi out of range, divi negative, name as a
        // number, warnings as a bare string instead of an array.
        let updates = parse_reply(
            r#"{"rx1":{"name":123,"warnings":"oops"},"m":{"rx1":{"rssi":"bad","rsqi":999,"divi":-1}}}"#,
            SscFamily::EwDx,
        );
        // "warnings" being present but not an array still yields an update
        // with an empty Vec (as_string_array degrades gracefully); "name"
        // being the wrong type yields nothing; rsqi/divi are out of the
        // clamp range and are skipped; rssi being a string yields nothing.
        assert_eq!(
            updates,
            vec![SscUpdate::ChannelWarnings {
                channel: 1,
                warnings: Vec::new(),
            }]
        );
    }

    #[test]
    fn malformed_or_truncated_datagrams_never_panic() {
        let inputs = [
            "",
            "not json at all",
            "{\"rx1\":{\"warnings\":[",
            "{\"m\":{\"rx1\":{\"rssi\":",
            "\u{0}\u{1}\u{2}\u{3}",
            "{\"rx999999999999999999\":{\"name\":\"x\"}}",
            "[1,2,3]",
            "null",
            "42",
        ];
        for input in inputs {
            for family in [SscFamily::EwDx, SscFamily::Digital6000] {
                let _ = parse_reply(input, family);
            }
        }
    }

    // ---- battery mapping ----

    #[test]
    fn d6000_battery_bucket_mapping() {
        assert_eq!(d6000_battery_percent("100%"), Some(100));
        assert_eq!(d6000_battery_percent("70%"), Some(70));
        assert_eq!(d6000_battery_percent("30%"), Some(30));
        assert_eq!(d6000_battery_percent("low"), Some(10));
        assert_eq!(d6000_battery_percent("unknown-future-value"), None);
        assert_eq!(d6000_battery_percent(""), None);
    }

    // ---- quality mapping boundaries ----

    #[test]
    fn quality_from_rsqi_percent_boundaries() {
        assert_eq!(quality_from_rsqi_percent(0), 0);
        assert_eq!(quality_from_rsqi_percent(9), 0);
        assert_eq!(quality_from_rsqi_percent(10), 1);
        assert_eq!(quality_from_rsqi_percent(29), 1);
        assert_eq!(quality_from_rsqi_percent(30), 2);
        assert_eq!(quality_from_rsqi_percent(49), 2);
        assert_eq!(quality_from_rsqi_percent(50), 3);
        assert_eq!(quality_from_rsqi_percent(69), 3);
        assert_eq!(quality_from_rsqi_percent(70), 4);
        assert_eq!(quality_from_rsqi_percent(89), 4);
        assert_eq!(quality_from_rsqi_percent(90), 5);
        assert_eq!(quality_from_rsqi_percent(100), 5);
    }

    // ---- end-to-end pure path ----

    #[test]
    fn ewdx_end_to_end_burst_produces_expected_samples() {
        let mut state = ReceiverState::default();
        let replies = [
            r#"{"rx1":{"warnings":[],"name":"VOCAL 1"}}"#,
            r#"{"rx2":{"warnings":["NoLink"],"name":"VOCAL 2"}}"#,
            r#"{"m":{"rx1":{"rssi":-40,"rsqi":85,"divi":1},"rx2":{"rssi":-95,"rsqi":5,"divi":0}}}"#,
            r#"{"mates":{"tx1":{"battery":{"gauge":72}},"tx2":{"battery":{"gauge":15}}}}"#,
        ];
        for reply in replies {
            for update in parse_reply(reply, SscFamily::EwDx) {
                apply_update(&mut state, update);
            }
        }

        let source_id = SourceId::new("sennheiser-ssc:10.0.0.6:45");
        let samples = to_samples(&source_id, 2, SscFamily::EwDx, &state);
        assert_eq!(samples.len(), 2);

        assert_eq!(samples[0].receiver.rx_channel, 1);
        assert_eq!(samples[0].battery, Some(72));
        assert_eq!(samples[0].rf_a_dbm, Some(-40));
        assert_eq!(samples[0].rf_b_dbm, None);
        assert_eq!(samples[0].quality, Some(4)); // rsqi 85 -> (85+10)/20=4
        assert!(samples[0].carrier);

        assert_eq!(samples[1].receiver.rx_channel, 2);
        assert_eq!(samples[1].battery, Some(15));
        assert_eq!(samples[1].rf_a_dbm, Some(-95));
        assert_eq!(samples[1].quality, Some(0)); // rsqi 5 -> (5+10)/20=0
        assert!(!samples[1].carrier); // NoLink warning suppresses carrier
    }

    #[test]
    fn d6000_end_to_end_burst_produces_expected_samples() {
        let mut state = ReceiverState::default();
        let replies = [
            r#"{"rx1":{"name":"D-6000 A","active_warnings":[],"active_status":["SyncOK","None"]}}"#,
            r#"{"rx1":{"skx":{"battery":["70%","5:12"]}}}"#,
            r#"{"rx2":{"name":"D-6000 B","active_warnings":["LowBattery"],"active_status":["SyncFail","SyncResultTimeout"]}}"#,
            r#"{"rx2":{"skx":{"battery":["low","0:45"]}}}"#,
        ];
        for reply in replies {
            for update in parse_reply(reply, SscFamily::Digital6000) {
                apply_update(&mut state, update);
            }
        }

        let source_id = SourceId::new("sennheiser-ssc:10.0.0.7:45");
        let samples = to_samples(&source_id, 2, SscFamily::Digital6000, &state);
        assert_eq!(samples.len(), 2);

        assert_eq!(samples[0].receiver.rx_channel, 1);
        assert_eq!(samples[0].battery, Some(70));
        assert_eq!(samples[0].rf_a_dbm, None);
        assert_eq!(samples[0].quality, None);
        assert!(samples[0].carrier);

        assert_eq!(samples[1].receiver.rx_channel, 2);
        assert_eq!(samples[1].battery, Some(10));
        assert!(!samples[1].carrier); // SyncFail
    }

    #[test]
    fn channels_never_heard_from_report_carrier_false_and_no_data() {
        let state = ReceiverState::default();
        for family in [SscFamily::EwDx, SscFamily::Digital6000] {
            let samples = to_samples(&SourceId::new("sennheiser-ssc:x:45"), 3, family, &state);
            assert_eq!(samples.len(), 3);
            for sample in &samples {
                assert_eq!(sample.rf_a_dbm, None);
                assert_eq!(sample.rf_b_dbm, None);
                assert_eq!(sample.quality, None);
                assert_eq!(sample.battery, None);
                assert!(!sample.carrier);
            }
        }
    }

    #[test]
    fn partial_burst_only_updates_heard_channels() {
        let mut state = ReceiverState::default();
        for update in parse_reply(r#"{"rx1":{"name":"only ch1"}}"#, SscFamily::EwDx) {
            apply_update(&mut state, update);
        }
        let samples = to_samples(
            &SourceId::new("sennheiser-ssc:x:45"),
            2,
            SscFamily::EwDx,
            &state,
        );
        // Channel 1 was heard from (a name update arrived) and reported no
        // "NoLink" warning (it reported no warnings at all yet), so carrier
        // defaults to true; channel 2 was never heard from at all.
        assert!(samples[0].carrier);
        assert_eq!(samples[0].receiver.rx_channel, 1);
        assert!(!samples[1].carrier);
        assert_eq!(samples[1].receiver.rx_channel, 2);
    }
}
