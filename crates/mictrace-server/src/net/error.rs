//! Top-level network errors — everything `net::NetworkServer`'s public API
//! can return. Per-connection failures (a malformed frame from one client,
//! a stream reset) are deliberately *not* funneled through this type: they
//! never leave `net::connection`'s task (logged via `tracing`, that
//! connection is dropped) since one misbehaving client must never be able
//! to surface an `Err` anywhere the rest of the server would have to react
//! to (spec/03 §3.7: "a slow/bad client only hurts itself").

use std::net::SocketAddr;

use thiserror::Error;

use crate::net::identity::IdentityError;
use crate::net::registry::ClientId;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetworkError {
    #[error("failed to build the server's TLS identity: {0}")]
    Identity(#[from] IdentityError),

    #[error("failed to bind the QUIC endpoint on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },

    #[error("failed to start the network runtime: {0}")]
    Runtime(std::io::Error),

    #[error("no client with id {0} is currently connected")]
    UnknownClient(ClientId),

    #[error("protocol codec error: {0}")]
    Proto(#[from] mictrace_proto::ProtoError),

    #[error("failed to send datagram: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
}
