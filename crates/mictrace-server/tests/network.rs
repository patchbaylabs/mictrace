//! Loopback integration tests for `mictrace_server::net` (TODO.md M4.2/M4.3,
//! spec/03-network-protocol.md). Exercises a real QUIC connection over
//! loopback end to end: bind on an ephemeral port, connect a `quinn`
//! client, handshake, pair, ping, datagram, disconnect.
//!
//! Every test client here presents a real mutual-TLS certificate via
//! [`mictrace_server::net::client::ClientIdentity`] — the server has
//! required one since M4.3 (`identity::ServerIdentity::quinn_server_config`'s
//! doc comment). Server-cert trust uses
//! [`mictrace_server::net::tofu::TofuVerifier::trust_on_first_use`] rather
//! than a pinned fingerprint for most tests (these tests spin up a fresh
//! server identity every case, so there's nothing to have pre-paired a pin
//! against) — [`tofu_pin_mismatch_fails_the_client_side_handshake`] is the
//! one test that deliberately pins, to exercise the mismatch-is-a-hard-error
//! half of the TOFU promise.
//!
//! Tests that don't care about the pairing flow itself pre-seed the test
//! client's fingerprint into a [`PairedClientsStore`] before connecting
//! (`paired_client_identity`), so they see the same immediate-`Welcome`
//! behavior M4.2's tests originally asserted. The pairing-specific tests
//! below exercise the six-digit-code dialog end to end instead.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mictrace_proto::{
    datagram_kind, decode_datagram, encode_frame, AckVerdict, AlertEvent, AlertKind, AlertStatus,
    ChannelPatch, ChannelSnapshot, CheckState, ClientKind, Command, DatagramHeader, DeltaPayload,
    DeniedPermission, Event, FrameDecoder, LikelyCause, StateDelta, StateSnapshot, TimeRange,
    PROTO_VER,
};
use mictrace_server::audio_stream::ClientAudioTaps;
use mictrace_server::net::client::{self, ClientIdentity};
use mictrace_server::net::client_session::{resolve_verifier, ClientSession, ClientSessionState};
use mictrace_server::net::pairing::PairedClientsStore;
use mictrace_server::net::tofu::{TofuStore, TofuVerifier};
use mictrace_server::net::{
    permissions, ClockSource, IdentityError, NetworkConfig, NetworkServer, PlaceholderClock,
    ServerIdentity, SessionInputs,
};

/// Generous relative to a loopback round trip; only ever hit if something
/// is actually broken (a missing reply, a connection that never closes),
/// per this crate's "no sleeps for correctness, timeouts only as a
/// failsafe" testing convention.
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn fresh_identity() -> Result<ServerIdentity, IdentityError> {
    ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate test keypair"))
}

fn fresh_client_identity() -> ClientIdentity {
    ClientIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate test client key"))
        .expect("build test client identity")
}

/// Starts a server bound to an ephemeral port (`port: 0`) so parallel test
/// runs never collide, with a fixed sample rate, a `PlaceholderClock` (most
/// tests here don't care about real clock values — see
/// `start_test_server_with_audio_taps_and_clock` for the ones that do), and
/// `paired` as its paired-clients store (in-memory only — tests pass
/// `PairedClientsStore::load_or_default_at(None)` unless they need to
/// pre-seed or later inspect entries).
fn start_test_server(paired: PairedClientsStore) -> NetworkServer {
    start_test_server_with_audio_taps(paired, ClientAudioTaps::new(240))
}

/// Like `start_test_server`, but lets the caller supply the
/// `ClientAudioTaps` handle instead of a fresh throwaway one (TODO M4.6) —
/// the end-to-end audio-streaming test needs the *same* handle it also
/// hands to a synthetic `engine_thread::spawn`, so the server's per-
/// connection tap and the tick thread's per-tick mix operate on one table,
/// exactly like real production wiring (`mictrace-desktop::app::
/// poll_audio_start`).
fn start_test_server_with_audio_taps(
    paired: PairedClientsStore,
    audio_taps: ClientAudioTaps,
) -> NetworkServer {
    let clock: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    start_test_server_with_audio_taps_and_clock(paired, audio_taps, clock)
}

/// Like `start_test_server_with_audio_taps`, but lets the caller supply the
/// `ClockSource` too (TODO M4.7) — the clock-sync/meters/timeline loopback
/// tests need the *same* `engine_thread::EngineClock` handle a synthetic
/// `engine_thread::spawn` also returned, exactly like real production wiring
/// (`mictrace-desktop::app::poll_audio_start`), rather than the fixed
/// wall-clock `PlaceholderClock` most other tests here don't care about.
fn start_test_server_with_audio_taps_and_clock(
    paired: PairedClientsStore,
    audio_taps: ClientAudioTaps,
    clock: Arc<dyn ClockSource>,
) -> NetworkServer {
    start_test_server_with_audio_taps_clock_and_replay(paired, audio_taps, clock, Vec::new(), 300)
}

/// Like `start_test_server_with_audio_taps_and_clock`, but also lets the
/// caller supply the per-channel replay readers/window (spec/03 §3.2
/// "Per-client replay transport", TODO M4.14) — the seek-and-hear loopback
/// test needs the *same* `ReplayHandle`s a synthetic `engine_thread::spawn`'s
/// `replay_writers` are appending into, exactly like real production wiring
/// (`mictrace-desktop::app::poll_audio_start`'s `ReplayStore::open_reader`).
fn start_test_server_with_audio_taps_clock_and_replay(
    paired: PairedClientsStore,
    audio_taps: ClientAudioTaps,
    clock: Arc<dyn ClockSource>,
    replay_readers: Vec<Option<mictrace_engine::replay::ReplayReader>>,
    replay_window_secs: u32,
) -> NetworkServer {
    let server = start_test_server_without_session(paired);
    server.attach_session(
        stub_session_inputs(audio_taps, clock, replay_readers, replay_window_secs),
        StateSnapshot::default(),
    );
    server
}

/// A server with no audio session attached (TODO M4.19): what a freshly
/// launched app looks like before Start audio.
fn start_test_server_without_session(paired: PairedClientsStore) -> NetworkServer {
    let identity = fresh_identity().expect("build test identity");
    NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        paired,
    )
    .expect("server must bind on an OS-chosen ephemeral port")
}

/// `SessionInputs` with throwaway `Latest*` handles — for tests that only
/// care about the handshake/audio path, not live meter data. (The broadcast
/// task still runs, publishing empty batches.)
fn stub_session_inputs(
    audio_taps: ClientAudioTaps,
    clock: Arc<dyn ClockSource>,
    replay_readers: Vec<Option<mictrace_engine::replay::ReplayReader>>,
    replay_window_secs: u32,
) -> SessionInputs {
    SessionInputs {
        channel_count: 16,
        sample_rate: 48_000,
        clock,
        audio_taps,
        replay_readers,
        replay_window_secs,
        meters: mictrace_server::engine_thread::LatestMeters::default(),
        timeline: mictrace_server::engine_thread::LatestTimeline::new(1, 1),
        waveforms: mictrace_server::engine_thread::LatestWaveforms::new(1, 1),
        ltc: mictrace_server::engine_thread::LatestLtc::default(),
    }
}

/// Generates a fresh client identity, pre-pairs it into `store` with kind-
/// default permissions, and returns the identity — connecting with it
/// reaches an immediate silent `Welcome` (spec/03 §3.1), the same behavior
/// M4.2's original tests (written before pairing existed) assumed.
fn paired_client_identity(
    store: &PairedClientsStore,
    name: &str,
    kind: ClientKind,
) -> ClientIdentity {
    let identity = fresh_client_identity();
    store.pair(identity.fingerprint_hex(), name.to_string(), kind);
    identity
}

/// `NetworkServer::spawn` binds `0.0.0.0` (every interface) by default —
/// `NetworkConfig::listen_addrs` empty, the default in every test here
/// except `listen_addrs_binds_one_endpoint_per_address_and_both_accept_clients`
/// — a valid bind address but not a valid one to *connect* to (quinn
/// rejects "unspecified" remote addresses outright). Tests always dial the
/// server back over loopback instead, keeping only the OS-assigned port
/// from `local_addr()`.
fn loopback_addr(server: &NetworkServer) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.local_addr().port())
}

/// Connects a throwaway client endpoint to `addr`, presenting `identity`'s
/// certificate and trusting whatever server fingerprint it first sees
/// (trust-on-first-use — real pin verification is exercised separately by
/// [`tofu_pin_mismatch_fails_the_client_side_handshake`]).
async fn connect(
    addr: SocketAddr,
    identity: &ClientIdentity,
) -> (quinn::Endpoint, quinn::Connection) {
    connect_with_tofu(addr, identity, TofuVerifier::trust_on_first_use()).await
}

async fn connect_with_tofu(
    addr: SocketAddr,
    identity: &ClientIdentity,
    tofu: TofuVerifier,
) -> (quinn::Endpoint, quinn::Connection) {
    let client_cfg = client::client_config(identity, tofu).expect("build test client config");
    // The client endpoint's own bind address must match `addr`'s family —
    // an IPv4-unspecified socket can't dial an IPv6 target and vice versa
    // (exercised by the multi-interface `listen_addrs` test below, which
    // connects to both an IPv4 and an IPv6 server address).
    let unspecified = match addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let mut endpoint = quinn::Endpoint::client(unspecified).expect("bind client endpoint");
    endpoint.set_default_client_config(client_cfg);
    let connection = tokio::time::timeout(TEST_TIMEOUT, async {
        endpoint
            .connect(addr, "localhost")
            .expect("start connecting")
            .await
            .expect("connection must complete")
    })
    .await
    .expect("connect must not hang");
    (endpoint, connection)
}

async fn send_command(send: &mut quinn::SendStream, command: &Command) {
    let bytes = command.encode().expect("encode command");
    let framed = encode_frame(&bytes).expect("frame command");
    send.write_all(&framed).await.expect("write command");
}

/// Reads exactly one `Event` off `recv`, using `decoder` to accumulate
/// bytes across however many QUIC reads it takes — mirrors
/// `net::connection::read_frame`'s contract from the client side.
async fn recv_event(recv: &mut quinn::RecvStream, decoder: &mut FrameDecoder) -> Option<Event> {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(frame) = decoder.next_frame().expect("frame within cap") {
                return Some(Event::decode(&frame).expect("decode event"));
            }
            let mut buf = [0u8; 8192];
            match recv.read(&mut buf).await.expect("read control stream") {
                Some(n) => decoder.push(&buf[..n]),
                None => return None,
            }
        }
    })
    .await
    .expect("recv_event must not hang")
}

#[tokio::test]
async fn hello_handshake_receives_welcome() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Test Desktop", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Test Desktop".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;

    let mut decoder = FrameDecoder::new();
    let event = recv_event(&mut recv, &mut decoder)
        .await
        .expect("server must reply, not close the stream");
    match event {
        Event::Welcome {
            snapshot,
            sample_rate,
            ..
        } => {
            assert_eq!(sample_rate, 48_000);
            assert!(snapshot.channels.is_empty(), "M4.5's job to populate this");
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// `NetworkConfig::listen_addrs` lets an operator restrict which interfaces
/// the server binds (Settings→Network's "Listen on" picker, spec/05 §5.9)
/// instead of always binding every interface. Exercises the multi-endpoint
/// bind path end to end without depending on the CI runner's real interface
/// list: IPv4 loopback and IPv6 loopback are two distinct addresses every
/// OS in this workspace's CI matrix (Linux/macOS/Windows) binds by default.
#[tokio::test]
async fn listen_addrs_binds_one_endpoint_per_address_and_both_accept_clients() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = fresh_identity().expect("build test identity");
    let server = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            listen_addrs: vec![
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        store.clone(),
    )
    .expect("server must bind both loopback addresses");

    let addrs = server.local_addrs().to_vec();
    assert_eq!(addrs.len(), 2, "one endpoint per listen_addrs entry");
    assert!(addrs.iter().any(SocketAddr::is_ipv4));
    assert!(addrs.iter().any(SocketAddr::is_ipv6));
    assert_eq!(
        server.local_addr(),
        addrs[0],
        "local_addr is the first entry"
    );

    for addr in &addrs {
        let client_identity =
            paired_client_identity(&store, "Multi-bind Tester", ClientKind::Desktop);
        let (client_endpoint, connection) = connect(*addr, &client_identity).await;
        let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
        send_command(
            &mut send,
            &Command::Hello {
                proto_ver: PROTO_VER,
                name: "Multi-bind Tester".into(),
                kind: ClientKind::Desktop,
            },
        )
        .await;
        let mut decoder = FrameDecoder::new();
        let event = recv_event(&mut recv, &mut decoder)
            .await
            .unwrap_or_else(|| panic!("server must reply on {addr}, not close the stream"));
        assert!(
            matches!(event, Event::Welcome { .. }),
            "expected Welcome on {addr}, got {event:?}"
        );
        drop((send, recv));
        client_endpoint.close(0u32.into(), b"test done");
    }

    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn hello_with_too_old_proto_ver_is_refused() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Ancient Client", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, _recv) = connection.open_bi().await.expect("open control stream");

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: 0,
            name: "Ancient Client".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;

    let closed = tokio::time::timeout(TEST_TIMEOUT, connection.closed())
        .await
        .expect("server must close the connection, not hang");
    match closed {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(close.error_code, quinn::VarInt::from_u32(1));
        }
        other => panic!("expected an application-level refusal close, got {other:?}"),
    }

    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn non_hello_first_message_is_refused() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = fresh_client_identity();
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, _recv) = connection.open_bi().await.expect("open control stream");

    // Ping before Hello: violates spec/03 §3.3's handshake contract
    // ("first message must be Hello").
    send_command(&mut send, &Command::Ping { t: 1 }).await;

    let closed = tokio::time::timeout(TEST_TIMEOUT, connection.closed())
        .await
        .expect("server must close the connection, not hang");
    match closed {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(close.error_code, quinn::VarInt::from_u32(2));
        }
        other => panic!("expected an application-level refusal close, got {other:?}"),
    }

    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn ping_receives_pong_with_the_same_t() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Ping Tester", ClientKind::Ios);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Ping Tester".into(),
            kind: ClientKind::Ios,
        },
    )
    .await;
    let welcome = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(welcome, Some(Event::Welcome { .. })));
    // spec/03 §3.2, TODO M4.14: `Event::ReplayConfig` is sent right after
    // every `Welcome` — consume it before reading the `Pong` below.
    let replay_config = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(replay_config, Some(Event::ReplayConfig { .. })));

    send_command(&mut send, &Command::Ping { t: 987_654 }).await;
    let pong = recv_event(&mut recv, &mut decoder)
        .await
        .expect("server must reply to Ping");
    match pong {
        Event::Pong { t, .. } => assert_eq!(t, 987_654),
        other => panic!("expected Pong, got {other:?}"),
    }

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// `Command::Listen` decoded off a client's control stream lands on that
/// client's audio tap (spec/03 §3.3, TODO M4.6 — `MictraceApp::
/// dispatch_command`'s `Command::Listen` handler, which isn't reachable
/// from this crate's tests, calls `ClientAudioTaps::set_listen` for a
/// `Client` origin; this test exercises that store/retrieve path directly
/// against a real registered client, which `audio_stream`'s own unit tests
/// can't do without a live connection creating the tap through
/// `net::connection`'s real insert path). This also proves the tap really
/// was created automatically at connect time (TODO M4.6's "created when a
/// client connects, after Welcome") -- nothing in this test calls
/// `ClientAudioTaps::insert` itself.
#[tokio::test]
async fn a_clients_listen_selection_can_be_stored_and_read_back_from_its_audio_tap() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Listen Tester", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Listen Tester".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::Welcome { .. })
    ));

    let client_id = wait_for_registered_client(&server).await;
    assert_eq!(
        server
            .audio_taps()
            .expect("session attached")
            .listen_selection(client_id),
        Some(mictrace_proto::ListenSelection::None),
        "a freshly connected client starts with the default (no) selection"
    );

    let selection = mictrace_proto::ListenSelection::solo(7);
    server
        .audio_taps()
        .expect("session attached")
        .set_listen(client_id, &selection);
    assert_eq!(
        server
            .audio_taps()
            .expect("session attached")
            .listen_selection(client_id),
        Some(selection)
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn server_can_send_a_datagram_the_client_decodes() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Datagram Tester", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Datagram Tester".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    let welcome = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(welcome, Some(Event::Welcome { .. })));

    let client_id = wait_for_registered_client(&server).await;
    let header = DatagramHeader::new(datagram_kind::METERS, 7, 555_000);
    server
        .registry()
        .send_datagram(client_id, header, b"synthetic meter payload")
        .expect("server must be able to address the just-registered client");

    // Since TODO M4.6, every connected client also has a live per-client
    // audio encoder task (`net::audio_encode::run`, spawned automatically
    // right after `Welcome`) streaming `datagram_kind::AUDIO` frames on its
    // own 20 ms cadence -- real background traffic on the same datagram
    // channel this test's own `kind::METERS` send shares, per spec/03
    // §3.2's table. Skip past any of those to find this test's own
    // datagram rather than assuming the very first arrival is it.
    let (decoded_header, payload) = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let datagram = connection
                .read_datagram()
                .await
                .expect("datagram read must succeed");
            let (decoded_header, payload) = decode_datagram(&datagram).expect("decode datagram");
            if decoded_header.kind == datagram_kind::METERS {
                return (decoded_header, payload.to_vec());
            }
        }
    })
    .await
    .expect("this test's own datagram must arrive, not hang");
    assert_eq!(decoded_header, header);
    assert_eq!(payload, b"synthetic meter payload");

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn disconnecting_client_is_removed_from_the_registry() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Disconnecting Client", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Disconnecting Client".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    let welcome = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(welcome, Some(Event::Welcome { .. })));

    wait_for_registered_client(&server).await;
    assert_eq!(server.registry().len(), 1);

    drop((send, recv, connection));
    endpoint.close(0u32.into(), b"client going away");
    endpoint.wait_idle().await;

    wait_until(TEST_TIMEOUT, || server.registry().is_empty()).await;

    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The core M4.3 flow: an unrecognized client's `Hello` gets
/// `Event::PairRequired` instead of `Welcome`; reading the six-digit code
/// off the server's pending-pairing list (what Settings→Network renders)
/// and replying with the matching `Command::Pair` completes pairing —
/// `Welcome` follows, and the store now contains the client's fingerprint.
#[tokio::test]
async fn unpaired_client_pairs_with_the_correct_code_and_reaches_welcome() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = fresh_client_identity();
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "New iPad".into(),
            kind: ClientKind::Ios,
        },
    )
    .await;

    let pair_required = recv_event(&mut recv, &mut decoder).await;
    assert!(
        matches!(pair_required, Some(Event::PairRequired)),
        "unpaired client must be asked to pair, got {pair_required:?}"
    );

    let code = wait_for_pending_code(&server).await;
    send_command(&mut send, &Command::Pair { code }).await;

    let welcome = recv_event(&mut recv, &mut decoder).await;
    assert!(
        matches!(welcome, Some(Event::Welcome { .. })),
        "correct code must be followed by Welcome, got {welcome:?}"
    );
    assert!(
        store.is_paired(&identity.fingerprint_hex()),
        "a successful pairing must persist the client's fingerprint"
    );
    assert!(
        server.pending_pairings().snapshot().is_empty(),
        "the pending entry must be cleared once pairing resolves"
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// Three wrong codes in a row and the server refuses the connection with
/// the `PAIRING_FAILED` close code, matching `VERSION_TOO_OLD`/
/// `PROTOCOL_VIOLATION`'s established "distinct small integer" convention
/// (`net::connection::close_code`, not itself public — this test hardcodes
/// `3`, mirroring how `hello_with_too_old_proto_ver_is_refused` and
/// `non_hello_first_message_is_refused` already hardcode `1`/`2`).
#[tokio::test]
async fn three_wrong_pairing_codes_closes_with_pairing_failed() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = fresh_client_identity();
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Fumbling Client".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    let pair_required = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(pair_required, Some(Event::PairRequired)));

    let correct_code = wait_for_pending_code(&server).await;
    for _ in 0..3 {
        let wrong_code = if correct_code == "000000" {
            "111111"
        } else {
            "000000"
        };
        send_command(
            &mut send,
            &Command::Pair {
                code: wrong_code.to_string(),
            },
        )
        .await;
    }

    let closed = tokio::time::timeout(TEST_TIMEOUT, connection.closed())
        .await
        .expect("server must close the connection, not hang");
    match closed {
        quinn::ConnectionError::ApplicationClosed(close) => {
            assert_eq!(close.error_code, quinn::VarInt::from_u32(3));
        }
        other => panic!("expected a pairing-failed refusal close, got {other:?}"),
    }
    assert!(!store.is_paired(&identity.fingerprint_hex()));

    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A fingerprint the store already knows about reconnects silently — no
/// `PairRequired` prompt (spec/03 §3.1's "subsequent connections are
/// silent").
#[tokio::test]
async fn preseeded_paired_fingerprint_reconnects_silently() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Known iPad", ClientKind::Ios);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Known iPad".into(),
            kind: ClientKind::Ios,
        },
    )
    .await;

    let event = recv_event(&mut recv, &mut decoder).await;
    assert!(
        matches!(event, Some(Event::Welcome { .. })),
        "a pre-paired fingerprint must go straight to Welcome, got {event:?}"
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// Revoking a client (Settings→Network's Revoke button, backed by
/// `PairedClientsStore::revoke`) makes its *next* connection attempt see
/// `PairRequired` again — revocation isn't just cosmetic in the UI list.
#[tokio::test]
async fn revoked_fingerprint_is_prompted_to_pair_again() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Revoked Client", ClientKind::Desktop);
    assert!(store.is_paired(&identity.fingerprint_hex()));

    assert!(store.revoke(&identity.fingerprint_hex()));
    assert!(!store.is_paired(&identity.fingerprint_hex()));

    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Revoked Client".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;

    let event = recv_event(&mut recv, &mut decoder).await;
    assert!(
        matches!(event, Some(Event::PairRequired)),
        "a revoked fingerprint must be re-prompted to pair, got {event:?}"
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The other half of the TOFU promise (spec/03 §3.1): once a client has
/// pinned a server's fingerprint, a *different* server presenting a
/// different cert must fail the TLS handshake outright, before any
/// application data (let alone a pairing prompt) is exchanged.
#[tokio::test]
async fn tofu_pin_mismatch_fails_the_client_side_handshake() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store);
    let identity = fresh_client_identity();

    // A pin for a fingerprint that is not this server's — as if the client
    // had paired with a different server earlier and a spoofed/different
    // device answered on this address instead.
    let wrong_pin = "0".repeat(64);
    let client_cfg = client::client_config(&identity, TofuVerifier::pinned(wrong_pin))
        .expect("build pinned client config");
    let unspecified = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let mut endpoint = quinn::Endpoint::client(unspecified).expect("bind client endpoint");
    endpoint.set_default_client_config(client_cfg);

    let result = tokio::time::timeout(
        TEST_TIMEOUT,
        endpoint
            .connect(loopback_addr(&server), "localhost")
            .expect("start connecting"),
    )
    .await
    .expect("connect attempt must not hang");

    assert!(
        result.is_err(),
        "a pinned fingerprint mismatch must fail the handshake, not silently connect"
    );

    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// Polls `server`'s registry until it has at least one client, returning
/// that client's id. There's no event to `.await` for "the server finished
/// processing Hello and updated its registry" short of this poll — bounded
/// by `TEST_TIMEOUT` as a failsafe, not used for pacing/synchronization
/// correctness (the `Welcome` reply already establishes the handshake
/// completed; this only waits for the registry write that happens
/// immediately after it on the server's task).
async fn wait_for_registered_client(server: &NetworkServer) -> mictrace_server::net::ClientId {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(client) = server.registry().snapshot().into_iter().next() {
                return client.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("client must appear in the registry")
}

/// Polls `server`'s pending-pairings list until an entry appears, returning
/// its six-digit code — same "no event to await, so poll with a failsafe
/// timeout" rationale as `wait_for_registered_client`.
async fn wait_for_pending_code(server: &NetworkServer) -> String {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(pending) = server.pending_pairings().snapshot().into_iter().next() {
                return pending.code;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a pending pairing entry must appear")
}

async fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) {
    tokio::time::timeout(timeout, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition must become true within the timeout");
}

// --- ClientSession loopback tests (TODO M4.4, spec/03 §3.1) ---------------
//
// `start_test_server` above already exercises `NetworkServer::spawn`'s
// mDNS-announce attempt for every test in this file (best-effort, non-
// fatal — see `net::mdns`'s module doc comment); none of the assertions
// below depend on it succeeding, so these stay safe in a sandboxed CI
// container with no real multicast.

/// Like `start_test_server`, but also returns the server's own SPKI
/// fingerprint — the ClientSession tests need it to pre-seed a `TofuStore`
/// for the "pre-paired + pinned" case, which `start_test_server` alone
/// doesn't expose (nothing else in this file needs a server's own
/// fingerprint back).
fn start_test_server_with_fingerprint(paired: PairedClientsStore) -> (NetworkServer, String) {
    let identity = fresh_identity().expect("build test identity");
    let fingerprint = identity.fingerprint_hex();
    let clock: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    let server = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        paired,
    )
    .expect("server must bind on an OS-chosen ephemeral port");
    server.attach_session(
        stub_session_inputs(ClientAudioTaps::new(240), clock, Vec::new(), 300),
        StateSnapshot::default(),
    );
    (server, fingerprint)
}

/// Polls `session.state()` until `pred` matches, returning that state —
/// same "no event to await, poll with a failsafe timeout" rationale as
/// `wait_for_registered_client`/`wait_for_pending_code` above.
async fn wait_for_state<F: Fn(&ClientSessionState) -> bool>(
    session: &ClientSession,
    pred: F,
) -> ClientSessionState {
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let state = session.state();
            if pred(&state) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("ClientSession state must reach the expected condition")
}

/// The core M4.4 flow end to end: an unpaired `ClientSession` sees
/// `PairingRequired`, submitting the correct code (read the same way
/// Settings→Network would) reaches `Connected`, and — since this was the
/// *first* pairing — the server's fingerprint lands in the `TofuStore`
/// (`ClientSession`'s doc comment: "persist-only-after-pairing").
#[tokio::test]
async fn client_session_pairs_with_the_correct_code_and_reaches_connected() {
    let store = PairedClientsStore::load_or_default_at(None);
    let (server, server_fingerprint) = start_test_server_with_fingerprint(store);
    let identity = fresh_client_identity();
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store.clone()),
        "Test Client".into(),
        Some("Test Server".into()),
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::PairingRequired)
    })
    .await;
    assert!(matches!(state, ClientSessionState::PairingRequired));

    let code = wait_for_pending_code(&server).await;
    session.submit_pairing_code(code);

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    match state {
        ClientSessionState::Connected { sample_rate, .. } => assert_eq!(sample_rate, 48_000),
        other => panic!("expected Connected, got {other:?}"),
    }
    assert!(
        tofu_store.get(&server_fingerprint).is_some(),
        "a successful first pairing must persist the server's fingerprint"
    );

    // `ClientSession::drop` blocks (briefly) to shut down its own tokio
    // runtime (`ClientSession`'s `Drop` impl doc comment) — same "run a
    // blocking teardown via `spawn_blocking`, never inline in an async
    // test" convention `NetworkServer::shutdown` calls already use above.
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A wrong code leaves the state at `PairingRequired` (spec/03 §3.1: "wrong
/// code just means waiting again"); three in a row closes with
/// `PAIRING_FAILED`, surfaced as `Failed` with a human-readable reason, and
/// the fingerprint is never persisted.
#[tokio::test]
async fn client_session_wrong_code_then_exhausted_reaches_failed() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store);
    let identity = fresh_client_identity();
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store.clone()),
        "Fumbling Client".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::PairingRequired)
    })
    .await;
    let correct_code = wait_for_pending_code(&server).await;
    let wrong_code = if correct_code == "000000" {
        "111111"
    } else {
        "000000"
    };

    session.submit_pairing_code(wrong_code.to_string());
    // Give the server a moment to process the wrong guess, then confirm the
    // state hasn't moved on to anything else — a single wrong code must not
    // fail or close the connection by itself (spec/03 §3.1's "3 wrong
    // attempts").
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(session.state(), ClientSessionState::PairingRequired);

    session.submit_pairing_code(wrong_code.to_string());
    session.submit_pairing_code(wrong_code.to_string());

    let state = wait_for_state(&session, |s| matches!(s, ClientSessionState::Failed { .. })).await;
    match state {
        ClientSessionState::Failed { reason } => assert!(
            reason.contains("pairing failed"),
            "expected a pairing-failed reason, got: {reason}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(tofu_store.snapshot().is_empty());

    // `ClientSession::drop` blocks (briefly) to shut down its own tokio
    // runtime (`ClientSession`'s `Drop` impl doc comment) — same "run a
    // blocking teardown via `spawn_blocking`, never inline in an async
    // test" convention `NetworkServer::shutdown` calls already use above.
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A client whose fingerprint the server already has paired — and whose
/// `TofuStore` already pins that server's fingerprint — connects straight
/// to `Connected`, with no `PairingRequired` in between.
#[tokio::test]
async fn client_session_pre_paired_and_pinned_reaches_connected_directly() {
    let store = PairedClientsStore::load_or_default_at(None);
    let (server, server_fingerprint) = start_test_server_with_fingerprint(store.clone());
    let identity = paired_client_identity(&store, "Known Desktop", ClientKind::Desktop);

    let tofu_store = TofuStore::load_or_default_at(None);
    tofu_store.remember(server_fingerprint.clone(), "Test Server".into());
    let verifier = Arc::new(resolve_verifier(Some(&server_fingerprint), &tofu_store));
    assert!(
        verifier.is_pinned(),
        "a known fingerprint must resolve to a pinned verifier"
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Known Desktop".into(),
        Some("Test Server".into()),
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    // `ClientSession::drop` blocks (briefly) to shut down its own tokio
    // runtime (`ClientSession`'s `Drop` impl doc comment) — same "run a
    // blocking teardown via `spawn_blocking`, never inline in an async
    // test" convention `NetworkServer::shutdown` calls already use above.
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A client offering an older `proto_ver` than the server's minimum is
/// refused with close code 1 (spec/03 §3.3) — surfaced as `Failed` with the
/// human-readable mapping `describe_close_code` provides, not a raw code.
#[tokio::test]
async fn client_session_version_refusal_reaches_failed_with_reason() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store);
    let identity = fresh_client_identity();
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Old Client".into(),
        None,
        0, // Older than any real server's minimum proto_ver.
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| matches!(s, ClientSessionState::Failed { .. })).await;
    match state {
        ClientSessionState::Failed { reason } => assert!(
            reason.contains("newer client"),
            "expected a version-refusal reason, got: {reason}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }

    // `ClientSession::drop` blocks (briefly) to shut down its own tokio
    // runtime (`ClientSession`'s `Drop` impl doc comment) — same "run a
    // blocking teardown via `spawn_blocking`, never inline in an async
    // test" convention `NetworkServer::shutdown` calls already use above.
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- M4.6 audio-streaming loopback test -------------------------------------
//
// The dispatch logic that turns a decoded `Command::Listen` into a
// `ClientAudioTaps::set_listen` call (`MictraceApp::dispatch_listen`) lives
// in `mictrace-desktop` and isn't reachable from this crate's tests --
// this test instead drives that one call directly against a real,
// connected client's tap (the same thing `dispatch_listen` would do) and
// otherwise exercises the *entire* real pipeline: a synthetic
// `engine_thread::spawn` tick thread feeding real per-tick mixes into a
// real `ClientAudioTaps` table, a real `NetworkServer` Opus-encoding and
// datagram-sending them, and a real `ClientSession` receiving, jitter-
// buffering, and Opus-decoding them back into PCM.

/// End-to-end spec/03 §3.4 pipeline over real loopback QUIC, nothing mocked
/// out below the synthetic input signal: engine tick → per-client tap →
/// Opus encode → datagram → jitter buffer → Opus decode → `AudioOut`.
#[tokio::test]
async fn audio_streams_end_to_end_from_a_synthetic_engine_feed_to_a_real_client_session() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Audio Tester", ClientKind::Desktop);

    // Synthetic engine tick thread (same conventions as `engine_thread`'s
    // own tests): a loud, sustained 220 Hz tone on channel 0 -- an actual
    // audible-range sine, not a per-sample-alternating (Nyquist-rate)
    // square wave, which Opus's psychoacoustic model treats as
    // out-of-band and attenuates by ~3-4 orders of magnitude (same
    // reasoning `audio_codec.rs`'s own round-trip test's `sine_frame`
    // helper documents). The tick thread starts draining this the instant
    // it spawns -- *before* the client even connects -- so this needs
    // enough margin to outlast the whole test's wall-clock budget (connect
    // + `TEST_TIMEOUT`'s bounded poll + the extra settle/steady-state
    // check afterward), not just `TEST_TIMEOUT` itself: 960_000 samples is
    // 20 s @ 48 kHz, comfortably over what this test actually needs.
    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (engine_handle, ..) = mictrace_server::engine_thread::spawn(
        device_rings,
        patch,
        1,
        output,
        48_000,
        block_len,
        mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
        mictrace_server::engine_thread::SharedSelection::default(),
        vec![],
        mictrace_server::engine_thread::TransportControl::default(),
        audio_taps.clone(),
        mictrace_server::engine_thread::SharedLtcControl::default(),
        mictrace_server::engine_thread::SharedFrozenClip::default(),
    );

    // The *same* `audio_taps` handle the tick thread above mixes into --
    // this is what makes it a real end-to-end pipeline rather than two
    // independent halves that happen to compile.
    let server = start_test_server_with_audio_taps(store.clone(), audio_taps);

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Audio Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    // Drive the client's listen selection the same way `mictrace-desktop`'s
    // `dispatch_listen` would for a real `Command::Listen` (TODO M4.6's
    // design decision: storage lives on the tap, not the registry).
    let client_id = wait_for_registered_client(&server).await;
    server
        .audio_taps()
        .expect("session attached")
        .set_listen(client_id, &mictrace_proto::ListenSelection::solo(0));

    // Wait (bounded) for real decoded, non-silent PCM to show up in the
    // client's `AudioOut` ring -- proves every stage of the pipeline ran:
    // tick → tap → Opus encode → datagram → jitter buffer → Opus decode.
    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut got_audio = false;
    while !got_audio && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Drain generously more than one 20 ms frame's worth (960 samples)
        // per poll -- `AudioOut`'s ring fills at that same 960-samples/
        // 20 ms rate, so a smaller poll buffer drains slower than it
        // fills and only ever catches whatever scraps the producer's
        // overwrite-oldest policy hasn't already evicted, not real audio.
        let mut buf = [0.0f32; 4096];
        let n = session.audio_out().pop_into(&mut buf);
        got_audio = buf[..n].iter().any(|s| s.abs() > 0.05);
    }
    assert!(
        got_audio,
        "the client should have received and decoded real, non-silent audio"
    );

    // A brief connection-startup underrun (the jitter buffer priming
    // before the first datagrams arrive) is expected and not a bug --
    // what matters on a clean, zero-loss loopback link is that
    // concealments stop accumulating once the stream is flowing. Snapshot
    // the count now, wait through several more frame cycles, and confirm
    // it hasn't grown.
    let concealments_once_flowing = session.audio_stats().concealments;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        session.audio_stats().concealments,
        concealments_once_flowing,
        "a clean loopback link shouldn't need any concealment once audio is flowing"
    );
    assert_eq!(
        session.audio_stats().late_drops,
        0,
        "loopback QUIC delivers datagrams in order with no duplicates"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

/// Per-client replay transport, end to end (spec/03 §3.2 "Per-client replay
/// transport", TODO M4.14): a client solos a channel whose device feed plays
/// a loud, known 220 Hz tone for its first ~2 s and then a *different*,
/// equally loud 880 Hz tone for the rest of the run — the tick thread's own
/// `ReplayWriter::append` writes that exact same signal into the replay ring
/// it shares with the server's `ReplayReader`s. Once the live edge has moved
/// well past the tone into the 880 Hz stretch, `Command::Transport(Seek(...))`
/// (driven directly on the tap, same "this crate's tests bypass
/// `mictrace-desktop`'s dispatch chokepoint" convention
/// `a_clients_listen_selection_can_be_stored_and_read_back_from_its_audio_tap`
/// already uses) must make the client hear the *old* 220 Hz tone again —
/// proving the encode task actually sourced PCM from the replay ring, not
/// the live tap — and `Transport(Live)` afterward must bring the client back
/// to today's live 880 Hz tone, promptly and without the tap's live ring
/// ever recording an overrun (review-panel finding on the M4.14 diff: the
/// tick thread pushes fresh live blocks into every tap's ring
/// unconditionally regardless of transport source, so a naive implementation
/// that stops draining the ring while replaying/silent pins it at capacity;
/// on snap-back the client would then be stuck listening to permanently
/// ~85 ms-stale live audio with recurring overwrite-oldest glitches, a
/// regression a plain silence-after-the-tone feed can't expose since stale
/// silence and live silence are indistinguishable).
#[tokio::test]
async fn client_transport_seek_replays_a_known_pattern_then_live_returns_to_the_tap() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Replay Tester", ClientKind::Desktop);

    // A loud 220 Hz tone for the first 2 s (96_000 samples @ 48 kHz), then a
    // different, equally loud 880 Hz tone for the rest of the run -- see
    // this test's own doc comment. Generous total length (20 s) for the
    // same "outlast the whole test's wall-clock budget" margin
    // `audio_streams_end_to_end_...`'s own device feed documents.
    const TONE_SAMPLES: usize = 96_000;
    const TOTAL_SAMPLES: u32 = 960_000;
    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..TOTAL_SAMPLES {
        let sample = if (i as usize) < TONE_SAMPLES {
            (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6
        } else {
            (std::f32::consts::TAU * 880.0 * i as f32 / 48_000.0).sin() * 0.6
        };
        device_rings[0].push(sample);
    }

    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    // A generous 30 s replay window -- large enough that the tone (written
    // in the first 2 s) is nowhere near aging out by the time the seek
    // below fires.
    let (replay_writer, replay_handle) =
        mictrace_engine::replay::ReplayWriter::create_with_capacity(48_000, 48_000 * 30)
            .expect("build test replay ring");

    let (engine_handle, .., engine_clock, _drift_stats, _latest_ltc) =
        mictrace_server::engine_thread::spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            block_len,
            30,
            mictrace_server::engine_thread::SharedSelection::default(),
            vec![Some(replay_writer)],
            mictrace_server::engine_thread::TransportControl::default(),
            audio_taps.clone(),
            mictrace_server::engine_thread::SharedLtcControl::default(),
            mictrace_server::engine_thread::SharedFrozenClip::default(),
        );

    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock.clone());
    let server = start_test_server_with_audio_taps_clock_and_replay(
        store.clone(),
        audio_taps.clone(),
        clock,
        vec![Some(mictrace_engine::replay::ReplayReader::open(
            &replay_handle,
        ))],
        30,
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Replay Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    let client_id = wait_for_registered_client(&server).await;
    server
        .audio_taps()
        .expect("session attached")
        .set_listen(client_id, &mictrace_proto::ListenSelection::solo(0));

    // Wait until the live edge is well past the tone (i.e. into the 880 Hz
    // stretch) -- so "live" and "replay-seeked-into-the-tone" are
    // unambiguously different signals -- and confirm the live feed really
    // is flowing loud 880 Hz audio, not stale silence left over from before
    // the 220 Hz tone ended.
    let past_tone_deadline = Instant::now() + TEST_TIMEOUT;
    while engine_clock.samples() < (TONE_SAMPLES as u64) + 48_000 {
        assert!(
            Instant::now() < past_tone_deadline,
            "engine clock must advance past the tone within the test timeout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let live_before_seek_deadline = Instant::now() + TEST_TIMEOUT;
    let mut heard_live_880hz = false;
    while !heard_live_880hz && Instant::now() < live_before_seek_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut buf = [0.0f32; 4096];
        let n = session.audio_out().pop_into(&mut buf);
        heard_live_880hz = buf[..n].iter().any(|s| s.abs() > 0.05);
    }
    assert!(
        heard_live_880hz,
        "the client should hear the live 880 Hz tone once past the recorded tone"
    );

    // Baseline: the tap's live ring must never have overrun yet -- steady
    // 5 ms-push/20 ms-pop cadence never fills it (`TAP_RING_CAPACITY_FRAMES`'s
    // own ~85 ms of headroom).
    let overruns_before_seek = server
        .audio_taps()
        .expect("session attached")
        .ring_overruns(client_id)
        .expect("tap must still be registered");
    assert_eq!(
        overruns_before_seek, 0,
        "the live tap ring shouldn't have overrun before any replay/silence transport was ever engaged"
    );

    // Seek back into the tone (a mid-tone absolute sample time, comfortably
    // inside both the replay window and the tone itself).
    server
        .audio_taps()
        .expect("session attached")
        .queue_transport(client_id, mictrace_proto::TransportCommand::Seek(48_000));

    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut got_replayed_tone = false;
    while !got_replayed_tone && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut buf = [0.0f32; 4096];
        let n = session.audio_out().pop_into(&mut buf);
        got_replayed_tone = buf[..n].iter().any(|s| s.abs() > 0.05);
    }
    assert!(
        got_replayed_tone,
        "seeking into the replay window's known tone must produce loud decoded audio"
    );

    // Stay parked in Replay for a few hundred ms -- many times the tap
    // ring's ~85 ms capacity worth of ticks -- while the tick thread keeps
    // pushing fresh live blocks into it unconditionally (this test's own doc
    // comment). If the encode task weren't draining the ring while sourcing
    // from Replay, it would pin at capacity and start overrunning almost
    // immediately; this is the direct regression check for that.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let overruns_during_replay = server
        .audio_taps()
        .expect("session attached")
        .ring_overruns(client_id)
        .expect("tap must still be registered");
    assert_eq!(
        overruns_during_replay, 0,
        "the live tap ring must stay drained (never overrun) while the transport plan is Replay"
    );

    // Snap back to live -- the live edge is well into the 880 Hz stretch by
    // now, so once the click-free fade settles the client must hear that
    // *current* live tone again, not a stale, ring-capacity-delayed replay
    // of whatever the ring happened to pin on.
    server
        .audio_taps()
        .expect("session attached")
        .queue_transport(client_id, mictrace_proto::TransportCommand::Live);

    // Drain past the ~40 ms fade window, then confirm the client is hearing
    // loud, live 880 Hz audio again promptly -- the same "resumes quickly"
    // bound this crate's other transport tests apply to their own snap-back.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let live_again_deadline = Instant::now() + TEST_TIMEOUT;
    let mut back_to_live_audio = false;
    while !back_to_live_audio && Instant::now() < live_again_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut buf = [0.0f32; 4096];
        let n = session.audio_out().pop_into(&mut buf);
        back_to_live_audio = n > 0 && buf[..n].iter().any(|s| s.abs() > 0.05);
    }
    assert!(
        back_to_live_audio,
        "Live must return the client to today's (loud, 880 Hz) live tap audio"
    );

    // The determining check for the review-panel finding: even after a full
    // seek-into-replay-then-back-to-live round trip, the tap's live ring
    // must never have overrun. A permanently ~85 ms-stale ring (the bug)
    // would still eventually deliver *some* 880 Hz content here (it's a
    // steady tone, so lag alone isn't audible as silence) -- what it can't
    // hide is the overwrite-oldest churn from staying pinned at capacity,
    // which this counter catches directly.
    let overruns_after_live = server
        .audio_taps()
        .expect("session attached")
        .ring_overruns(client_id)
        .expect("tap must still be registered");
    assert_eq!(
        overruns_after_live, 0,
        "returning to Live must never have let the tap ring overrun -- the snap-back must resume at the true live edge, not a ring-capacity-stale backlog"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

// --- M4.5 state-sync loopback tests -----------------------------------------
//
// The dispatch logic that actually *produces* these broadcasts
// (`MictraceApp::dispatch_command`) lives in `mictrace-desktop` and isn't
// reachable from this crate's tests -- these tests instead exercise the
// network layer's own contract: `Welcome` carries whatever was last
// published to `NetworkServer::latest_snapshot`, and every connected client
// receives every `ClientRegistry::broadcast_event` (which is exactly what a
// real dispatch would call to fan a delta out), constructing the deltas by
// hand the same way `mictrace-desktop`'s dispatcher does.

fn sample_snapshot(channel_name: &str) -> StateSnapshot {
    StateSnapshot::new(
        vec![ChannelSnapshot::new(
            1,
            channel_name.to_string(),
            CheckState::Unchecked,
        )],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
    )
}

#[tokio::test]
async fn welcome_carries_the_servers_published_snapshot() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let snapshot = sample_snapshot("Host");
    server.latest_snapshot().publish(snapshot.clone());

    let identity = paired_client_identity(&store, "Snapshot Tester", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();

    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Snapshot Tester".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;

    let event = recv_event(&mut recv, &mut decoder)
        .await
        .expect("server must reply with Welcome");
    match event {
        Event::Welcome {
            snapshot: received, ..
        } => assert_eq!(
            received, snapshot,
            "Welcome must carry the published snapshot"
        ),
        other => panic!("expected Welcome, got {other:?}"),
    }

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn broadcast_alert_updated_delta_reaches_every_connected_client() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());

    let identity_a = paired_client_identity(&store, "Client A", ClientKind::Desktop);
    let (endpoint_a, connection_a) = connect(loopback_addr(&server), &identity_a).await;
    let (mut send_a, mut recv_a) = connection_a.open_bi().await.expect("open stream a");
    let mut decoder_a = FrameDecoder::new();
    send_command(
        &mut send_a,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Client A".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv_a, &mut decoder_a).await,
        Some(Event::Welcome { .. })
    ));
    // spec/03 §3.2, TODO M4.14: consume the `Event::ReplayConfig` that
    // follows every `Welcome` before reading the broadcast delta below.
    assert!(matches!(
        recv_event(&mut recv_a, &mut decoder_a).await,
        Some(Event::ReplayConfig { .. })
    ));

    let identity_b = paired_client_identity(&store, "Client B", ClientKind::Desktop);
    let (endpoint_b, connection_b) = connect(loopback_addr(&server), &identity_b).await;
    let (mut send_b, mut recv_b) = connection_b.open_bi().await.expect("open stream b");
    let mut decoder_b = FrameDecoder::new();
    send_command(
        &mut send_b,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Client B".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv_b, &mut decoder_b).await,
        Some(Event::Welcome { .. })
    ));
    assert!(matches!(
        recv_event(&mut recv_b, &mut decoder_b).await,
        Some(Event::ReplayConfig { .. })
    ));

    let alert = AlertEvent::new(
        1,
        AlertKind::Peak,
        3,
        1_000,
        -0.5,
        TimeRange::new(0, 1),
        LikelyCause::Unknown,
        AlertStatus::Acked { by: "local".into() },
    );
    let delta =
        StateDelta::encode(&DeltaPayload::AlertUpdated(alert.clone())).expect("encode delta");
    server.registry().broadcast_event(Event::Delta(delta));

    let received_a = recv_event(&mut recv_a, &mut decoder_a)
        .await
        .expect("client A must receive the broadcast delta");
    match received_a {
        Event::Delta(delta) => match delta.decode().expect("decode delta") {
            DeltaPayload::AlertUpdated(received) => assert_eq!(received, alert),
            other => panic!("expected AlertUpdated, got {other:?}"),
        },
        other => panic!("expected Delta, got {other:?}"),
    }
    let received_b = recv_event(&mut recv_b, &mut decoder_b)
        .await
        .expect("client B must receive the broadcast delta too");
    assert!(matches!(received_b, Event::Delta(_)));

    drop((send_a, recv_a, send_b, recv_b));
    endpoint_a.close(0u32.into(), b"test done");
    endpoint_b.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn client_session_mirror_reflects_welcome_then_a_subsequent_delta() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let initial = sample_snapshot("Host");
    server.latest_snapshot().publish(initial.clone());

    let identity = paired_client_identity(&store, "Mirror Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Mirror Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    assert!(matches!(state, ClientSessionState::Connected { .. }));

    // The mirror is seeded a beat after `Connected` is published (`run`'s
    // own ordering) -- poll rather than assert immediately.
    wait_until(TEST_TIMEOUT, || {
        session
            .mirror()
            .is_some_and(|m| !m.snapshot.channels.is_empty())
    })
    .await;
    let mirror = session.mirror().expect("mirror seeded after Welcome");
    assert_eq!(mirror.snapshot, initial);
    assert!(!mirror.desynced);

    let renamed = ChannelSnapshot::new(1, "Renamed".into(), CheckState::Unchecked);
    let delta = StateDelta::encode(&DeltaPayload::ChannelUpdated(renamed)).expect("encode delta");
    server.registry().broadcast_event(Event::Delta(delta));

    wait_until(TEST_TIMEOUT, || {
        session.mirror().is_some_and(|m| {
            m.snapshot.channels.first().map(|c| c.name.as_str()) == Some("Renamed")
        })
    })
    .await;

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn client_mirror_hash_matches_server_hash_for_the_same_state() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let snapshot = sample_snapshot("Host");
    server.latest_snapshot().publish(snapshot.clone());

    let identity = paired_client_identity(&store, "Hash Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Hash Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    wait_until(TEST_TIMEOUT, || {
        session
            .mirror()
            .is_some_and(|m| !m.snapshot.channels.is_empty())
    })
    .await;

    let server_hash = mictrace_core::wire::state_hash(&snapshot);
    let delta = StateDelta::encode(&DeltaPayload::StateHash(server_hash)).expect("encode delta");
    server.registry().broadcast_event(Event::Delta(delta));

    // No event to await for "the delta was processed" beyond the hash
    // check itself succeeding -- a brief fixed wait, same convention as
    // `client_session_wrong_code_then_exhausted_reaches_failed`'s "give the
    // server a moment to process."
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mirror = session.mirror().expect("mirror present");
    assert!(!mirror.desynced, "matching hash must not flag a desync");
    assert_eq!(
        mictrace_core::wire::state_hash(&mirror.snapshot),
        server_hash
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

#[tokio::test]
async fn a_state_hash_mismatch_sets_the_mirrors_desynced_flag() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let snapshot = sample_snapshot("Host");
    server.latest_snapshot().publish(snapshot.clone());

    let identity = paired_client_identity(&store, "Desync Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Desync Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    wait_until(TEST_TIMEOUT, || {
        session
            .mirror()
            .is_some_and(|m| !m.snapshot.channels.is_empty())
    })
    .await;

    // A hash for a state that is deliberately *not* what Welcome actually
    // sent -- simulates the client's mirror having drifted from the
    // server's real state (a dropped delta, a bug, ...).
    let different = sample_snapshot("Something Else");
    let wrong_hash = mictrace_core::wire::state_hash(&different);
    let delta = StateDelta::encode(&DeltaPayload::StateHash(wrong_hash)).expect("encode delta");
    server.registry().broadcast_event(Event::Delta(delta));

    wait_until(TEST_TIMEOUT, || {
        session.mirror().is_some_and(|m| m.desynced)
    })
    .await;
    assert!(session.mirror().expect("mirror present").desynced);

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- M4.7 clock-sync / meters+timeline broadcast loopback tests ------------
//
// Same "nothing mocked out below the synthetic input signal" convention as
// the M4.6 audio test above: a real `engine_thread::spawn` tick thread,
// wired into a real `NetworkServer` (this time with its real `EngineClock`
// as the `ClockSource`, not `PlaceholderClock`) and the meters/timeline
// broadcast task, received by a real `ClientSession`.

#[tokio::test]
async fn meters_and_timeline_broadcast_reach_a_connected_client_session() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Meters Tester", ClientKind::Desktop);

    // A loud, sustained tone so the meter/timeline rows this test waits for
    // are non-silent -- same signal shape as the M4.6 audio test's.
    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (
        engine_handle,
        meters,
        _,
        _,
        _,
        waveforms,
        _,
        timeline,
        engine_clock,
        _drift_stats,
        latest_ltc,
    ) = mictrace_server::engine_thread::spawn(
        device_rings,
        patch,
        1,
        output,
        48_000,
        block_len,
        mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
        mictrace_server::engine_thread::SharedSelection::default(),
        vec![],
        mictrace_server::engine_thread::TransportControl::default(),
        audio_taps.clone(),
        mictrace_server::engine_thread::SharedLtcControl::default(),
        mictrace_server::engine_thread::SharedFrozenClip::default(),
    );

    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock);
    let server = start_test_server_without_session(store.clone());
    // The T3 broadcast task (TODO M4.7 + M4.12) starts at attach.
    server.attach_session(
        SessionInputs {
            meters,
            timeline,
            waveforms,
            ltc: latest_ltc,
            ..stub_session_inputs(audio_taps, clock, Vec::new(), 300)
        },
        StateSnapshot::default(),
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Meters Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    // Meters: ~30 Hz, so a bounded wait well under a second should already
    // see one -- generous relative to that for a loaded CI box.
    let network_meters = session.network_meters();
    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut got_meters = None;
    while got_meters.is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        got_meters = network_meters.snapshot();
    }
    let snapshot = got_meters.expect("expected a MeterBatch datagram within the timeout");
    assert!(
        !snapshot.batch.frames.is_empty(),
        "expected at least one channel's meter frame"
    );
    assert!(
        snapshot.clock > 0,
        "expected a nonzero server-clock timestamp, got {}",
        snapshot.clock
    );

    // The clock must keep advancing across successive broadcasts, not sit
    // frozen at whatever the first one happened to read (spec/03 §3.5's
    // "universal timestamp" is the live engine clock, not a snapshot of it).
    let first_clock = snapshot.clock;
    let mut second_clock = first_clock;
    let deadline = Instant::now() + TEST_TIMEOUT;
    while second_clock <= first_clock && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Some(s) = network_meters.snapshot() {
            second_clock = s.clock;
        }
    }
    assert!(
        second_clock > first_clock,
        "meters clock should keep advancing, stayed at {first_clock}"
    );

    // Timeline: 1 Hz, spec/03 §3.2 -- a generous bound past that cadence.
    // Waits specifically for a row with a nonzero `clock` -- i.e. one that
    // actually arrived via a live `TIMELINE` datagram, not the one-shot
    // `HistoryBackfill` (TODO M4.15) that also populates this ring right at
    // connect time: a backfilled row's `clock` is always `0` (`Network
    // Timeline::merge_backfill`'s own doc comment -- the wire's
    // `TimelineHistoryPoint` carries no per-point clock), so `rows[0]`
    // alone is no longer a reliable "a real datagram landed" signal now
    // that backfill can populate the ring first.
    let network_timeline = session.network_timeline();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut rows = Vec::new();
    let mut live_row = None;
    while live_row.is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        network_timeline.snapshot_channel(0, &mut rows);
        live_row = rows.iter().find(|r| r.clock > 0).copied();
    }
    let live_row = live_row.expect("expected a live TIMELINE datagram (nonzero clock) within ~2s");
    assert!(
        live_row.clock > 0,
        "expected a nonzero server-clock timestamp on the timeline row"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

/// TODO M4.12, spec/03 §3.2 "Waveform streaming": same real
/// `engine_thread` + `NetworkServer` + `attach_session` +
/// `ClientSession` rig as
/// `meters_and_timeline_broadcast_reach_a_connected_client_session` above,
/// this time confirming the client's received `NetworkWaveforms` columns
/// are index-aligned with the server's own `LatestWaveforms` end (allowing
/// for the small in-flight lag a real network hop introduces — the client
/// must never read as *ahead* of the server, only a little behind) and
/// carry real, non-silent audio.
#[tokio::test]
async fn waveform_broadcast_reaches_a_connected_client_session_index_aligned() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Waveform Tester", ClientKind::Desktop);

    // A loud, sustained tone -- same signal shape as the meters/timeline
    // test's, so received columns are non-silent.
    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (
        engine_handle,
        meters,
        _,
        _,
        _,
        waveforms,
        _,
        timeline,
        engine_clock,
        _drift_stats,
        latest_ltc,
    ) = mictrace_server::engine_thread::spawn(
        device_rings,
        patch,
        1,
        output,
        48_000,
        block_len,
        mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
        mictrace_server::engine_thread::SharedSelection::default(),
        vec![],
        mictrace_server::engine_thread::TransportControl::default(),
        audio_taps.clone(),
        mictrace_server::engine_thread::SharedLtcControl::default(),
        mictrace_server::engine_thread::SharedFrozenClip::default(),
    );

    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock);
    let server = start_test_server_without_session(store.clone());
    server.attach_session(
        SessionInputs {
            meters,
            timeline,
            waveforms: waveforms.clone(),
            ltc: latest_ltc,
            ..stub_session_inputs(audio_taps, clock, Vec::new(), 300)
        },
        StateSnapshot::default(),
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Waveform Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    let network_waveforms = session.network_waveforms();
    let mut columns = Vec::new();
    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut client_end = 0u64;
    while client_end == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        client_end = network_waveforms.snapshot_channel(0, &mut columns);
    }
    assert!(
        client_end > 0,
        "expected waveform columns within the timeout"
    );

    // Index alignment: the client's absolute column index must never read
    // ahead of the server's own `LatestWaveforms` end, and shouldn't lag it
    // by more than a generous few seconds' worth of columns (60 col/s) even
    // on a loaded CI box.
    let mut server_out = Vec::new();
    let server_end = waveforms.snapshot_channel(0, &mut server_out);
    assert!(
        client_end <= server_end,
        "client end {client_end} must never be ahead of the server's own end {server_end}"
    );
    assert!(
        server_end.saturating_sub(client_end) < 600,
        "client end {client_end} fell too far behind server end {server_end}"
    );

    // Confirms this is real synthesized-tone data, not just the ring's
    // default-initialized silent baseline.
    assert!(
        columns.iter().any(|c| c.max - c.min > 0.01),
        "expected at least one non-silent waveform column"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

/// spec/03 §3.2: "no clients connected" is the cheap check the broadcast
/// loop gates both cadences on (`net::broadcast`'s own doc comment) — a
/// live registry-emptiness assertion is `ClientRegistry`'s own unit-test
/// coverage (`net::registry::tests::new_registry_is_empty` and
/// `broadcast_datagram_on_an_empty_registry_is_a_harmless_no_op`); spinning
/// up a whole server here just to prove *this* task's loop never panics
/// with nobody connected would be redundant with those, so this loopback
/// suite doesn't duplicate it — doc-noted per the task's own "test the
/// cheap check if feasible, else doc" allowance.
#[test]
fn no_clients_connected_broadcast_skip_check_is_covered_by_registry_unit_tests() {
    // Intentionally empty -- see this test's own doc comment.
}

#[tokio::test]
async fn audio_datagram_clock_is_monotonic_and_advances_about_one_frame_per_send() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Clock Tester", ClientKind::Desktop);

    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (engine_handle, .., engine_clock, _drift_stats, _latest_ltc) =
        mictrace_server::engine_thread::spawn(
            device_rings,
            patch,
            1,
            output,
            48_000,
            block_len,
            mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
            mictrace_server::engine_thread::SharedSelection::default(),
            vec![],
            mictrace_server::engine_thread::TransportControl::default(),
            audio_taps.clone(),
            mictrace_server::engine_thread::SharedLtcControl::default(),
            mictrace_server::engine_thread::SharedFrozenClip::default(),
        );

    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock);
    let server = start_test_server_with_audio_taps_and_clock(store.clone(), audio_taps, clock);

    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Clock Tester".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    let mut decoder = FrameDecoder::new();
    let welcome = recv_event(&mut recv, &mut decoder).await;
    assert!(matches!(welcome, Some(Event::Welcome { .. })));

    let client_id = wait_for_registered_client(&server).await;
    server
        .audio_taps()
        .expect("session attached")
        .set_listen(client_id, &mictrace_proto::ListenSelection::solo(0));

    // Collect a run of consecutive AUDIO datagram clocks. Anything read
    // while `header.clock == 0` is still inside `audio_encode::run`'s
    // documented startup `saturating_sub` clamp region (right after the
    // tick thread starts, before the shared clock has advanced past one
    // frame's worth of samples) -- skipped rather than treated as the real
    // sequence start.
    let mut clocks: Vec<u64> = Vec::new();
    let deadline = Instant::now() + TEST_TIMEOUT;
    while clocks.len() < 20 && Instant::now() < deadline {
        let datagram = tokio::time::timeout(TEST_TIMEOUT, connection.read_datagram())
            .await
            .expect("read_datagram must not hang")
            .expect("datagram read must not error");
        let (header, _payload) = decode_datagram(&datagram).expect("decode datagram header");
        if header.kind != datagram_kind::AUDIO || header.clock == 0 {
            continue;
        }
        clocks.push(header.clock);
    }
    assert!(
        clocks.len() >= 10,
        "expected a steady run of AUDIO datagrams, got {}",
        clocks.len()
    );

    // Monotone nondecreasing across frames (spec/03 §3.2's jitter-buffer
    // ordering depends on this).
    for pair in clocks.windows(2) {
        assert!(
            pair[1] >= pair[0],
            "audio datagram clock went backwards: {pair:?}"
        );
    }

    // Advances ~960 samples/frame (`audio_codec::FRAME_SAMPLES`) on average
    // in steady state -- a generous tolerance either side, since this is
    // real tick-thread scheduling, not a fixed-rate simulator.
    let deltas: Vec<i64> = clocks
        .windows(2)
        .map(|w| w[1] as i64 - w[0] as i64)
        .collect();
    let avg_delta = deltas.iter().sum::<i64>() as f64 / deltas.len() as f64;
    assert!(
        (avg_delta - mictrace_server::audio_codec::FRAME_SAMPLES as f64).abs() < 200.0,
        "expected ~{} samples/frame on average, got {avg_delta}",
        mictrace_server::audio_codec::FRAME_SAMPLES
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

// --- M4.8 reconnect-supervisor loopback tests (spec/03 §3.7, spec/07 §M4) -
//
// These simulate "server restart" the same way spec/03 §3.7 describes it:
// shut a `NetworkServer` down and spawn a brand-new one bound to the exact
// same port, reusing the exact same `ServerIdentity` (so the client's
// TOFU-pinned fingerprint still matches — spec/03 §3.1's "known fingerprint
// ⇒ straight to Welcome") and the same `PairedClientsStore` (so the
// reconnect is silent, no re-pairing prompt).

/// Mirrors `command_inbox`/`dispatch_listen`'s real production wiring
/// (`mictrace-desktop::app::MictraceApp::dispatch_listen`) since this test
/// crate has no `MictraceApp` of its own to drive that chokepoint: drains
/// whatever `Command`s have arrived for `server` and applies any
/// `Command::Listen` straight onto its `ClientAudioTaps`, exactly like the
/// real desktop app's `drain_inbound_commands` -> `dispatch_command` ->
/// `dispatch_listen` chain does.
fn apply_inbound_listen_commands(server: &NetworkServer) {
    for (client_id, command) in server.command_inbox().drain() {
        if let Command::Listen(selection) = command {
            server
                .audio_taps()
                .expect("session attached")
                .set_listen(client_id, &selection);
        }
    }
}

/// The core TODO M4.8 / spec/07 §M4 acceptance: a client connected to a
/// server that goes away (simulated restart: shut down, respawn a fresh
/// `NetworkServer` on the identical port + identity) reaches `Connected`
/// again well within the spec's "< 3 s" bound, and the *server-side* tap's
/// `ListenSelection` — which only a real client resend after the fresh
/// `Welcome` can have repopulated, since the restarted server's own
/// `ClientAudioTaps` starts out completely empty — matches what the
/// operator had selected before the outage (TODO M4.8's "restore
/// selection" design decision).
#[tokio::test]
async fn reconnect_after_server_restart_reaches_connected_and_restores_selection() {
    let identity = fresh_identity().expect("build test identity");
    let store = PairedClientsStore::load_or_default_at(None);
    let client_identity = fresh_client_identity();
    store.pair(
        client_identity.fingerprint_hex(),
        "Reconnect Tester".to_string(),
        ClientKind::Desktop,
    );

    let clock: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    let server1 = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        store.clone(),
    )
    .expect("server1 must bind on an OS-chosen ephemeral port");
    server1.attach_session(
        stub_session_inputs(ClientAudioTaps::new(240), clock, Vec::new(), 300),
        StateSnapshot::default(),
    );
    let port = server1.local_addr().port();

    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(&server1),
        client_identity,
        verifier,
        Some(tofu_store),
        "Reconnect Tester".into(),
        Some("Test Server".into()),
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;

    // Operator picks a solo selection before the outage.
    let selection = mictrace_proto::ListenSelection::solo(11);
    session.send_command(Command::Listen(selection.clone()));
    let client1_id = wait_for_registered_client(&server1).await;
    wait_until(TEST_TIMEOUT, || {
        apply_inbound_listen_commands(&server1);
        server1
            .audio_taps()
            .expect("session attached")
            .listen_selection(client1_id)
            == Some(selection.clone())
    })
    .await;

    // "Server restart": tear the old one down, bring up a fresh
    // `NetworkServer` on the *same* port and identity (`server1.shutdown()`
    // closes with `SERVER_SHUTDOWN` = close code 0 -- spec/03 §3.7's
    // restart signal, TODO M4.8's `is_terminal_close_code`'s retryable
    // case). The restarted server's `ClientAudioTaps` is deliberately a
    // brand-new, empty one -- exactly what a real process restart would
    // produce -- so the selection assertion below can only pass if the
    // client actually resent `Command::Listen` after reconnecting, not
    // because some old in-memory state survived.
    let restart_started = Instant::now();
    tokio::task::spawn_blocking(move || server1.shutdown())
        .await
        .expect("server1 shutdown must not panic");

    let clock2: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    let server2 = NetworkServer::spawn(
        NetworkConfig {
            port,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        store,
    )
    .expect("server2 must rebind the same port");
    server2.attach_session(
        stub_session_inputs(ClientAudioTaps::new(240), clock2, Vec::new(), 300),
        StateSnapshot::default(),
    );

    // Generous relative to spec/07 §M4's "< 3 s" acceptance -- CI boxes can
    // be slow, and this is a real backoff (250 ms) + a real QUIC handshake,
    // not a zero-cost simulation. The actual elapsed time is logged either
    // way so a real run's number is visible.
    let state = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = session.state();
            if matches!(
                state,
                ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
            ) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("client session must reach Connected or Failed within 5s of the server restart");
    let elapsed = restart_started.elapsed();
    println!("M4.8 reconnect: reached {state:?} in {elapsed:?} after server restart");
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected the client to reconnect after the server restart, got {state:?} after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "reconnect took {elapsed:?}, expected well under spec/07 §M4's 3s (5s hard CI bound)"
    );

    // The restore-selection acceptance: the server-side tap only has this
    // because the client resent `Command::Listen` right after the new
    // `Welcome` (`run_once`'s doc comment) -- `server2`'s taps started
    // empty.
    let client2_id = wait_for_registered_client(&server2).await;
    wait_until(TEST_TIMEOUT, || {
        apply_inbound_listen_commands(&server2);
        server2
            .audio_taps()
            .expect("session attached")
            .listen_selection(client2_id)
            == Some(selection.clone())
    })
    .await;

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server2.shutdown())
        .await
        .expect("server2 shutdown must not panic");
}

/// TODO M4.8/M4.12's epoch-reset design decision: a fresh `Welcome` (a
/// reconnect included) clears `NetworkMeters`/`NetworkTimeline`/
/// `NetworkWaveforms`/the clock estimator so stale pre-restart data can
/// never be mistaken for the new epoch's. Feeds real meter/timeline/
/// waveform data to the client before the restart (via a real
/// `engine_thread` + `attach_session`, same rig
/// `meters_and_timeline_broadcast_reach_a_connected_client_session` uses),
/// confirms it actually arrived, then restarts the server *without* wiring
/// up a new broadcast task on the second one — so if the reset didn't
/// happen, the pre-restart snapshot/rows/columns would still be sitting
/// there after reconnecting; if it did, they read empty until something new
/// arrives (which, in this test, never does).
#[tokio::test]
async fn reconnect_resets_meters_timeline_and_clock_estimator_to_a_fresh_epoch() {
    let identity = fresh_identity().expect("build test identity");
    let store = PairedClientsStore::load_or_default_at(None);
    let client_identity = fresh_client_identity();
    store.pair(
        client_identity.fingerprint_hex(),
        "Epoch Tester".to_string(),
        ClientKind::Desktop,
    );
    let port_hint_store = store.clone();

    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (
        engine_handle,
        meters,
        _,
        _,
        _,
        waveforms,
        _,
        timeline,
        engine_clock,
        _drift_stats,
        latest_ltc,
    ) = mictrace_server::engine_thread::spawn(
        device_rings,
        patch,
        1,
        output,
        48_000,
        block_len,
        mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
        mictrace_server::engine_thread::SharedSelection::default(),
        vec![],
        mictrace_server::engine_thread::TransportControl::default(),
        audio_taps.clone(),
        mictrace_server::engine_thread::SharedLtcControl::default(),
        mictrace_server::engine_thread::SharedFrozenClip::default(),
    );
    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock);
    let server1 = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        port_hint_store,
    )
    .expect("server1 must bind on an OS-chosen ephemeral port");
    let port = server1.local_addr().port();
    server1.attach_session(
        SessionInputs {
            meters,
            timeline,
            waveforms,
            ltc: latest_ltc,
            ..stub_session_inputs(audio_taps, clock, Vec::new(), 300)
        },
        StateSnapshot::default(),
    );

    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(&server1),
        client_identity,
        verifier,
        Some(tofu_store),
        "Epoch Tester".into(),
        Some("Test Server".into()),
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;

    // Confirm real pre-restart data actually landed, so the post-restart
    // "must be empty" assertions below prove a reset happened rather than
    // "nothing ever arrived in the first place."
    let network_meters = session.network_meters();
    wait_until(TEST_TIMEOUT, || network_meters.snapshot().is_some()).await;
    let network_timeline = session.network_timeline();
    let mut rows = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while rows.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        network_timeline.snapshot_channel(0, &mut rows);
    }
    assert!(
        !rows.is_empty(),
        "expected pre-restart timeline data to have arrived"
    );
    let network_waveforms = session.network_waveforms();
    let mut columns = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while network_waveforms.snapshot_channel(0, &mut columns) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_ne!(
        network_waveforms.snapshot_channel(0, &mut columns),
        0,
        "expected pre-restart waveform columns to have arrived"
    );
    let clock_sync = session.clock_sync();
    wait_until(TEST_TIMEOUT, || clock_sync.rtt_stats().is_some()).await;

    engine_handle.stop();
    tokio::task::spawn_blocking(move || server1.shutdown())
        .await
        .expect("server1 shutdown must not panic");

    let server2 = NetworkServer::spawn(
        NetworkConfig {
            port,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        store,
    )
    .expect("server2 must rebind the same port");
    // Deliberately no `attach_session` on `server2` (it was never given
    // meter/timeline handles) -- see this test's own doc comment.

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;

    // Epoch reset assertions (TODO M4.8): the pre-restart data must be
    // gone, not just "not yet refreshed."
    assert_eq!(
        session.network_meters().snapshot(),
        None,
        "a fresh Welcome must reset NetworkMeters, not carry the previous epoch's snapshot forward"
    );
    let mut rows_after: Vec<mictrace_server::net::client_audio::TimelineRow> = Vec::new();
    session
        .network_timeline()
        .snapshot_channel(0, &mut rows_after);
    assert!(
        rows_after.is_empty(),
        "a fresh Welcome must reset NetworkTimeline, not carry the previous epoch's rows forward"
    );
    let mut columns_after = Vec::new();
    assert_eq!(
        session
            .network_waveforms()
            .snapshot_channel(0, &mut columns_after),
        0,
        "a fresh Welcome must reset NetworkWaveforms, not carry the previous epoch's columns forward"
    );
    assert!(columns_after.is_empty());
    // The clock estimator's reset (`ClockSync::reset`, called from the same
    // `run_once` epoch-reset block as the two assertions above) is *not*
    // asserted here as "still None" -- `tokio::time::interval`'s first
    // `tick()` resolves immediately rather than after a full
    // `HEARTBEAT_INTERVAL`, so by the time this test's polling loop
    // observes `Connected` again, `connected_loop` has very likely already
    // sent the new connection's first `Ping` and gotten a sub-millisecond
    // loopback `Pong` back -- there's no reliably observable "still None"
    // window to assert on from outside. The reset itself is unit-tested
    // directly in `client_session.rs` (`clock_sync_reset_...`), and
    // `ClockEstimator`'s own extensive unit suite (`clock_sync.rs`) covers
    // that a fresh estimator's first sample is a "fast start," never
    // blended against a stale prior anchor.

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server2.shutdown())
        .await
        .expect("server2 shutdown must not panic");
}

/// spec/03 §3.7 + TODO M4.8: an operator-initiated Disconnect (dropping the
/// `ClientSession`) must never trigger the reconnect supervisor -- unlike
/// every other connection-end reason, this one is deliberate. Proven from
/// the server side (the only side left to observe once the session itself
/// is gone): the client never reappears in the registry after the drop.
#[tokio::test]
async fn operator_disconnect_does_not_reconnect() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Disconnect Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Disconnect Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    wait_for_registered_client(&server).await;

    // Operator disconnect.
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");

    // The server's own connection task needs a moment to notice the closed
    // connection and remove its registry entry -- wait for that first...
    wait_until(TEST_TIMEOUT, || server.registry().snapshot().is_empty()).await;
    // ...then give a would-be reconnect attempt (a real one would take at
    // least the 250ms initial backoff plus a QUIC handshake) generous time
    // to have happened if the supervisor were (incorrectly) still running,
    // and confirm the registry stayed empty the whole time.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        server.registry().snapshot().is_empty(),
        "an operator Disconnect must never reconnect"
    );

    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// TODO M4.8's terminal-refusal case: a client revoked while connected
/// (spec/03 §3.1's "the server also proactively closes a revoked client's
/// live connection... close code REVOKED = 4") must land `Failed`, not
/// loop forever retrying against a server that will only ever refuse it.
#[tokio::test]
async fn revoked_while_connected_reconnect_lands_failed_not_reconnecting() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = fresh_client_identity();
    let fingerprint = identity.fingerprint_hex();
    store.pair(
        fingerprint.clone(),
        "Revoked Tester".to_string(),
        ClientKind::Desktop,
    );
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Revoked Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;

    // Revoke + proactively close the live connection (spec/03 §3.1's
    // revoke-while-connected path, `ClientRegistry::close_by_fingerprint`).
    store.revoke(&fingerprint);
    server.registry().close_by_fingerprint(
        &fingerprint,
        mictrace_server::net::connection::close_code::REVOKED,
        b"revoked",
    );

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Failed { .. } | ClientSessionState::Reconnecting { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Failed { .. }),
        "a revoked client must land Failed, not enter Reconnecting; got {state:?}"
    );
    if let ClientSessionState::Failed { reason } = &state {
        assert!(reason.contains("revoked"), "got reason: {reason}");
    }

    // Confirm it stays Failed (never flips to Reconnecting behind our
    // back) over a window a real reconnect attempt would have used.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(session.state(), ClientSessionState::Failed { .. }));

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- M4.9 permission enforcement (spec/03 §3.6) ----------------------------
//
// The actual mutation-prevention half of enforcement lives in
// `mictrace-desktop::MictraceApp::dispatch_command` (outside this crate,
// which owns no application state to mutate) — its own unit tests cover
// that a `Client`-origin command whose permissions can't be resolved is
// denied without mutating state, and that a `Server` origin always bypasses
// the gate. What belongs here, over a real QUIC connection, is everything
// `dispatch_command`'s M4.9 gate is built out of: resolving a connected
// client's *live* fingerprint from the registry, looking that fingerprint
// up in the paired store fresh on every check (never cached), the pure
// allow/deny decision (`net::permissions::check`) against real `Permissions`
// values, and `Event::Denied` actually reaching a real client over the wire.

/// `ClientRegistry::fingerprint_of` (TODO M4.9) resolves a live connection's
/// TLS-certificate fingerprint back out — the exact lookup
/// `mictrace-desktop`'s permission gate performs for a `CommandOrigin::
/// Client(id)` before consulting the paired store.
#[tokio::test]
async fn registry_fingerprint_of_resolves_a_connected_clients_paired_fingerprint() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Test Desktop", ClientKind::Desktop);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Test Desktop".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::Welcome { .. })
    ));

    let id = wait_for_registered_client(&server).await;
    assert_eq!(
        server.registry().fingerprint_of(id),
        Some(identity.fingerprint_hex())
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The exact resolution chain `dispatch_command`'s M4.9 gate performs for a
/// connected, paired client: `ClientId` -> live registry fingerprint ->
/// `PairedClientsStore` lookup -> `permissions::check`. An iOS client's
/// spec/03 §3.6 default (`listen+mark`, no `edit`) must deny `EditChannel`
/// and allow `AckAlert`.
#[tokio::test]
async fn permission_check_resolves_live_from_the_paired_store_for_a_connected_client() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "iOS Remote", ClientKind::Ios);
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "iOS Remote".into(),
            kind: ClientKind::Ios,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::Welcome { .. })
    ));

    let id = wait_for_registered_client(&server).await;
    let fingerprint = server
        .registry()
        .fingerprint_of(id)
        .expect("client must be registered");
    let client_permissions = store.get(&fingerprint).map(|c| c.permissions);

    let edit_channel = Command::EditChannel {
        channel: 0,
        patch: ChannelPatch::new(Some("renamed".into())),
    };
    let ack_alert = Command::AckAlert {
        alert: 1,
        verdict: AckVerdict::Ack,
    };
    assert_eq!(
        permissions::check(client_permissions.as_ref(), &edit_channel),
        Err(DeniedPermission::Edit),
        "iOS's default permissions have no edit"
    );
    assert_eq!(
        permissions::check(client_permissions.as_ref(), &ack_alert),
        Ok(()),
        "iOS's default permissions do have mark"
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// TODO M4.9's design decision: an operator's Settings→Network permission
/// edit "takes effect on the very next command," never cached — proven
/// here by calling `permissions::check` against the paired store's live
/// answer before and after a `set_permissions` edit, exactly as
/// `dispatch_command`'s gate does on every single dispatch (a fresh
/// `PairedClientsStore::get` call, not a value captured at connect time).
#[test]
fn operator_permission_edit_takes_effect_on_the_very_next_check() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = fresh_client_identity();
    let fingerprint = identity.fingerprint_hex();
    // Desktop default: listen+mark+edit.
    store.pair(fingerprint.clone(), "Desk".into(), ClientKind::Desktop);

    let ack_alert = Command::AckAlert {
        alert: 1,
        verdict: AckVerdict::Ack,
    };
    let before = store.get(&fingerprint).map(|c| c.permissions);
    assert_eq!(permissions::check(before.as_ref(), &ack_alert), Ok(()));

    // The operator flips `mark` off from Settings→Network mid-session.
    store.set_permissions(&fingerprint, false, true);
    let after = store.get(&fingerprint).map(|c| c.permissions);
    assert_eq!(
        permissions::check(after.as_ref(), &ack_alert),
        Err(DeniedPermission::Mark),
        "the very next check must see the edit -- nothing caches the old value"
    );
}

/// spec/03 §3.1's revoke-while-connected race, from the permission-gate's
/// side: revoking without also proactively closing the live connection
/// (`ClientRegistry::close_by_fingerprint`, a separate call the caller may
/// or may not make — `PairedClientsStore::revoke`'s own doc comment) still
/// leaves the connection resolvable in the registry, but the paired store no
/// longer has an entry for it at all. `dispatch_command`'s gate must treat
/// that as deny-everything-above-listen, matching TODO M4.9's design
/// decision.
#[tokio::test]
async fn revoked_mid_session_fingerprint_denies_every_command_above_listen_level() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Soon Revoked", ClientKind::Desktop);
    let fingerprint = identity.fingerprint_hex();
    let (endpoint, connection) = connect(loopback_addr(&server), &identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Soon Revoked".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::Welcome { .. })
    ));
    let id = wait_for_registered_client(&server).await;

    // Revoke without proactively closing the live connection.
    store.revoke(&fingerprint);
    assert_eq!(
        server.registry().fingerprint_of(id),
        Some(fingerprint.clone()),
        "the connection itself is still live in the registry"
    );
    assert!(
        store.get(&fingerprint).is_none(),
        "but the paired store no longer has this fingerprint at all"
    );

    let client_permissions = store.get(&fingerprint).map(|c| c.permissions);
    assert_eq!(
        permissions::check(
            client_permissions.as_ref(),
            &Command::AckAlert {
                alert: 1,
                verdict: AckVerdict::Ack,
            }
        ),
        Err(DeniedPermission::Mark)
    );
    assert_eq!(
        permissions::check(
            client_permissions.as_ref(),
            &Command::EditChannel {
                channel: 0,
                patch: ChannelPatch::new(Some("x".into())),
            }
        ),
        Err(DeniedPermission::Edit)
    );
    // Listen-level commands are never denied, revoked or not.
    assert_eq!(
        permissions::check(client_permissions.as_ref(), &Command::Ping { t: 0 }),
        Ok(())
    );

    drop((send, recv));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The full client-side wire path for TODO M4.9's `Event::Denied`: a real
/// `ClientSession`, connected over real QUIC, receives it and surfaces it
/// through `ClientSession::denial_state()` — the message, the incremented
/// count, and the affected affordance flipping to disallowed while the
/// other one stays untouched.
#[tokio::test]
async fn a_real_client_session_surfaces_a_server_sent_denied_event_in_its_denial_state() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let identity = paired_client_identity(&store, "Denied Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        verifier,
        Some(tofu_store),
        "Denied Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    let id = wait_for_registered_client(&server).await;

    let detail =
        "marking faults requires the mark permission — ask the server operator".to_string();
    server
        .registry()
        .send_event(
            id,
            Event::Denied {
                permission: DeniedPermission::Mark,
                detail: detail.clone(),
            },
        )
        .expect("send Denied to a connected client");

    wait_until(TEST_TIMEOUT, || session.denial_state().denial_count == 1).await;
    let denial = session.denial_state();
    assert_eq!(denial.last_message.as_deref(), Some(detail.as_str()));
    assert!(!denial.mark_allowed(), "the mark denial must disable it");
    assert!(
        denial.edit_allowed(),
        "an edit denial never happened, must stay allowed"
    );

    // The connection is otherwise untouched -- `Event::Denied` never closes
    // it (spec/03 §3.6, TODO M4.9: "not a connection-ending refusal").
    assert!(matches!(
        session.state(),
        ClientSessionState::Connected { .. }
    ));

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- M4.15 loopback tests: RequestReplay uni streams + history backfill ----

/// Polls `session.replay_exports()` for `channel`'s completed `ReplayAudio`
/// reply, same bounded-wait convention as this file's other `wait_for_*`
/// helpers — `None` means nothing arrived within [`TEST_TIMEOUT`].
async fn wait_for_replay_export(
    session: &ClientSession,
    channel: mictrace_proto::ChannelId,
) -> Option<mictrace_server::net::client_audio::ReplayAudioResult> {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(result) = session.replay_exports().take(channel) {
            return Some(result);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `NetworkServer::request_replay`'s round trip end to end: a pattern
/// written straight into the server's replay ring (bypassing any engine
/// tick thread — `ReplayWriter::append`/`ReplayReader::open`, the same
/// direct-ring-construction convention `mictrace-engine`'s own replay.rs
/// tests use) arrives at a real `ClientSession` byte-for-byte, and a
/// requested range that runs past the ring's `valid_range` is clamped —
/// the reply's `start`/`samples.len()` reflect the *clamped* truth, not an
/// echo of what was asked for (spec/03 §3.2).
#[tokio::test]
async fn request_replay_round_trip_delivers_clamped_samples_from_the_ring() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Replay Export Tester", ClientKind::Desktop);

    const SAMPLE_RATE: u32 = 48_000;
    const CAPACITY: u64 = SAMPLE_RATE as u64 * 5; // A 5 s ring, filled exactly full below.
    let (mut writer, handle) =
        mictrace_engine::replay::ReplayWriter::create_with_capacity(SAMPLE_RATE, CAPACITY)
            .expect("build test replay ring");
    // A deterministic, non-constant pattern (a repeating ramp) so a
    // byte-for-byte comparison is meaningful, not just "any nonzero data
    // came back."
    let source: Vec<f32> = (0..CAPACITY)
        .map(|i| ((i % 2_000) as f32 / 1_000.0) - 1.0)
        .collect();
    writer.append(&source);
    let expected: Vec<i16> = source[100_000..]
        .iter()
        .map(|&s| mictrace_engine::replay::f32_to_i16(s))
        .collect();

    let reader = mictrace_engine::replay::ReplayReader::open(&handle);
    let server = start_test_server_with_audio_taps_clock_and_replay(
        store.clone(),
        ClientAudioTaps::new(240),
        Arc::new(PlaceholderClock::default()),
        vec![Some(reader)],
        5,
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Replay Export Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );
    let client_id = wait_for_registered_client(&server).await;

    // Requested range runs 60_000 samples past the ring's valid end
    // (240_000) -- clamping must kick in.
    server.request_replay(client_id, 0, 100_000..300_000);

    let result = wait_for_replay_export(&session, 0)
        .await
        .expect("expected a ReplayAudio reply within the timeout");
    assert_eq!(result.channel, 0);
    assert_eq!(result.sample_rate, SAMPLE_RATE);
    assert_eq!(
        result.start, 100_000,
        "start must reflect the clamped truth, not an echo of what was requested"
    );
    assert_eq!(result.samples.len(), expected.len());
    assert_eq!(
        result.samples, expected,
        "received samples must be byte-for-byte the pattern written into the server ring"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// `NetworkServer::send_actor_photo` end to end: the encoded bytes handed to
/// the server arrive at a real `ClientSession`'s `ActorPhotos` store under
/// the id the snapshot named, byte-for-byte, and `mark_requested` stops
/// asking once they have (spec/03 §3.2 "Actor photo transfer").
#[tokio::test]
async fn send_actor_photo_round_trip_delivers_bytes_under_the_requested_id() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Photo Tester", ClientKind::Desktop);
    let server = start_test_server(store.clone());

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Photo Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");
    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );
    let client_id = wait_for_registered_client(&server).await;

    let photos = session.actor_photos();
    assert!(photos.mark_requested(42));
    // Larger than one QUIC packet so the payload really is multi-chunk.
    let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    server.send_actor_photo(client_id, 42, Arc::new(bytes.clone()));

    let deadline = Instant::now() + TEST_TIMEOUT;
    let received = loop {
        if let Some(got) = photos.get(42) {
            break got;
        }
        assert!(Instant::now() < deadline, "no ActorPhoto arrived in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(*received, bytes);
    assert!(
        !photos.mark_requested(42),
        "downloaded ids are never re-requested"
    );
    assert!(photos.get(43).is_none());

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// spec/03 §3.2's "a newer request for the same channel supersedes": a
/// large, slow-to-stream first request is immediately followed by a small
/// second request for the same channel — the client must only ever see the
/// *second* request's result, and even waiting well past when the first
/// (aborted) stream would have finished if it hadn't been canceled, nothing
/// further ever arrives to overwrite it.
#[tokio::test]
async fn request_replay_for_the_same_channel_is_superseded_by_a_newer_request() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Supersede Tester", ClientKind::Desktop);

    const SAMPLE_RATE: u32 = 48_000;
    // A generous 30 s ring for the first (soon-superseded) request -- large
    // enough that streaming it takes many chunked writes, giving the
    // supersede below ample opportunity to actually cancel it mid-flight
    // rather than racing it to completion.
    const CAPACITY: u64 = SAMPLE_RATE as u64 * 30;
    let (mut writer, handle) =
        mictrace_engine::replay::ReplayWriter::create_with_capacity(SAMPLE_RATE, CAPACITY)
            .expect("build test replay ring");
    writer.append(&vec![0.4f32; CAPACITY as usize]);
    let reader = mictrace_engine::replay::ReplayReader::open(&handle);

    let server = start_test_server_with_audio_taps_clock_and_replay(
        store.clone(),
        ClientAudioTaps::new(240),
        Arc::new(PlaceholderClock::default()),
        vec![Some(reader)],
        30,
    );

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Supersede Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );
    let client_id = wait_for_registered_client(&server).await;

    // The whole 30 s ring, then immediately a tiny, distinguishable
    // request for the same channel -- comfortably clear of the ring's
    // oldest edge (`uni_stream::send_replay_audio`'s start-safety-margin
    // doc comment) so this test exercises supersession, not clamping.
    server.request_replay(client_id, 0, 0..CAPACITY);
    server.request_replay(client_id, 0, 500_000..500_480);

    let result = wait_for_replay_export(&session, 0)
        .await
        .expect("expected a ReplayAudio reply within the timeout");
    assert_eq!(result.start, 500_000);
    assert_eq!(
        result.samples.len(),
        480,
        "the superseding (second, smaller) request's range must be what's delivered"
    );

    // Comfortably longer than the aborted first request could plausibly
    // still need to finish streaming its 30 s payload over loopback --
    // nothing further must ever arrive for this channel, proof the first
    // stream was actually canceled rather than merely racing (and losing)
    // against the second.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        session.replay_exports().take(0).is_none(),
        "the superseded request's stream must never complete and overwrite the newer result"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// spec/03 §3.2 "Replay bulk transfer + history backfill": a late-joining
/// client's waveform/timeline rings show pre-connect history immediately,
/// not just whatever a handful of live datagrams happen to deliver after
/// the fact. Proven without relying on timing at all: `net::broadcast`'s
/// `WAVEFORM`/`TIMELINE` arms only ever catch a *newly* connected client up
/// from at-or-near the current live edge (`net::broadcast`'s own "waveform
/// catch-up" doc comment — old, already-elapsed history is explicitly
/// skipped, never replayed), so a low, old absolute index reading non-
/// silent after connect could only have come from the one-shot
/// `HistoryBackfill` this test is exercising, regardless of how long the
/// test waits.
#[tokio::test]
async fn history_backfill_populates_a_late_joining_clients_rings_with_pre_connect_history() {
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = paired_client_identity(&store, "Late Joiner", ClientKind::Desktop);

    let device_rings: Vec<Arc<mictrace_engine::ring::SampleRing>> =
        vec![Arc::new(mictrace_engine::ring::SampleRing::new(1 << 21))];
    for i in 0..960_000u32 {
        let sample = (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.6;
        device_rings[0].push(sample);
    }
    let mut patch = mictrace_core::patch::Patch::new();
    patch.map_one_to_one(1);
    let patch = Arc::new(Mutex::new(patch));
    let output = Arc::new(mictrace_server::capture::OutputRings::new(4096));
    let block_len = 240;
    let audio_taps = ClientAudioTaps::new(block_len);

    let (
        engine_handle,
        meters,
        _,
        _,
        _,
        waveforms,
        _,
        timeline,
        engine_clock,
        _drift_stats,
        latest_ltc,
    ) = mictrace_server::engine_thread::spawn(
        device_rings,
        patch,
        1,
        output,
        48_000,
        block_len,
        mictrace_server::engine_thread::CARD_WAVEFORM_SECS,
        mictrace_server::engine_thread::SharedSelection::default(),
        vec![],
        mictrace_server::engine_thread::TransportControl::default(),
        audio_taps.clone(),
        mictrace_server::engine_thread::SharedLtcControl::default(),
        mictrace_server::engine_thread::SharedFrozenClip::default(),
    );

    let clock: Arc<dyn ClockSource> = Arc::new(engine_clock);
    let server = start_test_server_without_session(store.clone());
    // Attaching the session *before* any client connects is required for a
    // connecting client's first `Welcome` to trigger a real backfill.
    server.attach_session(
        SessionInputs {
            meters,
            timeline,
            waveforms,
            ltc: latest_ltc,
            ..stub_session_inputs(audio_taps, clock, Vec::new(), 300)
        },
        StateSnapshot::default(),
    );

    // Let real history accumulate with nobody connected -- long enough that
    // `net::broadcast`'s WAVEFORM/TIMELINE catch-up would, if it were the
    // only source, jump straight past this and never send it (this test's
    // own doc comment).
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    let session = ClientSession::connect(
        loopback_addr(&server),
        identity,
        Arc::new(resolve_verifier(None, &TofuStore::load_or_default_at(None))),
        None,
        "Late Joiner".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session");

    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected { .. } | ClientSessionState::Failed { .. }
        )
    })
    .await;
    assert!(
        matches!(state, ClientSessionState::Connected { .. }),
        "expected Connected, got {state:?}"
    );

    let network_waveforms = session.network_waveforms();
    let mut columns = Vec::new();
    let deadline = Instant::now() + TEST_TIMEOUT;
    let mut end = 0u64;
    while end == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        end = network_waveforms.snapshot_channel(0, &mut columns);
    }
    assert!(
        end > 0,
        "expected backfilled waveform columns within the timeout"
    );

    // Absolute index 10 is deep in the pre-connect history -- only the
    // one-shot backfill could ever have delivered it (this test's own doc
    // comment).
    let len = columns.len() as u64;
    assert!(
        end > 10,
        "expected the engine to have published well past column 10 before the client ever connected"
    );
    let pos = (10 + len - end) as usize;
    let column = columns[pos];
    assert!(
        column.max - column.min > 0.01,
        "expected non-silent backfilled waveform data at absolute index 10 (pre-connect history)"
    );

    // Same check one level up: a 1 Hz timeline point at absolute index 0
    // (the very first published point, long superseded by the time this
    // client connects -- `net::broadcast`'s TIMELINE arm only ever sends
    // the single *current* row, never a backlog) must also have arrived.
    let network_timeline = session.network_timeline();
    let mut rows = Vec::new();
    network_timeline.snapshot_channel(0, &mut rows);
    let backfilled_zero = rows.iter().find(|r| r.index == 0);
    assert!(
        backfilled_zero.is_some_and(|r| r.point.fd_score > 0.0 || r.point.rms_db > -120.0),
        "expected a non-silent backfilled timeline point at absolute index 0, got {rows:?}"
    );

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
    engine_handle.stop();
}

// --- Mic check multi-client convergence (TODO M5.10, spec/07 §M5) ----------

/// The spec/07 §M5 acceptance gate for M5.10: "mic check by two clients
/// simultaneously stays consistent."
///
/// Two real `ClientSession`s connect over loopback and fire racing
/// mic-check commands — both tap the same channel at once, and one
/// client's taps race the other's group reset. Consistency comes from
/// spec/04 §4.6's server-authoritative pipeline, reproduced here exactly
/// as `mictrace-desktop`'s `dispatch_command` runs it in production: the
/// test drains the server's command inbox in **arrival order** (the single
/// authoritative sequence — however the race actually interleaved on this
/// run), applies each command with the same pure
/// `net::mic_check_commands` functions the desktop dispatch handlers call
/// (including the server-side `by` re-stamp), and broadcasts each
/// resulting delta. Both mirrors must then converge to byte-identical
/// state whose `state_hash` matches the server's — the same check the
/// periodic `StateHash` desync broadcast performs in production.
#[tokio::test]
async fn mic_check_by_two_clients_simultaneously_stays_consistent() {
    use mictrace_core::groups::{Group, GroupColor};
    use mictrace_core::project::ChannelEntry;
    use mictrace_server::net::mic_check_commands;

    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());

    // The server-side authoritative model: 3 channels, group 0 = {1, 2}
    // (channel 0 stays ungrouped so the same-card race below has a
    // deterministic outcome to assert on).
    let mut channels: Vec<ChannelEntry> = (0..3u16)
        .map(|i| ChannelEntry {
            id: i,
            name: format!("Ch {}", i + 1),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            spare: false,
        })
        .collect();
    let groups = vec![Group {
        id: 0,
        name: "Stage L".into(),
        color: GroupColor::default(),
        members: vec![1, 2],
    }];
    let patch = mictrace_core::patch::Patch::new();
    let bindings = mictrace_core::telemetry_cfg::BindingTable::new();
    let build = |channels: &[ChannelEntry], groups: &[Group]| {
        mictrace_core::wire::build_state_snapshot(
            channels,
            &patch,
            std::iter::empty(),
            &[],
            &[],
            &bindings,
            groups,
            &[],
            &mictrace_core::actor::ActorLibrary::default(),
        )
    };
    // Seed the Welcome snapshot *before* either client connects, so both
    // mirrors start from the same authoritative baseline.
    server.latest_snapshot().publish(build(&channels, &groups));

    let mut sessions = Vec::new();
    for name in ["Client A", "Client B"] {
        let identity = paired_client_identity(&store, name, ClientKind::Desktop);
        let tofu_store = TofuStore::load_or_default_at(None);
        let verifier = Arc::new(resolve_verifier(None, &tofu_store));
        let session = ClientSession::connect(
            loopback_addr(&server),
            identity,
            verifier,
            Some(tofu_store),
            name.into(),
            Some("Test Server".into()),
            PROTO_VER,
        )
        .expect("build client session");
        wait_for_state(&session, |s| {
            matches!(s, ClientSessionState::Connected { .. })
        })
        .await;
        sessions.push(session);
    }
    let (session_a, session_b) = (&sessions[0], &sessions[1]);
    // Mirrors are seeded a beat after `Connected` (same wait the M4.5
    // mirror tests use) — both must hold the baseline before the race.
    wait_until(TEST_TIMEOUT, || {
        sessions.iter().all(|s| s.mirror().is_some())
    })
    .await;

    // The race (spec/05 §5.6's "two people can split the stage and check
    // in parallel"): both clients tap channel 0 at once; Client A's tap on
    // channel 1 races Client B's whole-group reset; Client B also flags
    // channel 2. Five commands, two connections, arbitrary interleave.
    let checked = || Command::SetMicCheck {
        channel: 0,
        state: CheckState::Checked {
            by: "spoofed — the server must re-stamp this".into(),
            at: 999,
        },
    };
    session_a.send_command(checked());
    session_b.send_command(checked());
    session_a.send_command(Command::SetMicCheck {
        channel: 1,
        state: CheckState::Checked {
            by: String::new(),
            at: 0,
        },
    });
    session_b.send_command(Command::ResetMicCheck {
        scope: mictrace_proto::MicCheckResetScope::Group(0),
    });
    session_b.send_command(Command::SetMicCheck {
        channel: 2,
        state: CheckState::Attention,
    });

    // The server dispatch loop, exactly as `mictrace-desktop` runs it:
    // drain in arrival order — the single authoritative sequence — apply
    // via the pure `net::mic_check_commands` functions (re-stamping `by`
    // from the registry, like `command_actor_name`), broadcast each delta.
    let mut processed = 0usize;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while processed < 5 {
            for (client_id, command) in server.command_inbox().drain() {
                let actor = server
                    .registry()
                    .snapshot()
                    .into_iter()
                    .find(|c| c.id == client_id)
                    .map(|c| c.name)
                    .unwrap_or_else(|| format!("client-{client_id}"));
                match command {
                    Command::SetMicCheck { channel, state } => {
                        if let Some(delta) = mic_check_commands::apply_set_mic_check(
                            &mut channels,
                            channel,
                            &state,
                            &actor,
                            0,
                            None,
                        ) {
                            server.registry().broadcast_event(Event::Delta(
                                StateDelta::encode(&delta).expect("encode delta"),
                            ));
                        }
                        processed += 1;
                    }
                    Command::ResetMicCheck { scope } => {
                        let (delta, _) = mic_check_commands::apply_mic_check_reset(
                            &mut channels,
                            &groups,
                            scope,
                        );
                        server.registry().broadcast_event(Event::Delta(
                            StateDelta::encode(&delta).expect("encode delta"),
                        ));
                        processed += 1;
                    }
                    // A reconnect-resent `Listen` or similar — not part of
                    // this race.
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("all five racing commands must reach the server inbox");

    // The production `StateHash` desync check over the post-race state.
    let final_snapshot = build(&channels, &groups);
    let server_hash = mictrace_core::wire::state_hash(&final_snapshot);
    server.latest_snapshot().publish(final_snapshot.clone());
    server.registry().broadcast_event(Event::Delta(
        StateDelta::encode(&DeltaPayload::StateHash(server_hash)).expect("encode hash"),
    ));

    wait_until(TEST_TIMEOUT, || {
        sessions.iter().all(|s| {
            s.mirror().is_some_and(|m| {
                !m.desynced && mictrace_core::wire::state_hash(&m.snapshot) == server_hash
            })
        })
    })
    .await;

    let mirror_a = session_a.mirror().expect("mirror a").snapshot;
    let mirror_b = session_b.mirror().expect("mirror b").snapshot;
    assert_eq!(
        mirror_a, final_snapshot,
        "client A's mirror must equal the server's authoritative state"
    );
    assert_eq!(
        mirror_b, final_snapshot,
        "client B's mirror must equal the server's authoritative state"
    );
    assert_eq!(mirror_a, mirror_b, "and therefore each other");

    let state_of = |snap: &StateSnapshot, id: u16| {
        snap.channels
            .iter()
            .find(|c| c.id == id)
            .expect("channel present")
            .mic_check
            .clone()
    };
    // Channel 0 (ungrouped, tapped by both at once): client-computed
    // Checked targets applied last-writer-wins — two simultaneous taps
    // converge on Checked, never toggle each other back off, and `by` is
    // the server-stamped registry name, never the spoofed wire value.
    match state_of(&mirror_a, 0) {
        CheckState::Checked { by, at } => {
            assert!(
                by == "Client A" || by == "Client B",
                "by must be a server-stamped registry name, got {by:?}"
            );
            assert_eq!(at, 0, "at must be the server's clock, not the wire's 999");
        }
        other => panic!("channel 0 must converge on Checked, got {other:?}"),
    }
    // Channels 1/2 raced the group reset — which of tap/reset landed last
    // depends on this run's real interleave, but each outcome set is
    // closed, and (asserted byte-identically above) all three states agree.
    assert!(
        matches!(
            state_of(&mirror_a, 1),
            CheckState::Checked { .. } | CheckState::Unchecked
        ),
        "channel 1 must be the tap's Checked or the reset's Unchecked"
    );
    assert!(
        matches!(
            state_of(&mirror_a, 2),
            CheckState::Attention | CheckState::Unchecked
        ),
        "channel 2 must be the flag's Attention or the reset's Unchecked"
    );

    for session in sessions {
        tokio::task::spawn_blocking(move || drop(session))
            .await
            .expect("ClientSession drop must not panic");
    }
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- M4.18 loopback tests: mid-connection Welcome, stopped state ----------
//
// These inject the re-sent `Welcome`/`ReplayConfig` pairs the spec
// describes through `ClientRegistry::send_event`, which enqueues onto the
// client's real control stream exactly like a server-built event would. The
// server's own attach/detach path (TODO M4.19) is covered in the
// "attach/detach" section further down.

/// Connects a `ClientSession` to `server` as a pre-paired client and waits
/// for `Connected`, returning the session and the client's registry id.
async fn connect_session(
    server: &NetworkServer,
    store: &PairedClientsStore,
) -> (ClientSession, mictrace_server::net::ClientId) {
    let identity = paired_client_identity(store, "Epoch Tester", ClientKind::Desktop);
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    let session = ClientSession::connect(
        loopback_addr(server),
        identity,
        verifier,
        Some(tofu_store),
        "Epoch Tester".into(),
        Some("Test Server".into()),
        PROTO_VER,
    )
    .expect("build client session");
    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    let id = wait_for_registered_client(server).await;
    (session, id)
}

/// Sends a `METERS` datagram with sequence `seq`, repeatedly until the
/// client's `NetworkMeters` publishes one (datagrams are unreliable and the
/// client's pipeline task may be a beat behind a just-injected `Welcome`).
async fn deliver_meters_datagram(
    server: &NetworkServer,
    id: mictrace_server::net::ClientId,
    session: &ClientSession,
    seq: u32,
) {
    let payload = mictrace_proto::MeterBatch::new(vec![mictrace_proto::MeterFrame {
        channel: 1,
        rms_db: -20.0,
        peak_db: -10.0,
        clip: false,
    }])
    .encode()
    .expect("encode meter batch");
    let meters = session.network_meters();
    tokio::time::timeout(TEST_TIMEOUT, async {
        while meters.snapshot().is_none() {
            let _ = server.registry().send_datagram(
                id,
                DatagramHeader::new(datagram_kind::METERS, seq, 1_000),
                &payload,
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the METERS datagram must reach the client");
}

fn welcome_event(
    snapshot: StateSnapshot,
    sample_rate: u32,
    clock: u64,
    audio_running: bool,
) -> Event {
    Event::Welcome {
        snapshot,
        sample_rate,
        clock,
        audio_running,
    }
}

/// spec/03 §3.3 "Audio state rides `Welcome`": a `Welcome` re-sent on the
/// live connection is a new epoch in both directions (running -> stopped,
/// stopped -> running). The session stays `Connected` with updated fields,
/// session-scoped stores are cleared, the mirror is re-seeded, and the
/// datagram pipeline restarts fresh (a low `seq` after a high one is
/// accepted again).
#[tokio::test]
async fn resent_welcome_resets_the_epoch_in_both_directions() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let (session, id) = connect_session(&server, &store).await;
    match wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected {
                audio_running: true,
                ..
            }
        )
    })
    .await
    {
        ClientSessionState::Connected {
            server_name,
            sample_rate,
            link_lost,
            ..
        } => {
            assert_eq!(server_name.as_deref(), Some("Test Server"));
            assert_eq!(sample_rate, 48_000);
            assert!(!link_lost);
        }
        other => panic!("expected Connected, got {other:?}"),
    }

    // Seed epoch-scoped state: a mirror delta, a denial, a meter batch (high
    // `seq`, so only a fresh tracker accepts the low one used later).
    let registry = server.registry();
    registry.broadcast_event(Event::Delta(
        StateDelta::encode(&DeltaPayload::ChannelUpdated(ChannelSnapshot::new(
            9,
            "Old epoch".into(),
            CheckState::Unchecked,
        )))
        .expect("encode delta"),
    ));
    registry
        .send_event(
            id,
            Event::Denied {
                permission: DeniedPermission::Mark,
                detail: "old epoch".into(),
            },
        )
        .expect("send Denied");
    wait_until(TEST_TIMEOUT, || {
        session.denial_state().denial_count == 1
            && session
                .mirror()
                .is_some_and(|m| m.snapshot.channels.iter().any(|c| c.id == 9))
    })
    .await;
    deliver_meters_datagram(&server, id, &session, 1_000).await;
    assert_eq!(session.replay_window_secs(), Some(300));

    // running -> stopped.
    registry
        .send_event(id, welcome_event(sample_snapshot("Stopped"), 0, 0, false))
        .expect("send stopped Welcome");
    registry
        .send_event(id, Event::ReplayConfig { window_secs: 0 })
        .expect("send ReplayConfig 0");
    wait_until(TEST_TIMEOUT, || session.replay_window_secs() == Some(0)).await;
    assert_eq!(
        session.state(),
        ClientSessionState::Connected {
            server_name: Some("Test Server".into()),
            sample_rate: 0,
            clock: 0,
            audio_running: false,
            link_lost: false,
        }
    );
    let mirror = session.mirror().expect("mirror re-seeded");
    assert_eq!(mirror.snapshot, sample_snapshot("Stopped"));
    assert!(!mirror.desynced);
    assert_eq!(session.network_meters().snapshot(), None);
    assert_eq!(session.denial_state().denial_count, 0);
    assert!(session.network_ltc().snapshot().is_none());
    assert!(session.network_telemetry().snapshot().is_empty());

    // stopped -> running, with a different clock.
    registry
        .send_event(
            id,
            welcome_event(StateSnapshot::default(), 44_100, 777, true),
        )
        .expect("send running Welcome");
    registry
        .send_event(id, Event::ReplayConfig { window_secs: 120 })
        .expect("send ReplayConfig 120");
    wait_until(TEST_TIMEOUT, || session.replay_window_secs() == Some(120)).await;
    assert_eq!(
        session.state(),
        ClientSessionState::Connected {
            server_name: Some("Test Server".into()),
            sample_rate: 44_100,
            clock: 777,
            audio_running: true,
            link_lost: false,
        }
    );
    assert_eq!(
        session.mirror().expect("mirror").snapshot,
        StateSnapshot::default()
    );

    // The restarted pipeline accepts a `seq` far below the pre-restart one
    // (fresh last-seen trackers) and the old task is not competing for
    // datagrams (this would flake or hang if two tasks raced `read_datagram`
    // and the loser's state dropped the packet).
    deliver_meters_datagram(&server, id, &session, 5).await;

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The last listen selection is re-sent after a re-sent `Welcome`
/// (spec/03 §3.3), observable as a second `Listen` in the server's command
/// inbox.
#[tokio::test]
async fn listen_selection_is_resent_after_a_resent_welcome() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server(store.clone());
    let (session, id) = connect_session(&server, &store).await;

    let selection = mictrace_proto::ListenSelection::solo(11);
    session.send_command(Command::Listen(selection.clone()));

    let seen = std::sync::atomic::AtomicUsize::new(0);
    let count_listens = || {
        for (_, command) in server.command_inbox().drain() {
            if matches!(&command, Command::Listen(s) if *s == selection) {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        seen.load(std::sync::atomic::Ordering::SeqCst)
    };
    wait_until(TEST_TIMEOUT, || count_listens() == 1).await;

    server
        .registry()
        .send_event(id, welcome_event(sample_snapshot("Stopped"), 0, 0, false))
        .expect("send Welcome");
    wait_until(TEST_TIMEOUT, || count_listens() == 2).await;

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

// --- attach/detach an audio session while clients stay connected (M4.19) ---

/// `SessionInputs` for a stub session whose sample clock reads
/// `clock_value` and whose taps table is fresh (each session gets its own).
fn running_inputs(clock_value: u64) -> SessionInputs {
    let clock: Arc<dyn ClockSource> = Arc::new(move || clock_value);
    stub_session_inputs(ClientAudioTaps::new(240), clock, Vec::new(), 300)
}

type DatagramLog = Arc<Mutex<Vec<DatagramHeader>>>;

/// Logs the header of every datagram `connection` receives, in arrival order.
fn spawn_datagram_log(connection: quinn::Connection) -> DatagramLog {
    let log: DatagramLog = Arc::default();
    let writer = log.clone();
    tokio::spawn(async move {
        while let Ok(datagram) = connection.read_datagram().await {
            if let Ok((header, _)) = decode_datagram(&datagram) {
                writer.lock().unwrap().push(header);
            }
        }
    });
    log
}

/// `kind`'s `seq` values logged at or after index `from`.
fn logged_seqs(log: &DatagramLog, kind: u8, from: usize) -> Vec<u32> {
    log.lock()
        .unwrap()
        .iter()
        .skip(from)
        .filter(|h| h.kind == kind)
        .map(|h| h.seq)
        .collect()
}

/// What a `Welcome` + `ReplayConfig` pair told the client.
#[derive(Debug, PartialEq)]
struct Epoch {
    sample_rate: u32,
    clock: u64,
    audio_running: bool,
    replay_window_secs: u32,
}

/// A bare-bones client over the raw control stream, so tests see exactly
/// which `Welcome`s arrive and which datagrams follow them.
struct RawClient {
    _endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    decoder: FrameDecoder,
    datagrams: DatagramLog,
}

impl RawClient {
    async fn connect(server: &NetworkServer, store: &PairedClientsStore) -> Self {
        let identity = paired_client_identity(store, "Raw Tester", ClientKind::Desktop);
        let (endpoint, connection) = connect(loopback_addr(server), &identity).await;
        let (mut send, recv) = connection.open_bi().await.expect("open control stream");
        send_command(
            &mut send,
            &Command::Hello {
                proto_ver: PROTO_VER,
                name: "Raw Tester".into(),
                kind: ClientKind::Desktop,
            },
        )
        .await;
        let datagrams = spawn_datagram_log(connection.clone());
        Self {
            _endpoint: endpoint,
            connection,
            send,
            recv,
            decoder: FrameDecoder::new(),
            datagrams,
        }
    }

    async fn next_event(&mut self) -> Event {
        recv_event(&mut self.recv, &mut self.decoder)
            .await
            .expect("control stream must stay open")
    }

    /// Reads (skipping unrelated events) up to and including the next
    /// `Welcome` and the `ReplayConfig` after it.
    async fn next_epoch(&mut self) -> (Epoch, StateSnapshot) {
        let (snapshot, sample_rate, clock, audio_running) = loop {
            if let Event::Welcome {
                snapshot,
                sample_rate,
                clock,
                audio_running,
            } = self.next_event().await
            {
                break (snapshot, sample_rate, clock, audio_running);
            }
        };
        let replay_window_secs = loop {
            match self.next_event().await {
                Event::ReplayConfig { window_secs } => break window_secs,
                Event::Welcome { .. } => panic!("Welcome not followed by ReplayConfig"),
                _ => {}
            }
        };
        (
            Epoch {
                sample_rate,
                clock,
                audio_running,
                replay_window_secs,
            },
            snapshot,
        )
    }

    /// Reads until a `Pong` for `t`, returning its `server_clock`.
    async fn ping(&mut self, t: u64) -> u64 {
        send_command(&mut self.send, &Command::Ping { t }).await;
        loop {
            if let Event::Pong {
                t: echoed,
                server_clock,
            } = self.next_event().await
            {
                assert_eq!(echoed, t);
                return server_clock;
            }
        }
    }

    fn is_open(&self) -> bool {
        self.connection.close_reason().is_none()
    }
}

const STOPPED: Epoch = Epoch {
    sample_rate: 0,
    clock: 0,
    audio_running: false,
    replay_window_secs: 0,
};

fn running(clock: u64) -> Epoch {
    Epoch {
        sample_rate: 48_000,
        clock,
        audio_running: true,
        replay_window_secs: 300,
    }
}

async fn shutdown(server: NetworkServer) {
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A client that connects and pairs while no session is attached is told
/// audio is stopped, and nothing session-bound is ever sent to it.
#[tokio::test]
async fn connect_before_audio_gets_a_stopped_welcome_and_no_datagrams() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    assert!(!server.is_audio_attached());
    assert!(server.audio_taps().is_none());

    let mut client = RawClient::connect(&server, &store).await;
    let (epoch, _) = client.next_epoch().await;
    assert_eq!(epoch, STOPPED);
    let id = wait_for_registered_client(&server).await;

    assert_eq!(
        client.ping(7).await,
        0,
        "Pong.server_clock is 0 while stopped"
    );
    assert_eq!(server.audio_encoder_count(), 0);

    // `RequestReplay` is a no-op with no session: no uni stream follows.
    server.request_replay(id, 0, 0..100);
    // Negative checks need a bounded wait: nothing may arrive in it.
    let uni =
        tokio::time::timeout(Duration::from_millis(300), client.connection.accept_uni()).await;
    assert!(uni.is_err(), "no backfill or replay stream while stopped");
    assert!(
        client.datagrams.lock().unwrap().is_empty(),
        "no datagrams while stopped"
    );

    shutdown(server).await;
}

/// Attaching with a client already connected: same connection, the client's
/// state flips to running with the real rate, meters arrive, a tap exists for
/// it, and the `Listen` it re-sends takes effect.
#[tokio::test]
async fn attach_updates_a_connected_client_in_place() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    let (session, id) = connect_session(&server, &store).await;
    match session.state() {
        ClientSessionState::Connected {
            audio_running,
            sample_rate,
            ..
        } => assert!(!audio_running && sample_rate == 0),
        other => panic!("expected Connected, got {other:?}"),
    }
    assert_eq!(session.replay_window_secs(), Some(0));

    // Sent while stopped: the server only queues it for the app, which
    // drops session-bound commands (spec/03 §3.3).
    let selection = mictrace_proto::ListenSelection::solo(3);
    session.send_command(Command::Listen(selection.clone()));
    wait_until(TEST_TIMEOUT, || !server.command_inbox().drain().is_empty()).await;

    let inputs = running_inputs(1_000_000);
    let taps = inputs.audio_taps.clone();
    server.attach_session(inputs, sample_snapshot("Attached"));

    wait_until(TEST_TIMEOUT, || {
        matches!(
            session.state(),
            ClientSessionState::Connected {
                audio_running: true,
                sample_rate: 48_000,
                ..
            }
        )
    })
    .await;
    wait_until(TEST_TIMEOUT, || session.replay_window_secs() == Some(300)).await;
    assert_eq!(
        session.mirror().expect("mirror").snapshot,
        sample_snapshot("Attached"),
        "the re-sent Welcome carries the snapshot passed to attach"
    );
    assert_eq!(server.registry().len(), 1, "same connection, no reconnect");
    assert_eq!(server.registry().snapshot()[0].id, id);
    assert_eq!(taps.len(), 1, "a tap exists for the connected client");
    assert_eq!(server.audio_encoder_count(), 1);

    // Meters arrive on the same connection.
    let meters = session.network_meters();
    wait_until(TEST_TIMEOUT, || meters.snapshot().is_some()).await;

    // The client re-sends its selection after the new Welcome and it lands
    // on the new tap.
    wait_until(TEST_TIMEOUT, || {
        apply_inbound_listen_commands(&server);
        taps.listen_selection(id) == Some(selection.clone())
    })
    .await;

    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
    shutdown(server).await;
}

/// Detaching: the client stays connected and is told audio stopped, datagrams
/// stop, the tap is gone, pings are still answered (with clock 0).
#[tokio::test]
async fn detach_stops_datagrams_but_keeps_the_client_connected() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    let mut client = RawClient::connect(&server, &store).await;
    assert_eq!(client.next_epoch().await.0, STOPPED);
    wait_for_registered_client(&server).await;

    let inputs = running_inputs(555);
    let taps = inputs.audio_taps.clone();
    server.attach_session(inputs, sample_snapshot("Attached"));
    let (epoch, snapshot) = client.next_epoch().await;
    assert_eq!(epoch, running(555));
    assert_eq!(snapshot, sample_snapshot("Attached"));
    wait_until(TEST_TIMEOUT, || {
        !logged_seqs(&client.datagrams, datagram_kind::METERS, 0).is_empty()
            && !logged_seqs(&client.datagrams, datagram_kind::AUDIO, 0).is_empty()
    })
    .await;

    server.detach_session(sample_snapshot("Detached"));
    assert!(!server.is_audio_attached());
    assert_eq!(server.audio_encoder_count(), 0);
    assert_eq!(taps.len(), 0, "taps are removed at detach");
    let (epoch, snapshot) = client.next_epoch().await;
    assert_eq!(epoch, STOPPED);
    assert_eq!(snapshot, sample_snapshot("Detached"));

    // Datagrams the server sent before the stopped `Welcome` was enqueued
    // may still be in flight to the client; let them land, then require
    // silence. (Negative check, so a bounded wait.)
    tokio::time::sleep(Duration::from_millis(150)).await;
    let settled = client.datagrams.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        client.datagrams.lock().unwrap().len(),
        settled,
        "no datagrams after detach"
    );

    assert!(client.is_open(), "the client stays connected");
    assert_eq!(client.ping(9).await, 0);
    assert_eq!(server.registry().len(), 1);

    shutdown(server).await;
}

/// stop/start/stop on one connection: a fresh `Welcome` each time, one
/// encoder per client while attached, and every datagram kind's `seq` keeps
/// increasing across the cycle instead of restarting at 0.
#[tokio::test]
async fn stop_start_stop_cycle_keeps_seq_monotonic_with_one_encoder() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    let mut client = RawClient::connect(&server, &store).await;
    assert_eq!(client.next_epoch().await.0, STOPPED);
    wait_for_registered_client(&server).await;

    let kinds = [datagram_kind::METERS, datagram_kind::AUDIO];
    let mut phase_start = 0usize;
    let mut last_max = [None::<u32>; 2];
    for round in 0..3u64 {
        let clock = 1_000 + round;
        server.attach_session(running_inputs(clock), StateSnapshot::default());
        assert_eq!(client.next_epoch().await.0, running(clock));
        assert_eq!(server.audio_encoder_count(), 1, "exactly one encoder");
        wait_until(TEST_TIMEOUT, || {
            kinds
                .iter()
                .all(|k| logged_seqs(&client.datagrams, *k, phase_start).len() >= 3)
        })
        .await;

        server.detach_session(StateSnapshot::default());
        assert_eq!(client.next_epoch().await.0, STOPPED);
        assert_eq!(server.audio_encoder_count(), 0);
        // Let in-flight datagrams from before the stopped `Welcome` land.
        tokio::time::sleep(Duration::from_millis(150)).await;

        for (i, kind) in kinds.iter().enumerate() {
            let seqs = logged_seqs(&client.datagrams, *kind, phase_start);
            assert!(
                seqs.windows(2).all(|w| w[0] < w[1]),
                "kind {kind} seq must increase within a session: {seqs:?}"
            );
            if let (Some(prev), Some(first)) = (last_max[i], seqs.first()) {
                assert!(
                    *first > prev,
                    "kind {kind} seq restarted after re-attach: {first} <= {prev}"
                );
            }
            last_max[i] = seqs.last().copied().or(last_max[i]);
        }
        phase_start = client.datagrams.lock().unwrap().len();
    }
    assert!(client.is_open());
    shutdown(server).await;
}

/// A connection finishing its handshake as audio starts or stops ends with
/// its last `Welcome` matching the server's real state, a tap/encoder iff a
/// session is attached, and never two encoders.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_racing_attach_and_detach_ends_consistent() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = Arc::new(start_test_server_without_session(store.clone()));
    // A big history makes a connect that saw "running" spend longer between
    // reading the session state and registering, widening the detach race.
    let big_inputs = || SessionInputs {
        waveforms: mictrace_server::engine_thread::LatestWaveforms::new(128, 60),
        timeline: mictrace_server::engine_thread::LatestTimeline::new(128, 60),
        ..running_inputs(42)
    };

    for round in 0..80u64 {
        let attach_race = round % 2 == 0;
        // Start from the opposite state of the one the race produces.
        let taps = if attach_race {
            None
        } else {
            let inputs = big_inputs();
            let taps = inputs.audio_taps.clone();
            server.attach_session(inputs, StateSnapshot::default());
            Some(taps)
        };

        let racing_inputs = big_inputs();
        let attach_taps = racing_inputs.audio_taps.clone();
        let connecting = {
            let server = server.clone();
            let store = store.clone();
            tokio::spawn(async move { RawClient::connect(&server, &store).await })
        };
        // Sweep the change across the handshake.
        tokio::time::sleep(Duration::from_micros(150 * (round / 2 % 20))).await;
        if attach_race {
            server.attach_session(racing_inputs, StateSnapshot::default());
        } else {
            server.detach_session(StateSnapshot::default());
        }
        let mut client = connecting.await.expect("connect task");
        let id = wait_for_registered_client(&server).await;

        // Barrier: `is_audio_attached` takes the same lock registration
        // holds, so once it returns this client's registration (and any
        // correcting `Welcome`) is enqueued. Then a sentinel on the same
        // queue marks the end of everything the client will be sent.
        let attached = server.is_audio_attached();
        assert_eq!(attached, attach_race);
        server
            .registry()
            .send_event(
                id,
                Event::Denied {
                    permission: DeniedPermission::Mark,
                    detail: "sentinel".into(),
                },
            )
            .expect("sentinel");

        let mut last_welcome = None;
        loop {
            match client.next_event().await {
                Event::Welcome { audio_running, .. } => last_welcome = Some(audio_running),
                Event::Denied { .. } => break,
                _ => {}
            }
        }
        assert_eq!(
            last_welcome,
            Some(attached),
            "round {round}: the client's last Welcome must match the server"
        );
        assert_eq!(server.audio_encoder_count(), usize::from(attached));
        if attached {
            assert_eq!(attach_taps.len(), 1, "round {round}: one tap");
            wait_until(TEST_TIMEOUT, || {
                !logged_seqs(&client.datagrams, datagram_kind::AUDIO, 0).is_empty()
            })
            .await;
            server.detach_session(StateSnapshot::default());
        } else if let Some(taps) = taps {
            assert_eq!(taps.len(), 0, "round {round}: no tap while detached");
        }

        // Disconnect and wait for the registry to empty before the next round.
        client.connection.close(0u32.into(), b"round done");
        wait_until(TEST_TIMEOUT, || server.registry().is_empty()).await;
    }

    let server = Arc::into_inner(server).expect("no other server handles");
    shutdown(server).await;
}

/// Sends large events at `id` until its outbound queue has no free slot,
/// without overflowing it (an overflow would close the connection with
/// `PROTOCOL_VIOLATION`). The client must not be reading its control stream,
/// so flow control stalls the server's writes and the queue stays full;
/// until the stall sets in, the control task keeps draining, so this tops the
/// queue up until it is still full after a pause.
async fn fill_outbound_queue(server: &NetworkServer, id: mictrace_server::net::ClientId) {
    let big = Event::Delta(
        StateDelta::encode(&DeltaPayload::ChannelUpdated(ChannelSnapshot::new(
            9,
            "x".repeat(60_000),
            CheckState::Unchecked,
        )))
        .expect("encode delta"),
    );
    loop {
        while server.registry().outbound_queue_free(id).expect("client") > 0 {
            server
                .registry()
                .send_event(id, big.clone())
                .expect("queue below capacity");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if server.registry().outbound_queue_free(id) == Some(0) {
            return;
        }
    }
}

/// Waits for `connection` to be closed by the server and returns the
/// application close code.
async fn closed_with_code(connection: &quinn::Connection) -> u64 {
    match tokio::time::timeout(TEST_TIMEOUT, connection.closed())
        .await
        .expect("the server must close this connection")
    {
        quinn::ConnectionError::ApplicationClosed(close) => close.error_code.into_inner(),
        other => panic!("expected an application close, got {other:?}"),
    }
}

/// A client whose queue cannot take the `Welcome` at attach is closed with a
/// retryable code (so it reconnects) while other clients are unaffected, and
/// a reconnect lands in the correct (running) state.
#[tokio::test]
async fn full_outbound_queue_at_attach_closes_the_client_with_resync() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    let mut healthy = RawClient::connect(&server, &store).await;
    assert_eq!(healthy.next_epoch().await.0, STOPPED);
    let stalled = RawClient::connect(&server, &store).await; // never reads
    let stalled_id = loop {
        let clients = server.registry().snapshot();
        if clients.len() == 2 {
            break clients[1].id;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    fill_outbound_queue(&server, stalled_id).await;

    server.attach_session(running_inputs(77), StateSnapshot::default());

    let code = closed_with_code(&stalled.connection).await;
    assert_eq!(
        code,
        u64::from(mictrace_server::net::connection::close_code::RESYNC)
    );
    assert_eq!(healthy.next_epoch().await.0, running(77));
    assert!(healthy.is_open());

    // Its replacement connection gets a fresh handshake matching the server.
    wait_until(TEST_TIMEOUT, || server.registry().len() == 1).await;
    let mut again = RawClient::connect(&server, &store).await;
    assert_eq!(again.next_epoch().await.0, running(77));
    wait_until(TEST_TIMEOUT, || server.audio_encoder_count() == 2).await;
    shutdown(server).await;
}

/// Same at detach: the stalled client is closed with `RESYNC`, and the
/// encoder/tap bookkeeping for it is cleaned up.
#[tokio::test]
async fn full_outbound_queue_at_detach_closes_the_client_with_resync() {
    let store = PairedClientsStore::load_or_default_at(None);
    let server = start_test_server_without_session(store.clone());
    server.attach_session(running_inputs(77), StateSnapshot::default());
    let stalled = RawClient::connect(&server, &store).await; // never reads
    let stalled_id = wait_for_registered_client(&server).await;
    wait_until(TEST_TIMEOUT, || server.audio_encoder_count() == 1).await;
    fill_outbound_queue(&server, stalled_id).await;

    server.detach_session(StateSnapshot::default());

    let code = closed_with_code(&stalled.connection).await;
    assert_eq!(
        code,
        u64::from(mictrace_server::net::connection::close_code::RESYNC)
    );
    wait_until(TEST_TIMEOUT, || server.registry().is_empty()).await;
    assert_eq!(server.audio_encoder_count(), 0);

    let mut again = RawClient::connect(&server, &store).await;
    assert_eq!(again.next_epoch().await.0, STOPPED);
    shutdown(server).await;
}

// --- fake raw-QUIC server (a peer that speaks the control stream by hand) --

struct FakePeer {
    endpoint: quinn::Endpoint,
    addr: SocketAddr,
}

impl FakePeer {
    fn start() -> Self {
        let config = fresh_identity()
            .expect("fake peer identity")
            .quinn_server_config()
            .expect("fake peer server config");
        let endpoint =
            quinn::Endpoint::server(config, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .expect("bind fake peer");
        let addr = endpoint.local_addr().expect("fake peer addr");
        Self { endpoint, addr }
    }

    /// Accepts the next connection and its control stream, reads `Hello`.
    async fn accept(&self) -> (quinn::Connection, quinn::SendStream, quinn::RecvStream) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let incoming = self.endpoint.accept().await.expect("endpoint open");
            let connection = incoming.await.expect("handshake");
            let (send, mut recv) = connection.accept_bi().await.expect("control stream");
            let mut decoder = FrameDecoder::new();
            let hello = fake_recv_command(&mut recv, &mut decoder).await;
            assert!(matches!(hello, Command::Hello { .. }), "got {hello:?}");
            (connection, send, recv)
        })
        .await
        .expect("fake peer must receive a Hello")
    }
}

async fn fake_recv_command(recv: &mut quinn::RecvStream, decoder: &mut FrameDecoder) -> Command {
    loop {
        if let Some(frame) = decoder.next_frame().expect("frame") {
            return Command::decode(&frame).expect("decode command");
        }
        let mut buf = [0u8; 4096];
        let n = recv
            .read(&mut buf)
            .await
            .expect("read")
            .expect("stream open");
        decoder.push(&buf[..n]);
    }
}

async fn fake_send_event(send: &mut quinn::SendStream, event: &Event) {
    let framed = encode_frame(&event.encode().expect("encode event")).expect("frame event");
    send.write_all(&framed).await.expect("write event");
}

fn start_client_to(addr: SocketAddr) -> ClientSession {
    let tofu_store = TofuStore::load_or_default_at(None);
    let verifier = Arc::new(resolve_verifier(None, &tofu_store));
    ClientSession::connect(
        addr,
        fresh_client_identity(),
        verifier,
        Some(tofu_store),
        "Fake Peer Tester".into(),
        None,
        PROTO_VER,
    )
    .expect("build client session")
}

/// `Pong` while audio is stopped: the heartbeat is answered (no
/// `link_lost`), but the Pong's `server_clock` never reaches the clock
/// estimator. A non-zero `server_clock` is sent deliberately, so a client
/// that wrongly fed it in would visibly grow an estimate. A `Denied` event
/// after the `Pong` is the ordering marker: the control stream is ordered,
/// so once it is observed the `Pong` has been processed.
#[tokio::test]
async fn pong_while_stopped_keeps_link_healthy_and_clock_estimate_empty() {
    let peer = FakePeer::start();
    let session = start_client_to(peer.addr);
    let (connection, mut send, mut recv) = peer.accept().await;

    fake_send_event(
        &mut send,
        &welcome_event(StateSnapshot::default(), 0, 0, false),
    )
    .await;
    fake_send_event(&mut send, &Event::ReplayConfig { window_secs: 0 }).await;
    wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::Connected {
                audio_running: false,
                sample_rate: 0,
                ..
            }
        )
    })
    .await;

    // The client pings immediately on entering its steady state.
    let mut decoder = FrameDecoder::new();
    let t = loop {
        if let Command::Ping { t } = fake_recv_command(&mut recv, &mut decoder).await {
            break t;
        }
    };
    fake_send_event(
        &mut send,
        &Event::Pong {
            t,
            server_clock: 12_345,
        },
    )
    .await;
    fake_send_event(
        &mut send,
        &Event::Denied {
            permission: DeniedPermission::Mark,
            detail: "marker".into(),
        },
    )
    .await;
    wait_until(TEST_TIMEOUT, || session.denial_state().denial_count == 1).await;

    assert!(session.clock_sync().rtt_stats().is_none());
    assert_eq!(session.clock_sync().server_clock_now_live(48_000), None);
    assert!(matches!(
        session.state(),
        ClientSessionState::Connected {
            link_lost: false,
            audio_running: false,
            ..
        }
    ));

    drop((send, recv));
    connection.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
}

/// The 13-byte v3-shaped `Welcome` (no trailing `audio_running`), as pinned
/// by `mictrace-proto`'s `WELCOME_V3_BYTES`.
const WELCOME_V3_BYTES: [u8; 13] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 247, 2, 1];

async fn fake_send_v3_welcome(send: &mut quinn::SendStream) {
    let framed = encode_frame(&WELCOME_V3_BYTES).expect("frame v3 welcome");
    send.write_all(&framed).await.expect("write v3 welcome");
}

fn assert_older_server_failure(state: ClientSessionState) {
    match state {
        ClientSessionState::Failed { reason } => assert!(
            reason.contains("older, incompatible version"),
            "expected the older-server reason, got: {reason}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// v4 client against a v3 server's `Welcome`: a distinct, terminal failure.
#[tokio::test]
async fn v3_shaped_welcome_fails_with_a_server_is_older_error() {
    let peer = FakePeer::start();
    let session = start_client_to(peer.addr);
    let (connection, mut send, _recv) = peer.accept().await;
    fake_send_v3_welcome(&mut send).await;

    let state = wait_for_state(&session, |s| matches!(s, ClientSessionState::Failed { .. })).await;
    assert_older_server_failure(state);

    connection.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
}

/// Same, but on a session that had already reached `Connected` once (so an
/// ordinary retryable failure *would* enter the reconnect loop): the server
/// comes back as an older version, and the client must go straight to
/// `Failed` and never dial again.
#[tokio::test]
async fn older_server_after_a_reconnect_is_terminal_and_never_retried() {
    let peer = FakePeer::start();
    let session = start_client_to(peer.addr);
    let (connection, mut send, _recv) = peer.accept().await;
    fake_send_event(
        &mut send,
        &welcome_event(StateSnapshot::default(), 48_000, 1, true),
    )
    .await;
    fake_send_event(&mut send, &Event::ReplayConfig { window_secs: 300 }).await;
    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;

    // "Restart" as an older server: drop the connection (retryable, code 0)
    // and answer the reconnect with a v3 `Welcome`.
    connection.close(0u32.into(), b"restarting");
    let (connection2, mut send2, _recv2) = peer.accept().await;
    fake_send_v3_welcome(&mut send2).await;

    let state = wait_for_state(&session, |s| matches!(s, ClientSessionState::Failed { .. })).await;
    assert_older_server_failure(state);

    // No further attempt: the longest backoff is 1 s; wait past it. (This is
    // the one negative check in the file, so it has to be a bounded wait.)
    let retried = tokio::time::timeout(Duration::from_millis(1_500), peer.endpoint.accept()).await;
    assert!(retried.is_err(), "the client must not dial again");
    assert!(matches!(session.state(), ClientSessionState::Failed { .. }));

    connection2.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
}

// --- Waker (TODO M4.20) ---------------------------------------------------

/// The optional `NetworkConfig::waker` fires on every event the UI thread
/// has to service: a pending pairing added and removed, a client registered,
/// a command landing in the inbox, and a client unregistering.
#[tokio::test]
async fn waker_fires_on_pairing_registration_inbox_push_and_disconnect() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let wakes = Arc::new(AtomicU64::new(0));
    let waker = {
        let wakes = wakes.clone();
        mictrace_server::net::Waker::new(Arc::new(move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }))
    };
    let store = PairedClientsStore::load_or_default_at(None);
    let identity = fresh_identity().expect("build test identity");
    let server = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            waker,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        store.clone(),
    )
    .expect("server must bind");
    let seen = || wakes.load(Ordering::SeqCst);

    let client_identity = fresh_client_identity();
    let (endpoint, connection) = connect(loopback_addr(&server), &client_identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Waker Tester".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::PairRequired)
    ));

    // Pending pairing added.
    let code = wait_for_pending_code(&server).await;
    assert!(seen() >= 1, "pending-pairing add must wake");

    // Pairing resolves: the pending entry is removed, then the client
    // registers; both wake.
    let before = seen();
    send_command(&mut send, &Command::Pair { code }).await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::Welcome { .. })
    ));
    wait_for_registered_client(&server).await;
    wait_until(TEST_TIMEOUT, || seen() >= before + 2).await;

    // Inbox push.
    let before = seen();
    send_command(
        &mut send,
        &Command::SetMicCheck {
            channel: 0,
            state: CheckState::Attention,
        },
    )
    .await;
    wait_until(TEST_TIMEOUT, || seen() > before).await;
    assert_eq!(server.command_inbox().drain().len(), 1);

    // Unregister.
    let before = seen();
    drop((send, recv, connection));
    endpoint.close(0u32.into(), b"client going away");
    endpoint.wait_idle().await;
    wait_until(TEST_TIMEOUT, || server.registry().is_empty()).await;
    wait_until(TEST_TIMEOUT, || seen() > before).await;

    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// A pending pairing the operator cancels also wakes (Cancel button path).
#[tokio::test]
async fn waker_fires_when_the_operator_cancels_a_pending_pairing() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let wakes = Arc::new(AtomicU64::new(0));
    let waker = {
        let wakes = wakes.clone();
        mictrace_server::net::Waker::new(Arc::new(move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }))
    };
    let identity = fresh_identity().expect("build test identity");
    let server = NetworkServer::spawn(
        NetworkConfig {
            port: 0,
            waker,
            ..NetworkConfig::default()
        },
        &identity,
        "Test Server",
        16,
        PairedClientsStore::load_or_default_at(None),
    )
    .expect("server must bind");

    let client_identity = fresh_client_identity();
    let (endpoint, connection) = connect(loopback_addr(&server), &client_identity).await;
    let (mut send, mut recv) = connection.open_bi().await.expect("open control stream");
    let mut decoder = FrameDecoder::new();
    send_command(
        &mut send,
        &Command::Hello {
            proto_ver: PROTO_VER,
            name: "Cancelled".into(),
            kind: ClientKind::Desktop,
        },
    )
    .await;
    assert!(matches!(
        recv_event(&mut recv, &mut decoder).await,
        Some(Event::PairRequired)
    ));
    wait_for_pending_code(&server).await;
    let id = server.pending_pairings().snapshot()[0].id;
    let before = wakes.load(Ordering::SeqCst);
    server.pending_pairings().cancel(id);
    wait_until(TEST_TIMEOUT, || wakes.load(Ordering::SeqCst) > before).await;
    wait_until(TEST_TIMEOUT, || {
        server.pending_pairings().snapshot().is_empty()
    })
    .await;

    drop((send, recv, connection));
    endpoint.close(0u32.into(), b"test done");
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// `attach_session` must not change the announced `chn` (the configured card
/// count, spec/03 §3.1) to the session's channel count.
#[test]
fn attach_session_does_not_override_the_announced_card_count() {
    let server = start_test_server_without_session(PairedClientsStore::load_or_default_at(None));
    let mut inputs = stub_session_inputs(
        ClientAudioTaps::new(240),
        Arc::new(PlaceholderClock::default()),
        Vec::new(),
        300,
    );
    inputs.channel_count = 4;
    server.attach_session(inputs, StateSnapshot::default());
    assert_eq!(server.announced_channel_count(), 16);
    server.set_announced_channel_count(24);
    assert_eq!(server.announced_channel_count(), 24);
    server.shutdown();
}

// ---------------------------------------------------------------------------
// Launch reconnect (TODO M4.22, spec/03 §3.7)
// ---------------------------------------------------------------------------

/// A UDP port nothing is listening on right now: bind, read the port, drop.
fn free_udp_port() -> u16 {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
    socket.local_addr().expect("probe addr").port()
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

/// A server with a known identity on a chosen port (`0` = ephemeral), no
/// audio session.
fn start_server_with_identity(
    identity: &ServerIdentity,
    port: u16,
    paired: PairedClientsStore,
) -> NetworkServer {
    NetworkServer::spawn(
        NetworkConfig {
            port,
            ..NetworkConfig::default()
        },
        identity,
        "Launch Server",
        16,
        paired,
    )
    .expect("server must bind")
}

fn launch_session(
    addr: SocketAddr,
    client: ClientIdentity,
    fingerprint: &str,
    tofu: &TofuStore,
) -> ClientSession {
    ClientSession::connect_launch(
        addr,
        client,
        fingerprint.to_string(),
        Some(tofu.clone()),
        "Test Client".into(),
        Some("Launch Server".into()),
        PROTO_VER,
    )
    .expect("build launch session")
}

async fn drop_session(session: ClientSession) {
    tokio::task::spawn_blocking(move || drop(session))
        .await
        .expect("ClientSession drop must not panic");
}

/// A launch attempt against a port with nothing listening keeps retrying
/// (state `Reconnecting`, attempt counting up) instead of failing once, and
/// connects as soon as a server with the pinned identity appears there. The
/// connect arms the last-server flag.
#[tokio::test]
async fn launch_reconnect_retries_a_dead_port_until_the_server_appears() {
    let paired = PairedClientsStore::load_or_default_at(None);
    let client = paired_client_identity(&paired, "Test Client", ClientKind::Desktop);
    let identity = fresh_identity().expect("identity");
    let fingerprint = identity.fingerprint_hex();
    let port = free_udp_port();
    let tofu = TofuStore::load_or_default_at(None);

    let session = launch_session(loopback(port), client, &fingerprint, &tofu);
    let state = wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Reconnecting { .. })
    })
    .await;
    assert!(matches!(state, ClientSessionState::Reconnecting { .. }));
    assert!(
        tofu.auto_connect_target().is_none(),
        "a failed attempt must not touch the record"
    );

    let server = start_server_with_identity(&identity, port, paired);
    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    let target = tofu.auto_connect_target().expect("Connected arms the flag");
    assert_eq!(target.fingerprint_hex, fingerprint);
    assert_eq!(target.address, loopback(port).to_string());

    drop_session(session).await;
    assert!(
        tofu.auto_connect_target().is_some(),
        "dropping the session (quitting) keeps the flag"
    );
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// Unchanged behaviour: a manually started connect against the same kind of
/// dead port fails once and stops (no `Reconnecting`). Ignored by default:
/// with nothing listening QUIC only gives up at its 30 s idle timeout.
/// `manual_connect_that_fails_its_first_attempt_does_not_retry` covers the
/// same branch quickly.
#[tokio::test]
#[ignore = "waits out QUIC's 30 s idle timeout"]
async fn manual_connect_to_a_dead_port_still_fails_once_without_retrying() {
    let client = fresh_client_identity();
    let tofu = TofuStore::load_or_default_at(None);
    let session = ClientSession::connect(
        loopback(free_udp_port()),
        client,
        Arc::new(resolve_verifier(None, &tofu)),
        Some(tofu),
        "Test Client".into(),
        None,
        PROTO_VER,
    )
    .expect("build session");

    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        match session.state() {
            ClientSessionState::Failed { .. } => break,
            ClientSessionState::Reconnecting { .. } => panic!("manual connect must not retry"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "manual connect never failed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop_session(session).await;
}

/// A different identity at the saved address: reported as an identity
/// mismatch, no pairing prompt, retrying stops.
#[tokio::test]
async fn launch_reconnect_identity_mismatch_is_terminal_and_never_prompts_pairing() {
    let paired = PairedClientsStore::load_or_default_at(None);
    let impostor = fresh_identity().expect("identity");
    let server = start_server_with_identity(&impostor, 0, paired);
    let saved_fingerprint = fresh_identity().expect("identity").fingerprint_hex();
    let tofu = TofuStore::load_or_default_at(None);

    let session = launch_session(
        loopback_addr(&server),
        fresh_client_identity(),
        &saved_fingerprint,
        &tofu,
    );
    let state = wait_for_state(&session, |s| {
        matches!(
            s,
            ClientSessionState::PairingRequired | ClientSessionState::IdentityMismatch { .. }
        ) || matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    match state {
        ClientSessionState::IdentityMismatch { expected, observed } => {
            assert_eq!(expected, saved_fingerprint[..8]);
            assert_eq!(observed, impostor.fingerprint_hex()[..8]);
        }
        other => panic!("expected IdentityMismatch, got {other:?}"),
    }
    // Retrying has stopped: the state stays put and the server never saw a
    // pairing request.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(matches!(
        session.state(),
        ClientSessionState::IdentityMismatch { .. }
    ));
    assert!(server.pending_pairings().snapshot().is_empty());
    assert!(tofu.auto_connect_target().is_none());

    drop_session(session).await;
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The server no longer knows this client: `PairRequired` is terminal in
/// launch mode, with the "connect manually" message and no pairing state.
#[tokio::test]
async fn launch_reconnect_pair_required_is_terminal_with_a_connect_manually_message() {
    let identity = fresh_identity().expect("identity");
    let fingerprint = identity.fingerprint_hex();
    let server =
        start_server_with_identity(&identity, 0, PairedClientsStore::load_or_default_at(None));
    let tofu = TofuStore::load_or_default_at(None);

    let session = launch_session(
        loopback_addr(&server),
        fresh_client_identity(),
        &fingerprint,
        &tofu,
    );
    let state = wait_for_state(&session, |s| {
        !matches!(
            s,
            ClientSessionState::Connecting | ClientSessionState::Reconnecting { .. }
        )
    })
    .await;
    match state {
        ClientSessionState::Failed { reason } => {
            assert!(reason.contains("Connect manually"), "got: {reason}")
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(tofu.auto_connect_target().is_none());

    drop_session(session).await;
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// The address-changed case: the saved address is dead, mDNS (here:
/// `offer_address`) supplies the server's real one, and the dial there wins.
/// The record then holds the address that worked.
#[tokio::test]
async fn launch_reconnect_connects_via_an_offered_address_when_the_saved_one_is_dead() {
    let paired = PairedClientsStore::load_or_default_at(None);
    let client = paired_client_identity(&paired, "Test Client", ClientKind::Desktop);
    let identity = fresh_identity().expect("identity");
    let fingerprint = identity.fingerprint_hex();
    let server = start_server_with_identity(&identity, 0, paired);
    let tofu = TofuStore::load_or_default_at(None);

    let session = launch_session(loopback(free_udp_port()), client, &fingerprint, &tofu);
    session.offer_address(loopback_addr(&server));
    wait_for_state(&session, |s| {
        matches!(s, ClientSessionState::Connected { .. })
    })
    .await;
    assert_eq!(
        tofu.auto_connect_target().expect("armed").address,
        loopback_addr(&server).to_string()
    );

    drop_session(session).await;
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}

/// Fast companion to the ignored dead-port test: a manual connect whose
/// first attempt fails (a pinned verifier meeting another identity) ends in
/// `Failed` and never enters `Reconnecting` — today's behaviour, unchanged
/// by the launch path.
#[tokio::test]
async fn manual_connect_that_fails_its_first_attempt_does_not_retry() {
    let identity = fresh_identity().expect("identity");
    let server =
        start_server_with_identity(&identity, 0, PairedClientsStore::load_or_default_at(None));
    let tofu = TofuStore::load_or_default_at(None);
    let session = ClientSession::connect(
        loopback_addr(&server),
        fresh_client_identity(),
        Arc::new(TofuVerifier::pinned("0".repeat(64))),
        Some(tofu),
        "Test Client".into(),
        None,
        PROTO_VER,
    )
    .expect("build session");

    wait_for_state(&session, |s| matches!(s, ClientSessionState::Failed { .. })).await;
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(
        matches!(session.state(), ClientSessionState::Failed { .. }),
        "no retry after a manual first failure, got {:?}",
        session.state()
    );

    drop_session(session).await;
    tokio::task::spawn_blocking(move || server.shutdown())
        .await
        .expect("shutdown must not panic");
}
