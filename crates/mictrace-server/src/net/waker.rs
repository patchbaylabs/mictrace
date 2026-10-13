//! Optional wake callback (TODO M4.20): lets the embedding app learn that
//! the network runtime changed something the UI thread must service — a
//! command landed in the inbox, a pending pairing appeared or went away, a
//! client registered or unregistered — without this crate knowing anything
//! about the UI toolkit. `mictrace-desktop` passes a closure that calls
//! `egui::Context::request_repaint`, so an idle UI (audio stopped, no
//! input) still drains the inbox and shows a pairing prompt.
//!
//! The callback runs on a tokio worker thread. It must be cheap and
//! non-blocking, and every call site here invokes it **after** releasing
//! the lock guarding the state it just changed, so a callback that
//! (indirectly) reaches the UI thread's own lock-taking paths cannot
//! deadlock.

use std::fmt;
use std::sync::Arc;

/// Cheap-to-clone handle; the default is a no-op.
#[derive(Clone, Default)]
pub struct Waker(Option<Arc<dyn Fn() + Send + Sync>>);

impl Waker {
    pub fn new(callback: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self(Some(callback))
    }

    pub(crate) fn wake(&self) {
        if let Some(callback) = &self.0 {
            callback();
        }
    }
}

impl fmt::Debug for Waker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Waker(set)"
        } else {
            "Waker(none)"
        })
    }
}
