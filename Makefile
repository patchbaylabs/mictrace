# `bench-compare` and `dep-direction` below open with `set -euo pipefail`,
# which is bash-only: make defaults SHELL to /bin/sh, and /bin/sh is dash on
# Debian/Ubuntu, which rejects `-o pipefail` outright ("set: Illegal option -o
# pipefail"). It only works unset on macOS because /bin/sh there is bash in
# POSIX mode. Make deliberately does *not* import SHELL from the environment
# (unlike every other variable), so this has to be declared here rather than
# inherited from whoever's running it -- which is also why none of these
# recipes are affected by a developer's interactive shell being fish/zsh/etc.
SHELL := /bin/bash

.PHONY: help build check run dev prod test test-engine bench bench-tick bench-replay bench-compare \
        fmt fmt-check clippy lint miri loom dep-direction \
        fixtures-sync fixtures-new fixtures-import fixtures-gen calibrate mine mine-extract ci clean

help:
	@echo "mictrace make targets:"
	@echo "  build           cargo build --workspace"
	@echo "  check           cargo check --workspace"
	@echo "  dev             run the desktop app, debug build (fast to build, slow at runtime —"
	@echo "                  e.g. large-channel-count session start is visibly slower; window"
	@echo "                  title says '(debug build)' so it's never ambiguous which is running)"
	@echo "  prod            run the desktop app, release build (optimized; what a real show"
	@echo "                  should run — slower to build, no debug-build runtime cost)"
	@echo "  run             alias for dev"
	@echo "  test            cargo test --workspace"
	@echo "  test-engine     cargo test -p mictrace-engine"
	@echo "  bench           alias for bench-tick"
	@echo "  bench-tick      criterion tick benchmark (mictrace-engine), raw output"
	@echo "  bench-replay    criterion replay-write benchmark (mictrace-engine), raw output"
	@echo "  bench-compare   both benches with CI's ceiling/baseline checks"
	@echo "  fmt             cargo fmt --all"
	@echo "  fmt-check       cargo fmt --all -- --check"
	@echo "  clippy          cargo clippy --workspace --all-targets -D warnings"
	@echo "  lint            fmt-check + clippy"
	@echo "  dep-direction   verify engine/proto stay dependency-light (CI parity)"
	@echo "  miri            miri test on mictrace-engine's ring.rs only (CI parity)"
	@echo "  loom            loom concurrency test on ring.rs (opt-in locally, not in CI)"
	@echo "  fixtures-sync   fetch fixtures.lock's pinned revision into .fixtures/"
	@echo "  fixtures-new    scaffold a new fixture (CLASS=... SLUG=...)"
	@echo "  fixtures-import import a *.mtfixture bundle (FILE=...)"
	@echo "  fixtures-gen    synthesize fixtures at test time"
	@echo "  calibrate       sweep + generate fd_defaults.rs"
	@echo "  mine            sweep per-track WAVs under DIR=... (default: mineable/) with the"
	@echo "                  real FD detector, writing an Audacity label-track sidecar per"
	@echo "                  track (THRESHOLD=... to override the mining-tuned default score,"
	@echo "                  e.g. THRESHOLD=1 to over-fire more, or higher on a noisy show;"
	@echo "                  MIN_DURATION=... to override the 0.3s candidate-length floor)"
	@echo "  mine-extract    slice TRACK=... START=... END=... CLASS=... SLUG=... into a ready"
	@echo "                  faults/<class>/NNN-slug/ fixture (ARGS=... for extra mine flags,"
	@echo "                  e.g. ARGS=\"--labels labels.txt --lead-in 2\")"
	@echo "  ci              everything CI runs: lint, test, dep-direction, bench-compare, miri"
	@echo "  clean           cargo clean"

build:
	cargo build --workspace

check:
	cargo check --workspace

dev:
	cargo run -p mictrace-desktop

prod:
	cargo run --release -p mictrace-desktop

run: dev

test:
	cargo test --workspace

test-engine:
	cargo test -p mictrace-engine

bench: bench-tick

bench-tick:
	cargo bench -p mictrace-engine --bench tick

bench-replay:
	cargo bench -p mictrace-engine --bench replay_write

# Mirrors the bench-compare job in .github/workflows/ci.yml: hard-fail past the
# spec CPU-budget ceiling (25% of a 5ms tick, 01-architecture.md), non-fatal
# warning past 150% of the recorded baseline file.
bench-compare:
	@set -euo pipefail; \
	ceiling_ns=1250000; \
	run() { \
		name="$$1"; bench="$$2"; baseline_file="$$3"; \
		cargo bench -p mictrace-engine --bench "$$bench" -- --output-format bencher | tee /tmp/mictrace_bench_$$bench.txt; \
		line=$$(grep 'ns/iter' /tmp/mictrace_bench_$$bench.txt | tail -n1); \
		measured_ns=$$(echo "$$line" | sed -E 's/.*bench:[[:space:]]*([0-9,]+) ns.*/\1/' | tr -d ','); \
		echo "$$name measured: $${measured_ns} ns/iter"; \
		if [ "$$measured_ns" -gt "$$ceiling_ns" ]; then \
			echo "ERROR: $$name measured $${measured_ns} ns/iter, over the spec CPU budget ceiling of $${ceiling_ns} ns"; \
			exit 1; \
		fi; \
		baseline_ns=$$(head -n1 "$$baseline_file"); \
		warn_threshold=$$((baseline_ns * 3 / 2)); \
		if [ "$$measured_ns" -gt "$$warn_threshold" ]; then \
			echo "WARNING: $$name measured $${measured_ns} ns/iter, over 150% of the recorded baseline ($${baseline_ns} ns in $$baseline_file)"; \
		fi; \
	}; \
	run "tick" "tick" "crates/mictrace-engine/benches/baseline_ns.txt"; \
	run "replay write" "replay_write" "crates/mictrace-engine/benches/replay_write_baseline_ns.txt"

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

lint: fmt-check clippy

# Mirrors the dependency-direction job in .github/workflows/ci.yml: fail if
# mictrace-engine or mictrace-proto transitively pull in a known-heavy crate.
dep-direction:
	@set -euo pipefail; \
	heavy="cpal eframe egui glow wgpu winit tokio quinn quinn-proto opus audiopus mdns-sd rusqlite reqwest"; \
	fail=0; \
	for crate in mictrace-engine mictrace-proto; do \
		deps=$$(cargo tree -p "$$crate" --prefix none | tail -n +2 | awk '{print $$1}' | sort -u); \
		for h in $$heavy; do \
			if echo "$$deps" | grep -qx "$$h"; then \
				echo "ERROR: $$crate must stay dependency-light but transitively depends on '$$h'"; \
				fail=1; \
			fi; \
		done; \
	done; \
	exit $$fail

# Mirrors the miri job in .github/workflows/ci.yml, *including its `-- ring`
# filter* -- which this target previously dropped, silently turning a
# minutes-long run into an hours-long one. ring.rs is the only file in this
# workspace with hand-rolled atomics, so it's the only thing Miri has to say
# anything about; interpreting the crate's FD/LTC/calibrate/fixture-gate
# workloads through a MIR-level UB detector costs hours for no added UB
# coverage (that job's own comment says as much). The unfiltered run also
# needed `-Zmiri-disable-isolation` purely so replay.rs's export_wav tests
# could do real file I/O -- not needed once those tests aren't in scope, and
# CI doesn't set it either.
#
# `rustup run nightly` rather than `cargo +nightly`: `+toolchain` is a feature
# of rustup's cargo *shim*, so the target breaks with "no such command:
# `+nightly`" whenever a real cargo binary (Homebrew's, say) wins the PATH
# race against ~/.cargo/bin. `rustup run` works either way.
#
# Expect ~15 min (measured: 883s on an M-series laptop, 15 tests). Nearly all
# of that is ring::tests::concurrent_producer_consumer_never_panics driving
# 20k pushes against a spinning consumer -- it prints nothing while it runs,
# which looks like a hang and isn't. Note `-- ring` filters on test *name*
# substrings, not module paths, so a handful of unrelated tests whose names
# happen to contain "ring" come along too (including "du-ring"); harmless, and
# CI's filter behaves identically.
miri:
	MIRIFLAGS="-Zmiri-strict-provenance" rustup run nightly cargo miri test -p mictrace-engine -- ring

# `--lib ring::loom_tests` matters (see ring.rs's loom_tests doc comment):
# without it, --cfg loom applies to every target in the crate, including
# benches/integration tests that link the plain (non-test) lib artifact,
# which never gets dev-dependencies visible — the plain lib won't see `loom`
# at all, and non-loom tests would try to drive loom's runtime outside a
# model and panic. Not run in CI: loom's state-space exploration is slow.
loom:
	RUSTFLAGS="--cfg loom" cargo test --release -p mictrace-engine --lib ring::loom_tests

# No `xtask` cargo alias is configured (no .cargo/config.toml) -- these run
# the xtask binary the same way `cargo run -p xtask --` always resolves,
# rather than depending on each dev's machine having such an alias set up.

fixtures-sync:
	cargo run -p xtask -- fixture sync

fixtures-new:
	cargo run -p xtask -- fixture new $(CLASS) $(SLUG)

fixtures-import:
	cargo run -p xtask -- fixture import $(FILE)

fixtures-gen:
	cargo run -p xtask -- fixture-gen

calibrate:
	cargo run -p xtask -- calibrate

DIR ?= mineable

mine:
	cargo run -p xtask -- mine $(DIR) $(if $(THRESHOLD),--threshold $(THRESHOLD)) \
		$(if $(MIN_DURATION),--min-duration $(MIN_DURATION))

mine-extract:
	cargo run -p xtask -- mine extract $(TRACK) $(START) $(END) $(CLASS) $(SLUG) $(ARGS)

ci: lint test dep-direction bench-compare miri

clean:
	cargo clean
