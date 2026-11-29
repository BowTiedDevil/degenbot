//! Verification-gate negative probes (ADR-068 D4; GLOSSARY "negative probe").
//!
//! The pre-commit on-chain-truth gate (`run_pool_backfill`'s per-chunk
//! gate, which runs on every chunk) is the production coherence mechanism - and
//! each probe here deliberately faults a COMMITTED golden capture IN MEMORY (the
//! committed files stay untouched) and asserts the exact red the gate must
//! produce. A gate whose red path has not been demonstrated is not evidence.
//!
//! - **Probe A (the coherence gate):** mutate ONE recorded verification
//!   answer - a `ticks(int24)` liquidityGross word the gate reads back via
//!   Multicall3/degraded direct calls - in the
//!   `pool_update_chunk_26102622-26102626` cassette. The replayed gated run
//!   MUST fail with `RunError::Verification`, the chunk MUST write no pool
//!   state, the exchange cursor MUST stay `unadvanced`, and the registry mirror
//!   MUST stay where the acquisition found it. A lying chain answer cannot reach
//!   the DB.
//! - **Probe B:** drop one log entry from an in-memory copy of the
//!   `pool_update_chunk_26102622-26102626` cassette - the replayed run's
//!   outcome goes red (0 pools written vs the committed corpus's 1) and the
//!   regenerated DB dump diverges from the committed golden.
//! - **Probe C:** mutate one apply input (the recorded `PoolCreated` log's
//!   `fee` topic word) in memory - the run still commits (the decode maps
//!   the fee verbatim), but the regenerated DB dump goes red against the
//!   committed golden (`fee_token0`/`fee_token1` 3001 vs 3000).
//!
//! Each probe prints its observed red evidence to stderr (captured in the
//! task sign-off).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::panic
)]

mod common;

use common::forward;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{CursorOrigin, Lifecycle, StopReason, TerminalDisposition};
use degenbot_pool_updater::{PoolBackfillError, RunError};
use degenbot_rpc::cassette::CassetteResponse;
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use serde_json::Value;
use tempfile::TempDir;

/// The pool the span's `PoolCreated` event created (the `RunError` names it
/// checksummed - an independent literal from the committed corpus).
const CREATED_POOL_CHECKSUMMED: &str = "0x1cD938dF5700D97B393dd9ad3bd5fF2Dd7fA8E13";

/// The `ticks(int24)` selector - the gate's per-tick read (Multicall3
/// degrades to direct calls against this historical state; the cassette
/// records both).
const TICKS_SELECTOR: &str = "0xf30dba93";

/// Parse a cassette ledger key into `(method, params)`.
fn key_parts(key: &str) -> (String, Value) {
    let parsed: Value = serde_json::from_str(key).expect("a canonical ledger key");
    (
        parsed[0].as_str().expect("method string").to_string(),
        parsed[1].clone(),
    )
}

/// The committed DB-dump golden as `(table -> (columns, rows))`.
fn committed_dump() -> std::collections::BTreeMap<String, (Vec<String>, Vec<Value>)> {
    let raw = forward::committed_dump();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let mut out = std::collections::BTreeMap::new();
    for table in parsed["tables"].as_array().expect("tables array") {
        let name = table["table"].as_str().expect("table name").to_string();
        let columns = table["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().expect("column name").to_string())
            .collect();
        let rows = table["rows"].as_array().expect("rows").clone();
        out.insert(name, (columns, rows));
    }
    out
}

fn table_rows<'a>(
    dump: &'a std::collections::BTreeMap<String, (Vec<String>, Vec<Value>)>,
    table: &str,
) -> &'a Vec<Value> {
    &dump.get(table).expect("table in dump").1
}

/// The exchange's seeded `Forward` claim, the state every negative arm must
/// leave untouched.
fn unconsumed_claim(span_from: u64) -> (Option<i64>, Option<String>) {
    (
        Some(i64::try_from(span_from - 1).unwrap()),
        Some(CursorOrigin::Forward.as_str().to_string()),
    )
}

// ── Probe A: the coherence gate catches a lying chain answer ──────────────

#[test]
fn probe_a_mutated_verification_answer_rolls_the_chunk_back() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;

    // Locate ONE recorded verification answer - the first `ticks(int24)`
    // read (the gate's per-tick gross/net lookup) - and mutate its
    // liquidityGross word (the response's first 32-byte word) in memory.
    let ticks_key = cassette
        .entries
        .keys()
        .find(|key| {
            let (method, params) = key_parts(key);
            method == "eth_call"
                && params[0]["input"]
                    .as_str()
                    .is_some_and(|input| input.starts_with(TICKS_SELECTOR))
        })
        .expect("the cassette records the gate's ticks() reads")
        .clone();

    let mutated = forward::with_entry_response(&cassette, &ticks_key, |response| {
        let CassetteResponse::Success { result } = response else {
            panic!("the ticks() entry replays a success");
        };
        let hex = result.as_str().expect("hex result");
        // gross = the first 32-byte word; flip its low nibble ('f' -> 'e'
        // for the recorded corpus answer 0x...15b143acff395a30a4f - any
        // other recorded value would differ by the same one-ulp shape).
        assert_eq!(&hex[64..66], "4f", "corpus-pinned gross low byte");
        let mutated_hex = format!("{}e{}", &hex[..65], &hex[66..]);
        CassetteResponse::Success {
            result: Value::String(mutated_hex),
        }
    });

    // D5 injection: the mutated cassette answers the gated run.
    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "probe-a.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    let err = forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
        .run_on_fixture(&db, provider.provider_arc())
        .expect_err("a lying chain answer MUST fail the gated run");

    // (1) The exact red: RunError::Verification carrying the diverging pool,
    //     the verify-at block, and the named divergence.
    let PoolBackfillError::Run(RunError::Verification {
        pool,
        block_number,
        divergences,
    }) = &err
    else {
        panic!("expected RunError::Verification, got {err:?}");
    };
    assert_eq!(pool, CREATED_POOL_CHECKSUMMED);
    assert_eq!(
        *block_number, span.to_block,
        "the gate reads at the chunk end"
    );
    assert!(!divergences.is_empty(), "the divergence list names the lie");
    eprintln!("PROBE A red transcript: {err}");
    eprintln!("PROBE A divergences: {divergences:#?}");

    // (2) The chunk never reached the DB: the verify RPC runs pre-transaction,
    //     so a RED never OPENS the chunk transaction (the observable contract is
    //     the same triple: error raised, zero rows, cursor unadvanced).
    assert_eq!(
        forward::scalar(
            &path,
            "SELECT COUNT(*) FROM pools WHERE chain = ?1",
            [chain_id]
        ),
        0,
        "the diverged chunk's writes must not be durable"
    );
    assert_eq!(
        forward::scalar(
            &path,
            "SELECT COUNT(*) FROM liquidity_positions WHERE pool_id IN \
             (SELECT id FROM pools WHERE chain = ?1)",
            [chain_id]
        ),
        0,
        "the diverged chunk writes no liquidity state either"
    );

    // (3) Neither cursor moved: the exchange row still states the seeded claim,
    //     and the registry mirror still states the acquisition's reading of it.
    assert_eq!(
        forward::cursor_row(&path, exchange_id),
        unconsumed_claim(span.from_block),
        "the exchange cursor must NOT advance through a verification rollback"
    );
    let record = forward::run_record(&path, chain_id, exchange_id)
        .expect("the refused run records its terminal outcome");
    assert_eq!(record.stop_reason, Some(StopReason::InternalFailure));
    assert_eq!(record.lifecycle, Lifecycle::Failed);
    assert_eq!(
        record.disposition,
        TerminalDisposition::InterventionRequired
    );
    assert_eq!(
        record.cursor,
        Some(i64::try_from(span.from_block - 1).unwrap()),
        "the registry mirror never advanced either"
    );
    assert_eq!(record.cursor_origin, Some(CursorOrigin::Forward));
    assert!(record.last_error.is_some(), "the divergence is recorded");
}

// ── Probe B: a dropped log is a loud red in the run outcome + the dump ────

#[test]
fn probe_b_dropped_log_turns_the_run_outcome_and_dump_red() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;

    // The PoolCreated fetch entry (the getLogs keyed by the factory address).
    let created_key = cassette
        .entries
        .keys()
        .find(|key| {
            let (method, params) = key_parts(key);
            method == "eth_getLogs" && !params[0]["address"].is_null()
        })
        .expect("the cassette records the PoolCreated fetch")
        .clone();

    // Drop the span's single recorded log from the answer.
    let mutated = forward::with_entry_response(&cassette, &created_key, |response| {
        let CassetteResponse::Success { result } = response else {
            panic!("the getLogs entry replays a success");
        };
        let logs = result.as_array().expect("log array");
        assert_eq!(logs.len(), 1, "the committed corpus carries one log");
        CassetteResponse::Success {
            result: Value::Array(Vec::new()),
        }
    });

    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();
    let dir = TempDir::new().unwrap();
    let (path, exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "probe-b.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    // Run outcome red: nothing decodes/applies, 0 pools written (vs the
    // committed corpus's 1 - an independent literal).
    let report =
        forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect("the run itself completes - the OUTCOME is the red");
    let committed_pools = capture
        .pool_applied()
        .expect("the authority states the pool capture's applied counts")
        .pools_written;
    assert_eq!(
        report.total_pools_written, 0,
        "RED: the dropped log means the span's PoolCreated decode/apply \
         never runs (the committed corpus writes {committed_pools})"
    );
    eprintln!(
        "PROBE B red transcript: run over the log-dropped cassette wrote {} pools \
         (the committed golden corpus writes {committed_pools})",
        report.total_pools_written
    );
    assert_eq!(
        forward::cursor_row(&path, exchange_id).0,
        Some(i64::try_from(span.to_block).unwrap()),
        "the committed chunk still advanced the cursor: the red is the outcome and the dump, \
         not a rollback"
    );

    // The regenerated dump diverges from the committed golden: the pool row
    // (+ its token rows) is missing entirely.
    let golden = committed_dump();
    let produced_raw = forward::dump_tables(&path);
    let produced: Value = serde_json::from_str(&produced_raw).unwrap();
    let produced_pools = produced["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "pools")
        .map(|t| t["rows"].as_array().unwrap().len())
        .unwrap();
    let golden_pools = table_rows(&golden, "pools").len();
    assert_ne!(
        produced_raw,
        forward::committed_dump(),
        "RED: the regenerated dump must diverge from the committed golden"
    );
    assert_eq!(produced_pools, 0, "the produced dump carries no pool row");
    assert_eq!(golden_pools, 1, "the committed dump golden carries one");
    eprintln!(
        "PROBE B dump diff: produced pools table has {produced_pools} rows, \
         the committed golden has {golden_pools}"
    );
}

// ── Probe C: a mutated apply input lands in the dump golden ───────────────

#[test]
fn probe_c_mutated_apply_input_turns_the_dump_golden_red() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;

    let created_key = cassette
        .entries
        .keys()
        .find(|key| {
            let (method, params) = key_parts(key);
            method == "eth_getLogs" && !params[0]["address"].is_null()
        })
        .expect("the cassette records the PoolCreated fetch")
        .clone();

    // Mutate ONE apply input: the PoolCreated log's `fee` topic word
    // (3000 = 0xbb8 -> 3001 = 0xbb9). The decode consumes it verbatim, so
    // the apply writes a DIFFERENT pool row. (The tickSpacing word is NOT
    // a legal mutation: the span's minted ticks are multiples of 60, and
    // flip_tick's documented Python-parity assert rejects the mismatch -
    // the fee is the clean apply-input knob.)
    let mutated = forward::with_entry_response(&cassette, &created_key, |response| {
        let CassetteResponse::Success { result } = response else {
            panic!("the getLogs entry replays a success");
        };
        let mut log = result[0].clone();
        let fee_topic = log["topics"][3].as_str().expect("fee topic").to_string();
        assert_eq!(&fee_topic[64..], "b8", "corpus-pinned fee word");
        let mutated_topic = format!("{}9", &fee_topic[..65]);
        log["topics"][3] = Value::String(mutated_topic);
        CassetteResponse::Success {
            result: Value::Array(vec![log]),
        }
    });

    let transport = CassetteReplayTransport::new(mutated);
    let provider = transport.as_alloy_provider();
    let dir = TempDir::new().unwrap();
    let (path, _exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "probe-c.db");
    let (db, _state) = FixtureDb::open_for_writes(&path).unwrap();

    // The run COMMITS (61 is a valid tick spacing) - the red is the dump.
    let report =
        forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
            .run_on_fixture(&db, provider.provider_arc())
            .expect("the mutated input still decodes to a valid pool");
    assert_eq!(
        report.total_pools_written,
        capture
            .pool_applied()
            .expect("the authority states the pool capture's applied counts")
            .pools_written
    );

    let produced_raw = forward::dump_tables(&path);
    assert_ne!(
        produced_raw,
        forward::committed_dump(),
        "RED: the mutated apply input must diverge the regenerated dump"
    );

    // Name the exact drift: the pool row's fee columns differ from the
    // committed golden.
    let golden = committed_dump();
    let find_field = |raw: &str, table: &str, column: &str| -> Value {
        let parsed: Value = serde_json::from_str(raw).unwrap();
        for t in parsed["tables"].as_array().unwrap() {
            if t["table"] == table {
                let columns: Vec<String> = t["columns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c.as_str().unwrap().to_string())
                    .collect();
                let idx = columns.iter().position(|c| c == column).unwrap();
                return t["rows"][0][idx].clone();
            }
        }
        panic!("table {table} missing");
    };
    let produced_fee = find_field(&produced_raw, "uniswap_v3_pools", "fee_token0");
    let golden_fee = {
        let (columns, rows) = golden.get("uniswap_v3_pools").expect("v3 table");
        let idx = columns.iter().position(|c| c == "fee_token0").unwrap();
        rows[0][idx].clone()
    };
    assert_ne!(
        produced_fee, golden_fee,
        "RED: the mutated fee changed the applied pool row"
    );
    eprintln!(
        "PROBE C dump diff: uniswap_v3_pools.fee_token0 produced {produced_fee}, \
         committed golden {golden_fee}"
    );
    let _ = table_rows(&golden, "pools").len();
}
