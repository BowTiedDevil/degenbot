//! The loader's schema covers the FULL `DEGENBOT_*` key inventory: the
//! `DEGENBOT_[A-Z_]*` names swept from the Rust tree are diffed against the
//! schema's env names, with the documented artifact/expansion set below.
//!
//! The sweep is the shared implementation in `scripts/env_surface.py`
//! (`inventory`), the module the companion's env-read gate also scans with,
//! invoked here so `rust-test-affected` keeps running it. `python3` is a
//! declared test-tool dependency, so its absence is a named refusal — never a
//! skip, and never a committed snapshot standing in for the tree.

use std::collections::BTreeSet;
use std::path::Path;

use degenbot_config::{SCHEMA, UNPREFIXED_ENV_NAMES};

mod support;

/// Raw regex matches that are NOT real static keys:
/// - `DEGENBOT_JAEGER_E` — the sweep regex stops at the digit of `DEGENBOT_JAEGER_E2E`.
/// - `DEGENBOT_V` — the regex stops at the `3` of `DEGENBOT_V3_FIXTURE_*`.
/// - `DEGENBOT_RPC_CHAINID_` — trailing `_` of the DYNAMIC per-chain var
///   `DEGENBOT_RPC_CHAINID_<chain_id>` (documented next to `SCHEMA`).
const SWEEP_ARTIFACTS: &[&str] = &[
    "DEGENBOT_JAEGER_E",
    // the sweep regex stops at the `2` of `DEGENBOT_EVM2_OPT_LEVEL`
    // (see SWEEP_EXPANSIONS).
    "DEGENBOT_EVM",
    // the sweep regex stops at the digit of the retired dispatch
    // profit-capture env name (RETIRED_ENV_NAMES in `loader.rs`).
    "DEGENBOT_ERC",
    // the family wildcard in the allocator doc comment (the loader
    // owns the four concrete DEGENBOT_MIMALLOC_* keys).
    "DEGENBOT_MIMALLOC_",
    "DEGENBOT_V",
    // the family wildcards in the facet-invariant tests' prefix assertions
    // (the schema owns the concrete per-ecosystem backrun keys).
    "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_",
    "DEGENBOT_STRATEGY_TXPOOL_BACKRUN_",
    // ADR-051 D8: the family wildcard in the cli-core operator doc comment
    // (the loader owns the four concrete DEGENBOT_FLEET_CORDON_* keys).
    "DEGENBOT_FLEET_CORDON_",
    // ADR-062: the family wildcard in the capture-recapture example's doc
    // comment (the schema owns the concrete DEGENBOT_RPC_*_CHAINID_<id>
    // keys and the loader owns their per-chain expansion).
    "DEGENBOT_RPC_",
    // The retired click per-flag envvar fallback named in the argv doc
    // comment; the console models these inputs as argv only.
    "DEGENBOT_CHUNK_SIZE",
    // The family wildcard in the crawl admission replay's module doc comment
    // (the TEST_HARNESS_KEYS set owns the concrete DEGENBOT_CRAWL_EXPECT_*
    // expectation keys).
    "DEGENBOT_CRAWL_EXPECT_",
];

/// Real static env keys the config crate reads BEFORE/OUTSIDE the schema:
/// `DEGENBOT_CONFIG` selects the config FILE layer (see
/// `with_standard_file_paths` in `loader.rs`) — chicken-and-egg, it cannot
/// be an option inside the file it locates, so it is deliberately NOT a
/// schema key.
const BOOTSTRAP_KEYS: &[&str] = &["DEGENBOT_CONFIG"];

/// Shell-environment inputs resolved outside the typed schema: the
/// operator-socket override, a console input resolved by cli-core's
/// `resolve_socket` cascade (ADR-051 D8). The per-chain RPC families, the
/// session chain id, and the database path are NOT here: ADR-062 D1/D2/D4
/// declared them, so the file layer and these env names are one cascade.
const DRIVER_DOMAIN_KEYS: &[&str] = &["DEGENBOT_OPERATOR_SOCKET"];

/// Test-harness knobs (live fixtures + guards): these steer the replay
/// test tiers (fixture block pins, scan windows, trace toggles) and the
/// classifier panic-guard — they change which STATIC inputs a test sees,
/// never runtime configuration, so they are deliberately NOT schema keys.
const TEST_HARNESS_KEYS: &[&str] = &[
    // The exit-chain child harness selector: the parent sets this to pick one
    // scenario in the ignored child dispatcher; never configures production
    // boot.
    "DEGENBOT_TEST_CHILD_SCENARIO",
    // The pathfinding snapshot bench's fixture-path override
    // (`degenbot-db/benches/sweep_snapshot.rs`): selects which static DB the
    // bench opens, the same class as the offline parity-fixture dirs.
    "DEGENBOT_SNAPSHOT_DB",
    // Restore drill fault-injection hook: parent tests set this for deliberate
    // fault/crash points; it never configures a production boot.
    "DEGENBOT_RESTORE_FAULT",
    "DEGENBOT_CLASSIFIER_GUARD",
    "DEGENBOT_FRAME_ORACLE_CAPTURE",
    "DEGENBOT_ORACLE_",
    "DEGENBOT_ORACLE_SCAN_BLOCKS",
    "DEGENBOT_ORACLE_TRACE",
    "DEGENBOT_PARITY_BLOCK",
    // The ADR-090 hooked re-quote latency bench's burst length
    // (`degenbot-simulation/tests/evm2_v4_hook_requote_bench.rs`): narrows the
    // 1,000-quote burst for a smoke run, never read by the engine.
    "DEGENBOT_REQUOTE_BENCH_BURST",
    // The phantom-parity rig's corpus filter
    // (`degenbot-simulation/tests/evm2_phantom_parity.rs`): narrows the
    // corpus to matching path ids, never read by the engine.
    "DEGENBOT_PHANTOM_PATH",
    // The ADR-107 D10 cutover certification replays
    // (`degenbot-bot/src/arb_engine/tests/path_admission_replay.rs`,
    // `degenbot-bot/src/arb_engine/crawl/unit/tests/path_admission_replay.rs`,
    // `degenbot-arbitrage/tests/release_binding/admission_replay.rs`): the
    // expected old/new values and report paths each leg asserts against, plus
    // the replay's process-role selector (isolated child vs harness). They
    // steer a measurement, never the bot.
    "DEGENBOT_ADMISSION_REPLAY_MODE",
    "DEGENBOT_ADMISSION_REPLAY_OUT",
    "DEGENBOT_ALL_TARGETS_EXPECT_SERIES_LINES",
    "DEGENBOT_ALL_TARGETS_REPLAY_OUT",
    "DEGENBOT_CRAWL_EXPECT_BUILD_ENTRIES",
    "DEGENBOT_CRAWL_EXPECT_CONTROL_REGISTERED",
    "DEGENBOT_CRAWL_EXPECT_CONTROL_STAGES",
    "DEGENBOT_CRAWL_EXPECT_CONTROL_VERIFY",
    "DEGENBOT_CRAWL_EXPECT_FIRST_REGISTERED",
    "DEGENBOT_CRAWL_EXPECT_FIRST_STAGES",
    "DEGENBOT_CRAWL_EXPECT_FIRST_VERIFY",
    "DEGENBOT_CRAWL_EXPECT_RESIGHT_REGISTERED",
    "DEGENBOT_CRAWL_EXPECT_RESIGHT_REGISTERED_ANY",
    "DEGENBOT_CRAWL_EXPECT_RESIGHT_STAGES",
    "DEGENBOT_CRAWL_EXPECT_RESIGHT_VERIFY",
    "DEGENBOT_REPLAY_EXPECT_HOOK_REFUSED",
    "DEGENBOT_REPLAY_EXPECT_INLINE_CANDIDATES",
    "DEGENBOT_REPLAY_EXPECT_NO_ENCODER_ARM",
    "DEGENBOT_REPLAY_EXPECT_REGISTERED_PATHS",
    "DEGENBOT_REPLAY_EXPECT_SOLVE_EVALUATIONS",
    "DEGENBOT_REPLAY_EXPECT_UNSUPPORTED_ADMISSIONS",
    // The concurrent acceptance soak's capture override
    // (`scripts/concurrent-soak.sh`, M2.6c / ADR-051 D11): the script resolves
    // the recipe's capture and the operator's override, then states it as
    // `--database`. The soak binary reads no environment, so this names a
    // harness input, never runtime configuration.
    "DEGENBOT_SOAK_DATABASE",
];

/// Retired env names: the env layer refuses each of them at the config boundary
/// (`RETIRED_ENV_NAMES` in `loader.rs`), naming its replacement and the
/// migration doc, so none of them is a schema key and the parity sweep must not
/// expect one.
const RETIRED_KEYS: &[&str] = &[
    // The transport-split endpoint families: one ordered list per chain
    // replaced them, and the loader refuses any name under these prefixes
    // (RETIRED_ENV_FAMILIES), so no schema key can exist for one.
    "DEGENBOT_RPC_HTTP_CHAINID_",
    "DEGENBOT_RPC_WS_CHAINID_",
    "DEGENBOT_RPC_IPC_CHAINID_",
    "DEGENBOT_LPT_PARTITION",
    "DEGENBOT_SOLVE_EXECUTOR",
    "DEGENBOT_FLEET",
    "DEGENBOT_SOLVE_SIM_INFLIGHT",
    "DEGENBOT_DETACHED_SOLVES",
    "DEGENBOT_STRATEGY_NAME",
    "DEGENBOT_STRATEGY_SETTLEMENT_DEFAULT_ENDPOINTS",
    // ADR-043 §5 retired verbosity flags. These literals live in
    // `degenbot_core::telemetry::RETIRED_ENV_NAMES` (the boot-time detection
    // list) because the scanner sweeps the crates; the names are detected and
    // warned about, never honored.
    "DEGENBOT_VERIFY_DBG",
    "DEGENBOT_V2_CALC_TRACE",
    "DEGENBOT_SIM_LOG_REVERTED_SWAPS",
    "DEGENBOT_SIM_DIVERGENCE_LOG",
    "DEGENBOT_DUMP_CALL_TRACE",
    "DEGENBOT_DUMP_TICK_MAPS",
    "DEGENBOT_WS_TRACE",
    "DEGENBOT_DRAIN_DBG",
    "DEGENBOT_TRACE_DISPATCH",
    "DEGENBOT_TRACE_REGISTER_SEED",
    "DEGENBOT_TRACE_LIQUIDITY",
    "DEGENBOT_TRACE_TICK",
    "DEGENBOT_GATE_TRACE",
    "DEGENBOT_AAVE_EVTRACE",
    "DEGENBOT_AAVE_TX_TRACE",
    // ADR-043 §6: the retired stderr-fmt two-tunnel switch.
    "DEGENBOT_LOG_FMT",
];

/// Real static keys the artifact regex cannot capture (digit-terminated
/// matches expand to these full names).
const SWEEP_EXPANSIONS: &[&str] = &[
    "DEGENBOT_JAEGER_E2E",
    "DEGENBOT_V3_FIXTURE_RPC",
    "DEGENBOT_V3_FIXTURE_BLOCK",
    "DEGENBOT_EVM2_OPT_LEVEL",
];

fn repo_root() -> &'static Path {
    let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4) else {
        unreachable!("repo root is four levels above the role-grouped crate manifest dir");
    };
    root
}

/// The live sweep: every `DEGENBOT_*` name in the Rust tree, from the shared
/// scanner. A refusal — an unreadable tree, an empty sweep, a missing
/// interpreter — is a panic carrying the scanner's own reason, because this
/// gate's population cannot be replaced by a remembered one.
fn inventory() -> Vec<String> {
    let output = support::run("python3", repo_root(), &["inventory"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the shared env-surface inventory refused, so this gate cannot judge the \
         schema:\n{stdout}{stderr}"
    );
    stdout.lines().map(str::to_string).collect()
}

/// Every `DEGENBOT_*` name the schema declares: the one set an inventory
/// sweep can produce. A declared name that predates the prefix is filtered by
/// the schema's own named exception list rather than by a second copy of it
/// here, so a key added to that list cannot pass this gate by being forgotten
/// in two places.
fn declared_prefixed_names() -> BTreeSet<String> {
    SCHEMA
        .iter()
        .map(|k| k.env.to_string())
        .filter(|env| !UNPREFIXED_ENV_NAMES.contains(&env.as_str()))
        .collect()
}

/// The schema inventory a sweep implies: every swept name minus the documented
/// artifact, bootstrap, driver-domain, harness, and retired sets, plus the
/// digit-truncated expansions the artifact regex could not reach.
fn expected_schema_inventory(sweep: &BTreeSet<String>) -> BTreeSet<String> {
    let mut expected: BTreeSet<String> = sweep
        .iter()
        .filter(|k| {
            !SWEEP_ARTIFACTS.contains(&k.as_str())
                && !BOOTSTRAP_KEYS.contains(&k.as_str())
                && !DRIVER_DOMAIN_KEYS.contains(&k.as_str())
                && !TEST_HARNESS_KEYS.contains(&k.as_str())
                && !RETIRED_KEYS.contains(&k.as_str())
        })
        .cloned()
        .collect();
    for expansion in SWEEP_EXPANSIONS {
        // Only expand when the artifact that produced it was actually observed,
        // so an expansion names a key the sweep implies rather than one no
        // source mentions.
        if SWEEP_ARTIFACTS.iter().any(|a| sweep.contains(*a)) || sweep.contains(*expansion) {
            let _ = expected.insert((*expansion).to_string());
        }
    }
    expected
}

#[test]
fn schema_covers_the_full_key_inventory() {
    let sweep: BTreeSet<String> = inventory().into_iter().collect();
    assert!(!sweep.is_empty(), "inventory sweep produced no keys");

    let expected = expected_schema_inventory(&sweep);
    let actual = declared_prefixed_names();

    let unknown: Vec<_> = actual.difference(&expected).collect();
    let uncovered: Vec<_> = expected.difference(&actual).collect();
    assert!(
        unknown.is_empty() && uncovered.is_empty(),
        "schema/inventory mismatch\n  schema keys not in inventory: {unknown:?}\n  inventory keys not in schema: {uncovered:?}"
    );
}
