//! OSC bridge (spec/03-network-protocol.md §3.8, TODO M5.15): a UDP OSC 1.0
//! "convenience tier" for third-party show-control tools — a cue engine, a
//! QLab/SCS bridge, a Stream Deck panel — to focus a channel and drop
//! cue/note annotations into the Notebook without QUIC pairing, and for
//! mictrace to tap fired alerts back out to them. Disabled by default,
//! server-mode only (`mictrace-server`, i.e. the desktop app running as the
//! server — a client-mode desktop never opens a socket here, same split as
//! telemetry, spec/04 §4.5).
//!
//! Deliberately unauthenticated and a strictly smaller surface than any
//! paired QUIC client (spec/03 §3.6): it can focus and annotate, never
//! control. Every inbound message is packet-shape-validated here (address
//! recognized, argument types present) and rate-limited per peer; *domain*
//! validation (a focus channel actually in range) is `mictrace-desktop`'s
//! job once it drains [`OscBridge::inbox`], since only it knows the current
//! channel count — this module has no state to check that against.
//!
//! Binds a single UDP socket (not one per QUIC `listen_addrs` entry): unlike
//! `quinn::Endpoint`, a UDP socket bound to `Ipv4Addr::UNSPECIFIED` already
//! receives on every interface, so there's no correctness reason to mirror
//! QUIC's one-endpoint-per-selected-interface shape — doing so would mean
//! sharing the per-peer rate-limit state (`PeerGuard`) across N independently
//! polled sockets for no benefit. When the operator has picked specific
//! "Listen on" interfaces (spec/05 §5.9) rather than "All interfaces," this
//! binds to the *first* of them — full multi-interface parity with QUIC is a
//! v1 scope cut for a single unauthenticated convenience port.
//!
//! Runs on the caller's tokio runtime (`NetworkServer`'s own [T3], spec/01
//! §threads) — bound and spawned from inside [`crate::net::NetworkServer::spawn`]
//! itself, not a separate `spawn_osc_bridge` call like
//! [`crate::net::NetworkServer::spawn_telemetry_poller`]/
//! [`crate::net::NetworkServer::attach_session`]: those are split out because
//! they are session-scoped and need data handles `spawn` doesn't have; this
//! needs its bind *result* (the actual bound port, or
//! "disabled") before `spawn`'s mDNS TXT record (spec/03 §3.8's conditional
//! `osc` key) is built a few lines later in the same function.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mictrace_core::alerts::AlertKind;
use mictrace_proto::ChannelId;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// spec/03 §3.8: "the server listens on port 48621 by default — one above
/// the QUIC port" ([`crate::net::DEFAULT_PORT`] is 48620).
pub const DEFAULT_PORT: u16 = 48621;

/// Sustained per-peer traffic cap across every address (spec/03 §3.8: "20
/// msg/s is dropped + logged once").
const MSG_RATE_CAP: usize = 20;
const MSG_RATE_WINDOW: Duration = Duration::from_secs(1);

/// Per-peer cap on `/mictrace/cue`/`/mictrace/note` specifically (spec/03
/// §3.8: "the annotation addresses are additionally capped at 10 entries/min
/// per peer — a flooded notebook is worse than a flashed UI").
const ANNOTATION_RATE_CAP: usize = 10;
const ANNOTATION_RATE_WINDOW: Duration = Duration::from_secs(60);

/// How often a dead outbound alert target's send failure is re-logged
/// (spec/03 §3.8: "a dead target logs periodically, never blocks anything").
const DEAD_TARGET_RELOG_INTERVAL: Duration = Duration::from_secs(60);

/// Generous relative to how many OSC packets could plausibly queue up
/// between two UI frames — same sizing rationale as [`crate::net::inbox::
/// CommandInbox`]'s own `CAPACITY`.
const INBOX_CAPACITY: usize = 256;

/// Server-side bridge configuration (Settings→Network's OSC bridge
/// sub-section, spec/05 §5.9's line 183-185) — `None` on
/// [`crate::net::NetworkConfig::osc`] means the bridge is disabled entirely,
/// matching "disabled by default."
#[derive(Debug, Clone)]
pub struct OscConfig {
    /// UDP port to bind. `0` asks the OS to pick an ephemeral free port —
    /// this crate's own loopback-test convention (mirrors
    /// [`crate::net::NetworkConfig::port`]'s doc comment).
    pub port: u16,
    /// Source-IP allowlist (spec/03 §3.8) — empty accepts a peer on any
    /// bound interface.
    pub allowlist: Vec<IpAddr>,
    /// Outbound `/mictrace/alert/<kind>` targets (spec/03 §3.8), default
    /// empty (nothing sent until the operator adds one in Settings).
    pub alert_targets: Vec<SocketAddr>,
}

impl Default for OscConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            allowlist: Vec::new(),
            alert_targets: Vec::new(),
        }
    }
}

/// One decoded, packet-shape-valid inbound OSC message, queued for
/// `mictrace-desktop`'s UI thread to drain and dispatch (same "network
/// runtime never mutates application state directly" shape as
/// [`crate::net::inbox::CommandInbox`]) — domain validation (an in-range
/// channel, e.g.) happens there, not here.
#[derive(Debug, Clone, PartialEq)]
pub enum OscEvent {
    /// `/mictrace/focus`: `channel_raw` is the wire's 1-based channel number,
    /// unvalidated (spec/03 §3.8: "zero or out-of-range `ch` → drop + log" —
    /// that check needs the live channel count, which only the desktop app
    /// has).
    Focus {
        peer: SocketAddr,
        channel_raw: i32,
        source: Option<String>,
    },
    /// `/mictrace/cue`.
    Cue {
        peer: SocketAddr,
        name: String,
        source: Option<String>,
    },
    /// `/mictrace/note`.
    Note {
        peer: SocketAddr,
        text: String,
        source: Option<String>,
    },
}

/// Shared handle: every clone refers to the same underlying queue, matching
/// [`crate::net::inbox::CommandInbox`]'s established shape.
#[derive(Clone, Default)]
pub struct OscInbox {
    inner: Arc<Mutex<VecDeque<OscEvent>>>,
}

impl OscInbox {
    fn push(&self, event: OscEvent) {
        let mut queue = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() >= INBOX_CAPACITY {
            tracing::warn!(?event, "OSC inbox full; dropping event");
            return;
        }
        queue.push_back(event);
    }

    /// Drains every currently-queued event, oldest first. Called once per UI
    /// frame from `MictraceApp` (never blocking — a plain mutex only ever
    /// held briefly by `push`/`drain`).
    pub fn drain(&self) -> Vec<OscEvent> {
        let mut queue = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        queue.drain(..).collect()
    }
}

/// An outbound alert, ready to become `/mictrace/alert/<kind>` (spec/03
/// §3.8) — built from an `AlertEvent` on its Active transition
/// (`mictrace-desktop`'s alert thread, never the RT tick thread).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutboundAlert {
    pub kind: AlertKind,
    /// 0-based, this codebase's internal convention — converted to 1-based
    /// on the wire (spec/03 §3.8: "Channel numbers on this wire are
    /// mictrace's own 1-based channels").
    pub channel: ChannelId,
    /// Seconds since engine start (spec/03: "sample clock ÷ sample rate;
    /// OSC has no `u64`").
    pub at_secs: f32,
    pub id: u64,
}

fn osc_kind_str(kind: AlertKind) -> &'static str {
    match kind {
        AlertKind::Peak => "peak",
        AlertKind::Fd => "fd",
        AlertKind::Silence => "silence",
        AlertKind::Battery => "battery",
        AlertKind::LowRf => "low_rf",
        AlertKind::Interference => "interference",
    }
}

/// What `mictrace-desktop`'s Diagnostics window shows for this session's OSC
/// bridge — same three-state shape as `mdns::MdnsStatus`.
#[derive(Debug, Clone, PartialEq)]
pub enum OscBridgeStatus {
    /// `NetworkConfig::osc` was `None` — never attempted.
    Disabled,
    Bound {
        port: u16,
    },
    Failed(String),
}

/// A running OSC bridge — bind failure is the caller's (`NetworkServer::
/// spawn`'s) concern to log and treat as nonfatal, matching the mDNS
/// precedent; this type only exists once a bind has actually succeeded.
pub struct OscBridge {
    port: u16,
    inbox: OscInbox,
    alert_tx: mpsc::UnboundedSender<OutboundAlert>,
}

impl OscBridge {
    /// Binds `bind_ip:config.port` and spawns the receive + outbound-alert
    /// tasks on `runtime`. Must run inside `runtime.enter()` — wrapping a
    /// `std::net::UdpSocket` into a `tokio::net::UdpSocket` reaches for the
    /// current runtime's reactor internally, same requirement
    /// `quinn::Endpoint::server` has (see `NetworkServer::spawn`'s own
    /// comment on this).
    pub fn bind(
        runtime: &tokio::runtime::Runtime,
        bind_ip: IpAddr,
        config: OscConfig,
    ) -> std::io::Result<Self> {
        let std_socket = std::net::UdpSocket::bind(SocketAddr::new(bind_ip, config.port))?;
        std_socket.set_nonblocking(true)?;
        let socket = {
            let _guard = runtime.enter();
            UdpSocket::from_std(std_socket)?
        };
        let port = socket.local_addr()?.port();
        let socket = Arc::new(socket);
        let inbox = OscInbox::default();
        let (alert_tx, alert_rx) = mpsc::unbounded_channel();

        runtime.spawn(recv_loop(socket.clone(), config.allowlist, inbox.clone()));
        runtime.spawn(send_loop(socket, config.alert_targets, alert_rx));

        tracing::info!(port, "OSC bridge listening");
        Ok(Self {
            port,
            inbox,
            alert_tx,
        })
    }

    /// The actual bound port — relevant when `config.port` was `0` (an
    /// OS-assigned ephemeral port, this crate's loopback-test convention).
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn inbox(&self) -> OscInbox {
        self.inbox.clone()
    }

    /// Best-effort, never blocks (spec/03 §3.8) — silently dropped if the
    /// outbound task already exited, same `let _ =` convention as
    /// `telemetry_poller::TelemetryPollerHandle::set_sources`.
    pub fn send_alert(&self, alert: OutboundAlert) {
        let _ = self.alert_tx.send(alert);
    }

    /// A cloneable handle onto [`send_alert`](Self::send_alert)'s queue, for
    /// a caller that sends from another thread than the one owning the
    /// bridge (the desktop's alert-evaluation thread). Sends after the
    /// bridge stops are dropped silently, same as `send_alert`'s.
    pub fn alert_sender(&self) -> OscAlertSender {
        OscAlertSender(self.alert_tx.clone())
    }
}

/// See [`OscBridge::alert_sender`].
#[derive(Clone, Debug)]
pub struct OscAlertSender(mpsc::UnboundedSender<OutboundAlert>);

impl OscAlertSender {
    pub fn send_alert(&self, alert: OutboundAlert) {
        let _ = self.0.send(alert);
    }
}

/// Per-peer rate-limit/log-once state (spec/03 §3.8) — task-local to
/// `recv_loop`, never shared across threads, so a plain `HashMap` (no
/// `Arc<Mutex<_>>`) is enough.
#[derive(Default)]
struct PeerGuard {
    msg_times: VecDeque<Instant>,
    annotation_times: VecDeque<Instant>,
    logged_flood: bool,
    logged_annotation_flood: bool,
    logged_malformed: bool,
}

impl PeerGuard {
    /// Sliding-window check against the sustained 20 msg/s cap. Logs once on
    /// first exceeding it, then stays quiet until the peer's rate actually
    /// recovers (so a renewed flood later in the show logs again, rather
    /// than the peer going permanently unheard-from in the log).
    fn allow_message(&mut self, peer: SocketAddr, now: Instant) -> bool {
        while let Some(&t) = self.msg_times.front() {
            if now.duration_since(t) > MSG_RATE_WINDOW {
                self.msg_times.pop_front();
            } else {
                break;
            }
        }
        if self.msg_times.len() >= MSG_RATE_CAP {
            if !self.logged_flood {
                tracing::warn!(%peer, "OSC bridge: peer exceeded {MSG_RATE_CAP} msg/s; dropping");
                self.logged_flood = true;
            }
            return false;
        }
        self.logged_flood = false;
        self.msg_times.push_back(now);
        true
    }

    /// Narrower cap for the annotation addresses only (`/mictrace/cue`,
    /// `/mictrace/note`), same log-once-until-recovered shape as
    /// `allow_message`.
    fn allow_annotation(&mut self, peer: SocketAddr, now: Instant) -> bool {
        while let Some(&t) = self.annotation_times.front() {
            if now.duration_since(t) > ANNOTATION_RATE_WINDOW {
                self.annotation_times.pop_front();
            } else {
                break;
            }
        }
        if self.annotation_times.len() >= ANNOTATION_RATE_CAP {
            if !self.logged_annotation_flood {
                tracing::warn!(%peer, "OSC bridge: peer exceeded {ANNOTATION_RATE_CAP} annotations/min; dropping");
                self.logged_annotation_flood = true;
            }
            return false;
        }
        self.logged_annotation_flood = false;
        self.annotation_times.push_back(now);
        true
    }
}

/// Decodes one already rate-checked message into an [`OscEvent`], or `None`
/// for an unrecognized address (the caller logs that as malformed) or a
/// recognized address whose annotation rate cap just tripped.
fn decode_message(
    peer: SocketAddr,
    msg: &rosc::OscMessage,
    guard: &mut PeerGuard,
    now: Instant,
) -> Option<OscEvent> {
    match msg.addr.as_str() {
        "/mictrace/focus" => {
            let channel_raw = msg.args.first()?.clone().int()?;
            let source = msg.args.get(1).and_then(|a| a.clone().string());
            Some(OscEvent::Focus {
                peer,
                channel_raw,
                source,
            })
        }
        "/mictrace/cue" => {
            if !guard.allow_annotation(peer, now) {
                return None;
            }
            let name = msg.args.first()?.clone().string()?;
            let source = msg.args.get(1).and_then(|a| a.clone().string());
            Some(OscEvent::Cue { peer, name, source })
        }
        "/mictrace/note" => {
            if !guard.allow_annotation(peer, now) {
                return None;
            }
            let text = msg.args.first()?.clone().string()?;
            let source = msg.args.get(1).and_then(|a| a.clone().string());
            Some(OscEvent::Note { peer, text, source })
        }
        _ => None,
    }
}

async fn recv_loop(socket: Arc<UdpSocket>, allowlist: Vec<IpAddr>, inbox: OscInbox) {
    let mut buf = [0u8; 4096];
    let mut peers: HashMap<IpAddr, PeerGuard> = HashMap::new();
    loop {
        let (len, peer) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(error = %err, "OSC bridge: recv error");
                continue;
            }
        };
        if !allowlist.is_empty() && !allowlist.contains(&peer.ip()) {
            continue;
        }
        let now = Instant::now();
        let guard = peers.entry(peer.ip()).or_default();
        if !guard.allow_message(peer, now) {
            continue;
        }
        match rosc::decoder::decode_udp(&buf[..len]) {
            Ok((_, rosc::OscPacket::Message(msg))) => {
                match decode_message(peer, &msg, guard, now) {
                    Some(event) => {
                        guard.logged_malformed = false;
                        inbox.push(event);
                    }
                    None => {
                        // Either an unrecognized address, a recognized address
                        // with the wrong argument shape, or the annotation rate
                        // cap just tripped (already logged inside
                        // `allow_annotation`, so don't double-log here).
                        if !guard.logged_malformed {
                            tracing::warn!(%peer, addr = %msg.addr, "OSC bridge: unrecognized address or bad argument shape; dropping");
                            guard.logged_malformed = true;
                        }
                    }
                }
            }
            _ => {
                if !guard.logged_malformed {
                    tracing::warn!(%peer, "OSC bridge: malformed packet; dropping");
                    guard.logged_malformed = true;
                }
            }
        }
    }
}

async fn send_loop(
    socket: Arc<UdpSocket>,
    targets: Vec<SocketAddr>,
    mut alert_rx: mpsc::UnboundedReceiver<OutboundAlert>,
) {
    let mut last_logged: HashMap<SocketAddr, Instant> = HashMap::new();
    while let Some(alert) = alert_rx.recv().await {
        if targets.is_empty() {
            continue;
        }
        let msg = rosc::OscMessage {
            addr: format!("/mictrace/alert/{}", osc_kind_str(alert.kind)),
            args: vec![
                rosc::OscType::Int(i32::from(alert.channel) + 1),
                rosc::OscType::Float(alert.at_secs),
                rosc::OscType::String(alert.id.to_string()),
            ],
        };
        let packet = match rosc::encoder::encode(&rosc::OscPacket::Message(msg)) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = %err, "OSC bridge: failed to encode outbound alert");
                continue;
            }
        };
        for &target in &targets {
            if let Err(err) = socket.send_to(&packet, target).await {
                let now = Instant::now();
                let should_log = last_logged
                    .get(&target)
                    .is_none_or(|t| now.duration_since(*t) >= DEAD_TARGET_RELOG_INTERVAL);
                if should_log {
                    tracing::warn!(%target, error = %err, "OSC bridge: outbound alert send failed");
                    last_logged.insert(target, now);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)
    }

    #[test]
    fn inbox_drains_in_order_and_empties() {
        let inbox = OscInbox::default();
        inbox.push(OscEvent::Focus {
            peer: addr(1),
            channel_raw: 3,
            source: None,
        });
        inbox.push(OscEvent::Cue {
            peer: addr(1),
            name: "12".into(),
            source: Some("console".into()),
        });
        let drained = inbox.drain();
        assert_eq!(drained.len(), 2);
        assert!(matches!(drained[0], OscEvent::Focus { channel_raw: 3, .. }));
        assert!(inbox.drain().is_empty());
    }

    #[test]
    fn inbox_drops_past_capacity_instead_of_growing_unbounded() {
        let inbox = OscInbox::default();
        for i in 0..INBOX_CAPACITY {
            inbox.push(OscEvent::Focus {
                peer: addr(1),
                channel_raw: i as i32,
                source: None,
            });
        }
        inbox.push(OscEvent::Note {
            peer: addr(1),
            text: "dropped".into(),
            source: None,
        });
        assert_eq!(inbox.drain().len(), INBOX_CAPACITY);
    }

    #[test]
    fn peer_guard_allows_up_to_the_message_cap_then_drops() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        for _ in 0..MSG_RATE_CAP {
            assert!(guard.allow_message(addr(1), now));
        }
        assert!(!guard.allow_message(addr(1), now));
    }

    #[test]
    fn peer_guard_message_cap_recovers_once_the_window_elapses() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        for _ in 0..MSG_RATE_CAP {
            assert!(guard.allow_message(addr(1), now));
        }
        assert!(!guard.allow_message(addr(1), now));
        let later = now + MSG_RATE_WINDOW + Duration::from_millis(1);
        assert!(guard.allow_message(addr(1), later));
    }

    #[test]
    fn peer_guard_allows_up_to_the_annotation_cap_then_drops() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        for _ in 0..ANNOTATION_RATE_CAP {
            assert!(guard.allow_annotation(addr(1), now));
        }
        assert!(!guard.allow_annotation(addr(1), now));
    }

    #[test]
    fn decode_message_extracts_focus_with_optional_source() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let msg = rosc::OscMessage {
            addr: "/mictrace/focus".into(),
            args: vec![
                rosc::OscType::Int(4),
                rosc::OscType::String("console".into()),
            ],
        };
        let event = decode_message(addr(1), &msg, &mut guard, now).expect("decodes");
        assert_eq!(
            event,
            OscEvent::Focus {
                peer: addr(1),
                channel_raw: 4,
                source: Some("console".into()),
            }
        );
    }

    #[test]
    fn decode_message_extracts_focus_with_no_source() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let msg = rosc::OscMessage {
            addr: "/mictrace/focus".into(),
            args: vec![rosc::OscType::Int(4)],
        };
        let event = decode_message(addr(1), &msg, &mut guard, now).expect("decodes");
        assert_eq!(
            event,
            OscEvent::Focus {
                peer: addr(1),
                channel_raw: 4,
                source: None,
            }
        );
    }

    #[test]
    fn decode_message_extracts_cue_and_note() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let cue = rosc::OscMessage {
            addr: "/mictrace/cue".into(),
            args: vec![rosc::OscType::String("12".into())],
        };
        assert_eq!(
            decode_message(addr(1), &cue, &mut guard, now),
            Some(OscEvent::Cue {
                peer: addr(1),
                name: "12".into(),
                source: None,
            })
        );

        let note = rosc::OscMessage {
            addr: "/mictrace/note".into(),
            args: vec![
                rosc::OscType::String("buzzing".into()),
                rosc::OscType::String("A1".into()),
            ],
        };
        assert_eq!(
            decode_message(addr(1), &note, &mut guard, now),
            Some(OscEvent::Note {
                peer: addr(1),
                text: "buzzing".into(),
                source: Some("A1".into()),
            })
        );
    }

    #[test]
    fn decode_message_rejects_unrecognized_addresses() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let msg = rosc::OscMessage {
            addr: "/mictrace/unknown".into(),
            args: vec![],
        };
        assert_eq!(decode_message(addr(1), &msg, &mut guard, now), None);
    }

    #[test]
    fn decode_message_rejects_missing_required_args() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let msg = rosc::OscMessage {
            addr: "/mictrace/focus".into(),
            args: vec![],
        };
        assert_eq!(decode_message(addr(1), &msg, &mut guard, now), None);
    }

    #[test]
    fn decode_message_annotation_cap_blocks_further_cues() {
        let mut guard = PeerGuard::default();
        let now = Instant::now();
        let cue = rosc::OscMessage {
            addr: "/mictrace/cue".into(),
            args: vec![rosc::OscType::String("x".into())],
        };
        for _ in 0..ANNOTATION_RATE_CAP {
            assert!(decode_message(addr(1), &cue, &mut guard, now).is_some());
        }
        assert_eq!(decode_message(addr(1), &cue, &mut guard, now), None);
    }

    /// Full bind → send-a-real-`rosc`-encoded-packet → inbox round trip on a
    /// loopback socket (`port: 0`, this crate's own test convention).
    #[test]
    fn bind_receives_a_real_osc_packet_end_to_end() {
        let runtime = tokio::runtime::Runtime::new().expect("build test runtime");
        let bridge = OscBridge::bind(
            &runtime,
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            OscConfig {
                port: 0,
                ..OscConfig::default()
            },
        )
        .expect("bind loopback OSC socket");
        let port = bridge.port();
        let inbox = bridge.inbox();

        runtime.block_on(async {
            let sender = UdpSocket::bind("127.0.0.1:0").await.expect("bind sender");
            let packet = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
                addr: "/mictrace/focus".into(),
                args: vec![
                    rosc::OscType::Int(7),
                    rosc::OscType::String("console".into()),
                ],
            }))
            .expect("encode");
            sender
                .send_to(&packet, ("127.0.0.1", port))
                .await
                .expect("send");

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let drained = inbox.drain();
                if !drained.is_empty() {
                    assert_eq!(
                        drained[0],
                        OscEvent::Focus {
                            peer: sender.local_addr().expect("sender local addr"),
                            channel_raw: 7,
                            source: Some("console".into()),
                        }
                    );
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!("timed out waiting for the OSC event to arrive");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }
}
