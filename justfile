# One home for the workspace-lane gated feature ride (ADR-084 D3): every
# recipe that promises "the fixture-corpus and lab features ride every lane"
# derives its list from this definition, so a new gated corpus cannot be
# silently skipped by one leg while riding another.
#
# The list is complete against the manifests, and what it does NOT carry is
# named here with its reason (the audit that reconciles it is
# `scripts/feature_lane_inventory.py`: run it with every workspace feature to
# list the gated units, then with this ride's set to see the difference):
#
#   degenbot-simulation/evm2-jit     12 units (jit.rs, frame_replay_jit.rs,
#                                    jit_spine.rs). Opt-in JIT lane: it needs the
#                                    evm2-jit build toolchain and llvm-sys, which
#                                    no CI runner provisions and which would put
#                                    an LLVM link into every workspace test
#                                    binary. Stayed out on purpose; the CI rust
#                                    job states the same exclusion.
#   degenbot-arbitrage/order-index   4 units (admission.rs). Rides its own
#                                    configuration lane instead:
#                                    `test-rust-policy-lane <package> order-index`
#                                    (ci.yml matrix), which asserts the feature
#                                    reached the resolved graph before running.
#
# Two more gates gate test code and need no entry because the workspace ride
# already compiles them: a feature that is in its package's `default` set is on
# in every build here (degenbot_rs auto-initialize/submission/aave-updater/rpc;
# degenbot-order-index envelope, whose 8 envelope_invariant units run under
# `just test-rust-nextest -p degenbot-order-index`). `degenbot-db/writer` is
# reached through `sql-ledger`, which forwards to it.
gated_features := "degenbot-pools/capture-fixtures,degenbot-pools/cache-lab,degenbot-pools/telemetry,degenbot-bot/executor-ab-probe,degenbot-simulation/test-harness,degenbot-simulation/probe-support,degenbot-arbitrage/probe-support,degenbot-db/sql-ledger,degenbot-solver-lab/capture-fixtures,degenbot-solver-lab/cache-lab,degenbot-rpc/cassette-artifacts"

# Justfile for degenbot development
# https://github.com/casey/just

# Cargo target directory — per-environment, like UV_PROJECT_ENVIRONMENT and
# PYTHONPYCACHEPREFIX. The repo is bind-mounted between host and container, so a
# shared target dir makes the two sides fight over cargo fingerprints and
# artifacts; point each environment at its own dir (container: devcontainer.json;
# host: .envrc). Defaults to rust/target for CI and a bare checkout.
target_dir := env_var_or_default("CARGO_TARGET_DIR", "rust/target")

# The project-venv command prefix. `--no-sync` skips uv's project build so
# `uv run` does not re-link the extension before every recipe; a plain `uv sync`
# now builds the same dev-features extension (pyproject.toml
# `config-settings-package`), so this is a speed choice, not a correctness
# guard. Defined once so recipes never hand-write the flag.
# Recipe argv reaches the body as real positional parameters, so "$@"
# forwards each argument exactly as the caller typed it (a `{{ args }}` text
# splice re-splits quoted words in bash and silently runs the wrong thing).
set positional-arguments := true

py_run := "uv run --no-sync"
# Root pytest runs through the lock venv like every other Python command.
pytest_run := "uv run --no-sync pytest"

# The python linters are dev dependencies (`[dependency-groups] dev` in
# pyproject.toml) run out of the lock venv, so `uv.lock` owns their versions:
# `ruff format` / `check --fix` and the gen-stubs pipeline whose output lands in
# the committed stub tree produce the same bytes here as in CI, and a version
# move is a lock diff rather than a recipe edit. `just update-deps`
# (`uv lock --upgrade`) is what advances them.
#
# The npm tools the markdown and commit-message gates run have no python lock to
# live in: markdownlint-cli2 carries the one literal below, used by both markdown
# recipes AND the commit-time hook (scripts/gates.toml), and @commitlint/cli's
# literal must agree across prek.toml and the commit-range recipe. CI lints
# through that recipe, so ci.yml names no version of its own
# (tests/test_commitlint_push_gate.py).
markdownlint_cli := "markdownlint-cli2@0.24.1"

# Default recipe - show available commands
default:
    @just --list


# Print the current environment's virtualenv path (host or container, whichever
# is active — uv resolves it from UV_PROJECT_ENVIRONMENT or a local .venv).
venv:
    @{{ py_run }} python -c 'import sys; print(sys.prefix)'


# Run a command against the project venv without hand-writing `--no-sync`
# (ad-hoc use; recipes should use `{{ py_run }}` directly, which preserves
# argument quoting).
py *args:
    # argv is forwarded word-for-word through "$@"; a text splice of the raw
    # args would re-parse the joined text in bash (the paren in
    # `just py python -c 'x=f(1)'` breaks a splice).
    {{ py_run }} "$@"

# Print the project's single source-of-truth version (the [workspace.package]
# literal in rust/Cargo.toml, inherited by every crate + bridged into the wheel
# by maturin — ADR-009).
version:
    #!/usr/bin/env python3
    import json, subprocess
    meta = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1",
         "--manifest-path", "rust/Cargo.toml", "--no-deps"]
    )
    pkgs = json.loads(meta)["packages"]
    print(next(p["version"] for p in pkgs if p["name"] == "degenbot_rs"))

# Bump every crate to a new SEMVER version in one atomic edit (ADR-009 lockstep).
# cargo-edit updates the [workspace.package] literal, every inherited [package]
# version, every internal [workspace.dependencies] requirement, and Cargo.lock —
# version drift that felled the 0.6.0-alpha.6 crates.io publish is impossible
# here. Pass the crates.io SEMVER form (0.6.0-alpha.7), not the PEP440 tag form
# (0.6.0a7). Requires cargo-edit: cargo install cargo-edit
bump-version version:
    cargo set-version --workspace {{ version }} --manifest-path rust/Cargo.toml

#
# Release-checklist step (schema-carrying releases): bump the Rust schema
# ritual in lockstep — `RUST_SCHEMA_VERSION` in `degenbot-db/src/schema.rs` →
# append the matching `MigrationStep` to `RUST_MIGRATIONS` in
# `degenbot-db/src/migrate.rs` → extend the fixture matrix (one DB per released
# revision). Verify the publish chain with `just publish-dry-run`.

# ========== Rust Development ==========

# Local Cargo and maturin development builds intentionally use the workspace
# [profile.dev]: opt-level = 1, no LTO or stripping, and line-tables-only debug
# info. This favors representative optimization while keeping rebuilds cheaper
# than release. Release builds keep thin LTO and stripping, with the ADR-088
# codegen shape: member default 16 units, the degenbot_rs cdylib pinned to 1.

# Print the active Rust toolchain and the repository policy. The root
# rust-toolchain.toml pins development and release builds to Rust 1.100.1;
# the workspace MSRV is Rust 1.100, checked by `just check-msrv` (CI's msrv
# job). The devcontainer runs the distro's Rust -- un-pinned, at the MSRV
# floor or newer -- instead of a rustup-managed stream (ADR-116).
toolchain:
    @echo "Pinned Rust policy: 1.100.1 (workspace MSRV: 1.100)"
    @rustc --version
    @cargo --version

# Classify the active toolchain against the workspace contract and enforce its
# floor. Tiers, not a hard pin: any toolchain meeting the MSRV certifies the
# portable contract (build, tests, architecture gates, clippy's deny-by-default
# lints), while the strict lint/format layer is the reference channel's verdict
# and runs in CI — a compliant contributor's toolchain vintage must never fail a
# gate. Classification lives in scripts/toolchain_tier.sh (one owner).
check-toolchain:
    #!/usr/bin/env bash
    set -euo pipefail
    tier="$(scripts/toolchain_tier.sh)"
    echo "toolchain: $tier tier certified"

# Resolves the reth-vs-anvil ambiguity behind tests reporting an anvil
# conclusion from a reth response. Ask the node; never infer from PATH.
# Measured shape matrix and sim-gate implications: /skill:node-identity
node-identity:
    @node="${TEST_ETHEREUM_HEAD_NODE_URIS:?set TEST_ETHEREUM_HEAD_NODE_URIS}"; \
        curl -s -X POST -H 'content-type: application/json' \
        --data '{"jsonrpc":"2.0","id":1,"method":"web3_clientVersion","params":[]}' \
        "${node%%,*}"

# Run the standalone-Rust-consumer smoke (ADR-005 standalone claim). Proves a
# `cargo add degenbot` consumer reaches BotState/DexIdentity/calc math with no
# Python in the build graph. `examples/standalone_consumer.rs` panic!s on any
# check failure, so this is the standalone-consumer gate. The example is a
# `cargo add degenbot` showcase binary AND a CI-runnable assertion.
test-standalone:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot --example standalone_consumer
    # The WS-ingestion crate's headless boot (no Python, no net) is an
    # owning-crate integration test, invoked directly: this recipe backs
    # `test-rust-dev` in CI with NO uv, and `test-rust-nextest` strictly
    # requires uv.
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot-ingestion --test headless_boot

# ========== Tests ==========
#
# "Run the tests" is no longer a language choice: Python is a driver shell over
# the Rust core, so the default gate runs BOTH the native Rust suite and the
# full pytest suite (which itself drives the core through the PyO3 seam, golden
# on-chain-oracle replay, and the relocated seam suites) under one entrypoint.
# CI still addresses the language tracks directly (`test-rust` / `test-python`)
# so the python-version matrix and job partitioning keep working; the pre-push
# stage runs neither — it carries the whole-tree lint/format contract plus
# `just test-rust-affected`, the Rust tests of the packages a push touches.
# Deliberately excluded from `test` (run on demand):
# toolchain-gated Tier-3 harness rebuilds (`test-tier3` / `verify-tier3-*`),
# net-gated suites (`test-fork`, `record-golden`, `verify-deployments`), and the
# release-profile leg (`test-rust-release`), which stays out of the dev loop and
# runs in CI. Its bug class, a mutation inside a conditionally-evaluated
# `debug_assert!` expression, is denied as a lint at dev speed where the lint
# can see it (`debug_assert_with_mut_call`); the leg stays the whole-class
# backstop at the boundary.

# Default gate: workspace lint (fails fast) + the retirement-tripwire ratchet +
# standalone smoke + cargo workspace + full pytest + the executor contract lane
# (ordinary Forge tree + trusted production calldata; the live PoolManager
# parity lane is explicit-only via `just test-executor`). The ratchet is a ~1s
# source scan (ADR-087 D4), so it rides here as well as at pre-push: a tripwire
# introduced while iterating fails at `just test`, not only at the push that
# follows.
test: lint-rust-check lint-tripwire-ratchet test-rust-nextest test-python test-executor-offline check-consumer-probes

# Run the pre-push gates before `git push`. prek.toml's
# `stages = ["pre-push"]` entries are the single owner of the gate list (the
# push-gate manifest, ADR-074); this recipe only delegates to them, so it can
# never drift into a shorter list that reports green while the push is blocked
# by a gate the recipe never ran. prek is a global uv tool (see
# `just setup-git-hooks`), installed on demand here.
#
# live-invariant gate (ADR-087 D2): watches the live `stages = ["pre-push"]` entries in prek.toml; not tripwire precedent.
pre-push:
    #!/usr/bin/env bash
    set -euo pipefail
    command -v prek >/dev/null 2>&1 || uv tool install prek
    prek run --stage pre-push

# Run only the Rust track: the standalone smoke, the cargo workspace suite, and
# the shipped-profile (release) leg. This aggregator is the whole truth for a
# human and for the push hook; CI splits the two halves into its `rust-test` and
# `rust-release-tests` jobs so one profile's link cost cannot delay the other's
# verdict.
test-rust: check-toolchain test-rust-dev test-rust-release

# The dev-profile half of `test-rust`: the standalone smoke plus every workspace
# suite. Pure cargo plus a `python3` on PATH (the `degenbot-config`
# env-surface adapters run the shared scanner in `scripts/env_surface.py`; a
# declared test-tool dependency, and its absence is a named refusal), and it
# tolerates a missing `uv` (best-effort LIBDIR probe).
test-rust-dev: check-toolchain test-standalone
    #!/usr/bin/env bash
    set -euo pipefail

    # The venv python's LIBDIR for LD_LIBRARY_PATH (dep-crate test binaries
    # link libpython). BEST-EFFORT BY CONTRACT, unlike the rest of this recipe
    # (which fails closed): CI's `rust-test` job provisions no `uv`; an omitted
    # probe just lets rust-lld autoprobe a LIBDIR. Tolerated ONLY here --
    # `test-rust-nextest` and the coverage recipe are uv-required by design and
    # stay strict.
    python_libdir=""
    if command -v uv >/dev/null 2>&1; then
        python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))' || true)"
    else
        echo "note: uv not found; skipping the python-libdir probe (best-effort)" >&2
    fi
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    # vendored deployments.json (degenbot-uniswap) must match the canonical
    # Python-tree registry file byte-for-byte: a crate can only embed
    # in-tarball files, so the embed uses the in-crate mirror
    cmp -s src/degenbot/registry/deployments.json rust/crates/foundation/degenbot-uniswap/src/deployments.json || { echo 'ERROR: deployments.json vendor drift (canonical vs degenbot-uniswap mirror)' >&2; exit 1; }
    # The fixture-corpus and lab features ride every workspace lane (ADR-084
    # D3): the corpora, the simulation harness, and the cache-lab strategies
    # stay EXECUTED here, never silently skipped behind required-features, and
    # the assertion-free green exit of a zero-match filter can not hide a lost
    # corpus.
    # Cargo shares process-global signal and tracing state across test workers;
    # nextest supplies the process isolation these tests require by default.
    cargo test --locked --manifest-path rust/Cargo.toml --workspace --features {{ gated_features }} -- --test-threads=1

# The fixture surface (`probe_support`) is a NON-DEFAULT feature of both engine
# crates: a default build compiles none of it and links none of its deps, so
# nothing that ships can lean on a fixture contract or its waived lint set.
# Checked PER PACKAGE on purpose — a workspace build unifies features, so a
# consumer that names the feature (the engine-lab tool package) would otherwise
# smuggle it into this proof.
probe-surface-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cd rust
    fail=0
    # Both crates declare the feature (a control: a check that cannot fire is
    # not a check) and declare it OUTSIDE `default`; and the module declaration
    # is what carries the gate.
    meta_file="$(mktemp)"
    cargo metadata --no-deps --format-version 1 >"$meta_file"
    # one-line assert: the feature exists AND is not in `default`
    probe_feature_ok='import json, sys; pkg = next(p for p in json.load(open(sys.argv[2]))["packages"] if p["name"] == sys.argv[1]); f = pkg["features"]; assert "probe-support" in f, pkg["name"] + " declares no probe-support feature"; assert "probe-support" not in f.get("default", []), pkg["name"] + " enables probe-support by default"'
    for pkg in degenbot-simulation degenbot-arbitrage; do
        if ! python3 -c "$probe_feature_ok" "$pkg" "$meta_file"; then
            echo "ERROR: $pkg does not declare a non-default probe-support feature" >&2
            fail=1
        fi
        if ! grep -A2 -F '#[cfg(feature = "probe-support")]' \
            "crates/engine/$pkg/src/lib.rs" | grep -qF 'pub mod probe_support;'; then
            echo "ERROR: $pkg declares probe_support without the feature gate" >&2
            fail=1
        fi
    done
    # degenbot-arbitrage's OWN fixture edges are optional and enabled only by
    # the feature. (Transitive presence proves nothing here: alloy brings
    # serde_json and degenbot-simulation brings alloy-eip7928 in every build, so
    # "absent from cargo tree" would be a false claim and a check that cannot
    # distinguish a working gate from a typo. What the card asks for is that
    # THIS crate's fixture surface — and its own edges to those crates — are
    # feature-gated.)
    probe_edges_ok='import json, sys; pkg = next(p for p in json.load(open(sys.argv[1]))["packages"] if p["name"] == "degenbot-arbitrage"); deps = {d["name"]: d for d in pkg["dependencies"] if not d.get("kind")}; feat = pkg["features"]["probe-support"]; missing = [n for n in sys.argv[2:] if "dep:" + n not in feat]; assert not missing, "probe-support does not pull " + str(missing); leaked = [n for n in sys.argv[2:] if n in deps and not deps[n]["optional"]]; assert not leaked, "these fixture edges are not optional: " + str(leaked)'
    if ! python3 -c "$probe_edges_ok" "$meta_file" serde_json tower alloy-eip7928; then
        echo "ERROR: degenbot-arbitrage has a fixture edge outside probe-support" >&2
        fail=1
    fi
    rm -f "$meta_file"
    # Both build legs compile. The default leg is the SHIPPED library (what a
    # dependent compiles) with the feature off; the crate's own lib-test target
    # is a fixture consumer like the engine-lab package, so it rides the lane
    # features (`gated_features`) exactly as the `test-harness` lab does.
    cargo check --locked -p degenbot-simulation -p degenbot-arbitrage \
        --lib --no-default-features
    cargo check --locked -p degenbot-simulation -p degenbot-arbitrage \
        --all-targets \
        --features degenbot-simulation/probe-support,degenbot-arbitrage/probe-support
    exit "$fail"


# Reproduce CI's test-binary build exactly (ci.yml sets these two globally):
# a crate-private fn's LAYOUT can depend on profile flags -- the ADR-071 D3
# entry-row identity gate failed in CI under exactly these while passing
# locally (2026-10-14). Any "passes here, fails in CI" suspicion gets
# reproduced with this recipe before anything else is theorized.
test-rust-ci:
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 just test-rust


# Two-sided golden replay gate (offline): the owning `degenbot-pools`
# integration tests assert the contract over both committed corpora — profit
# under-shoot bounded by PROFIT_EPS, over-shoot past the few-wei tolerance,
# determinism across repetitions, and null-golden reconciliation — through the
# canonical nextest lane (the selector fails closed on zero matches). The
# solver-lab replay follows as the non-gating measurement/readout pass over
# the same corpora; its stale-golden regeneration (`--regen-golden`,
# over-shoot-only) stays a manual write mode. The deterministic walk-budget
# check is a separate blocking gate. Golden replay and budgets block in CI;
# the pre-push stage runs `just test-rust-affected`, not this recipe. The tests
# read the corpora from the pools crate's fixture home behind the package's
# `capture-fixtures` feature, which the nextest lane enables; the lab binary
# reads the same home through the tool package's `capture-fixtures` forward.
generate-walk-budgets:
    cd rust && cargo run --locked -q -p degenbot-solver-lab --features capture-fixtures,telemetry --bin concentrated_liquidity_solve_replay -- --generate-budgets crates/foundation/degenbot-pools/tests/fixtures/concentrated_liquidity_capture_offline.jsonl

check-walk-budgets:
    cd rust && cargo run --locked -q -p degenbot-solver-lab --features capture-fixtures,telemetry --bin concentrated_liquidity_solve_replay -- --check-budgets crates/foundation/degenbot-pools/tests/fixtures/concentrated_liquidity_capture_offline.jsonl

# Resolve every `test(...)` selector in the rust/.config/nextest.toml profile
# against real test functions. A per-test override exists to grant ONE test a
# budget the default bound would fail; when that test is renamed and the selector
# is not, the override grants its budget to nothing, the test it was written for
# is killed by the default bound again, and the gate reports as flaky in every
# lane. Fast and static: no build, no test run, no node.
check-nextest-filters:
    python3 scripts/hooks/nextest_filter_resolution.py

test-golden-replay:
    just test-rust-nextest -p degenbot-pools -E 'binary(concentrated_liquidity_golden_replay)'
    cd rust && cargo run --locked -q -p degenbot-solver-lab --features capture-fixtures --bin concentrated_liquidity_solve_replay -- crates/foundation/degenbot-pools/tests/fixtures/concentrated_liquidity_capture_offline.jsonl
    cd rust && cargo run --locked -q -p degenbot-solver-lab --features capture-fixtures --bin concentrated_liquidity_solve_replay -- crates/foundation/degenbot-pools/tests/fixtures/heavy_concentrated_liquidity_solve_captures.jsonl
    just check-walk-budgets


# Run the cargo workspace suite under cargo-nextest: per-process test
# isolation, cross-binary parallelism, and per-test durations as JUnit XML at
# <cargo target dir>/nextest/ci/nextest-ci.junit.xml. `--no-fail-fast` so one failing
# test never aborts the whole run.
# Requires cargo-nextest: cargo install --locked cargo-nextest
# Extra args forward to `cargo nextest run` (e.g. `just test-rust-nextest -E 'test(foo) or test(bar)'`
# or `just test-rust-nextest -p degenbot-substrate`). They cross the recipe
# boundary as real argv (`"$@"` under `set positional-arguments`), so quoted
# multi-word filters keep their grouping and parens are never bash-parsed.
# `-p`/`--package` must ALSO drop the trailing `--workspace`: nextest gives
# --workspace precedence and silently runs every workspace member when both
# selections are present, so the documented `-p <crate>` narrowing would never
# narrow. The gated feature list narrows with it: each entry is `<package>/
# <feature>`, and a selection keeps exactly the entries whose owning package it
# selected (`-p degenbot-pools` keeps the two pools entries) and drops the rest
# — cargo rejects a feature spec naming a package the run does not select
# (`the package 'degenbot-pools' does not contain these features: degenbot-bot/
# executor-ab-probe, ...`). A selection whose packages own none of them passes
# no `--features` at all.
#
# Why the whole-workspace default over `-p <crate>`: resolver v3 unifies
# features for `--workspace`, so its artifacts are the one warm, canonical set
# in `rust/target`. A `-p <crate>` selection unifies features differently
# (core crates lose the `pyo3` feature the binding layer enables; dep features
# like tokio's shrink), so cargo stores a second rlib set under different
# metadata hashes — alternating between the two rebuilds shared dependencies on
# every shared edit (measured: `-p degenbot-simulation` recompiled 6 just-built
# crates in ~1m; a leaf crate pays nothing). The workspace run also executes
# every crate's suite, catching cross-crate fallout (signature changes
# rippling into dependents, e.g. examples/settlement_bot) that a scoped run
# never sees.
# The pre-push test leg: the packages the outgoing diff touches plus every
# package that depends on them, so a foundation-crate edit re-runs the
# dependents that consume it. An edit to a workspace-wide build input
# (`rust/Cargo.toml`, the lockfile, nextest and toolchain config,
# `.cargo/config.toml`, `pyproject.toml`) invalidates every member instead, as
# does a deletion no member owns: the tree that owned it may have gone with it,
# and its former consumers can only declare themselves through their own
# changed files. The whole workspace suite otherwise stays CI's job, where its
# legs run as parallel jobs; repeating it serially before every push is what
# made a session long without telling anyone anything a push could not already
# prove.
# Loose-object housekeeping. Not a verdict about the tree, so it is not a gate:
# it rewrites the object database, and a push hook that mutates the repository
# is a side effect nobody asked for. Run it when the object DB grows.
gc-objects:
    scripts/hooks/object-gc.sh

test-rust-affected:
    #!/usr/bin/env bash
    set -euo pipefail
    packages="$(python3 scripts/rust_affected_packages.py)"
    if [ -z "$packages" ]; then
        echo "pre-push: the outgoing diff touches no Rust package; no test leg runs."
        exit 0
    fi
    echo "pre-push: testing what this push changes: $packages"
    just test-rust-nextest $packages

# Run degenbot-pools with live walk counters and capture fixtures. Default
# builds flush WalkStats to zero, so count-identity checks must use this lane
# and reject missing measurements rather than accepting zero == zero.
test-pools-telemetry *args: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    cargo nextest run --locked --manifest-path rust/Cargo.toml -p degenbot-pools \
        --profile ci --no-fail-fast \
        --features degenbot-pools/capture-fixtures,degenbot-pools/cache-lab,degenbot-pools/telemetry "$@"

test-rust-nextest *args: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    # argv rides "$@" — each flag and its value reach cargo intact (`-p <crate>`,
    # `-E 'test(a) or test(b)'`). `-p`/`--package` must ALSO drop the trailing
    # `--workspace`: nextest gives --workspace precedence and silently runs
    # every workspace member when both selections are present, and the same
    # scan records the selected packages so the gated feature list can narrow
    # to what those packages own.
    selection="--workspace"
    # Fixture-corpus and lab features ride every lane (ADR-084): the golden
    # corpora, the simulation harness, the cache-lab strategies behind their
    # gated module, and degenbot-db's statement-ledger fixture capability (its
    # integration tests name `fixture::FixtureDb`) are executed here, never
    # silently skipped behind required-features. Every entry is tagged with its
    # owning package, the text before the first `/` (the same prefix cargo
    # binds a feature spec to).
    fixed_features="{{ gated_features }}"
    packages=""
    pending_package=""
    for arg in "$@"; do
        if [ -n "$pending_package" ]; then
            packages="$packages $arg"
            pending_package=""
            continue
        fi
        case "$arg" in
            -p|--package) selection=""; pending_package=1 ;;
            --package=*) selection=""; packages="$packages ${arg#--package=}" ;;
            -p?*) selection=""; packages="$packages ${arg#-p}" ;;
        esac
    done
    if [ -n "$packages" ]; then
        # A narrowed selection carries exactly the gated features its own
        # packages declare. Handing it the whole list is a cargo error (the
        # package does not contain another package's features), and passing
        # none when some are owned would leave that package's corpora behind
        # required-features — green over a silently skipped corpus. The
        # unselected packages' gated binaries are not in this run at all, so
        # nothing is skipped by leaving their features out.
        selected_features=""
        for feature in ${fixed_features//,/ }; do
            for package in $packages; do
                # `name@version` package specs still name the same package.
                if [ "${package%%@*}" = "${feature%%/*}" ]; then
                    selected_features="${selected_features:+$selected_features,}$feature"
                fi
            done
        done
        fixed_features="$selected_features"
    fi
    # An empty --features value is a cargo error, so a selection that owns no
    # gated feature passes no flag.
    feature_flag=""
    if [ -n "$fixed_features" ]; then
        feature_flag="--features $fixed_features"
    fi
    cargo nextest run --locked --manifest-path rust/Cargo.toml $selection --profile ci --no-fail-fast $feature_flag "$@"

# The feature-gated lane (offline): every test the canonical gated features
# and the observability family compile, selected by ONE filter GENERATED from
# scripts/feature_lane_inventory.py -- never a hand list. The script enumerates
# every feature-gated test target and inline item mechanically (cargo metadata
# for required-features targets, a module walk for inline cfged items), reads the
# owning-ADR dispositions that keep live/ignored/measurement units out of this
# lane, and prints the nextest -E expression those dispositions imply. The same
# generated expression then runs the suite, and the two lists captured
# afterwards prove the selection in both directions: the filtered list selects
# every offline unit and no excluded one, and the UNFILTERED list fails the same
# reconciliation (the negative probe) -- so a live probe or abort-by-design
# repro cannot become a green run by disappearing. The lane's feature set is the
# canonical fixed list plus degenbot-bot/otel, degenbot_rs/otel, and
# degenbot-arbitrage/otel-replay; the otel-gated tests exist only here, and the
# live Jaeger E2E legs and the TLS abort repro stay out by ADR-043's recorded
# dispositions. Extra args forward to cargo nextest run.
test-rust-feature-lanes *args: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    lane_features="{{ gated_features }},degenbot-bot/otel,degenbot_rs/otel,degenbot-arbitrage/otel-replay,degenbot/soak"
    python3 scripts/feature_lane_inventory.py --features "$lane_features" check
    lane_filter="$(python3 scripts/feature_lane_inventory.py --features "$lane_features" filter)"
    python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    cargo nextest run --locked --manifest-path rust/Cargo.toml --workspace --profile ci --no-fail-fast \
        --features "$lane_features" -E "$lane_filter" "$@"
    capture_dir="$(mktemp -d)"
    trap 'rm -rf "$capture_dir"' EXIT
    cargo nextest list --locked --manifest-path rust/Cargo.toml --workspace \
        --features "$lane_features" -E "$lane_filter" --message-format json > "$capture_dir/filtered.json"
    cargo nextest list --locked --manifest-path rust/Cargo.toml --workspace \
        --features "$lane_features" --message-format json > "$capture_dir/unfiltered.json"
    python3 scripts/feature_lane_inventory.py --features "$lane_features" verify \
        --list "$capture_dir/filtered.json" --negative-probe "$capture_dir/unfiltered.json"

# The feature-lane inventory's own probes: the synthetic workspace and captures
# (both reconciliation directions, the negative probe, and the fail-closed
# refusals) plus the committed tree's reconciliation. No extension build: the
# gate is a stdlib script, so this narrows without the dev recipe.
check-feature-lane-inventory *args:
    {{ pytest_run }} tests/test_feature_lane_inventory.py -q --no-header {{ args }}

# Policy-configuration lane: run one crate's suite under ONE of its two
# supported public configurations. `degenbot-arbitrage` and
# `degenbot-batch-executor` each ship one policy feature, `order-index`
# (ADR-024): off, the caller's pre-sort IS the simulation order and the
# pre-sim cap keeps the input prefix; on, a deterministic profit-descending
# reorder runs before the SAME cap, so cap-binding survivor selection may differ
# and those survivors simulate in that reordered sequence. Each configuration
# owns tests the other cannot even compile (`#[cfg(feature = "order-index")]` /
# `#[cfg(not(feature = "order-index"))]`).
#
# The workspace lanes cannot cover that pair. Resolver v3 unifies features
# across a `--workspace` build, and BOTH consumers enable the feature on their
# dep edges (the `degenbot` umbrella and the `degenbot_rs` cdylib), so a
# workspace run compiles the leaf with `order-index` ON: the default-
# configuration tests are not in that build at all, and its feature lane is
# indistinguishable from the default one. A direct `-p` selection drops those
# consumers and resolves the package's own features alone.
#
# The resolved feature graph is then asserted against the configuration the
# lane claims, before the suite runs: `degenbot-order-index` is the optional
# dependency the feature switches on, so its presence in `cargo tree` IS the
# feature's presence. Without that read, a lane could pass green while its
# configuration was unified back on (default) or its `--features` selection
# never reached the graph (order-index) — argument forwarding through this
# recipe and nextest is invisible to crates whose test names are the same in
# both configurations.
#
# Usage: `just test-rust-policy-lane <package> [default|order-index]`. CI
# schedules both configurations for each of the two policy crates.
test-rust-policy-lane package policy='default':
    #!/usr/bin/env bash
    set -euo pipefail
    package="{{ package }}"
    policy="{{ policy }}"
    case "$policy" in
        default)
            tree="$(cargo tree --locked --manifest-path rust/Cargo.toml -e features -p "$package")"
            case "$tree" in
                *"degenbot-order-index v"*)
                    echo "ERROR: $package resolved order-index, but this lane selects the default configuration (another selected package unified it on)" >&2
                    exit 1
                    ;;
            esac
            exec just test-rust-nextest -p "$package"
            ;;
        order-index)
            tree="$(cargo tree --locked --manifest-path rust/Cargo.toml -e features -p "$package" --features "$package/order-index")"
            case "$tree" in
                *"degenbot-order-index v"*) ;;
                *)
                    echo "ERROR: $package/order-index did not reach the resolved graph, so this lane would test the default configuration" >&2
                    exit 1
                    ;;
            esac
            exec just test-rust-nextest -p "$package" --features "$package/order-index"
            ;;
        *)
            echo "ERROR: unknown policy '$policy' (expected 'default' or 'order-index')" >&2
            exit 1
            ;;
    esac

# Release-profile leg: the shipped artifacts (the `degenbot_rs` cdylib, every
# pure-Rust release binary) are built with `debug_assertions` OFF, so a side
# effect parked inside a `debug_assert!` *vanishes* there. `PoolTable::allocate`
# shipped its map insert exactly that way (4afecc9cf): every dev-profile test
# passed while the release profile left the pool table empty. This leg runs the
# state-layer suites under the release profile, so that class of bug fails at
# the push/CI boundary (`test-rust`) instead of shipping.
#
# Scope (audit-driven, re-run it before widening): `degenbot-substrate` is the
# incident crate (PoolTable, BotState) and `degenbot-simulation` is the state/
# seam layer that reads it. A workspace scan of all 62 `debug_assert` sites
# found no side-effecting call in an assertion expression and no behavior-
# changing `#[cfg(debug_assertions)]` block anywhere else, so a wider release
# build would buy no coverage — only compile time.
#
# `degenbot-abi` sits outside the state layer and is here for a different
# reason: the ABI type seam is what every encode/decode path crosses, and its
# answers are runtime behavior rather than compile-time types — `uint0` is a
# refused bit width, never a repair to `uint256`. Its acceptance
# (`abi_uint_zero_bit_width_is_refused_not_repaired`) is a shipped-profile
# claim, so it is witnessed under the shipped profile. The crate is pyo3-free
# and its test binary is one small link, so the widening adds no compile-time
# family to the leg.
#
# `--release` is the whole point (debug-assertions off, overflow-checks off,
# opt-level 3). The gated feature list narrows to what the selected packages own
# — `test-rust-nextest`'s rule: a feature naming an unselected package is a
# cargo error, and dropping `degenbot-simulation/test-harness` would leave the
# harness modules behind required-features.
#
# Plain `cargo test`, not nextest: this leg is CI's `rust-release-tests` job,
# a cargo lane — it provisions neither nextest nor `uv`. A nextest-shaped body
# here leaves the shipped-profile check unrunnable in the one environment it
# exists to guard. Nothing downstream consumes a
# JUnit report from this leg; `just test-timing` reads the whole-workspace `ci`
# profile.
#
# Release profile, the state layer and the ABI type seam — a release-only
# regression fails here.
#
# `--profile release-tests` carries release's semantics (opt-level,
# debug_assertions off, codegen-units) and drops only its packaging `lto`/`strip`,
# which on a test binary is a multi-minute link with no behavioural witness. The
# profile-policy gate pins the override set (ADR-088).
test-rust-release: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    # No LIBDIR export, unlike `test-rust-nextest`: this selection is
    # `degenbot-substrate` + `degenbot-simulation` + `degenbot-abi`, pyo3-free
    # core crates with no pyo3 anywhere in their graph, so no test binary links
    # libpython and
    # there is no LIBDIR to hand the loader. That is why this leg runs with no
    # Python and no `uv` -- the state CI's release-test job is in -- while the
    # whole-workspace lane stays uv-required. Widening the selection to a crate
    # that turns pyo3 on (or a test that drives the binding) reinstates the
    # runtime dependency and the export with it.
    cargo test --locked --manifest-path rust/Cargo.toml --profile release-tests \
        -p degenbot-substrate -p degenbot-simulation -p degenbot-abi \
        --features degenbot-simulation/test-harness

# Run the binding crate's tests with no domain feature on
# (`--no-default-features`): the EXECUTABLE half of
# `check-rust-binding-no-default`, which compiles the same shape and runs no
# test out of it. A no-domain build's answers are runtime behavior -- the Aave
# observation factory returns its typed `ObservationUnavailable` arm instead of
# failing to compile -- so the refusal executes here, and a regression in that
# arm is a red lane rather than a silently absent test.
#
# `-p degenbot_rs --no-default-features`: resolver v3 unifies features across a
# `--workspace` build and every in-tree consumer of the binding enables its
# default domains, so a workspace run cannot reach this configuration at all
# (`test-rust-policy-lane` narrows for the same reason). LIBDIR is exported
# exactly as `test-rust-nextest` exports it: the selection is not pyo3-free, so
# its test binaries link libpython. The test targets that need a live
# interpreter carry their own `required-features = ["auto-initialize"]`, so they
# are skipped by construction rather than by a filter, and the lane's own unit
# tests are the ones that run.
#
# `pyo3/auto-initialize` is not a domain, and the lane's claim is about domains:
# the binding's older unit tests call Python APIs, and without interpreter
# auto-initialization each one fails with pyo3's "interpreter is not initialized"
# panic. The dependency-feature spelling is deliberate -- the crate's own
# `auto-initialize` feature is a `required-features` gate on two `[[test]]`
# targets that need domains this lane must not have, so naming it would build
# test targets the no-domain shape cannot compile.
# No `--features` forwarding: the recipe IS the configuration it claims, so a
# caller cannot re-unify the domains on and get a green run of some other build.
test-rust-binding-no-default: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    cargo nextest run --locked --manifest-path rust/Cargo.toml \
        -p degenbot_rs --no-default-features --features pyo3/auto-initialize \
        --profile ci --no-fail-fast

# Run the fork/RPC-gated suites — the legs every offline gate (test, pre-push,
# CI) deliberately deselects:
#   - the pytest live-RPC tiers (`online_rpc` / `base`, minus `slow`, minus the
#     dedicated `deployment_verify` module — deployment-drift verification has
#     its own owning lane, `just verify-deployments`);
#   - the Rust live evm2 fork-truth legs: the `#[ignore]`d `live_*` tests in
#     degenbot-simulation, gated on the chain-1 endpoint env family
#     `DEGENBOT_RPC_CHAINID_1` (exported here from the probe target).
# Fails CLOSED unless the machine DECLARES an endpoint (process env or the
# gitignored tests.env, resolved through tests/conftest.py: env > tests.env >
# table default — the same layers the pytest legs dial, so the probe can never
# green-light one machine while the tests hit another) AND that endpoint answers
# eth_chainId (probe, don't assume). The conftest table default is not a lane
# declaration: it serves the offline suite's imports. The devcontainer's reth
# satisfies both (containerEnv sets http://host.containers.internal:8545/, WS
# :8546); any reachable archive endpoint works.
# On demand only: minutes of live-RPC work, never in `test` / pre-push / CI.
test-fork: dev
    #!/usr/bin/env bash
    set -euo pipefail
    # Resolve the probe target through tests/conftest.py's declared layers so
    # this gate dials exactly what the pytest legs dial.
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable Ethereum endpoint" >&2
        echo "       (the devcontainer sets http://host.containers.internal:8545/ for its reth)" >&2
        exit 1
    fi
    chain_id=""
    chain_id="$(curl -sS -m 10 -X POST -H 'Content-Type: application/json' \
        --data '{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":1}' "$rpc_uri")" \
        || chain_id=""
    if [[ ! $chain_id == *'"result"'* ]]; then
        echo "ERROR: no reachable Ethereum RPC at TEST_ETHEREUM_HISTORY_NODE_URIS=$rpc_uri" >&2
        echo "       (eth_chainId response: ${chain_id:-<none>}) — start the node or re-point the URI" >&2
        exit 1
    fi
    echo "▶ fork lane RPC: $rpc_uri (chain $({{ py_run }} python -c 'import json,sys; print(int(json.load(sys.stdin)["result"], 16))' <<<"$chain_id"))"
    echo
    echo "▶ pytest fork legs: -m '(online_rpc or base) and not slow and not deployment_verify'"
    pytest_rc=0
    {{ pytest_run }} -n0 -m '(online_rpc or base) and not slow and not deployment_verify' -q --no-header || pytest_rc=$?
    echo
    echo "▶ Rust live evm2 fork legs: degenbot-simulation live_* (run-ignored only)"
    rust_rc=0
    # The live_ fork-truth legs run on the engine (ADR-089: post-cutover
    # the evm2 engine is unconditional — no feature flag to carry).
    DEGENBOT_RPC_CHAINID_1="$rpc_uri" cargo nextest run --locked --manifest-path rust/Cargo.toml \
        -p degenbot-simulation -E 'test(live_)' --run-ignored only --no-fail-fast || rust_rc=$?
    echo
    # Both legs always run: a failing first leg must not starve the lane of
    # the second leg's evidence. The lane still fails closed on any leg.
    if [ "$pytest_rc" -ne 0 ] || [ "$rust_rc" -ne 0 ]; then
        echo "✗ fork lane FAILED (pytest exit ${pytest_rc}, rust exit ${rust_rc})" >&2
        exit $(( pytest_rc != 0 ? pytest_rc : rust_rc ))
    fi
    echo "✓ fork lane complete."

# The Base head lane: current-state forks (pool construction, bytecode presence)
# against the local node first, the official endpoint only as an availability
# fallback. Pinned-block reads are excluded by construction: they belong to the
# archive tier, and a pruned full node cannot serve them.
# Fails closed unless a declared Base candidate answers eth_chainId with 8453.
# On demand only: a live-RPC lane, never in `test` / pre-push / CI.
test-base-full *args: dev
    #!/usr/bin/env bash
    set -euo pipefail
    echo "▶ Base head lane: -m base (declared candidates, local node first)"
    {{ py_run }} python -m tests.probe_base_head_lane
    {{ pytest_run }} -n0 -m base -q --no-header {{ args }}

# Aave V3 deployment-to-head soak — ON DEMAND only, never in `test`,
# pre-push, or CI (it writes an operator database and reads an archive node for
# minutes).
#
#   Short cassette smoke (offline, seconds — the committed capture replays):
#       just test-rust-nextest -p degenbot-aave -E 'test(aave_cassette_replay)'
#
#   Full live soak:
#       just aave-soak                                  # resume to the head
#       just aave-soak -- --reset                       # purge, then sync
#       just aave-soak -- --to-block 20000000 --stop-after-one-chunk
#       just aave-soak -- --help                        # the tool's own surface
#
# The tool is `scripts/aave_reset_sync.sh`: a `latest` target (the default)
# is resolved to its concrete block FIRST (`cast block-number` through `--node`
# or the CLI's resolved `nodes.http[<chain-id>]`), then it captures the target
# head BEFORE syncing, pins the run to that exact block, and asserts the
# market's cursor reached it, then reports the cursor, the applied event count,
# and the wall time. Resume is the default — only an explicit `--reset` purges. Every write
# goes through `uv run --no-sync degenbot` (the console-script shim over
# `degenbot-cli-core`), which the `dev` prerequisite builds, so the soak never
# runs a stale extension. Each CLI command the soak runs (`aave reset`,
# `aave update`) takes that market's one writer lock for its own duration, so a
# concurrent writer of the same market (the PyO3 seam, a Rust consumer, another
# soak command) is refused instead of interleaved. The script adds no lock of
# its own and holds none across its commands: its plan reads are dry-runs, and a
# multi-command soak is several separately locked invocations, not one atomic
# operation.
aave-soak *args: dev
    bash scripts/aave_reset_sync.sh "$@"

# The concurrent continuous-sync acceptance soak — ON DEMAND only,
# never in `test`, pre-push, or CI: it copies a production capture's state and
# drives the REAL continuous runner (`ContinuousSyncRunner`, the same one
# `aave sync` drives) and the real `run_frame` work-admission path CONCURRENTLY
# under a seeded fault schedule for minutes. Faults enter where production reads
# them — a scripted chain answer or the runner's observation adapter — never
# through a production writer's own round door.
#
#   just concurrent-soak                                  # the recipe's defaults
#   just concurrent-soak -- --seed 7 --blocks 64 --max-seconds 180
#   just concurrent-soak -- --report rust/target/concurrent-soak/report.md
#   just concurrent-soak -- --help                        # the bin's own surface
#
# `scripts/concurrent-soak.sh` owns the one resolution: it injects this recipe's
# capture (`evidence_db`, the measurement lane's own capture) as `--database`
# only when the forwarded arguments name none, and `DEGENBOT_SOAK_DATABASE`
# overrides it. The binary itself reads NO environment, so an explicit
# `--database` (or `--database=PATH`) is forwarded alone. The source capture is
# READ-ONLY here: the soak copies it into --work-dir and proves the source is
# byte-identical afterwards. Duration (--max-seconds), seed, and
# block window (--blocks) are explicit and printed; the seeded schedule fully
# determines the fault offsets. The run exits nonzero on any failed verdict and
# leaves no process behind.
concurrent-soak *args:
    scripts/concurrent-soak.sh --default-database {{ evidence_db }} "$@"

# The ADR-089 phase-6 offline engine benchmark: one executor
# corpus (real cmd_executor bytecode + V2 stub pairs), four engine modes
# (interp / jit-block / jit-pool / aot), first-run + steady-state latency and
# JIT compile telemetry, with a cross-mode verdict-identity gate. Offline by
# construction; the decision instrument for the AOT/worker-pool tasks.
bench-sim-modes *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --features evm2-jit --bin sim_mode_bench -- {{ ARGS }}

# The production executor's AOT prep lane: compile
# `rust/crates/foundation/degenbot-executor/releases/v2/deployment/cmd_executor_runtime_bytecode.txt` into the durable artifact store
# the JIT holder opens at `<persistence.state_dir>/aot-artifacts`, proving the
# artifact loads back as `ProgramKind::Aot`. Idempotent; an alternate artifact
# path may be passed as ARGS.
aot-prepare-executor *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --features evm2-jit --bin aot_prepare_executor -- {{ ARGS }}

# The per-worker EVM fan-out probe (ADR-089 concurrency trio item 4): corpus,
# four drive strategies (serial shared / per-worker threads / per-candidate
# fibers with batched-round scheduler / warm fibers), cross-leg verdict
# identity gate. Offline by construction; the decision instrument for the
# ADR-089 concurrency-trio item 4 prototype.
worker-fanout-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin worker_fanout_probe -- {{ ARGS }}


# The session-scheduler captured-data benchmark (ADR-089 concurrency trio): the
# 444 recorded production read walks replayed through the committed `ReadHub`
# under the committed W/F slot bound, walled against the serial and per-worker
# read shapes under ONE latency model with the recorded execution spent as wall,
# with a slot-count sensitivity table, the multi-fan-out submission bound, and a
# cross-leg read-digest gate. Offline by construction; the corpus is the
# `fanout-trace` stream of `logs/bot_run.log` (default `/tmp/fanout_trace.log`;
# `SESSION_FANOUT_TRACE` overrides it, and its absence is a hard failure).
session-fanout-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin session_fanout_probe -- {{ ARGS }}


# The deterministic wall-clock ceiling benchmark of BAL carry-forward: the 444
# recorded read walks replayed under three cache policies (cold per anchor /
# cold + exact-anchor BAL write seeding / parent-linked carry-forward through
# every intermediate block) under ONE modeled cost model with the recorded
# execution spent as wall, candidate wall time attributed to six reconciled
# buckets, and the eliminable storage-wait ceiling reported per price point —
# in BOTH write-coverage modes (`BAL_WALL_COVERAGE=synthetic|real|both`, default
# both): the modeled ~50%-per-block write bit beside the captured real write
# identities (`BAL_WALL_FIXTURE`, default
# `tests/fixtures/bal_real_coverage.json`), with identical candidates, order,
# W/F, prices, and read values. Offline by construction; the corpus is the
# `fanout-trace` stream (default `/tmp/fanout_trace.log`; `BAL_WALL_TRACE`
# overrides it, and its absence is a hard failure). Knobs:
# `BAL_WALL_STORAGE_US` / `BAL_WALL_ACCOUNT_US` / `BAL_WALL_W` / `BAL_WALL_F`,
# `BAL_WALL_LEGS` (comma list of `cold`, `seed`, `carry`; cold and carry are
# required, the default keeps all three), the negative probes
# `BAL_WALL_PLANT_STORAGE_DELAY_US` (reports bucket/ceiling
# deltas) and `BAL_WALL_PLANT_DIVERGENCE` (exits 1), and `BAL_WALL_DEBUG`.
# Every run also publishes the corpus's density segmentation (per-anchor
# profiles and per-regime segments with read-set diversity, real write overlap,
# and per-segment cold-versus-carry results).
bal-wall-ceiling-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_wall_ceiling_probe -- {{ ARGS }}


# The real write-coverage fixture capture (dev-only; the measured replay's
# offline input): every canonical block of the corpus stretch (default
# 26375033..=26375053) is fetched at its exact hash, its block access list's
# write identities over the corpus's addresses folded through the production
# decoder, and the stretch's real parent linkage written to
# `tests/fixtures/bal_real_coverage.json` (`BAL_WALL_FIXTURE` relocates it; the
# raw multi-megabyte list responses are never stored). Fails closed unless the
# machine DECLARES an endpoint (the conftest layers, the same resolution
# `test-fork` probes).
bal-real-coverage-capture *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        exit 1
    fi
    cd rust && DEGENBOT_RPC_CHAINID_1="$rpc_uri" BAL_WALL_FIXTURE_CAPTURE=1 cargo run --locked --release -p degenbot-engine-lab --bin bal_wall_ceiling_probe -- {{ ARGS }}


# The parent-linked BAL carry-forward live probe: EVERY canonical block of the
# captured corpus range (default 26375033..26375053; `BAL_CARRY_FIRST` /
# `BAL_CARRY_LAST` / `BAL_CARRY_TRACE` override) advanced through the
# production decode/advance pipeline (`ReadHubCache::advance_bal`) against live
# reth, so parent links are real, with every candidate anchor's carried/cold
# values compared against independent cold-node reads at that anchor — any
# value mismatch is a hard failure (nonzero exit). Recorded storage-read
# replay, not full EVM verdict parity. Fails closed unless the machine DECLARES
# an endpoint (the conftest layers, the same resolution `test-fork` probes).
bal-carry-probe *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        exit 1
    fi
    cd rust && DEGENBOT_RPC_CHAINID_1="$rpc_uri" cargo run --locked --release -p degenbot-engine-lab --bin bal_carry_probe -- {{ ARGS }}


# The real-candidate READ-SET oracle replay: the BAL soak's own
# `fanout-trace` rows replayed through exact-anchor BAL generations and compared
# identity by identity against independent cold reads at the same block. A
# bounded selection (`BAL_READ_ORACLE_ANCHORS`, default 6, x
# `BAL_READ_ORACLE_ROWS`, default 2) keeps each row's PRODUCTION relevance set
# and recorded read identities; the trace is `BAL_READ_ORACLE_TRACE` (default
# `logs/bal_postfix_soak_trace.log`). Every selected anchor's real list is
# acquired through the production negotiation, seeded under the row's own
# relevance set, and every read answered from the snapshot or the dynamic
# fallback is compared against a separate provider's cold batch — any value
# mismatch is a hard failure (nonzero exit). One anchor also proves the raw,
# official JSON and negotiated seeds agree. The first anchor's two-generation
# `IdleBlocks(0)` leg proves an expired identity takes the dynamic fallback and
# still matches cold. `BAL_READ_ORACLE_PLANT_WEI=1` is the negative control: a
# one-wei skew on each leg's first answer, which the comparison must catch
# (nonzero exit is the expected result). Diverse real-candidate STORAGE-READ
# parity, NOT executable path/verdict parity. Fails closed unless the machine
# DECLARES an endpoint (the conftest layers, the same resolution `test-fork`
# probes). Measurements: the result doc was removed in the stale-docs cleanup
# 9e8db621e (recoverable from git history).

bal-real-read-oracle-probe *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        exit 1
    fi
    export BAL_READ_ORACLE_TRACE="${BAL_READ_ORACLE_TRACE:-$PWD/logs/bal_postfix_soak_trace.log}"
    cd rust && DEGENBOT_RPC_CHAINID_1="$rpc_uri" cargo run --locked --release -p degenbot-engine-lab --bin bal_real_read_oracle_probe -- {{ ARGS }}


# The canonical-head lifecycle probe: real mainnet heads driven through the
# asynchronous head driver (`BalHeadDriver`), with each head delivered, proven
# COLD before its list applies, prepared (BAL fetch + full decode) and applied
# as separate timed stages, then cold-verified identity by identity against an
# independent read at the same anchor. Two legs report separately: the
# historical stretch `BAL_HEAD_FIRST`..`BAL_HEAD_LAST` (default
# `26375033..=26375053`), where the node has no cached list and the first
# request pays its cold list work, and the last `BAL_HEAD_FRESH` (default `6`)
# canonical heads, whose lists reth precomputes with the block. Each head's
# prepare wall is also reported against candidate windows (25ms/100ms/500ms/1s/
# 2s) as a count of preparations that would have outlasted them. A third, offline
# leg reports the WAIT: `BAL_HEAD_WAIT_SAMPLES` (default `21`, the committed
# capture's own stretch) heads from the real-coverage capture, each with a
# CLAIMED advance parked on the chain stub's controllably deferred transport and
# a `wait_for_head` registered on that live attempt, reporting the wait's
# resolution NET of the prepare wall it overlapped, with p50/p95 — the settle and
# wake a same-block caller pays after the preparation it joined finishes.
# Timing is reported, never asserted; any settled value that disagrees with the
# cold read, and any head that served a carried value before its apply, fails the
# run (nonzero exit). `BAL_HEAD_FRESH=0` disables the fresh-head leg entirely: it
# selects no tip head and fetches no list (the pinned steady-state invocation).
# `BAL_HEAD_WAIT_HOLD_MS` (default `20`) is the parked window each
# waiter sample waits out; it lands inside the wait and inside the prepare alike,
# so it cancels out of the reported resolution. `BAL_HEAD_PLANT_DIVERGENCE=1` is
# the negative probe: a one-wei skew armed on the settled value the comparison
# reads, which it must catch. Fails closed unless the machine DECLARES an
# endpoint (the conftest layers, the same resolution `test-fork` probes).
# Measurements: the result doc was removed in the stale-docs cleanup 9e8db621e
# (recoverable from git history).
#
# `BAL_HEAD_SUMMARY_OUT=<path>` writes the machine-readable summary the
# comparison rule reads: one JSON object (`schema` `bal-head-lifecycle/1`) with
# the historical leg's apply p50/p95 and the waiter leg's resolve p50/p95 in
# integer nanoseconds. The human report is unchanged and is the measurement; a
# single run asserts no timing.

bal-head-lifecycle-probe *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        exit 1
    fi
    cd rust && DEGENBOT_RPC_CHAINID_1="$rpc_uri" cargo run --locked --release -p degenbot-engine-lab --bin bal_head_lifecycle_probe -- {{ ARGS }}

# The BAL head-lifecycle SUMMARY COMPARATOR: the executable form of the
# lifecycle's regression rule, over exactly three `--before` and three `--after`
# summaries written by `BAL_HEAD_SUMMARY_OUT` in the probe recipe above (no
# node, no build, no timing of its own). Per metric it takes the median of each
# side's three runs — the historical leg's apply p50/p95 and the waiter leg's
# resolve p50/p95 — prints a review table, and passes while every after median
# is <= the before median + 10%; growth strictly beyond 10% exits 1. Any
# summary it cannot read (missing file, unparsable JSON, a foreign schema
# identity, a missing field, a non-integer or negative count, a p95 below its
# own p50, a leg that measured nothing, a zero before median, or a trio of the
# wrong size) exits 2: the rule fails closed rather than read an unreadable
# sample as fast. Absolute timings stay LOCAL artifacts — the rule compares
# whatever summaries the caller points it at, and nothing here is committed as
# a baseline. Rehearsal of the rule itself:
# `just py pytest tests/dispatch/test_bal_head_lifecycle_compare.py`.
#
#   BAL_HEAD_SUMMARY_OUT=logs/before-1.json just bal-head-lifecycle-probe
#   ... (three before runs, three after runs)
#   just bal-head-lifecycle-compare --before logs/before-{1,2,3}.json --after logs/after-{1,2,3}.json

bal-head-lifecycle-compare *ARGS:
    {{ py_run }} python scripts/bal_head_lifecycle_compare.py {{ ARGS }}

# The analytical BAL candidate-scaling report: the shared scaling model's
# two-corpus calibration closure against the committed real-coverage
# accounting and the measured storage-wait ceilings (11.7%/26.9% and
# 8.9%/22.0%, 10% relative tolerance), then the scenario matrix over candidate
# counts 1k/10k/100k/1m x three families (exact repeated read sets,
# steady-state age/survival, discovery-heavy novelty) with novelty varied
# independently of the candidate count, at both calibrated price points and
# under a documented W/F sensitivity rule. Formulas over committed aggregates:
# no candidate is executed and nothing sleeps. Its red calibration probe:
# `BAL_SCALING_PLANT_MISMATCH=1 just bal-candidate-scaling-probe` fails the
# gate and exits nonzero. NOT modeled: actual p95 wall, lock contention,
# allocation cost, economic outcomes.
bal-candidate-scaling-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_candidate_scaling_probe -- {{ ARGS }}


# The full-clone versus delta-chain snapshot measurement: the same BAL
# carry-forward advances driven through the production full-clone control
# (`ReadHubCache::advance_bal`) and the parent-linked delta-chain prototype at
# the working-set sizes `BAL_DELTA_SIZES` (default `2500,25000,100000,1000000`),
# reporting advance latency, single-thread lookup, compaction cost, walk depth,
# and RSS/allocation evidence as p50/p95 over `BAL_DELTA_REPS` runs
# (`BAL_DELTA_LOOKUPS`, `BAL_DELTA_MAX_DEPTH` tune the replay). The offline
# real-coverage replay gates correctness first — zero delta-versus-control
# mismatches or nonzero exit — and `BAL_DELTA_PLANT_DIVERGENCE=1` is the
# negative probe: a one-wei skew armed on the prototype's serial reads that the
# same comparison must catch. NOT modeled: lock contention, concurrent
# readers. Measurements: `logs/bal_delta_snapshot_result.md`.
bal-delta-snapshot-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_delta_snapshot_probe -- {{ ARGS }}


# The idle-block retention measurement: the delta-chain snapshot driven over
# both committed real write-coverage captures and one synthetic long run, at
# the unbounded control and at thresholds `BAL_RETENTION_THRESHOLDS` (default
# `1,2,4,8`), reporting live entries, memory/allocations, advance/compaction
# cost, carried-hit loss, and extra dynamic fetches. The cold-read replay
# gates correctness first — every served value at every anchor equals an
# independent cold read or nonzero exit — and
# `BAL_RETENTION_PLANT_DIVERGENCE=1` is the negative probe: a one-wei skew
# armed on the prototype's serial reads that the same comparison must catch.
# `BAL_RETENTION_SYNTH_BLOCKS`, `BAL_RETENTION_SYNTH_KEYS`, and
# `BAL_RETENTION_SYNTH_WAVE` size the synthetic run. NOT modeled: lock
# contention, concurrent readers, dispatch. Measurements:
# `logs/bal_retention_result.md`.
bal-retention-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_retention_probe -- {{ ARGS }}





# The round-coalesced delta read replay: both committed recorded scheduler
# corpora (`/tmp/fanout_trace.log` and `/tmp/bal_broader_trace.log`, the same
# `fanout-trace` streams the wall-ceiling legs replay) driven through the
# full-clone control and the delta chain whose storage misses take the
# production read hub's rounds, at `BAL_DELTA_ROUNDS_STORAGE_US` /
# `BAL_DELTA_ROUNDS_ACCOUNT_US` (default both 200/400 and 700/1200 price
# points) under `BAL_DELTA_ROUNDS_W` / `BAL_DELTA_ROUNDS_F` (default 2/8). The
# third leg measures `Retention::IdleBlocks(BAL_DELTA_ROUNDS_IDLE)` (default 8)
# against the observed candidate re-read gap distribution instead of assuming
# it. The read-digest gate must agree across all three legs, and
# `BAL_DELTA_ROUNDS_PLANT_DIVERGENCE=1` is the negative probe: a one-wei skew
# armed on the delta legs' storage answers that the same gate must catch. Both
# traces are required; `BAL_DELTA_ROUNDS_TRACES` / `BAL_DELTA_ROUNDS_FIXTURES`
# relocate the corpora and their real-coverage captures. NOT modeled: dispatch,
# production relevance derivation, EVM verdicts. Measurements:
# `logs/bal_delta_rounds_result.md`.
bal-delta-rounds-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_delta_rounds_probe -- {{ ARGS }}


# The paired relevance replay: one captured production-relevance corpus
# (`/tmp/bal_production_trace.log`, 26382028..=26382051) replayed twice, changing
# ONLY the set that scopes each anchor's snapshot — the pre-simulation production
# `relevance` field versus the recorded-read-address oracle — over one committed
# real write-coverage capture (`tests/fixtures/bal_real_coverage_production.json`,
# captured by `just bal-real-coverage-capture` with `BAL_WALL_TRACE` and
# `BAL_WALL_FIXTURE` set, the only live step). Identical candidates, order, W/F,
# prices, and values; per anchor and per density regime it reports the relevance
# sets and their differences, the excluded post-read-only addresses, seedable/
# known/overwritten writes, carried/final-write/dynamic hits, fetch members,
# rounds, wall buckets, snapshot entries, and re-read gaps, under
# `Retention::Unbounded` and `Retention::IdleBlocks(BAL_PROD_IDLE)` (default 8).
# Gates: cross-leg read-digest parity, each variant's unbounded delta accounting
# against its full-clone control, and the production full-clone leg's exact
# reconciliation with the committed live `bal_carry_probe` accounting
# (`just bal-carry-probe` over the same range). `BAL_PROD_PLANT_DIVERGENCE=1`
# skews the delta legs' storage answers by one wei and must exit 1. Knobs:
# `BAL_PROD_TRACE`, `BAL_PROD_FIXTURE`, `BAL_PROD_STORAGE_US`,
# `BAL_PROD_ACCOUNT_US`, `BAL_PROD_W`, `BAL_PROD_F`, `BAL_PROD_IDLE`.
# Measurements: `logs/bal_production_relevance_result.md`.
bal-production-relevance-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_production_relevance_probe -- {{ ARGS }}


# The controlled BAL dispatch-scaling probe: the production dispatch entry
# (`dispatch_profitable_results`) driven over ONE scripted head, ONE candidate
# list, ONE deployment declaration and ONE provider state — the shipped legacy
# memo + prefetch lane against an already-settled BAL delta generation (current
# and previous, its list carrying the candidate's read key), the unknown-read
# control (the same ready head settled from a list that OMITS that key) and BOTH
# cold controls, from a single candidate to a burst fan-out. Every leg of a
# point runs the same head, the same candidates, the same deployment and the same
# scripted storage chain, so the storage representation is the only variable —
# the confound the live OFF/ON pair could not remove. Each candidate executes a
# minimal value-sensitive reader: one SLOAD of the executor's own slot, then a
# two-word receipt whose gross depends on the stored word, so the read is
# witnessed in the post-execution access list and the outcome category moves
# with the value. Every point runs TWO words (zero and nonzero) and TWO latency
# models: zero added latency (the CPU/scheduler cost alone) and a deterministic
# 400 us storage round trip with a 20 us per-member charge and a 400 us serial
# read. All SYNTHETIC: nothing here is a claim about a live node's latency, and
# no timing is ever asserted. The ready heads' lists carry exactly the identities
# the PRODUCTION prefetch derives (learned by one untimed discovery fan-out) plus
# the read key, so the covered lane's zero dynamic reads and the unknown lane's
# ONE dynamic read are checked per point instead of assumed, and the background
# prepare/apply walls are reported in their own table — never subtracted from a
# fan-out wall. Gates are fixture identity only: every leg's own lane label, the
# controls' BAL-free dispatch wire, the ready generation's coverage, the covered
# and unknown read-key presence, the read witness on every simulated candidate,
# and candidate verdict parity across every leg. Knobs:
# `BAL_DISPATCH_SCALING_COUNTS` (default `1,4,16,50,100,500,1000`) and
# `BAL_DISPATCH_SCALING_REPS` (default `3`, interleaved). The production fan-out
# truncates at `MAX_SIMULATE_CONCURRENT`, so a count above 50 measures the
# pre-filter cost over a longer input list, not a larger simulated set.
# Measurements: `logs/bal_dispatch_scaling_result.md`.
bal-dispatch-scaling-probe *ARGS:
    cd rust && cargo run --locked --release -p degenbot-engine-lab --bin bal_dispatch_scaling_probe -- {{ ARGS }}


# The live reth BAL acquisition probe: raw versus JSON acquisition of ONE fixed
# historical block's EIP-7928 block access list — both representations' fetch
# and decode walls at one fixed historical hash, their decode seeds and the seed
# parity between them and the production negotiated acquisition, every decoded
# final write cold-verified against an independent read, and the per-fan-out
# packet prices at the same anchor (the header read, the dynamic serial read,
# and the legacy prefetch batch over the existing corpus's derived identities at
# every matrix width). Deliberately NOT a live fan-out comparison: the matched
# corpus cannot be transplanted to a real hash without inventing state, so the
# legacy-versus-delta comparison stays the modeled one the matched matrix
# records. Timing is reported, never asserted; a seed mismatch, a cold-read
# mismatch or an empty anchor list fails the run (nonzero exit). Knobs:
# `BAL_ACQ_ANCHOR` (default 26375043), `BAL_ACQ_REPS` (default 7),
# `BAL_ACQ_CORPUS_COUNTS` (default `1,4,16,50,100,500,1000`). Fails closed
# unless the machine DECLARES an endpoint (the conftest layers, the same
# resolution `test-fork` probes). Measurements: `logs/bal_live_acquisition_result.md`.
bal-live-acquisition-probe *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        exit 1
    fi
    cd rust && DEGENBOT_RPC_CHAINID_1="$rpc_uri" cargo run --locked --release -p degenbot-engine-lab --bin bal_live_acquisition_probe -- {{ ARGS }}


# The live OFF/ON dispatch capture analysis: parse one pair of
# `DEGENBOT_DELTA_DISPATCH` bot captures apart by evidence class. The per-fan-out
# rows (`fan-out storage selection`, `storage prefetch`, `[sim] cands=`) are
# reportable as dispatch telemetry because each names its own block, anchor, and
# storage lane. A per-candidate `fanout-trace` row is attributed only through the
# additive `fanout` key its dispatch fan-out stamps on every row it emits: the
# seam's other caller (the inline hook re-quote arm) writes no key, so its rows
# stay whole-window numbers and are never assigned to a lane by block. The recipe
# refuses a pair that fails a capture check (OFF selecting `delta`, a mismatched
# executor image, no dispatch rows) unless `--allow-validation-problems` is
# passed, and it never asserts a speedup. Both captures are inputs, not artifacts
# of the recipe: they come from two live `just run` windows, a
# `DEGENBOT_DELTA_DISPATCH=0` one and a `=1` one, with
# `RUST_LOG='degenbot=debug,degenbot=sim=trace'` so the trace
# stream and the dispatch diag rows land in the same file. Every row count is a
# lower bound: the console sink drops and counts records under burst (ADR-043
# §6). The report also derives the per-read RE-READ GAP distribution (p50/p90/
# p95/p99/max and the share beyond `GAP_WINDOW_BLOCKS`) from the `fanout-trace`
# read walks — the measured input the idle window's threshold was chosen against
# — and summarizes the `bal-head` rows' `held`/`live`/`expired` identity counts,
# which are counts of identities, never bytes or RSS. Report:
# `logs/bal_live_ab_result.md`; the v2 pair's report is
# `logs/bal_live_ab_v2_result.md`.
bal-live-ab-report off='logs/bal_dispatch_off.log' on='logs/bal_dispatch_on.log' out='logs/bal_live_ab_result.md' off_trace='logs/bal_dispatch_off_trace.log' on_trace='logs/bal_dispatch_on_trace.log' *ARGS:
    {{ py_run }} python scripts/bal_live_ab_analysis.py --off {{ off }} --on {{ on }} --out {{ out }} --off-trace {{ off_trace }} --on-trace {{ on_trace }} {{ ARGS }}


# Rank the slowest tests from the last `just test-rust-nextest` JUnit report.
test-timing top='30':
    #!/usr/bin/env bash
    set -euo pipefail
    {{ py_run }} python - <<'EOF'
    import statistics, xml.etree.ElementTree as ET
    top = int("{{top}}")
    tree = ET.parse("{{ target_dir }}/nextest/ci/nextest-ci.junit.xml")
    cases = sorted(
        ((float(tc.get("time")), f"{tc.get('classname')}. {tc.get('name')}") for tc in tree.iter("testcase")),
        reverse=True,
    )
    serial = sum(d for d, _ in cases)
    slow = [c for c in cases if c[0] >= 1.0]
    print(f"tests: {len(cases)}  serial sum: {serial:.1f}s  median: {statistics.median(d for d, _ in cases)*1000:.1f}ms")
    print(f"tests >= 1s: {len(slow)}  combined: {sum(d for d, _ in slow):.1f}s ({100*sum(d for d, _ in slow)/serial:.0f}% of serial time)")
    for d, name in cases[:top]:
        print(f"  {d:8.3f}s  {name}")
    EOF

# The recovery-evidence measurement lane (ADR-111 D6, plan sections 9.4 and 11.2): two on-demand
# recipes over REAL production-market-scale Aave state, never a synthetic
# fixture. The capture recipe backfills the mainnet Aave Ethereum Market to a
# pinned block with the production forward driver and prints the market's
# identity manifest (chain, market, block, per-relation row counts and digests);
# the measurement recipe drives the REAL continuous engine one block per commit
# over the real unfinalized window above that block, at every cadence candidate,
# then rehearses restore, replay, prune, and end-to-end recovery writeback
# through the production transaction. It reports durable bytes per block, the
# production RetainedEvidence accounting, transient peak heap, replay-view
# residency, and the recovery latencies. The markdown it prints is the committed
# derivation in docs/updater-durability-measurements.md.
#
# The capture is LARGE and stays out of git: the default database is
# $CARGO_TARGET_DIR/evidence-bench/production.db (gitignored). Both recipes need
# a reachable archive node (default: TEST_ETHEREUM_HISTORY_NODE_URIS, the
# devcontainer's reth). The measurement pins a HISTORICAL window relative to the
# captured cursor (finalized-offset blocks above it, then --blocks more), so two
# runs of one capture apply the same real blocks, and it reports the live chain's
# finality depth beside the pinned one.
#
#   just bench-evidence-capture                    # ~25 min: 16,291,071 -> 18,351,070
#   just bench-continuous-evidence                 # ~5 min: every arm
#   just bench-continuous-evidence -- --blocks 16  # a shorter window
#   just bench-continuous-evidence -- --keep-work  # keep each arm's database copy
evidence_db := target_dir + "/evidence-bench/production.db"
# The pinned capture target: the block the retired operator snapshot was taken
# at, so the capture's row counts are independently cross-checked. A capture
# only needs ONE target; anything at or below the live finalized watermark and
# large enough to clear the measurement lane's production floors works.
evidence_block := "18351070"

bench-evidence-capture:
    #!/usr/bin/env bash
    set -euo pipefail
    node="${TEST_ETHEREUM_HISTORY_NODE_URIS:-http://host.containers.internal:8545/}"
    database="{{ evidence_db }}"
    mkdir -p "$(dirname "$database")"
    cli() { cargo run --locked -q --manifest-path rust/Cargo.toml -p degenbot-cli -- --node "$node" --database "$database" "$@"; }
    cli aave activate
    cli aave update --to-block {{ evidence_block }}
    cli aave digest > "$(dirname "$database")/identity.json"
    echo "evidence capture: $(realpath "$database") at block {{ evidence_block }}"
    echo "identity manifest: $(dirname "$database")/identity.json"

# The measurement half of the lane. It needs the capture above; pass another
# database with --database when measuring a different capture.
bench-continuous-evidence *args:
    #!/usr/bin/env bash
    set -euo pipefail
    node="${TEST_ETHEREUM_HISTORY_NODE_URIS:-http://host.containers.internal:8545/}"
    cargo bench --locked --manifest-path rust/Cargo.toml -p degenbot-aave --features measurement --bench continuous_evidence_bench -- --database {{ evidence_db }} --node "$node" "$@"

# The EVM-oracle capture generator's gate: regenerate the
# pool-update cassettes + SQL goldens into a temp home and exit 1 on any byte
# drift against the committed artifacts. The generator is a
# `degenbot-fixture-tools` binary; its `[[bin]]` required-features name the SQL
# ledger, carried by the tool package's `sql-ledger` lane forward —
# this recipe is the one command that carries the feature. The two positional
# homes are accepted and ignored (the program resolves them from the repository
# root); pass `--fixtures-home <dir>` to run the same gate against a copy.
check-evm-captures *args:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --features sql-ledger --bin generate_evm_oracle_captures -- --check tests/fixtures/cassettes/evm_oracle tests/fixtures/sql_goldens/evm_oracle {{ args }}

# The WRITE mode of the EVM-oracle generator: the one recording entry point for
# the committed pool-update cassettes and their SQL goldens. Byte-identical to
# `check-evm-captures` minus `--check`, so the writer and its gate cannot
# spell the homes differently; pass `--fixtures-home <dir>` to record into a
# copy. Its output is proven two ways: the write into a copy is byte-identical
# to the committed tree, and the gate over a deliberately perturbed copy fails.
write-evm-captures *args:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --features sql-ledger --bin generate_evm_oracle_captures -- tests/fixtures/cassettes/evm_oracle tests/fixtures/sql_goldens/evm_oracle {{ args }}

# The aave-side adversarial capture generator's gate: the
# same drift gate as check-evm-captures over the adversarial fixture homes, run from
# the same `degenbot-fixture-tools` sql-ledger lane.
check-aave-captures *args:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --features sql-ledger --bin generate_aave_adversarial_captures -- --check tests/fixtures/cassettes/aave_adversarial tests/fixtures/sql_goldens/aave_adversarial {{ args }}

# The WRITE mode of the adversarial generator — the recording entry point for the
# Aave adversarial fixtures (the wave2/wave3 provenance bytes and the `w2_..w5_`
# window labels among them). Same invocation as its gate minus `--check`; record
# into a copy with `--fixtures-home <dir>`.
write-aave-captures *args:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --features sql-ledger --bin generate_aave_adversarial_captures -- tests/fixtures/cassettes/aave_adversarial tests/fixtures/sql_goldens/aave_adversarial {{ args }}

# Record one Aave updater cassette (the full chunk loop) against a reachable
# archive node. This wrapper is the ONE recording entry point — it supplies
# `--kind aave-run`, so no hand-typed cargo recording path exists. The market is
# activated and the warm-boot substrate seeded from facts the node serves at the
# capture parent (`--from` minus one); `--seed-out` dumps that substrate through
# degenbot-db's case-preserving replay-seed codec before the recorded update
# runs. On-demand only: a capture needs the live node, so this lane stays outside
# `just test`, pre-push, and CI.
#   just record-aave-cassette --address-provider <addr> --gho <addr> \
#       --from 17699253 --to 17699253 \
#       --out tests/fixtures/cassettes/aave_gho_first_mint_17699253.json.zst \
#       --seed-out tests/fixtures/cassettes/aave_gho_first_mint_17699253.seed.json
#
# `--check-seed <seed.json>...` is the seed's offline drift gate: it restores the
# committed seed into a fresh harness DB and requires the re-export to be
# byte-identical. The wrapper's `--kind aave-run` is ignored by that arm.
#   just record-aave-cassette --check-seed tests/fixtures/cassettes/<name>.seed.json
#
# `--cassette <cassette.json.zst> --delta <delta-stream.json>` extend that seed
# gate with its REPLAY half, still offline: after the byte-identical restore the
# recorded run replays through the cassette replay transport and must reproduce
# the committed canonical delta stream byte-for-byte. Both paths are explicit;
# nothing is inferred from the seed name, and the arm pairs ONE seed with one
# cassette and one delta stream.
#   just record-aave-cassette --check-seed tests/fixtures/cassettes/<name>.seed.json \
#       --cassette tests/fixtures/cassettes/<name>.json.zst \
#       --delta tests/fixtures/sql_goldens/<name>.delta-stream.json
record-aave-cassette *args:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --bin record_updater_cassette -- --kind aave-run {{ args }}

# crates.io publish oracle (crates-io-publishing-prep handoff §2, gate G1):
# verification-builds every workspace member that can publish, with the
# publication plan's check run FIRST (docs/gates.md section 6). At a
# fresh lockstep version the siblings a member requires are not on crates.io
# yet, and the rewritten manifests must resolve before any verify build --
# `--no-verify` does NOT skip resolution -- so the run drives ONE Cargo-owned
# loopback registry (scripts/publish_verify.py): the lock's external crates
# mirrored verbatim from the crates.io sparse index, plus every covered member
# uploaded by cargo itself to the loopback's Publish API (cargo packages,
# generates each index entry, and polls the index in its own dependency
# order), then a `--dry-run` verification round builds the pending members
# against the populated registry. Uploads are confined to the loopback under
# a run-owned CARGO_HOME and a fixed dummy token; no real token is read and
# nothing reaches crates.io. A member whose published manifest would require
# a dependency crates.io cannot resolve ends the run at its withhold boundary
# -- named with its reason, never dropped by silence -- so the population that
# once needed a ledger stays empty.
# ~20-40 min cold with verification; CI's PR gate runs the clean-tree
# `--no-verify` form.
publish-dry-run *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cd rust
    python3 ../scripts/publish_verify.py "$@"


# The publication plan's own check (docs/gates.md section 6): every internal
# versioned requirement in the root manifest's [workspace.dependencies] table
# carries [workspace.package].version, and the publishable members' retained
# normal and dev dependencies form no cycle. Both facts are derived by the
# static plan (scripts/publication_plan.py) and reported by its `--check` mode
# with one exit-code contract: 0 clean, 1 a finding naming the stale row (with
# the `just bump-version` repair) or the cycle, 2 a workspace the plan cannot
# certify.
#
# Interpreter: a plain `python3`, deliberately NOT `{{ py_run }} python`: this
# check rides the uv-free Rust lint leg, and the script imports nothing outside
# the standard library.
#
# live-invariant gate (ADR-087 D2): watches the live workspace manifests' internal requirement literals and the dependency edges their published forms retain; not tripwire precedent.
check-publication-plan *args:
    python3 scripts/publication_plan.py --check "$@"

# Reconcile rust/tools/README.md's catalog against the live Cargo metadata and this
# justfile: every public example and lab [[bin]] covered exactly once in both
# directions, source links resolving to the targets' src_path, tool-package and
# feature-lane assignments matching, and every referenced `just` recipe
# existing. It rides the Rust lint leg, so target drift cannot bypass it
# because no Markdown changed.
#
# Interpreter: a plain `python3`, deliberately NOT `{{ py_run }} python` (same
# reason as check-publication-plan): this gate rides the uv-free Rust lint leg,
# and the script imports nothing outside the standard library.
#
# live-invariant gate (ADR-087 D2): watches the live tool/example targets and just recipes against rust/tools/README.md; not tripwire precedent.
check-tool-catalog:
    python3 scripts/tool_catalog_check.py

# --- gate registry (ADR-102) ---
# Every git hook's facts live in scripts/gates.toml: id, stage, entry, trigger,
# flags. This renders them into prek.toml's hook lines, one line each (ci-parity
# extracts them with a line-anchored sed) and keeps the prose above them. Edit
# the registry, then run this; never hand-edit a hook line.
gates-regen:
    python3 scripts/gate_registry.py regen

# Fail on drift between prek.toml and scripts/gates.toml. Installed as the
# `gate-registry` pre-commit hook, so a hand-edited hook line cannot outlive
# the commit that carries it.
gates-check:
    python3 scripts/gate_registry.py check

# Which publishable members are live on crates.io at the workspace version, and
# which are not — the audit the release workflow's crates.io leg runs before every
# upload round. The oracle is the crates.io sparse index (what `cargo publish`
# gates on), not `cargo search`, whose backend lags publication. Prints pending
# members; pass `--live` or `--classify` for the other views.
crates-io-pending *args:
    scripts/crates_io_pending.sh "$@"

# Authoritative CI/pre-push Clippy gate. It deliberately checks default
# features without `--all-features`, so test-only and mutually exclusive build
# variants cannot hide a default regression. Cheap source/census checks run
# first; the compiled architecture tests run once in the workspace test suite.
# Run the non-mutating Rust Clippy check (CI-identical gate).
# Default Rust lint lane, tier-aware (scripts/toolchain_tier.sh): on the
# reference toolchain this is CI-identical (`--deny warnings`); on any other
# supported toolchain it runs clippy's deny-by-default floor only, because the
# lint surface drifts with the toolchain and CI is the strict authority.
# `--all-features` stays off; the two named features carried here are the lab
# gates, `degenbot-simulation/test-harness` and `degenbot-pools/cache-lab`,
# each of which keeps a lab `src` module (not a build variant) out of the
# shipped crate root, so the lab keeps its `--deny warnings` coverage. The
# feature-OFF production shape — every dependent compiling without either — is
# `check-rust-default`'s claim.
lint-rust-check: check-toolchain check-publication-plan check-tool-catalog
    #!/usr/bin/env bash
    set -euo pipefail
    tier="$(scripts/toolchain_tier.sh)"
    if [ "$tier" = "strict" ]; then
        cargo clippy --locked --workspace --all-targets --manifest-path rust/Cargo.toml --features {{ gated_features }} -- --deny warnings
    else
        cargo clippy --locked --workspace --all-targets --manifest-path rust/Cargo.toml --features {{ gated_features }}
    fi

# Default Rust lint lane: a CI-identical, non-mutating alias of
# `lint-rust-check`, so a green run here is exactly what CI will accept.
# Run the default non-mutating Rust Clippy check (alias of `lint-rust-check`).
lint-rust: lint-rust-check

# Check every workspace member with its declared default features. This is the
# independent default-feature check; it is not an all-features build.
check-rust-default:
    cargo check --locked --workspace --all-targets --manifest-path rust/Cargo.toml

# Check the pure-Rust umbrella consumer surface, including its standalone
# examples, without selecting the PyO3 binding crate.
check-rust-consumer:
    cargo check --locked -p degenbot --all-targets --manifest-path rust/Cargo.toml

# Check the binding crate with its intentionally broad default domain surface,
# but without the extension-module link mode.
check-rust-binding-default:
    cargo check --locked -p degenbot_rs --all-targets --manifest-path rust/Cargo.toml

# Check the binding crate with no domain feature on (`--no-default-features`):
# the module tree a consumer that selects domains explicitly compiles, and the
# shape that proves each `#[pymodule_export]` carries the gate its module needs.
# Only the domains the caller names exist here, so an export reaching a gated
# module without its own gate fails to compile.
check-rust-binding-no-default:
    cargo check --locked -p degenbot_rs --all-targets --manifest-path rust/Cargo.toml --no-default-features

# Check the dev-wheel feature set. Keep this explicit: these profiling and
# telemetry features are not part of the release-wheel or standalone-default
# matrix. The dev wheel uses the system allocator; mimalloc is a separate opt-in.
check-rust-dev-features:
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$(scripts/build_extension.sh rustflags)" cargo check --locked -p degenbot_rs --all-targets --manifest-path rust/Cargo.toml --features dev-features

# Check the release-equivalent extension feature set in the release profile.
# The release maturin command uses `pyo3/extension-module`; this package feature
# forwards to the same PyO3 feature while retaining the binding crate defaults.
check-rust-extension-release:
    cargo check --locked --release -p degenbot_rs --lib --manifest-path rust/Cargo.toml --features extension-module

# Exhaustive all-features compilation is an explicit diagnostic, not the
# default gate. It intentionally includes test-only and mutually exclusive
# variants and must never be used to validate default or release behavior.
check-rust-all-features:
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$(scripts/build_extension.sh rustflags)" cargo check --locked --workspace --all-targets --all-features --manifest-path rust/Cargo.toml

# The development-tool lanes (`rust/tools/`): one named check per tool package
# feature family, each its own cargo invocation. This is a grouping of separate
# checks, never one combined feature set and never `--all-features`: each lane
# enables its own family and no other tool package's family, and a lane is a
# claim about the forwards these packages declare, not about resolved-package
# absence (the fixture lanes resolve `rusqlite` through `degenbot-db` and the
# hotpath no-op stub through `degenbot-pools`, and reach no `degenbot` facade
# package). rust/tools/README.md owns the full per-binary catalog, the lane
# table, and the feature-isolation evidence. A tool binary that needs a feature
# joins its lane through its own `[[bin]] required-features`, so that lane
# builds it on purpose and every other lane skips it on purpose; a binary that
# needs no feature is the `default` lane's target. With no argument the recipe
# runs `default` and prints the menu; a leading `--` on a lane name is ignored.
#
# This lane table is OUT of ADR-084 D3's one-home rule, deliberately: that rule
# governs TEST coverage (which gated tests a run executes) and its home is
# `gated_features` at the top of this file. THIS table compiles (`cargo check
# --all-targets`) one dev-tool lane at a time and executes nothing, so its truth
# is each binary's own `required-features`, not the ride's list: a binary that
# needs a feature is built here only when its lane names that feature, and every
# other lane skips it on purpose. It is kept honest mechanically by that
# per-binary declaration plus `cargo check --all-targets`, which is what caught
# the boundary-21 `capture_rows` E0433 the tests could not reach.
check-dev-tools *lanes:
    #!/usr/bin/env bash
    set -euo pipefail

    manifest="rust/Cargo.toml"

    usage() {
        cat >&2 <<'LANES'
    lanes (one cargo invocation each; no union, never --all-features; a leading
    -- on a lane name is ignored; per-binary catalog in rust/tools/README.md):
      default                  degenbot-fixture-tools, degenbot-executor-fixture-tools,
                               degenbot-solver-lab, and degenbot-engine-lab with no
                               feature lane
      fixture-sql-ledger       degenbot-fixture-tools --features sql-ledger
      solver-capture-fixtures  degenbot-solver-lab --features capture-fixtures
      solver-cache-lab         degenbot-solver-lab --features capture-fixtures,cache-lab
      solver-cache-telemetry   degenbot-solver-lab --features
                               capture-fixtures,cache-lab,telemetry
      solver-hotpath           degenbot-solver-lab --features hotpath
      solver-envelope          degenbot-solver-lab --features envelope
      engine-jit               degenbot-engine-lab --features evm2-jit
      engine-prometheus        degenbot-engine-lab --features prometheus
    LANES
    }

    check_lane() {
        local package="$1"
        local features="$2"
        if [ -z "$features" ]; then
            echo "check-dev-tools: ${package} (default features)"
            cargo check --locked --manifest-path "$manifest" -p "$package" --all-targets
        else
            echo "check-dev-tools: ${package} --features ${features}"
            cargo check --locked --manifest-path "$manifest" -p "$package" --all-targets --features "$features"
        fi
    }

    check_default() {
        echo "check-dev-tools: default (four packages, no feature lane; per-binary catalog in rust/tools/README.md)"
        cargo check --locked --manifest-path "$manifest" \
            -p degenbot-fixture-tools -p degenbot-executor-fixture-tools \
            -p degenbot-solver-lab -p degenbot-engine-lab \
            --all-targets
    }

    run_lane() {
        case "$1" in
            default) check_default ;;
            fixture-sql-ledger) check_lane degenbot-fixture-tools sql-ledger ;;
            solver-capture-fixtures) check_lane degenbot-solver-lab capture-fixtures ;;
            solver-cache-lab) check_lane degenbot-solver-lab capture-fixtures,cache-lab ;;
            solver-cache-telemetry) check_lane degenbot-solver-lab capture-fixtures,cache-lab,telemetry ;;
            solver-hotpath) check_lane degenbot-solver-lab hotpath ;;
            solver-envelope) check_lane degenbot-solver-lab envelope ;;
            engine-jit) check_lane degenbot-engine-lab evm2-jit ;;
            engine-prometheus) check_lane degenbot-engine-lab prometheus ;;
            help|list) usage ;;
            *)
                echo "check-dev-tools: unknown lane '$1'" >&2
                usage
                return 2
                ;;
        esac
    }

    if [ "$#" -eq 0 ]; then
        check_default
        echo
        echo "check-dev-tools: no lane named; ran the 'default' lane only."
        usage
        exit 0
    fi

    for lane in "$@"; do
        run_lane "${lane#--}"
    done

# Hotpath test lane. Tokio's full RuntimeMetrics getters sit behind the
# unstable API and there is no global rustflag, so any direct hotpath
# Cargo/maturin invocation must set the cfg explicitly. Extra args forward to
# `cargo test` (e.g. `just test-hotpath -- frame_pipeline`).
# Canonical form; do not hand-type the RUSTFLAGS.
test-hotpath *args:
    RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$(scripts/build_extension.sh rustflags)" cargo test --locked --manifest-path rust/Cargo.toml -p degenbot-bot --features hotpath {{ args }}

# Forbid file-level inner "#![allow]" - clippy's allow_attributes catches only the
# outer #[allow] form; this closes the historical inner-attribute loophole it
# misses. One reasoned outer #[allow(..., reason = "...")] remains permitted for
# the legitimate cross-target conditional suppressions #[expect] cannot express.
# The MSRV compile check CI runs (the `msrv` job): the whole workspace at the
# `rust-version` floor, all targets. Local name for the job's raw command.
check-msrv:
    #!/usr/bin/env bash
    set -euo pipefail
    msrv="$(awk -F'"' '/^rust-version = /{print $2}' rust/Cargo.toml | head -n1)"
    floor="$msrv"
    case "$floor" in
        *.*.*) ;;
        *) floor="$floor.0" ;;
    esac
    # A rustup proxy can select the floor toolchain outright (CI). A
    # rustup-free host (the devcontainer's dnf stack) certifies the floor only
    # when the active toolchain IS the floor. Either way never a newer
    # toolchain: compiling above the floor and calling it the MSRV would
    # report a false green.
    if cargo "+$floor" --version >/dev/null 2>&1; then
        exec cargo "+$floor" check --manifest-path rust/Cargo.toml --workspace --all-targets --locked
    fi
    if [ "$(rustc --version 2>/dev/null | awk '{print $2}')" = "$floor" ]; then
        exec cargo check --manifest-path rust/Cargo.toml --workspace --all-targets --locked
    fi
    echo "ERROR: the MSRV check compiles at exactly Rust $floor (rust/Cargo.toml rust-version)," >&2
    echo "and this host offers neither a rustup 'cargo +$floor' nor that exact toolchain active." >&2
    echo "Install Rust $floor (Fedora: dnf install rust-$floor). CI's msrv job runs this check." >&2
    exit 1


# live-invariant gate (ADR-087 D2): watches the live `rust/crates` sources for inner `#![allow]` attributes; not tripwire precedent.
check-no-inner-allow:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- no_inner_allow_attributes --exact --nocapture

# Check Rust formatting (read-only; fails on drift). Run `just format` to fix.
fmt-check: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    cargo fmt --manifest-path rust/Cargo.toml --all -- --check || {
        echo "fmt-check: the diff above is this rustfmt's verdict. The reference formatter" >&2
        echo "  is the pinned channel's rustfmt (rust-toolchain.toml). If 'just format'" >&2
        echo "  under it produces no diff, this is a formatter-version artifact." >&2
        exit 1
    }

# Enforce the no-pyo3-in-core invariant. Pure Rust core crates must
# not depend on pyo3 under their default features. Add new core crates here.
#
# live-invariant gate (ADR-087 D2): watches the default-feature dependency set of every live core crate; not tripwire precedent.
check-no-pyo3-in-cores:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- core_crates_are_pyo3_free_under_default_features --exact --nocapture

# live-invariant gate (ADR-087 D2): watches the live `degenbot-cli-core` crate's dependency set, which must stay clap- and indicatif-free; not tripwire precedent.
check-cli-core-purity:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- cli_core_is_clap_and_indicatif_free --exact --nocapture

# Enforce the ADR-051 D2 dependency charter for the argv facade: `degenbot-cli`
# may name workspace members (the clap-free semantics crate + the sink crates)
# plus a small, explicit external allowlist - argv spelling (clap), progress
# rendering (indicatif), the SIGINT runtime (tokio) and the sink stack (tracing
# / tracing-subscriber). Anything else is a layering regression: the facade
# maps argv into `degenbot-cli-core` and must never reach a domain-engine crate
# on its own. Mirrors check-cli-core-purity / check-no-pyo3-in-cores.
#
# live-invariant gate (ADR-087 D2): watches the external dependency allowlist of the live `degenbot-cli` facade; not tripwire precedent.
check-cli-shell-purity:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- cli_shell_names_only_allowlisted_externals --exact --nocapture


# Structural gate: the engine
# seam deepens until `EngineStages` is the ONE external driver surface and
# every `impl ArbitrageEngine` block outside `arb_engine/mod.rs` is dissolved.
# The workspace suite owns the canonical run; this alias runs only this gate.
# The `{` anchor keeps the prose mention of `impl ArbitrageEngine` in
# mod.rs's module-tree comment from being counted as a block.
#
# Two assertions:
#   1. exactly ONE `impl ArbitrageEngine` block, in arb_engine/mod.rs.
#   2. `ArbitrageEngine` appears in degenbot-python/src exactly ONCE - the
#      pyclass `name = "ArbitrageEngine",` compat string (the deliberate
#      Python-API name exemption). Any other hit is a seam regression.
#
# live-invariant gate (ADR-087 D2): watches the one live `impl ArbitrageEngine` block in `arb_engine/mod.rs` and the pyclass compat string; not tripwire precedent.
check-engine-impl-blocks:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- one_engine_impl_block --exact --nocapture


# Structural ratchet for the config-holder test seam: every
# process-once static (`OnceLock`/`LazyLock`/`OnceCell`/`Once`) whose
# initialization path reads `degenbot_config::holder::config()`/`config_arc()`
# (or the substrate `stance::config()` delegate) must be classified in
# rust/crates/facade/degenbot/tests/config_derived_statics_census.txt as
# per-read | republishable | process-lifetime. The call-site audit is a
# snapshot in a result doc; this gate makes it durable, so the next
# holder-derived once-static cannot land silently stale-able. The workspace
# suite owns the canonical run; this alias runs only this gate.
#
# live-invariant gate (ADR-087 D2): watches every live config-derived process-once static against `tests/config_derived_statics_census.txt`; not tripwire precedent.
check-config-derived-statics:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- config_derived_statics_are_classified --exact --nocapture

# ADR-084 D1 capability-catalog ratchet: docs/capabilities.md must name every
# publishable crate at least once, resolve every home path against the module
# tree, land every umbrella alias on a catalogged crate, and keep the console
# rows on consumer (v). A new capability without a catalog row fails here.
# The workspace suite owns the canonical run; this alias runs only this gate.
check-capability-catalog:
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- capability_catalog_covers_every_public_crate --exact --nocapture

# ADR-088 release-profile shape gate: `[profile.release]` carries
# lto = "thin" / strip = true / codegen-units = 16 and the explicit
# [profile.release.package.*] set is {degenbot_rs} at codegen-units = 1.
# Shape-based, not a member enumeration: a crate split inherits the root
# default without touching this gate.
#
# live-invariant gate (ADR-087 D2): watches the live release-profile wiring in rust/Cargo.toml; not tripwire precedent.
check-profile-policy:
    # C7: the gate body lives as cargo tests on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs). The filter is a
    # substring, so both profile gates run: the release shape and the test-only
    # profile that carries it (ADR-088).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- profile_release --nocapture

# ADR-084 D3 dependency-charter gate: every deny rule in
# rust/crates/facade/degenbot/tests/dependency_charter.txt asserted over
# `cargo tree -p X -e normal` at single-package, default-feature resolution.
# A new C-build or pyo3 leak into a seam crate's published dependency set
# fails here. The workspace suite owns the canonical run; this alias runs only this gate.
#
# live-invariant gate (ADR-087 D2): watches the resolved dependency tree of every live crate against the ADR-084 D3 deny rules; not tripwire precedent.
check-dependency-charter:
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- dependency_charter_is_respected --exact --nocapture

# ADR-084 D1/C5 consumer probes: each named catalog consumer completes a real
# task through its own surface. (ii) the pools-only Rust consumer solves a
# path through the solve door; (iii) the Python driver solves through the FFI
# seam; (v) the console operator runs the offline `config show --resolved`
# task. Wired into `just test`; `check-rust-consumer` only checks the umbrella
# and never runs pools' examples, so it cannot satisfy C5.
check-consumer-probes:
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-pools --features capture-fixtures --example solve_path_probe
    {{ pytest_run }} tests/standalone_parity/test_solve_surface_probe.py -q -p no:cacheprovider
    {{py_run}} degenbot config show --resolved > /dev/null

# Build Rust extension module in the release-equivalent feature set. This uses
# the workspace development profile (opt-level = 1, no LTO or stripping) for
# local validation; the feature set is the same as the release maturin
# invocation.
build-rust-extension:
    scripts/build_extension.sh build

# Build the dev-features extension as a wheel. CI's `python-wheel` job builds this
# once and every Python leg installs the artifact, instead of each leg paying its
# own `maturin develop`. The wheel is abi3-py3.12, so one artifact serves 3.12-3.15.
build-rust-extension-wheel out="dist":
    scripts/build_extension.sh wheel --out {{out}}

# The counterpart to `build-rust-extension-wheel`: sync the lock venv, then put
# the artifact's compiled extension where the suite imports it from.
#
# pytest's `pythonpath = ["src", "."]` makes `degenbot` resolve to the source
# tree, so the editable build's only piece CI is missing is the compiled
# `src/degenbot/_ffi.abi3.so` — a site-packages install would be shadowed and
# never imported (and `uv sync --no-install-project` deliberately installs no
# project at all).
install-extension-wheel wheel:
    #!/usr/bin/env bash
    set -euo pipefail
    uv sync --locked --dev --no-install-project
    # `uv pip install` targets the project environment this recipe just synced,
    # whichever way `UV_PROJECT_ENVIRONMENT` names it.
    python_exe="$({{ py_run }} python -c 'import sys; print(sys.executable)')"
    # `degenbot/version.py` reads installed distribution metadata, which
    # `--no-install-project` deliberately leaves out.
    uv pip install --no-deps --python "${python_exe}" {{wheel}}
    # ... and the compiled extension has to sit in the source tree, because the
    # import that matters resolves there first.
    unzip -o -j {{wheel}} 'degenbot/_ffi.abi3.so' -d src/degenbot
    # A wheel repaired by auditwheel vendors its shared libraries beside the
    # extension and points RPATH at `$ORIGIN/../degenbot.libs`; keeping that
    # relative layout is what makes the module loadable. An unrepaired wheel (a
    # local build with no auditwheel on PATH) carries no such directory.
    if unzip -l {{wheel}} | grep -q 'degenbot\.libs/'; then
        unzip -o -q {{wheel}} 'degenbot.libs/*' -d src
    else
        # Switching artifacts must not leave a repaired wheel's vendored
        # libraries shadowing the system ones an unrepaired build links.
        rm -rf src/degenbot.libs
    fi

# ========== Build-Artifact Housekeeping ==========

# Reclaim disk space under the Cargo target roots. The sweep covers BOTH
# environment roots when they exist — the devcontainer's in-tree rust/target
# and the host's out-of-tree ~/.cache/degenbot-target (bind-mounted into the
# container; see devcontainer.json) — so one invocation reclaims both sides
# from either side. Set GC_TARGET_DIR to narrow the sweep to exactly one root.
# Preview first; both modes report every cache family and exact target/reclaimable
# byte counts:
#   DRY_RUN=1 just gc-target     # report candidates; delete nothing
#   AGE=3 just gc-target         # remove artifacts older than three days
#   AGE=0 DRY_RUN=1 just gc-target
#
# Normal Cargo caches age-sweep deps/examples/build/.fingerprint, always drop
# incremental state, and dedupe old large test binaries. Separate rebuildable
# families are age-swept too: coverage reports/builds, LLVM coverage, Criterion,
# wheels, and rustdoc output. Every root's maturin/ cache is always protected.
# The family policy is this script.
gc-target:
    scripts/gc-target.sh

# ========== Python Development ==========

# Install the locked Python environment without building the project a second
# time. `dev` is the sole editable-extension install path and selects the
# canonical Cargo `dev-features` alias explicitly.
bootstrap:
    uv sync --locked --dev --no-install-project
    just dev

# Build and install the Python extension in development mode. Maturin consumes
# pyproject's `profile = "dev"` setting, which matches rust/Cargo.toml's
# opt-level = 1 development profile (not an unoptimized debug build). Run
# `just bootstrap` first; `--no-sync` keeps this build from silently replacing
# the explicit development feature set with ordinary package defaults.
dev:
    #!/usr/bin/env bash
    set -euo pipefail
    # CI's Python matrix installs the extension from the artifact `python-wheel`
    # builds once (`just install-extension-wheel`) and sets this to stop five
    # legs from each rebuilding identical source. A local caller never sets it,
    # so `just test-python` keeps its stale-.so guarantee.
    if [ "${DEGENBOT_EXTENSION_INSTALLED:-0}" = "1" ]; then
        echo "dev: extension already installed by the caller; skipping the build"
        exit 0
    fi
    scripts/build_extension.sh develop


# `uv.lock` must match `pyproject.toml` -- the uv mirror of the rust side's
# `cargo metadata --locked` check (the `test-rust` job's first gate). Runs in
# the CI `python` job; run it locally after editing dependencies.
check-uv-lock:
    uv lock --check

# Run only the Python track (full pytest). CI's python-test matrix job calls
# this subunit directly and humans reach it through `just test`; no pre-push
# hook runs it. Under the default offline marker filter
# (`-m "not slow and not base and not online_rpc and not stub_drift"`)
# this covers the PyO3 seam, golden on-chain-oracle replay, AND the relocated
# seam suites. A focused parity-only run is `just py pytest -m onchain_oracle`.
#
# The `dev` prerequisite builds + installs the extension (incremental `maturin
# develop`) so the suite always exercises the current Rust sources. This replaces
# the retired runtime build-receipt/staleness gate: freshness is guaranteed by
# building the thing we test, not by inspecting whether a build happened.
test-python: dev check-executor-release-ratchet
    {{ pytest_run }} -x -q --no-header


# Accepted cmd_executor release packages are append-only. The generator proves
# current file hashes; the base index prevents regeneration from laundering a
# frozen-release edit. The pytest probes prove both red paths and the next-tag path.
# live-invariant gate (ADR-087 D2): watches accepted cmd_executor release packages and their sequential release index; not tripwire precedent.
check-executor-release-ratchet: check-executor-release-ratchet-index
    {{ pytest_run }} tests/test_executor_release_ratchet.py -q --no-header

# The live-tree half alone: the committed index must match regeneration AND
# every package in a base index independent of HEAD must survive byte-for-byte
# (`DEGENBOT_RELEASE_RATCHET_BASE` names the base in CI). CI runs this half only:
# the probes above already ride the suite its python job executes.
check-executor-release-ratchet-index:
    {{ py_run }} scripts/executor_release_ratchet.py check


# Build the pure-Rust production-encoder consumer used by the three-hop
# production-calldata execution matrix. Keeping the build here ensures tests never
# invoke cargo directly or test a stale helper binary.
#
# The helper is the `degenbot-executor-fixture-tools` `encode_three_hop` [[bin]]; the matrix
# (`tests/foundry_executor/test/CmdExecutorThreeHopProductionCalldata.t.sol`) reads
# the binary at its canonical cargo output path `{{ target_dir }}/debug/encode_three_hop`,
# resolving {{ target_dir }} the same way this file does. The JSON-in/hex-out contract
# and the binary name are stable.
build-executor-three-hop-encoder:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --locked --manifest-path rust/Cargo.toml -p degenbot-executor-fixture-tools --bin encode_three_hop

# The ONE command for the bankroll matrix — both capital postures against one
# injected registration set, through the canonical run_bot.sh launcher:
#
#   just executor-bankroll-matrix -- --owner 0x... --injected-address 0x... \
#       --runtime /path/to/cmd_executor_runtime.txt --output-dir /path/to/run
#
# It refuses a nonempty output directory and an already-running bot, never reads
# or prints key material, archives every artifact (logs, registrations, reports,
# metadata) in the output directory, and stops the bot through the launcher's
# own `stop` on every exit path. Optional: --capital, --fixed-input, --chain-id,
# --release-id, --ready-timeout.
#
# Run both bankroll postures against one registration set.
executor-bankroll-matrix *args:
    #!/usr/bin/env bash
    set -euo pipefail
    # An operator may separate the recipe from its own flags with `--` (the
    # familiar `just recipe -- --flag` habit); just passes that token through as
    # a literal argument here, so drop one leading separator before forwarding.
    if [ "${1:-}" = "--" ]; then shift; fi
    exec {{ py_run }} python scripts/executor_bankroll_matrix.py "$@"


# ── Executor contract tests (Vyper sources under contracts/vyper) ────────────
#
# The canonical test suite is the Forge project at tests/foundry_executor; its
# README owns the lane documentation. Forge's Vyper import resolver only
# understands `from <dir> import <module>.vy` and cannot resolve this tree's
# `from .interfaces.UniswapV4 import IPoolManager` name-imports of `.vyi`
# interface files, so the lane compiles with the pinned vyper from the uv
# environment and hands forge-ready artifacts to Solidity tests. That keeps one
# compiler identity: the taken bytecode is the same pinned-vyper output
# `verify-tier3-executor-artifact` certifies.
#
# The suites split by the resource they need. `test-executor-tree` is the
# ordinary tree; `test-executor-production-calldata` is the trusted FFI lane
# that executes the production Rust composer's bytes;
# `test-executor-pool-manager-parity` is the live fake-vs-real PoolManager fork
# lane; `test-executor-access-list` is an on-demand RPC benchmark. The canonical
# `test-executor` composes the tree, the trusted lane and the live parity lane
# against the declared archive node; `test-executor-offline` composes the first
# two and touches no node.

# Rebuild the lane's test artifacts: the pinned-vyper executor and fakes, the
# canonical Solidity references, and the generated interfaces. Every lane recipe
# depends on this one build step. `--check-release` makes the lane red when the
# compiled executor is not the tracked release bytecode
# (rust/crates/foundation/degenbot-executor/releases/v2).
#
# Build the lane's artifacts + generated interfaces.
test-executor-artifacts:
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    {{ py_run }} python build_artifacts.py --check-release
    {{ py_run }} python build_solidity_artifacts.py
    {{ py_run }} python gen_interfaces.py

# Resolve and probe the declared archive endpoint, printing only the URI. Every
# node-backed lane resolves the URI through tests/conftest.py's declared layers
# (process env > tests.env) and fails closed BEFORE forge runs when the machine
# declares nothing, the endpoint does not answer, or it is not Ethereum mainnet.
_executor-archive-rpc:
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$({{ py_run }} python -c 'from tests.conftest import declared_rpc_uris; print(next(iter(declared_rpc_uris("TEST_ETHEREUM_HISTORY_NODE_URIS") or ()), ""))')"
    if [ -z "$rpc_uri" ]; then
        echo "ERROR: no RPC declared — set TEST_ETHEREUM_HISTORY_NODE_URIS (process env or tests.env) to a reachable archive endpoint" >&2
        echo "       (the devcontainer's reth: http://host.containers.internal:8545/)" >&2
        exit 1
    fi
    chain_id="$(curl -sS -m 10 -X POST -H 'Content-Type: application/json' \
        --data '{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":1}' "$rpc_uri")" \
        || chain_id=""
    if [[ ! $chain_id == *'"result"'* ]]; then
        echo "ERROR: no reachable Ethereum RPC at TEST_ETHEREUM_HISTORY_NODE_URIS=$rpc_uri" >&2
        echo "       (eth_chainId response: ${chain_id:-<none>}) — start the node or re-point the URI" >&2
        exit 1
    fi
    chain_number="$({{ py_run }} python -c 'import json,sys; print(int(json.load(sys.stdin)["result"], 16))' <<<"$chain_id")"
    if [ "$chain_number" != "1" ]; then
        echo "ERROR: the executor lane needs Ethereum mainnet (chain 1); $rpc_uri answered chain $chain_number" >&2
        exit 1
    fi
    client_version="$(curl -sS -m 10 -X POST -H 'Content-Type: application/json' \
        --data '{"jsonrpc":"2.0","method":"web3_clientVersion","params":[],"id":1}' "$rpc_uri")" \
        || client_version=""
    if [[ ! $client_version == *'"result"'* ]]; then
        echo "ERROR: $rpc_uri did not answer web3_clientVersion; refusing to run without a node identity" >&2
        echo "       (response: ${client_version:-<none>})" >&2
        exit 1
    fi
    printf '%s\n' "$rpc_uri"

# The ordinary Forge tree: every suite except the three lane-gated ones (the
# trusted production-calldata suite, the PoolManager parity fork suite and the
# optional access-list RPC suite). They are EXCLUDED rather than left to skip, so
# a lane can require zero skipped tests: a contract that skips itself in `setUp`
# still exits forge 0, and a lane must never report green over coverage it did
# not run. Extra args forward to `forge test` (`--match-path`, `--match-test`,
# `-vvv`) for tight loops; the summary guard still refuses a filter that matched
# nothing.
#
# Ordinary Forge tree: no node, no FFI.
test-executor-tree *args: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    forge test --no-match-path 'test/{AccessListBenchmark,CmdExecutorThreeHopProductionCalldata,PoolManagerParity}.t.sol' "$@" 2>&1 | tee "$log"
    {{ justfile_directory() }}/scripts/forge_lane_summary.sh test-executor-tree "$log"

# The trusted FFI lane for the three-hop production-calldata matrix. The suite
# drives the production Rust composer through `vm.ffi` — it runs the encoder
# built by `build-executor-three-hop-encoder`, executes the returned bytes
# verbatim, and pins the encoder's five CLI refusals through `vm.tryFfi`. FFI and
# its lane switch are set here and nowhere else: the ordinary tree keeps FFI off,
# and the suite skips rather than shelling out when the switch is absent (the
# summary guard turns such a skip into a red lane). Extra args forward to
# `forge test` (`--match-test testV2V4V4`, `-vvv`).
#
# Trusted FFI lane: production Rust calldata.
test-executor-production-calldata *args: test-executor-artifacts build-executor-three-hop-encoder
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    env DEGENBOT_THREE_HOP_PRODUCTION_FFI=1 \
        forge test --ffi --match-path test/CmdExecutorThreeHopProductionCalldata.t.sol "$@" 2>&1 | tee "$log"
    {{ justfile_directory() }}/scripts/forge_lane_summary.sh test-executor-production-calldata "$log"

# Fork lane for the fake-vs-real PoolManager parity suite
# (`tests/foundry_executor/test/PoolManagerParity.t.sol`).
#
# The suite is the parity tier for `contracts/vyper/fake_uniswap_v4_pool_manager.vy`:
# it deploys the fake beside the DEPLOYED mainnet Uniswap V4 PoolManager at a
# pinned archive height and asserts the same behavior on both, reading the
# managers' own transient slots (`exttload`) and pool state (`extsload`). That
# needs an archive endpoint, so this is an on-demand lane: the ordinary tree
# excludes the suite, and `DEGENBOT_POOL_MANAGER_PARITY_FORK` is set here and
# nowhere else — the same shape as the trusted FFI lane.
#
# The endpoint is resolved and probed BEFORE forge runs by `_executor-archive-rpc`
# (chain 1 + node identity), so a machine with no archive node fails closed here
# instead of asserting parity against an account with no code. The suite repeats
# the check that matters for its own claims (PoolManager bytecode at the pinned
# block). Extra args forward to `forge test`
# (`--match-test testTakeNativeTransfersEth`, `-vvv`).
#
# Live fake-vs-real PoolManager parity lane.
test-executor-pool-manager-parity *args: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$(just _executor-archive-rpc)"
    echo "▶ pool-manager parity fork: $rpc_uri"
    cd tests/foundry_executor
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    env DEGENBOT_POOL_MANAGER_PARITY_FORK=1 \
        TEST_ETHEREUM_HISTORY_NODE_URIS="$rpc_uri" \
        forge test --match-path test/PoolManagerParity.t.sol "$@" 2>&1 | tee "$log"
    {{ justfile_directory() }}/scripts/forge_lane_summary.sh test-executor-pool-manager-parity "$log"

# Optional RPC lane for the EIP-2930 access-list comparison
# (`tests/foundry_executor/test/AccessListBenchmark.t.sol`): ONE real mainnet
# call object estimated twice at a pinned block — bare, then with exactly the
# access list `eth_createAccessList` returned. It is on demand for the same
# reason the parity lane is: it dials an endpoint, and neither canonical gate
# runs it. `DEGENBOT_ACCESS_LIST_RPC` is set here and nowhere else; the endpoint
# is resolved and probed BEFORE forge runs, and the summary guard refuses a run
# that skipped the suite. `-vv` is the default so the emitted figures print;
# extra args forward to `forge test`.
#
# On-demand EIP-2930 access-list benchmark.
test-executor-access-list *args: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    rpc_uri="$(just _executor-archive-rpc)"
    echo "▶ access-list benchmark: $rpc_uri"
    cd tests/foundry_executor
    log="$(mktemp)"
    trap 'rm -f "$log"' EXIT
    env DEGENBOT_ACCESS_LIST_RPC=1 \
        TEST_ETHEREUM_HISTORY_NODE_URIS="$rpc_uri" \
        forge test --match-path test/AccessListBenchmark.t.sol -vv "$@" 2>&1 | tee "$log"
    {{ justfile_directory() }}/scripts/forge_lane_summary.sh test-executor-access-list "$log"

# The full executor acceptance lane: the ordinary Forge tree, the trusted
# production-calldata lane and the live fake-vs-real PoolManager parity lane,
# against the archive node the machine declares. The node is probed before any
# lane runs, so a machine with no archive endpoint fails at the start rather
# than after the offline work. The access-list benchmark is NOT part of this
# lane (on demand only: `just test-executor-access-list`).
#
# Full executor lane: tree + production calldata + live PoolManager parity.
test-executor: _executor-archive-rpc test-executor-tree test-executor-production-calldata test-executor-pool-manager-parity
    @echo "executor: full lane green (tree + production calldata + PoolManager parity)"

# The offline executor lane for CI and machines without an archive node: the
# SAME ordinary tree and trusted production-calldata lane as `test-executor`,
# with the node-backed PoolManager parity lane as the only omission. Nothing else
# is deselected and no suite is left to skip: each lane's summary guard requires
# its own executed tests. The access-list benchmark is on demand only and never
# runs here.
#
# Offline executor lane: ordinary tree + production calldata, no node.
test-executor-offline: test-executor-tree test-executor-production-calldata
    @echo "executor: offline lane green (tree + production calldata)"

# Forge gas snapshot for the production-calldata matrix: one stable row label per
# permutation in `test/CmdExecutorThreeHopProductionCalldata.t.sol`, committed as
# `tests/foundry_executor/.gas-snapshot-production`. The production streams are
# not the optimized matrix's bytes — V2-V2-V2 is self-funded and V3-V2-V4 uses
# its forward-flash/final-repayment arm (both one transfer wider), and V4-V2-V4
# nets differently — so they carry their own file and drift gate rather than
# sharing `.gas-snapshot`. The lane needs FFI and the encoder, exactly like
# `test-executor-production-calldata`; `--match-test 'testV'` keeps the five
# `testEncoder…` refusal cases out of the file.
#
# Write .gas-snapshot-production.
test-executor-production-snapshot: test-executor-artifacts build-executor-three-hop-encoder
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec env DEGENBOT_THREE_HOP_PRODUCTION_FFI=1 \
        forge snapshot --ffi \
            --match-path test/CmdExecutorThreeHopProductionCalldata.t.sol \
            --match-test 'testV' \
            --snap .gas-snapshot-production

# Drift gate for the production-calldata snapshot: regenerating the 27
# permutation row figures must reproduce `.gas-snapshot-production`
# byte-for-byte. Fails closed when a row's gas moves or its label disappears.
#
# Drift-check .gas-snapshot-production.
test-executor-production-snapshot-check: test-executor-artifacts build-executor-three-hop-encoder
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec env DEGENBOT_THREE_HOP_PRODUCTION_FFI=1 \
        forge snapshot --ffi \
            --match-path test/CmdExecutorThreeHopProductionCalldata.t.sol \
            --match-test 'testV' \
            --check .gas-snapshot-production

# Forge gas snapshot for the optimized three-hop routing matrix: one stable row
# label per test in `test/CmdExecutorThreeHopOptimized.t.sol`, committed as
# `tests/foundry_executor/.gas-snapshot`. A committed per-row figure with a
# drift check, not a printed total: a moved figure fails its check gate.
#
# Write .gas-snapshot.
test-executor-snapshot: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec forge snapshot --match-path test/CmdExecutorThreeHopOptimized.t.sol

# Drift gate for the committed snapshot: regenerating the row gas figures must
# reproduce `.gas-snapshot` byte-for-byte. Fails closed when a row's gas moves
# or its label disappears.
#
# Drift-check .gas-snapshot.
test-executor-snapshot-check: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec forge snapshot --check --match-path test/CmdExecutorThreeHopOptimized.t.sol

# Forge gas snapshot for the lane's per-variant gas evidence: one committed
# label per measured variant. The tests are named `testGasEvidence…` (one test
# per arm), so the snapshot key names the variant: direct-vs-calc on the
# V2-V4-V4 path, the three three-pool approaches, bribe baseline-vs-bribed,
# ERC6909 MINT-vs-TAKE, the four V3/V4 three-hop approaches, and every PM-bank
# path × mode. The comparison tests (`testGasComparison…`, `testMintVsTake…`,
# `testBribeAddress…`) keep their cross-variant assertions and stay out of this
# file on purpose — the file is one label per arm, not one per comparison. The
# optimized matrix (`.gas-snapshot`) and the production-calldata matrix
# (`.gas-snapshot-production`) keep their own files: their labels are the 27
# permutation rows, not these arms.
#
# Write .gas-snapshot-evidence.
test-executor-evidence-snapshot: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec forge snapshot --snap .gas-snapshot-evidence --match-test '^testGasEvidence'

# Drift gate for the per-variant gas evidence: regenerating every arm's figure
# must reproduce `.gas-snapshot-evidence` byte-for-byte. Fails closed when a
# figure moves, a label disappears, or a renamed/removed `testGasEvidence…`
# test drops its entry. Only `forge snapshot` writes this file — a plain
# `forge test` never rewrites it — so the check compares against the committed
# figures rather than against whatever the last test run happened to measure.
#
# Drift-check .gas-snapshot-evidence.
test-executor-evidence-snapshot-check: test-executor-artifacts
    #!/usr/bin/env bash
    set -euo pipefail
    cd tests/foundry_executor
    exec forge snapshot --check --snap .gas-snapshot-evidence --match-test '^testGasEvidence'


# Spray tripwire over the Python suite (scripts/pytest_noise_gate.sh). Runs
# pytest with the whole child-process output captured to a log file, then scans
# the capture for the two signatures of the historical "exception spray" class:
# `--- Logging error ---` blocks and raw `Reconnection attempt` lines. Those
# printed to the real stdout/stderr AFTER the pytest session ended and left the
# exit code at 0, which is why post-session output is invisible to pytest
# plugins and the scan has to live at the process/recipe level.
#
# The suite's own exit code is captured separately from the signature scan and
# propagated unchanged, so a genuine test failure is never masked by a clean
# signature scan; a spray signature instead yields its own distinct nonzero
# exit. The single positional argument is the pytest keyword filter, quoted as
# one argument so `just`'s unquoted variadic splicing cannot shred it; the
# default is empty (full suite). Trailing tokens forward verbatim:
#   just test-python-noise-gate                  # full suite
#   just test-python-noise-gate 'not readme'     # skip the README sybil items
#   just test-python-noise-gate '' tests/golden  # full suite plus a path arg
#
# Negative probe (the red path, demonstrable without re-running the suite):
#   printf '%s\n' 'Reconnection attempt' > /tmp/spray.log
#   bash scripts/pytest_noise_gate.sh scan /tmp/spray.log   # exits 3, prints it
#
# CI: armed as the python job's "Run Tests" step in .github/workflows/ci.yml
# (it replaced the bare `just test-python` call; that recipe is untouched). No
# pre-push hook runs pytest, so locally this is an on-demand lane; the bare
# `just test-python` recipe stays for callers that only want the suite's exit
# code.
test-python-noise-gate kw="" *args: dev
    #!/usr/bin/env bash
    set -euo pipefail
    # Usage: just test-python-noise-gate [KW] [PYTEST_ARGS ...]. KW is the -k
    # expression (quoted as one word here); everything after it rides "$@" so
    # extra pytest args and multiple test targets reach pytest exactly as typed
    # (a raw text splice re-split those words and silently ran the wrong tests).
    kw="${1-}"; [ $# -eq 0 ] || shift
    if [ -n "$kw" ]; then
        exec bash scripts/pytest_noise_gate.sh run -k "$kw" "$@"
    fi
    exec bash scripts/pytest_noise_gate.sh run "$@"

# Flake probe for the ordering-sensitive suites (session/operator-channel
# state machines, where inter-test order leaks surface): run both suites
# three consecutive times with the cache provider off; ANY failing run fails
# the recipe. Each invocation is `timeout`-bounded as a process-level backstop
# beside pytest-timeout's in-process guard, so the probe completes or fails —
# never hangs.
# Mirror of the CI python job's NON-floor legs: the suite with `anvil` NOT
# reachable (CI installs Foundry only on the 3.12 floor leg). Guarded tests
# must skip cleanly -- an unguarded spawn fails at `AnvilFork(...)`, exactly
# the regression class this caught once (2026-10-14). The simulation + its
# fail-closed reachability check live in scripts/no_anvil_run.sh. This full
# suite is the manual mirror of those CI legs; the spawn-surface slice below is
# its ~1s on-demand narrowing (without the binary the anvil-dependent tests
# skip instantly), and no pre-push hook runs either.
test-python-no-anvil kw="" *args: dev
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ kw }}" ]; then
        exec bash scripts/no_anvil_run.sh -k "{{ kw }}" {{ args }}
    fi
    exec bash scripts/no_anvil_run.sh {{ args }}


# The no-anvil dimension's ~1s slice: the same simulation scoped to the
# SPAWN SURFACE -- every test file mentioning AnvilFork / standalone_anvil /
# anvil_factory, discovered from the tree at invocation time. Self-maintaining:
# a new spawn site joins automatically, because spawning means mentioning one
# of those tokens. An unguarded spawn anywhere in the surface fails at
# construction; guarded tests skip. Discovery failing closed matters: an empty
# selection would make this gate vacuous.
test-python-no-anvil-spawn-surface kw="" *args: dev
    #!/usr/bin/env bash
    set -euo pipefail
    mapfile -t files < <(rg -l "AnvilFork|standalone_anvil|anvil_factory" tests/ --glob '**/test_*.py')
    if [ "${#files[@]}" -eq 0 ]; then
        echo "ERROR: spawn-surface discovery found nothing -- the pattern or the tree moved" >&2
        exit 1
    fi
    if [ -n "{{ kw }}" ]; then
        exec bash scripts/no_anvil_run.sh -k "{{ kw }}" {{ args }} "${files[@]}"
    fi
    exec bash scripts/no_anvil_run.sh {{ args }} "${files[@]}"


# Repeat-run gate for the ordering-sensitive suites
# (tests/arbitrage/test_arbitrage_session.py, tests/operator/test_operator_channel.py):
# three consecutive runs under `-p no:cacheprovider`, failing on any failing
# run. A single green pass can hide cross-run ordering or state coupling;
# repetition is the detector.
#
# The feature-lane inventory suite is here for its pure-stdout contract: an
# engine boot's async log record used to land in the file's capture
# (tests/test_boot_log_scope.py pins the boot record scope, VTGI4B), and that
# flake only appears when another suite's boot shares the process.
test-flake-probe:
    #!/usr/bin/env bash
    set -euo pipefail
    for i in 1 2 3; do
        echo "▶ flake-probe run ${i}/3"
        timeout 600 {{ pytest_run }} -n0 -q --no-header -p no:cacheprovider \
            tests/arbitrage/test_arbitrage_session.py \
            tests/operator/test_operator_channel.py \
            tests/test_boot_log_scope.py \
            tests/test_feature_lane_inventory.py
    done
    echo "✓ flake-probe: 3/3 green"

# Repeat-run gate for the Rust tests that fail only under whole-crate load: the
# crawl controller's abort/drain and window/receipt tests, the driver's
# close-latches-the-crawl teardown test, and the sim divergence tally's six lib
# tests. Their fixtures establish the orderings with events (a teardown latch, a
# fill gate, a quiesce notify) instead of clocks, so a green run in isolation
# proves little -- the load that exposed them is the whole-crate run's own
# scheduling.
#
# Measured basis for the granularity: the stop-latch test failed 2 of 25
# consecutive whole-crate `-p degenbot-bot` runs while passing in isolation, and
# it is the most reproducible of the three. The nextest selection below is
# therefore the WHOLE packages, never an `-E` filter: a narrow filter re-runs
# these tests in exactly the isolation where they never flaked. Five consecutive
# runs; ANY red run fails the recipe.
#
# The tally tests add a RELEASE repeat of the existing `test-rust-release`
# recipe (`--locked`, `degenbot-substrate` + `degenbot-simulation` with the sim's
# `test-harness` feature). Default multi-threaded one-process execution is the
# point: the interleaving is the race the injected `DivergenceTallyHandle`
# retires, and the six lib tests are `#[cfg(test)]` unit tests, not
# `test-harness`-gated -- so the repeat must never serialize with
# `--test-threads=1`.
#
# Non-vacuity: `cargo nextest list` must still name every probe test before the
# first run, so a rename or a moved module fails here instead of leaving this
# probe repeating an empty selection (`cargo nextest run` has no `--list`; the
# listing is its own subcommand, and its selection mirrors `test-rust-nextest`'s
# for these packages, gated features included).
#
# On demand only -- never in `test`, pre-push, or CI: five repetitions of each
# selection are minutes of wall clock, and the load this gate depends on is the
# whole-crate run it is repeating.
test-flake-probe-rust: check-toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    runs=5
    probe_tests=(
        'arb_engine::crawl::controller::tests::a_fatal_unit_aborts_the_crawl_loudly_after_the_drain'
        'arb_engine::crawl::controller::tests::the_window_fills_by_submission_and_every_receipt_folds_in_order'
        'arb_engine::driver::tests::a_close_latches_the_crawl_before_the_pump_join'
        'sim::divergence_probe::tests::storage_ref_returns_rpc_value_unchanged_when_probe_on_or_off'
        'sim::divergence_probe::tests::observe_logs_divergence_when_engine_lags_rpc_and_tally_accumulates'
        'sim::divergence_probe::tests::observe_never_complains_when_engine_matches_rpc'
        'sim::divergence_probe::tests::observe_ignores_untracked_slot'
        'sim::evm2::bot_state_db::tests::one_anchors_fan_outs_share_the_storage_memo'
        'sim::evm2::bot_state_db::tests::an_anchor_move_starts_a_fresh_storage_memo'
    )
    python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
    export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    listing="$(cargo nextest list --locked --manifest-path rust/Cargo.toml \
        -p degenbot-bot -p degenbot-simulation \
        --features degenbot-bot/executor-ab-probe,degenbot-simulation/test-harness)"
    for test in "${probe_tests[@]}"; do
        if ! grep -qF -- "$test" <<<"$listing"; then
            echo "ERROR: probe test missing from the -p degenbot-bot -p degenbot-simulation selection:" >&2
            echo "       $test" >&2
            echo "       Renamed or moved? Update this recipe's test ids." >&2
            exit 1
        fi
    done
    for i in $(seq 1 "$runs"); do
        echo "▶ flake-probe-rust run ${i}/${runs}"
        just test-rust-nextest -p degenbot-bot -p degenbot-simulation
    done
    for i in $(seq 1 "$runs"); do
        echo "▶ flake-probe-rust release run ${i}/${runs}"
        just test-rust-release
    done
    echo "✓ flake-probe-rust: ${runs}/${runs} green (nextest) + ${runs}/${runs} green (release)"

# Re-populate golden files for on-chain-oracle parity tests. Requires a working
# fork (tests.env RPC or local node). Pass a nodeid to refresh a single test:
#   just record-golden -- tests/uniswap/v3/test_uniswap_v3_liquidity_pool.py::test_cached_calculations
# Single-process: parametrized parity tests share one golden file per test
# function and accumulate keys across params; parallelism would race the shared
# file (last-writer-wins, losing keys). Replay is read-only and safe under xdist.
record-golden *args:
    {{ pytest_run }} -n0 --golden-mode record -m onchain_oracle -q --no-header {{ args }}

# Live chain-data drift gate (explicit only — never in test/pre-push/CI lanes):
# re-records every py_oracle corpus twice and requires byte-identity with disk,
# per chain, against live archive endpoints. Minutes of paced live RPC and the
# endpoints rate-limit, so this runs on demand, not in any gate battery:
#   just live-drift                # all three chains
#   just live-drift -- -k ethereum # one chain
live-drift *args:
    {{ pytest_run }} -n0 -m live_drift -q --no-header tests/golden/test_live_drift.py {{ args }}


# Record the README examples' chain surface into the offline replay cassette
# (`tests/fixtures/chain_data/1/readme_examples.json`). Drives the real
# `Bot.build_pool` / token-utility surface through a head-pinned recording proxy
# in front of the archive node, so regeneration is byte-identical (the head is
# pinned at `scripts/record_readme_cassette.py`'s `PIN`, and every "latest" tag
# is rewritten to it). The README suite then replays offline via the
# `Bot(provider=...)` seam (conftest.py). Requires a reachable archive node.
record-readme-cassette:
    {{ py_run }} python scripts/record_readme_cassette.py


# Drift gate for the README cassette: re-record and require byte-identity with
# the committed file. Needs a reachable archive node (not a CI gate — CI replays
# the committed cassette offline).
check-readme-cassette:
    {{ py_run }} python scripts/record_readme_cassette.py --check

# Verify every shipped deployment address is actually deployed on-chain (cast).
# Tier 1 (bytecode presence) by default; escalate via the env var:
#   DEGENBOT_VERIFY_DEPLOYMENTS=4 just verify-deployments   # +init_code_hash reproduces pool address
# Tiers 2 (selector fingerprint) and 3 (verified source name) are no longer
# live here: they are recorded facts, replayed offline by
# tests/registry/test_deployment_golden_verification.py in the default suite.
# Requires a reachable RPC per chain (tests.env / env vars). Deselected from the
# default `test-python` run (online_rpc marker) and from `just test-fork`
# (`deployment_verify` marker): this recipe is the single owning live lane for
# deployment-drift verification — run on demand only.
verify-deployments *args:
    DEGENBOT_VERIFY_DEPLOYMENTS=${DEGENBOT_VERIFY_DEPLOYMENTS:-1} {{ pytest_run }} -n0 -m online_rpc -q --no-header -p no:randomly {{ args }} tests/registry/test_deployment_onchain_verification.py

# Re-populate the golden deployment-verification capture (tier 1/2/4 facts for
# every factory row on a reachable chain, plus the tier-3 verified source name
# for every row) consumed by the hermetic replay
# tests tests/registry/test_deployment_golden_verification.py (default suite,
# fully offline). Requires a reachable RPC per chain (tests.env / env vars);
# unreachable chains contribute no rows. Tier 4 is asserted live while
# recording, so a capture is only committed when every recorded row verified.
record-deployment-golden *args:
    DEGENBOT_VERIFY_DEPLOYMENTS=4 {{ pytest_run }} -n0 --golden-mode record -m online_rpc -q --no-header -p no:randomly {{ args }} tests/registry/test_deployment_onchain_verification.py

# ========== Tier-3 On-Chain Oracles ==========
#
# `just test-tier3 [family]` — build a family's pinned canonical-reference
# harness (real solc/forge toolchain), republish its artifacts under
# `tier3-oracle/artifacts/`, and run that family's byte-exact
# Rust-vs-real-EVM test. No family (default `all`) runs EVERY family, in the
# order listed below.
#
# Family notes (harness sources under `tier3-oracle/src*/`):
#   step      SwapMath.computeSwapStep (V3 + V4) vs the real canonical core
#             libraries run as EVM bytecode in evm2. V3 via direct
#             solc 0.7.6 (v3-core pragmas <0.8 + foundry can't resolve solc
#             <0.8 in this env — documented toolchain deviation; the script
#             caches solc 0.7.6 in the svm dir) + V4 via forge 0.8.26.
#             Asserts each Rust output field === the on-chain output.
#   swap      V3 `Pool.swap` end-to-end. solc 0.7.6 harness, drives
#             `v3_simulate_swap` against real UniswapV3Pool bytecode in evm2.
#   v2        V2 `Pair.swap` (family 1/3 of the Tier-3 cutover). solc 0.5.16
#             harness; `IntHopState::swap` (V2 getAmountOut) byte-exact via the
#             K-invariant boundary.
#   v4        V4 `PoolManager.swap` end-to-end. solc 0.8.26 harness
#             (PoolManager singleton + unlocker + mock tokens);
#             `v4_simulate_swap` through the unlock/settle dance, with
#             amount0/amount1 byte-exact to the on-chain BalanceDelta.
#   path5000  path-5000 V4 CL-hop clamp regression: prove the CL-hop
#             input clamp turns the 20.7M-gas EMPTY-HALT into a clean
#             byte-exact fill under the executor's 5M ceiling. Rebuilds the
#             shared v4 harness and runs the pair from the umbrella `degenbot`
#             crate.
#   curve     Curve stableswap `get_dy` (family 2/3 of the Tier-3 cutover). solc
#             0.8.26 harness — a faithful Solidity port of the STANDARD
#             stableswap `get_dy` (Curve's canonical source is Vyper, absent
#             here); the `simulate_swap` standard path is byte-exact to the
#             on-chain `getDy`.
#   balancer  Balancer weighted/stable (family 3/3 of the Tier-3 cutover). solc
#             0.7.6 harness over the CANONICAL balancer-v2-monorepo math cores
#             (FixedPoint/LogExpMath/WeightedMath/StableMath, pinned commit
#             f8b6f44); the `simulate_swap` weighted + stable
#             (invariant_version==1) paths are byte-exact.
#   pancake   PancakeSwap V3 `PancakeV3Pool.swap`. solc 0.7.6 harness over the
#             Etherscan-verified deployed source (pool 0x1445F32D1A74872bA41f3D8cF4022E9996120b31,
#             vendored under `lib/pancake-src/`); byte-exact math AND the
#             9-field `Swap` event variant decodes only via the PancakeSwap
#             decoder (not the Uniswap one).
#   pancake2  PancakeSwap V2 pair swap (the fork-fee sub-slice of the V2
#             family — the source of
#             `tier3_v2_pair_swap_vs_reference_bytecode.rs`'s deferral). solc 0.5.16 harness over the REAL Ethereum-mainnet
#             `PancakePair` (hardcoded 0.25% fee = the engine's
#             `PANCAKESWAP_V2` preset, 3-tuple timestamped reserves);
#             `IntHopState::swap` byte-exact at the fork fee via the
#             K-invariant boundary.
#
# The same tests ALSO run in the default `just test-rust` (they load the
# COMMITTED bytecode from `tier3-oracle/artifacts/`, toolchain-free), so this
# recipe's unique role is regenerate + publish the artifacts (after a
# harness-source edit; `rebuild-tier3-artifacts` republishes without running
# them) and re-run the family. Recompiling dozens of evm2 harnesses is slow —
# run a single family, or `all`, accordingly.
test-tier3 family='all':
    #!/usr/bin/env bash
    set -euo pipefail

    run_family() {
        local harness pkg test
        case "$1" in
            step)     harness=build-tier3-harnesses.sh;           pkg=degenbot-math; test=tier3_compute_swap_step_vs_reference_bytecode ;;
            swap)     harness=build-tier3-v3-swap-harness.sh;     pkg=degenbot-simulation; test=tier3_v3_pool_swap_vs_reference_bytecode ;;
            v2)       harness=build-tier3-v2-swap-harness.sh;     pkg=degenbot-pools; test=tier3_v2_pair_swap_vs_reference_bytecode ;;
            v4)       harness=build-tier3-v4-swap-harness.sh;     pkg=degenbot-simulation; test=tier3_v4_pool_swap_vs_reference_bytecode ;;
            path5000) harness=build-tier3-v4-swap-harness.sh;     pkg=degenbot; test=tier3_path5000_v4_clamp ;;
            curve)    harness=build-tier3-curve-swap-harness.sh;  pkg=degenbot-pools; test=tier3_curve_swap_vs_reference_bytecode ;;
            balancer) harness=build-tier3-balancer-swap-harness.sh; pkg=degenbot-pools; test=tier3_balancer_swap_vs_reference_bytecode ;;
            pancake)  harness=build-tier3-pancake-v3-swap-harness.sh; pkg=degenbot-simulation; test=tier3_pancake_v3_swap_vs_reference_bytecode ;;
            pancake2) harness=build-tier3-pancake-v2-swap-harness.sh; pkg=degenbot-pools; test=tier3_pancake_v2_swap_vs_reference_bytecode ;;
            *) echo "unknown tier-3 family '$1' (families: step swap v2 v4 path5000 curve balancer pancake pancake2 | all)" >&2; exit 2 ;;
        esac
        tier3-oracle/"$harness"
        python_libdir="$({{ py_run }} python -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')"
        export LD_LIBRARY_PATH="${python_libdir}${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
        cargo test --locked --manifest-path rust/Cargo.toml -p "$pkg" --test "$test"
    }

    if [ "{{ family }}" = "all" ]; then
        for f in step swap v2 v4 path5000 curve balancer pancake pancake2; do
            run_family "$f"
        done
    else
        run_family "{{ family }}"
    fi

# Validate the committed tier-3 artifacts: recompile EVERY oracle harness and
# every executor stub fixture with the real solc/forge toolchain (into a
# throwaway dir, PUBLISH=0 — committed artifacts are never mutated) and
# byte-compare creation code AND deployed runtime against what the Rust tests
# load from `tier3-oracle/artifacts/`. Selection comes from the shared map
# `tier3-oracle/harness-artifacts.tsv`, so a new harness is covered the moment
# it is listed there. This is the authoritative compile-vs-use check (covers a
# harness-source OR pinned vendored-lib edit without a rebuild); the
# toolchain-free complement `tier3_harness_artifacts.rs` runs in the default
# suite. Requires the toolchain (bootstrap-libs + svm solc). Wired into the CI
# `tier3-oracle` job.
verify-tier3-artifacts:
    tier3-oracle/verify-tier3-artifacts.sh

# Validate the committed Vyper executor artifact (tier-3b): recompile
# rust/crates/foundation/degenbot-executor/releases/v2/contract.vy with the pinned vyper 0.5.0b2 (into a
# throwaway dir, PUBLISH=0) and byte-compare against what the Rust tier-3b tests
# load from `rust/crates/foundation/degenbot-executor/releases/v2/artifacts/`. This is the authoritative
# compile-vs-use check for the vyper artifact; the toolchain-free complement
# `tier3_executor_artifacts.rs` runs in the default suite. Requires the
# toolchain: the root uv project (vyper ==0.5.0b2). Wired into
# the CI `tier3-oracle` job (not the default cargo-test path).
verify-tier3-executor-artifact:
    tier3-oracle/verify-tier3-executor-artifact.sh

# Rebuild + publish every Tier-3 ORACLE harness artifact (bytecode + source-hash
# manifest) from the current sources, without running the test suites. Run this
# after editing a `tier3-oracle/src*/**/*.sol` harness (or bumping a pinned
# vendored lib), then commit the updated `tier3-oracle/artifacts/`. Each script
# publishes the map's oracle group (the no-argument `publish-artifacts.sh`
# call), so the executor fakes stay untouched — `rebuild-tier3-executor-stubs`
# owns those.
rebuild-tier3-artifacts:
    #!/usr/bin/env bash
    set -euo pipefail
    tier3-oracle/build-tier3-harnesses.sh
    tier3-oracle/build-tier3-v2-swap-harness.sh
    tier3-oracle/build-tier3-v3-swap-harness.sh
    tier3-oracle/build-tier3-v4-swap-harness.sh
    tier3-oracle/build-tier3-curve-swap-harness.sh
    tier3-oracle/build-tier3-balancer-swap-harness.sh
    tier3-oracle/build-tier3-pancake-v3-swap-harness.sh
    tier3-oracle/build-tier3-pancake-v2-swap-harness.sh

# Rebuild + publish only the executor's fake Uniswap fixtures. Compiles the
# stubs into OUT_DIR (default tier3-oracle/out) at their `harness/*.json` entry
# paths, then PUBLISH=1 (the default) republishes artifacts/harness through
# `publish-artifacts.sh executor` and refreshes their source hashes — keeping
# both synchronized after a stub edit. `OUT_DIR=... PUBLISH=0` stops after the
# build for a scratch comparison that leaves tracked files alone.
rebuild-tier3-executor-stubs:
    tier3-oracle/build-tier3-executor-stubs.sh

# ========== Code Coverage ==========
#
# `scripts/coverage.sh` runs three arms over LLVM instrumentation, all writing
# HTML (for humans) + `coverage.json` (llvm-cov export format, agents) under
# `rust/target/coverage/`:
#
#   just coverage-rust        # cargo workspace suite (cargo-llvm-cov)
#   just coverage-pyo3        # pytest driving an instrumented degenbot._ffi cdylib
#   just coverage             # both, merged into one report + coverage.lcov
#
# The merged report is also the highest-fidelity LCOV available (cargo suite
# ∪ pytest-driven binding coverage).
#
# Slow (full instrumented rebuilds, ~10-20 min cold) — on-demand, not wired
# into pre-push/CI. Scoped runs keep the rebuild narrow:
#   COV_PACKAGES="-p degenbot-config" just coverage-rust
# Args pass to the pytest arm: just coverage-pyo3 tests/abi -q

coverage-rust *args:
    scripts/coverage.sh rust {{ args }}

coverage-pyo3 *args:
    scripts/coverage.sh pyo3 {{ args }}

coverage *args:
    scripts/coverage.sh all {{ args }}

# ========== Code Quality ==========

# Lint Markdown files (fix mode). `lint-markdown-check` is the non-mutating
# twin CI runs — the same glob list spelled in both, the shape
lint-markdown:
    npx --yes {{ markdownlint_cli }} --fix "**/*.md" "!**/node_modules/**" "!**/.venv/**" "!tier3-oracle/lib/**" "!logs/**" "!.scratch/**" "!**/target/**"


# Lint Markdown (check-only; non-mutating). Mirrors CI's pinned step.
lint-markdown-check:
    npx --yes {{ markdownlint_cli }} "**/*.md" "!**/node_modules/**" "!**/.venv/**" "!tier3-oracle/lib/**" "!logs/**" "!.scratch/**" "!**/target/**"

# Lint Python files. The population is four directories -- the package source,
# examples, every script gate, and the whole test tree -- so a script, hook or
# test helper is linted the moment it lands instead of waiting for someone to add
# its name to a list here. The hand-maintained test-file list this replaced left
# `tests/helpers/` and `tests/aerodrome/` outside every Python lint gate, and the
# chain-1 synthetic-identity fixture was accepted there with no detector to
# contradict it.
# `pyproject.toml` declares the two rule policies the roles need: the
# library-shaped rules (docstrings, complexity caps, annotations) step aside for
# `scripts/`, whose stdout is its interface, and for `tests/*`, where the
# test-idiomatic families are named with their reasons. Correctness, security and
# bugbear rules stay on everywhere.
# `ty` still covers the hand-picked gate surface only: the test tree's 1400+
# pre-existing diagnostics are not triaged yet.
lint-python:
    {{ py_run }} ruff check --fix src/ examples/ scripts/*.py scripts/hooks/*.py tests/
    # ty runs in the project environment (it resolves third-party imports and the
    # degenbot stubs from the venv), which is where its dev dependency installs it.
    {{ py_run }} ty check --fix --no-progress src/ scripts/publish_verify.py scripts/publication_plan.py scripts/tool_catalog_check.py scripts/feature_lane_inventory.py scripts/rust_affected_packages.py scripts/gate_registry.py scripts/just_recipe_index.py scripts/env_surface.py scripts/hooks/*.py tests/test_concurrent_soak_script.py

# The AGENTS.md "Comment Hygiene" gate (docs/comments.md): tracker citations and
# RED/GREEN gate narration never live in code comments.
lint-comment-hygiene:
    scripts/hooks/comment-hygiene.sh


# ADR-087 D4 — the retirement-tripwire ratchet. Scans the code/test surface (rust
# test files, tests/, scripts/, justfile, prek.toml) for the signatures of a tripwire:
# an assertion that a deleted name is still absent, a grep for a retired identifier,
# or a collection named for the revival asserted empty. Deleting code is the complete
# retirement (D1), so one hit fails the gate.
#
# Prose is not scanned (the D4 amendment): a Markdown revival ban is review-owned,
# because a ban and a design note arguing the same words share one paragraph shape.
# docs/ leaving the surface is pinned by the probe — a docs-only tree fails closed.
#
# It flags and does not classify: delete the flagged artifact, or label it with the
# D2 marker naming the PRESENT code it watches. The marker is the only exemption —
# there is no waiver file, and adding one would recreate the garrison.
#
# The gate body is scripts/hooks/tripwire_ratchet.py; its negative probe (a synthetic
# tripwire fixture, observed failing) lives in tests/test_tripwire_ratchet.py, which
# runs in the default pytest selection.
#
# live-invariant gate (ADR-087 D2): watches the present test/gate surface for the tripwire signatures ADR-087 D1 bans; not tripwire precedent.
lint-tripwire-ratchet:
    {{ py_run }} python scripts/hooks/tripwire_ratchet.py

# Lint Python (check-only; non-mutating). The Python lint gate: CI and the
# pre-push hook both run this form, so neither can green over a tree it silently
# repaired. `lint-python` is the same detectors with the repairs applied.
lint-python-check:
    {{ py_run }} ruff check src/ examples/ scripts/*.py scripts/hooks/*.py tests/
    {{ py_run }} ty check --no-progress src/ scripts/publish_verify.py scripts/publication_plan.py scripts/tool_catalog_check.py scripts/feature_lane_inventory.py scripts/rust_affected_packages.py scripts/gate_registry.py scripts/just_recipe_index.py scripts/env_surface.py scripts/hooks/*.py tests/test_concurrent_soak_script.py

# Dead-code detector (off the gate — output is a triage list). Each hit
# needs an `rg` call before deletion: vulture is static and can't see
# FFI-seam callers (Rust core) or framework dispatch (pydantic validators,
# SQLAlchemy TypeDecorator signatures, `__exit__`/Protocol params). 80%
# confidence is the operating point; the 60% tier is mostly framework-
# dispatched methods (validators, properties on models, enum members).
# Complements ruff: ruff's F401 rule exempts `if TYPE_CHECKING:` imports
# and there is no ruff unreachable-code rule, so vulture catches both.
dead-code:
    uvx vulture src/degenbot vulture_whitelist.py --min-confidence 80

# Deeper dead-code sweep — catches unused functions/methods/classes too
# (the 80% tier only catches unused variables, imports, unreachable code).
# Output is much noisier (~hundreds of findings, mostly framework-dispatched
# pydantic validators, @property on models, enum members). Use periodically
# for intentional dead-code audits; not a routine gate. Generate whitelist
# candidates with: vulture src/degenbot --min-confidence 60 --make-whitelist
dead-code-deep:
    uvx vulture src/degenbot --min-confidence 60 --make-whitelist

# Check Python formatting (read-only; fails on drift). The population is the
# staged hook's (prek.toml python-fmt-staged): every tracked python file,
# executor/ excluded -- the same detector over the same set a commit can
# carry, so the push sweep and the commit hook can never disagree about a
# tracked file. Run `just format` to fix.
fmt-check-python:
    git ls-files -z '*.py' | xargs -0 -r sh -c 'for path do [ ! -f "$path" ] || printf "%s\\0" "$path"; done' sh | grep -zv '^executor/' | xargs -0 -r {{ py_run }} ruff format --check

# Lint commit messages across a range (default: everything not yet pushed).
# Examples: just lint-commits              # @{push}..HEAD
#           just lint-commits HEAD~5..HEAD # explicit range
# just lint-commits main..HEAD   # branch commits
lint-commits range="@{push}..HEAD":
    #!/usr/bin/env bash
    set -euo pipefail
    range="{{ range }}"
    if [[ "$range" == *".."* ]]; then
      from="${range%%..*}"
      to="${range##*..}"
      [ -z "$to" ] && to=HEAD
    else
      from="$range"
      to=HEAD
    fi
    # Pinned once for the commit-msg hook, this recipe, and CI (which runs this
    # recipe -- see tests/test_commitlint_push_gate.py): a floating
    # @commitlint/cli can flip the shared gate's verdict with no diff to review.
    npx --yes @commitlint/cli@21.2.4 --from "$from" --to "$to"

# Run all linters (Rust + Python + Markdown)
lint: fmt-check fmt-check-python lint-rust lint-python lint-markdown

# Format all code
format: check-toolchain
    git ls-files -z '*.py' | xargs -0 -r sh -c 'for path do [ ! -f "$path" ] || printf "%s\\0" "$path"; done' sh | grep -zv '^executor/' | xargs -0 -r {{ py_run }} ruff format
    cargo fmt --manifest-path rust/Cargo.toml --all

# ========== Dependency Updates ==========

# Upgrade Python and Rust dependencies (incl. semver-major bumps) — the
# repo-local replacement for dependabot's pip + cargo ecosystems.
#
# Python — two passes, mirroring Cargo's split of requirements from lockfile:
#   1. `scripts/bump_python_deps.py` rewrites the version *requirements* in
#      pyproject.toml (main deps + pinned dependency-group entries) to the
#      latest stable on PyPI, across semver major boundaries (e.g.
#      `pydantic ~= 2.13` -> `~= 2.14`) — the `cargo upgrade` analog. Plain
#      `uv sync --upgrade`/`uv lock --upgrade` cannot do this: re-resolving
#      only advances within the existing ranges. Unpinned dev-group entries
#      are already open-ended, and the script honors the [tool.uv]
#      `exclude-newer` horizon so the new pins remain resolvable by uv. A
#      requirement already pinned to a prerelease is left alone: the newest
#      stable is often older than a deliberate beta pin.
#   2. `uv lock --upgrade` re-resolves uv.lock inside the new ranges — direct
#      + transitive, all groups — the `cargo update` analog; `uv sync` then
#      refreshes the venv.
#
# Rust — two passes, because Cargo splits the job:
#   1. `cargo upgrade --incompatible` rewrites the version *requirements* in
#      every member Cargo.toml to the latest published, including across
#      semver major boundaries (a crate at 41 -> 42). `cargo update` alone
#      cannot do this — it only refreshes Cargo.lock within the existing
#      `^x.y.z` range, so a major release on crates.io is invisible to it.
#   2. `cargo update` then refreshes Cargo.lock to satisfy the new
#      requirements. `cargo upgrade` already rewrites the lock too, but the
#      explicit pass also pulls compatible patch bumps it left at the floor.
#
# Requires the `cargo-edit` subcommand (`cargo upgrade`); install with
#   `cargo install --locked cargo-edit`
update-deps:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ py_run }} python scripts/bump_python_deps.py
    uv lock --upgrade
    # --no-install-project: skip uv's redundant project build (a plain `uv sync`
    # now builds the same dev-features extension); `just dev` rebuilds it
    # explicitly.
    uv sync --no-install-project
    just dev
    cargo upgrade --manifest-path rust/Cargo.toml --incompatible
    cargo update --manifest-path rust/Cargo.toml

# ========== Repository Setup ==========

# Regenerate the committed operator key reference (`docs/rust-config-keys.md`)
# from the ONE schema authority (`SCHEMA` in
# `rust/crates/foundation/degenbot-config/src/schema.rs`). The `doc_generation`
# test renders the reference from the schema and compares the committed file
# byte-for-byte, so a hand-edited row is a drift failure; its
# `REGEN_CONFIG_DOCS=1` opt-in is the in-place write, and this recipe is the
# place a caller names it. Never hand-edit the generated output.
#
# `just gen-config-docs --check` regenerates in memory and fails on any drift
# without writing — the read-only gate form.
#
# live-invariant gate (ADR-087 D2): watches the committed `docs/rust-config-keys.md` against the schema render; not tripwire precedent.
gen-config-docs check="":
    #!/usr/bin/env bash
    set -euo pipefail
    check=0
    case "{{ check }}" in
        "") ;;
        --check) check=1 ;;
        *) echo "usage: just gen-config-docs [--check]" >&2; exit 2 ;;
    esac
    if [[ "$check" == 1 ]]; then
        cargo test --locked --manifest-path rust/Cargo.toml -p degenbot-config \
            --test doc_generation -- committed_doc_matches_schema --exact --nocapture
    else
        REGEN_CONFIG_DOCS=1 cargo test --locked --manifest-path rust/Cargo.toml \
            -p degenbot-config --test doc_generation -- \
            committed_doc_matches_schema --exact --nocapture
    fi


# Install prek git hooks and configure template.
# Run this once after cloning. Commit MESSAGE lint runs at commit time (low
# friction, since .commitlintrc.yml is relaxed: free-form scope, 100-col) so a
# bad message is caught the moment it is written — not at push, when amending
# days-old commits needs a deep rebase. Code linters (clippy/ty) run at pre-push
# + CI: a code-lint failure is fixable with a follow-up commit. Hooks are
# declared in prek.toml. For manual message range checks: just lint-commits.
setup-git-hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    # prek installs into git's effective hooks dir (default .git/hooks). Clear
    # any stale custom hooksPath from the old .githooks setup so it isn't used.
    git config --unset core.hooksPath 2>/dev/null || true
    git config commit.template .commit-template
    # prek is installed as a global uv tool (~/.local/bin/prek) so the hooks
    # it generates do NOT pin a throwaway venv path — they fall back to `prek`
    # on PATH, which survives venv recreations and is reproducible across
    # host/container installs. Install on demand if missing (host first run).
    command -v prek >/dev/null 2>&1 || uv tool install prek
    prek install
    echo "✓ prek hooks installed:"
    echo "    pre-commit : Markdown lint + comment hygiene + censuses (tool"
    echo "                 catalog, parity ledger) + worker census +"
    echo "                 staged Rust/Python fmt + stub drift + gate-registry"
    echo "    commit-msg : commitlint against .commitlintrc.yml (relaxed rules)"
    echo "    pre-push   : toolchain tier + CI parity + commitlint push-range +"
    echo "                 whole-tree Rust/Python fmt + lint (clippy/ty) + stubtest +"
    echo "                 ratchets + Rust tests of the affected packages"
    echo "    Bypass: git push --no-verify (CI still runs)."
    echo "✓ commit template configured."


# ========== Settlement-Bot Parity Gate ==========
#
# The executable successor to the parity ledger
# (docs/architecture/rust-settlement-bot-parity.md): the fixture boot gate
# (Rust integration test + Python PyO3 probe against the shared oracle
# tests/standalone_parity/fixtures/settlement_bot_boot.json) plus the
# recorded dual-driver decision diff. CI-safe and offline (no RPC); the live
# anvil arm is opt-in via DEGENBOT_DUAL_DRIVER_GATE=1 + DEGENBOT_FORK_RPC
# (tests/standalone_parity/dual_driver_gate.py --live).
test-settlement-parity:
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot-settlement-bot-example --test boot_gate
    {{ pytest_run }} tests/standalone_parity/test_settlement_bot_boot_gate.py tests/standalone_parity/test_settlement_bot_dual_driver_gate.py -q
    {{ py_run }} python -m tests.standalone_parity.dual_driver_gate --recorded

# Single-source check for the settlement-bot parity ledger's statuses. They have
# exactly one machine-checked home — the boot gate's oracle,
# tests/standalone_parity/fixtures/settlement_bot_boot.json
# `expected.ledger_rows` — and the prose in
# docs/architecture/rust-settlement-bot-parity.md repeats those facts in three
# places. This recipe reconciles each of the three against the oracle in both
# directions (a status either side drops or changes fails, and so does a prose
# row the oracle's contiguous 01..NN series lacks) and fails any status restated
# beside a row reference outside them. Registered at pre-commit so a one-sided
# status edit cannot land; negative probes in
# tests/test_parity_ledger_single_source.py.
#
# live-invariant gate (ADR-087 D2): watches the live parity-ledger prose against the boot-gate oracle's ledger rows; not tripwire precedent.
check-parity-ledger-single-source:
    {{py_run}} python scripts/hooks/parity_ledger_single_source.py

# The worker-census spawn-site gate (docs/gates.md section 3): every
# `thread::Builder::new`, `thread::spawn`, `Builder::new_multi_thread` or
# `Builder::new_current_thread` site in the PRODUCTION sources under rust/crates
# must sit in a function that registers a `WorkerCensusEntry`, or be admitted by a
# row under a written reason in scripts/hooks/worker-census-spawn-inventory.txt.
# Test code is out of scope: a `tests`/`benches` target, a `cfg(test)` region
# (including `cfg(all(test, ...))`) and the files such a region declares spawn
# threads no production reader sees, and a `cfg(test)` registration would pollute
# the table the production assertions read; a feature-gated module still counts.
# The reconciliation runs both ways (a site with no row, a row with no site) and
# fails closed on a missing inventory or a scan that found no site. Stdlib Python
# only, one pass over the crate tree, so it rides the per-commit tier; the
# negative-probe suite is tests/test_worker_census_spawn_gate.py.
#
# `just check-worker-census-spawn --rows` prints the rows the inventory does not
# hold yet.
#
# live-invariant gate (ADR-087 D2): watches the live spawn sites of the crate tree against their registrations and the reviewed inventory; not tripwire precedent.
check-worker-census-spawn *args:
    python3 scripts/hooks/worker_census_spawn_gate.py {{args}}

# ========== No-Python Console Gate (ADR-051 D10) ==========
#
# The Rust-owned console (`degenbot`) must build and run with NO Python in the
# path. This recipe builds the `degenbot-cli` binary, then runs the fixed argv
# smoke set (--help / --version / `database inspect` over committed
# Alembic-stamped fixtures copied to a temp dir / `exchange activate`+`deactivate`
# idempotence on a fresh DB copy) and diffs the machine-checkable stdout against
# the checked-in oracle
# (.github/workflows/cli-no-python-expected.txt). Bash + sed + diff only — no
# Python, no uv. Mirrors the `cli-no-python` CI job.
#
# Seeded-divergence proof (the comparator must be able to fail), selectable by
# DEGENBOT_CLI_GATE_SEED (both must exit 0, i.e. the injected divergence WAS
# caught):
#   DEGENBOT_CLI_GATE_SEED=expected just ci-no-python-cli-gate
#       mutate one expected line in a temp oracle copy; the diff must trip.
#   DEGENBOT_CLI_GATE_SEED=live just ci-no-python-cli-gate
#       point `database inspect` at a Rust-owned DB copy (real binary, real
#       different output); the diff must trip.
# Authoring aid only: DEGENBOT_CLI_GATE_DUMP_ACTUAL=1 prints the normalized
# capture so the oracle can be regenerated deliberately.
ci-no-python-cli-gate:
    cargo build --locked -p degenbot-cli --manifest-path rust/Cargo.toml
    bash .github/workflows/cli-no-python-gate.sh

# Cancelling-async-rust: a `timeout(..)` deadline belongs on the OPERATION
# boundary, never on the future that carries the value. RFD 400's select-loops
# case study is the canonical trap —
# `timeout(Duration, tx.send(value)).await` reads as a deadline on a send but
# is a deadline on a FUTURE, so a fired timeout drops it mid-await and the moved
# value is lost with no way to tell cancellation from delivery. The same shape
# over `AsyncWriteExt::write_all` silently swallows partial progress: bytes the
# peer accepted vanish from the caller's view, so a retry can duplicate a
# partial frame. This gate flags a production `timeout(` whose second argument
# mentions `.send(` or `.write_all(`. Mirrors check-no-pyo3-in-cores: a
# permanent, mechanical sweep gate (the one legitimate production site is named
# in the gate's allowlist with its reason, not excused by a looser pattern).
#
# live-invariant gate (ADR-087 D2): watches live production `timeout(..)` calls that wrap a data-carrying send or a non-resumable write; not tripwire precedent.
check-cancel-safety:
    # C7: the gate body lives as a cargo test on the umbrella crate
    # (rust/crates/facade/degenbot/tests/architecture_gates.rs).
    cargo test --locked --manifest-path rust/Cargo.toml -p degenbot --test architecture_gates -- no_timeout_wrapped_value_sends_or_write_all --exact --nocapture

# ========== Stub Generation + Verification (ADR-066) ==========
#
# `just gen-stubs` regenerates the committed `src/degenbot/_ffi/` stub tree
# from the seam's built cdylib (ADR-066 D1/D2): it (1) builds `degenbot_rs`
# with the named `experimental-inspect` feature — a TEMPORARY toggle per
# ADR-066 D1; release wheels never select it, and this build exists solely to
# be introspected — (2) runs the `degenbot-stubgen` generator over that
# cdylib, and (3) replaces the committed stub tree with the output.
#
# Regeneration is deterministic: the same cdylib produces a byte-identical
# tree, so the second of two consecutive runs must be diff-empty (the drift
# gate below asserts this continuously). The introspected build lands in its
# own target dir (`<target_dir>/stubgen-inspect`), so it never churns the
# canonical cache: the installed development extension and `just dev`'s build
# plan are untouched, and no follow-up `just dev` is needed.
#
# `just gen-stubs --check` (used by tests/ffi/test_ffi_stub_drift.py)
# generates into a temp dir and FAILS on any diff against the committed tree
# without writing; `REGEN_STUBS=1` opts the check into writing, mirroring
# `just gen-config-docs` (the REGEN pattern of docs/rust-config-keys.md). No hand edits over generated output, ever:
# generator gaps live only in tests/ffi/stubtest_allowlist.txt (ADR-066 D3).
#
# live-invariant gate (ADR-087 D2): watches the committed `src/degenbot/_ffi/` stub tree against this generator's output; not tripwire precedent.
gen-stubs check="":
    #!/usr/bin/env bash
    set -euo pipefail
    # just does not pass recipe arguments as positional script arguments
    # (recipe argv is forwarded as `"$@"`), but the flag is read from `{{ check }}` so
    # its one-token contract is explicit.
    check=0
    case "{{ check }}" in
        "") ;;
        --check) check=1 ;;
        *) echo "usage: just gen-stubs [--check]" >&2; exit 2 ;;
    esac
    # The generator parses introspection chunks statically (object-file
    # symbols), so the introspected build is never loaded or installed. Build it
    # into its own target dir: `experimental-inspect` is a distinct feature set
    # from `dev-features`, so sharing the canonical dir would churn its
    # fingerprints. The first run pays a from-scratch workspace compile; later
    # runs are incremental.
    inspect_dir="{{ target_dir }}/stubgen-inspect"
    CARGO_TARGET_DIR="$inspect_dir" cargo build --locked --manifest-path rust/Cargo.toml -p degenbot_rs --features experimental-inspect
    CARGO_TARGET_DIR="$inspect_dir" cargo build --locked --manifest-path rust/Cargo.toml -p degenbot-stubgen
    out="$(mktemp -d)"
    trap 'rm -rf "$out"' EXIT
    "$inspect_dir/debug/degenbot-stubgen" \
        "$inspect_dir/debug/libdegenbot_rs.so" _ffi "$out"
    # Pipeline steps: ruff-format then ruff-check-fix the generated tree
    # BEFORE the diff/copy branch. The generator's raw signatures (long
    # single-line defs, `X |None`, unsorted imports) are not format- or
    # lint-clean, and `just fmt-check-python` / `just lint-python-check` fail
    # on them. Because the steps sit above the branch, `gen-stubs --check`
    # also applies them — the drift gate's contract (regeneration reproduces
    # the committed tree byte-for-byte) holds only if the committed tree is
    # pipeline output inclusive of formatting and lint fixing. `--config`
    # pins the repo's pyproject: the temp out dir is outside the repo, so
    # ruff's upward config discovery would otherwise fall back to defaults
    # and the tree would not be reproducible. The generated-stub rules the
    # check pass cannot fix (Rust doc-comment prose) are exempted under the
    # bare `"*.pyi"` per-file-ignores key, which matches the temp dir too.
    {{ py_run }} ruff format --config pyproject.toml "$out"
    {{ py_run }} ruff check --fix --config pyproject.toml "$out"
    if [ "$check" = 1 ] && [ -z "${REGEN_STUBS:-}" ]; then
        if diff -ru src/degenbot/_ffi "$out"; then
            echo "✓ committed stubs match generator output"
        else
            echo "ERROR: src/degenbot/_ffi has drifted from generator output; run \`just gen-stubs\`" >&2
            exit 1
        fi
    else
        rm -rf src/degenbot/_ffi
        cp -R "$out" src/degenbot/_ffi
        echo "✓ committed stubs regenerated (src/degenbot/_ffi)"
    fi

# ========== Stub-to-Runtime Drift Gate (ADR-053 stubs, ADR-066 D3 cutover) ==========
#
# mypy.stubtest is now GENERATOR VERIFICATION (ADR-066 D3): it introspects the
# INSTALLED degenbot._ffi extension and compares it against the GENERATED
# src/degenbot/_ffi/*.pyi stubs in BOTH directions, across every class member,
# with no curated table. Its allowlist (tests/ffi/stubtest_allowlist.txt)
# carries only generator gaps — the enumerated PyO3-introspection limitations,
# never hand-edits over generated output. The regenerate-and-diff gate against
# the generator is tests/ffi/test_ffi_stub_drift.py (via `just gen-stubs
# --check`). What stubtest cannot see (Python-side surface in driver modules)
# stays in tests/ffi/test_ffi_registration_surface.py.
#
# mypy.stubtest replaces the bespoke drift gate's R1/R3/R4 mechanics (and R2,
# verified below): it introspects the INSTALLED degenbot._ffi extension and
# compares it against the generated src/degenbot/_ffi/*.pyi stubs in
# BOTH directions, across every class member, with no curated table. The
# allowlist (tests/ffi/stubtest_allowlist.txt) carries only PyO3-
# introspection noise and stub-only type exemptions, each group annotated with
# the drift rule it serves. What stubtest cannot see (Python-side surface in
# driver modules) stays in tests/ffi/test_ffi_registration_surface.py.
lint-stubtest:
    #!/usr/bin/env bash
    set -euo pipefail
    # --ignore-disjoint-bases: PEP 800 disjoint-base flags on every #[pyclass]
    # are PyO3-synthetic runtime semantics, not stub drift. Staleness of the
    # introspected .so is owned by the build step (the test tracks depend on
    # `dev`) — stubtest simply checks whatever is installed.
    {{ py_run }} stubtest --ignore-disjoint-bases \
        --allowlist tests/ffi/stubtest_allowlist.txt degenbot._ffi

# Dedicated regenerate-and-diff stub gate (ADR-066 D2/D3): the compile-coupled
# face of the stub-drift ratchet. `just gen-stubs --check` cargo-builds
# degenbot_rs with the temporary `experimental-inspect` feature + degenbot-stubgen
# before introspecting the cdylib, so it is NOT in the default pytest selection
# (the `stub_drift` marker excludes it) — it runs once as the CI `stub-drift`
# job, and here for an on-demand local run. Run it with exclusive use of the
# build graph: a concurrent `just dev` / `cargo build` holds the debug lock and
# can relink the introspected `.so`.
lint-stub-drift:
    just gen-stubs --check

# The solve-entry A/B readout (the unification harness): per-path median/p95
# for the all-CL intake vs the direct entry over a capture corpus, parity-gated
# (exits 1 on divergence). DR_AB_ITERS / DR_AB_MEMO shape the run.
entry-ab corpus="heavy_concentrated_liquidity_solve_captures.jsonl":
    cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-solver-lab --features capture-fixtures --bin entry_ab_readout -- rust/crates/foundation/degenbot-pools/tests/fixtures/{{corpus}}
