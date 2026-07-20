//! Loopback integration tests for `mictrace_server::net` (TODO.md M4.2,
//! spec/03-network-protocol.md). Exercises a real QUIC connection over
//! loopback end to end: bind on an ephemeral port, connect a `quinn`
//! client, handshake, ping, datagram, disconnect.
//!
//! The client side here uses [`SkipServerVerification`] — a certificate
//! verifier that accepts anything — instead of real TOFU pinning. That's
//! **test-only**: M4.3 is what builds the real client-side TOFU store
//! (persisted trust-on-first-use against a server's SPKI fingerprint,
//! spec/03 §3.1). These tests only care that the server side of the wire
//! protocol behaves correctly; they deliberately don't exercise (and don't
//! need to, since it doesn't exist yet) the pairing gate M4.3 inserts
//! before `Welcome`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mictrace_proto::{
    decode_datagram, encode_frame, ClientKind, Command, DatagramHeader, Event, FrameDecoder,
    PROTO_VER,
};
use mictrace_server::net::{
    ClockSource, IdentityError, NetworkConfig, NetworkServer, PlaceholderClock, ServerIdentity,
};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

/// Generous relative to a loopback round trip; only ever hit if something
/// is actually broken (a missing reply, a connection that never closes),
/// per this crate's "no sleeps for correctness, timeouts only as a
/// failsafe" testing convention.
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn fresh_identity() -> Result<ServerIdentity, IdentityError> {
    ServerIdentity::from_key_pair(rcgen::KeyPair::generate().expect("generate test keypair"))
}

/// Starts a server bound to an ephemeral port (`port: 0`) so parallel test
/// runs never collide, with a fixed sample rate and a `PlaceholderClock`
/// (the real engine clock is M4.7's job, see `net::ClockSource`'s doc
/// comment).
fn start_test_server() -> NetworkServer {
    let identity = fresh_identity().expect("build test identity");
    let clock: Arc<dyn ClockSource> = Arc::new(PlaceholderClock::default());
    NetworkServer::spawn(NetworkConfig { port: 0 }, &identity, 48_000, clock)
        .expect("server must bind on an OS-chosen ephemeral port")
}

/// Dummy certificate verifier that accepts any certificate — see this
/// file's module doc comment for why that's fine here. Lifted from
/// `quinn`'s own `insecure_connection` example.
#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new() -> Arc<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Arc::new(Self(Arc::new(rustls::crypto::ring::default_provider())))
    }
}

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn insecure_client_config() -> quinn::ClientConfig {
    let crypto = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(SkipServerVerification::new())
        .with_no_client_auth();
    let quic_crypto = QuicClientConfig::try_from(crypto).expect("build test QuicClientConfig");
    quinn::ClientConfig::new(Arc::new(quic_crypto))
}

/// `NetworkServer::spawn` binds `0.0.0.0` (every interface) — a valid bind
/// address but not a valid one to *connect* to (quinn rejects "unspecified"
/// remote addresses outright). Tests always dial the server back over
/// loopback instead, keeping only the OS-assigned port from `local_addr()`.
fn loopback_addr(server: &NetworkServer) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.local_addr().port())
}

/// Connects a throwaway client endpoint to `addr`, trusting any cert (see
/// this file's module doc comment).
async fn connect(addr: SocketAddr) -> (quinn::Endpoint, quinn::Connection) {
    let unspecified = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let mut endpoint = quinn::Endpoint::client(unspecified).expect("bind client endpoint");
    endpoint.set_default_client_config(insecure_client_config());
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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
    let server = start_test_server();
    let (endpoint, connection) = connect(loopback_addr(&server)).await;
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

async fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) {
    tokio::time::timeout(timeout, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition must become true within the timeout");
}
