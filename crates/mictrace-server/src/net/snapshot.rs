//! The latest published `StateSnapshot` (spec/03 §3.2's "full `StateSnapshot`
//! on join", TODO M4.5) — read by a connection task at `Welcome` time and by
//! the periodic state-hash broadcast. The snapshot's *content* is owned by
//! the UI thread (`MictraceApp`/`AudioSession` — spec/04 §4.6: "the desktop
//! app owns the state"); this is just a latest-wins mailbox the network
//! runtime can read without reaching into UI-thread state directly, same
//! shape as `mictrace_server::engine_thread::LatestMeters`.
//!
//! `MictraceApp` republishes every frame (see its call site's doc comment
//! for the cost reasoning) rather than only on a detected change — simpler,
//! and cheap enough at this scale that "only on change" would just be
//! premature complexity.

use std::sync::{Arc, Mutex};

use mictrace_proto::StateSnapshot;

/// Shared handle: every clone refers to the same underlying slot (`Arc`
/// inside), matching `ClientRegistry`/`CommandInbox`'s shared-handle shape.
#[derive(Clone, Default)]
pub struct SharedSnapshot {
    inner: Arc<Mutex<StateSnapshot>>,
}

impl SharedSnapshot {
    /// Replaces the published snapshot.
    pub fn publish(&self, snapshot: StateSnapshot) {
        *self.inner.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
    }

    /// A clone of the currently published snapshot — `StateSnapshot::default()`
    /// (empty but valid) until the app's first `publish` call, matching the
    /// pre-M4.5 `Welcome` behavior this replaces.
    pub fn get(&self) -> StateSnapshot {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_an_empty_but_valid_snapshot() {
        let shared = SharedSnapshot::default();
        assert_eq!(shared.get(), StateSnapshot::default());
    }

    #[test]
    fn publish_then_get_round_trips() {
        let shared = SharedSnapshot::default();
        let snapshot = StateSnapshot::new(vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
        shared.publish(snapshot.clone());
        assert_eq!(shared.get(), snapshot);
    }

    #[test]
    fn clones_share_the_same_underlying_slot() {
        let a = SharedSnapshot::default();
        let b = a.clone();
        let snapshot = StateSnapshot::new(vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
        a.publish(snapshot.clone());
        assert_eq!(b.get(), snapshot);
    }
}
