.PHONY: help build check run test test-engine bench fmt fmt-check clippy lint miri loom \
        fixtures-sync fixtures-new fixtures-import fixtures-gen calibrate ci clean

help:
	@echo "mictrace make targets:"
	@echo "  build           cargo build --workspace"
	@echo "  check           cargo check --workspace"
	@echo "  run             run the desktop app (mictrace-desktop)"
	@echo "  test            cargo test --workspace"
	@echo "  test-engine     cargo test -p mictrace-engine"
	@echo "  bench           criterion tick benchmark (mictrace-engine)"
	@echo "  fmt             cargo fmt --all"
	@echo "  fmt-check       cargo fmt --all -- --check"
	@echo "  clippy          cargo clippy --workspace --all-targets -D warnings"
	@echo "  lint            fmt-check + clippy"
	@echo "  miri            miri test on mictrace-engine (ring.rs UB checks)"
	@echo "  loom            loom concurrency test on mictrace-engine (opt-in, slow)"
	@echo "  fixtures-sync   fetch fixtures.lock's pinned revision into .fixtures/"
	@echo "  fixtures-new    scaffold a new fixture (CLASS=... SLUG=...)"
	@echo "  fixtures-import import a *.mtfixture bundle (FILE=...)"
	@echo "  fixtures-gen    synthesize fixtures at test time"
	@echo "  calibrate       sweep + generate scp_defaults.rs"
	@echo "  ci              run the checks CI runs (fmt-check, clippy, test)"
	@echo "  clean           cargo clean"

build:
	cargo build --workspace

check:
	cargo check --workspace

run:
	cargo run -p mictrace-desktop

test:
	cargo test --workspace

test-engine:
	cargo test -p mictrace-engine

bench:
	cargo bench -p mictrace-engine --bench tick

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

lint: fmt-check clippy

miri:
	cargo +nightly miri test -p mictrace-engine

loom:
	RUSTFLAGS="--cfg loom" cargo test --release -p mictrace-engine

fixtures-sync:
	cargo xtask fixture sync

fixtures-new:
	cargo xtask fixture new $(CLASS) $(SLUG)

fixtures-import:
	cargo xtask fixture import $(FILE)

fixtures-gen:
	cargo xtask fixture-gen

calibrate:
	cargo xtask calibrate

ci: lint test

clean:
	cargo clean
