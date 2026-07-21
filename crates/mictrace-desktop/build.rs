use std::env;

/// Embeds the version `mictrace --version`/Diagnostics reports. CI's release
/// workflow sets `MICTRACE_VERSION` from the pushed tag before building;
/// local `cargo build`/`make dev`/`make prod` have no such env var, so this
/// falls back to `Cargo.toml`'s static `0.1.0` (see `workspace.package.version`
/// in the root `Cargo.toml` — this workspace isn't published, so that value
/// doesn't otherwise matter).
///
/// `rerun-if-env-changed` matters: without it, Cargo has no reason to know
/// `MICTRACE_VERSION` affects the build, so a cache-restored `target/` (e.g.
/// `Swatinem/rust-cache` in CI) could skip recompiling `version.rs` and ship
/// a stale embedded version.
fn main() {
    println!("cargo:rerun-if-env-changed=MICTRACE_VERSION");
    let version = env::var("MICTRACE_VERSION")
        .unwrap_or_else(|_| env::var("CARGO_PKG_VERSION").expect("Cargo always sets this"));
    println!("cargo:rustc-env=MICTRACE_VERSION={version}");
}
