//! Build-time version info, shown by `mictrace --version` and the
//! Diagnostics panel. `VERSION` is embedded by `build.rs` — see there for
//! how it's sourced (a tagged CI release vs. a local dev build).

pub const VERSION: &str = env!("MICTRACE_VERSION");

/// `debug_assertions` is on for `cargo run`/`make dev` (no optimizations —
/// among other things, this is why starting a large-channel-count session
/// takes visibly longer: `mictrace_engine::replay`'s per-channel ring
/// zero-init only collapses to a fast lazy-zeroed allocation when LLVM's
/// optimizer actually runs) and off for `cargo run --release`/`make prod`.
/// Surfaced in the startup log, window title, and Diagnostics panel so it's
/// obvious after launch which one is running, not just from the command
/// used to start it.
pub const BUILD_KIND: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};
