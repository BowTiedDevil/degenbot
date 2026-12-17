#!/usr/bin/env bash
# Canonical degenbot Rust-extension build. One home for the workspace manifest,
# the binding crate, and the feature sets, so `just dev`, `just
# build-rust-extension`, and scripts/coverage.sh cannot drift apart (they
# historically did: the coverage arm claimed the dev feature set but built the
# defaults). Honors CARGO_TARGET_DIR — the justfile `target_dir`.
#
# Modes:
#   develop    editable install of the dev-feature extension  (`just dev`)
#   build      release-equivalent extension build, no install (`just build-rust-extension`)
#   wheel      dev-features extension wheel, no install (`just build-rust-extension-wheel`)
#   coverage   instrumented editable install, dev features    (scripts/coverage.sh)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

manifest="rust/Cargo.toml"
crate="degenbot_rs"

# tokio's full RuntimeMetrics getters sit behind the unstable API. The cfg is
# declared once in `.cargo/config.toml` (`[target.'cfg(all())'] rustflags`), so
# every cargo/uv build — including uv's PEP 517 project build — gets it. Setting
# RUSTFLAGS here would override the config (and drop the repo/container linker
# flag such as -fuse-ld=lld), so only coverage does it, because
# instrument-coverage cannot come from the shared config.
mode="${1:-}"
if [ "$#" -gt 0 ]; then shift; fi

case "$mode" in
    develop)
        uv run --no-sync maturin develop --features dev-features "$@"
        ;;
    build)
        cargo build --locked --manifest-path "$manifest" -p "$crate" --features extension-module "$@"
        ;;
    wheel)
        uv run --no-sync maturin build --features dev-features "$@"
        ;;

    coverage)
        RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--cfg tokio_unstable -C instrument-coverage" \
            uv run --no-sync maturin develop --features dev-features "$@"
        ;;
    *)
        printf 'usage: %s {develop|build|wheel|coverage}\n' "$(basename "$0")" >&2
        exit 2
        ;;
esac
