//! Inbound command queue (spec/04-data-model.md §4.6, TODO M4.5): decoded
//! `Command`s a connected client's control-stream task hands off here for
//! `mictrace-desktop`'s UI thread to drain and dispatch — the network
//! runtime never mutates application state directly (§4.6: "the server's own
//! UI uses the identical command path", which only makes sense if the
//! network side of that path is just handing commands to the same
//! dispatcher, not applying them itself).
//!
//! Bounded, and a full queue drops the newest command with a
//! `tracing::warn` rather than blocking the tokio worker thread on a mutex
//! the UI thread might not be draining (e.g. mid Stop/Start) — this crate's
//! established "never block the runtime on a slow/stalled peer" convention
//! (`registry::ClientRegistry::broadcast_datagram`'s "a slow client only
//! hurts itself").

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mictrace_proto::Command;

use crate::net::registry::ClientId;
use crate::net::waker::Waker;

/// Generous relative to how many commands one client could plausibly queue
/// up between two UI frames (a handful of clicks) times the max client
/// count (spec/00: up to 4) — sized so an ordinary burst never drops a
/// command, while still bounding worst-case memory if the UI thread ever
/// truly stalls.
const CAPACITY: usize = 256;

/// Shared handle: every clone refers to the same underlying queue (`Arc`
/// inside), matching `ClientRegistry`/`PendingPairings`'s established
/// shared-handle shape.
#[derive(Clone, Default)]
pub struct CommandInbox {
    inner: Arc<Mutex<VecDeque<(ClientId, Command)>>>,
    waker: Waker,
}

impl CommandInbox {
    /// An inbox that calls `waker` after every accepted push (TODO M4.20).
    pub(crate) fn with_waker(waker: Waker) -> Self {
        Self {
            inner: Arc::default(),
            waker,
        }
    }

    /// `net::connection`-internal: called from a connection's control-loop
    /// task for every decoded `Command` past the handshake (barring `Ping`,
    /// which that task still answers directly — see `connection::
    /// control_loop`'s doc comment).
    pub(crate) fn push(&self, client: ClientId, command: Command) {
        let mut queue = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if queue.len() >= CAPACITY {
            tracing::warn!(client, ?command, "command inbox full; dropping command");
            return;
        }
        queue.push_back((client, command));
        drop(queue);
        self.waker.wake();
    }

    /// Drains every currently-queued command, oldest first. Called once per
    /// UI frame from `MictraceApp` (never blocking — a plain mutex only
    /// ever held briefly by `push`/`drain`, same convention as
    /// `ClientRegistry::snapshot`).
    pub fn drain(&self) -> Vec<(ClientId, Command)> {
        let mut queue = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        queue.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_proto::AckVerdict;

    #[test]
    fn new_inbox_drains_empty() {
        let inbox = CommandInbox::default();
        assert!(inbox.drain().is_empty());
    }

    #[test]
    fn push_then_drain_preserves_order_and_client_id() {
        let inbox = CommandInbox::default();
        inbox.push(1, Command::Ping { t: 1 });
        inbox.push(2, Command::Ping { t: 2 });
        inbox.push(1, Command::Ping { t: 3 });
        let drained = inbox.drain();
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[0].0, 1);
        assert_eq!(drained[1].0, 2);
        assert_eq!(drained[2].0, 1);
        match &drained[0].1 {
            Command::Ping { t } => assert_eq!(*t, 1),
            other => panic!("expected Ping, got {other:?}"),
        }
    }

    #[test]
    fn drain_empties_the_queue() {
        let inbox = CommandInbox::default();
        inbox.push(1, Command::Ping { t: 1 });
        assert_eq!(inbox.drain().len(), 1);
        assert!(inbox.drain().is_empty());
    }

    #[test]
    fn a_full_queue_drops_the_newest_command_instead_of_blocking() {
        let inbox = CommandInbox::default();
        for i in 0..CAPACITY {
            inbox.push(0, Command::Ping { t: i as u64 });
        }
        // One more, past capacity -- must be dropped, not panic or grow
        // unbounded.
        inbox.push(
            0,
            Command::AckAlert {
                alert: 1,
                verdict: AckVerdict::Ack,
            },
        );
        let drained = inbox.drain();
        assert_eq!(drained.len(), CAPACITY);
        // The dropped command never made it in.
        assert!(drained
            .iter()
            .all(|(_, cmd)| matches!(cmd, Command::Ping { .. })));
    }
}
