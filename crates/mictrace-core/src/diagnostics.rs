//! `tracing` ring-buffer subscriber backing the Diagnostics window
//! (spec/01-architecture.md §observability): techs won't run a terminal during
//! a show, so the last N log lines need to live in the app itself.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;
use tracing_subscriber::Layer;

pub const RING_CAPACITY: usize = 500;

/// Cheap to clone; every clone shares the same underlying ring.
#[derive(Clone, Default)]
pub struct LogRing(Arc<Mutex<VecDeque<String>>>);

impl LogRing {
    fn push(&self, line: String) {
        let mut buf = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if buf.len() == RING_CAPACITY {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    /// Oldest first, at most `RING_CAPACITY` lines.
    pub fn recent(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Oldest first, at most the last `n` lines — only clones the tail, not
    /// the whole ring. Diagnostics repaints this on every pointer-move event
    /// egui delivers to that window with no throttling (immediate-mode
    /// default), so cloning + re-laying-out all `RING_CAPACITY` (500) lines
    /// on every one of those was expensive enough to visibly perturb the
    /// real-time tick thread during continuous mouse movement; capping what
    /// actually gets rendered keeps that cost bounded regardless of how full
    /// the ring is.
    pub fn recent_n(&self, n: usize) -> Vec<String> {
        let buf = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let skip = buf.len().saturating_sub(n);
        buf.iter().skip(skip).cloned().collect()
    }
}

struct RingLayer {
    ring: LogRing,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.ring
            .push(format!("{:>5} {}", event.metadata().level(), visitor.0));
    }
}

/// Installs the process-wide subscriber (ring layer + stderr fmt layer) and
/// returns the handle the Diagnostics window polls. Call once, from `main`.
///
/// Defaults to `info` (overridable via `RUST_LOG`) so dependency trace spam
/// (e.g. winit) doesn't blow through `RING_CAPACITY` before real app events do.
pub fn init_tracing() -> LogRing {
    let ring = LogRing::default();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(RingLayer { ring: ring.clone() });
    // In tests multiple crates may already have installed a subscriber; that's fine,
    // this ring just won't receive events in that case.
    let _ = tracing::subscriber::set_global_default(subscriber);
    ring
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_caps_at_capacity_and_drops_oldest() {
        let ring = LogRing::default();
        for i in 0..RING_CAPACITY + 10 {
            ring.push(format!("line {i}"));
        }
        let recent = ring.recent();
        assert_eq!(recent.len(), RING_CAPACITY);
        assert_eq!(recent[0], "line 10");
        assert_eq!(
            recent[recent.len() - 1],
            format!("line {}", RING_CAPACITY + 9)
        );
    }

    #[test]
    fn ring_layer_captures_events() {
        let ring = LogRing::default();
        let subscriber = tracing_subscriber::registry().with(RingLayer { ring: ring.clone() });
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("hello from diagnostics test");
        });
        let recent = ring.recent();
        assert!(recent
            .iter()
            .any(|l| l.contains("hello from diagnostics test")));
    }
}
