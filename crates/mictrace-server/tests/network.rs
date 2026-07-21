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

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{
    decode_datagram, encode_frame, ClientKind, Command, DatagramHeader, Event, FrameDecoder,
    PROTO_VER,
};
use mictrace_server::net::client::{self, ClientIdentity};
use mictrace_server::net::client_session::{resolve_verifier, ClientSession, ClientSessionState};
use mictrace_server::net::pairing::PairedClientsStore;
use mictrace_server::net::tofu::{TofuStore, TofuVerifier};
use mictrace_server::net::{
    ClockSource, IdentityError, NetworkConfig, NetworkServer, PlaceholderClock, ServerIdentity,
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
/// runs never collide, with a fixed sample rate, a `PlaceholderClock` (the
/// real engine clock is M4.7's job, see `net::ClockSource`'s doc comment),
/// and `paired` as its paired-clients store (in-memory only — tests pass
/// `PairedClientsStore::load_or_default_at(None)` unless they need to
/// pre-seed or later inspect entries).
fn start_test_server(paired: PairedClientsStore) -> NetworkServer {
    let identity = fresh_identity().expect("build test identity");
    let clock: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    NetworkServer::spawn(
        NetworkConfig { port: 0 },
        &identity,
        "Test Server",
        16,
        48_000,
        clock,
        paired,
    )
    .expect("server must bind on an OS-chosen ephemeral port")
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

/// `NetworkServer::spawn` binds `0.0.0.0` (every interface) — a valid bind
/// address but not a valid one to *connect* to (quinn rejects "unspecified"
/// remote addresses outright). Tests always dial the server back over
/// loopback instead, keeping only the OS-assigned port from `local_addr()`.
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
    let unspecified = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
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
    let header = DatagramHeader::new(7, 555_000);
    server
        .registry()
        .send_datagram(client_id, header, b"synthetic meter payload")
        .expect("server must be able to address the just-registered client");

    let datagram = tokio::time::timeout(TEST_TIMEOUT, connection.read_datagram())
        .await
        .expect("datagram must arrive, not hang")
        .expect("datagram read must succeed");
    let (decoded_header, payload) = decode_datagram(&datagram).expect("decode datagram");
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
        NetworkConfig { port: 0 },
        &identity,
        "Test Server",
        16,
        48_000,
        clock,
        paired,
    )
    .expect("server must bind on an OS-chosen ephemeral port");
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
