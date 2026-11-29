//! Statement-ledger + canonical DB-dump goldens for the replayed pool chunk
//! (ADR-068 D3/D4; GLOSSARY "statement ledger").
//!
//! The workload is the SAME forward-backfilled run as `cassette_replay_run.rs`:
//! the supported entry point (`run_pool_backfill`) over the committed
//! cassette through the cassette replay provider — zero network. Here the run's
//! DB handle is the statement-ledger wrapper (`LedgerDb`), so the goldens are
//! its SQL trace and post-run DB state:
//!
//! - **Ledger golden** — every statement one chunk apply runs, in order,
//!   normalized (whitespace collapsed, literals → `?`), with arg count and
//!   rows changed. The forward chunk commits through
//!   `degenbot_db::sync::PoolBackfillChunkTx`, so the trace carries the typed
//!   capability's exchange cursor compare-and-swap and registry mirror writes
//!   inside ONE transaction — the SQL face of the atomic commit.
//! - **DB-dump golden** — the touched tables (pools + the v2/v3/v4 subclass
//!   tables + liquidity positions + the token rows the pool apply creates +
//!   the exchange rows carrying the chunk stamp and `forward` cursor origin),
//!   rows sorted, hex identifiers lowercased.
//!
//! **Drift gate (machine-emitted discipline, GLOSSARY "Verification idioms"):**
//! regenerate BOTH artifacts through the same wrapper/writer pipeline and
//! diff byte-identical against the committed files. The artifact home is the
//! repo-root corpus home's sibling directory `tests/fixtures/sql_goldens/` —
//! one home per artifact kind: `tests/fixtures/cassettes/` holds RPC
//! recordings; SQL/DB goldens are a distinct artifact kind with its own home.
//!
//! **Statement-count assertion:** the expected count is the committed
//! replay-surface authority's entry for this capture
//! (`tests/fixtures/replay_surfaces/manifest.json`, shared with
//! `updater_replay_bench`), so an N+1 regression (any added statement per
//! chunk) fails this plain `cargo test` run even before the byte-diff.
//!
//! **Negative probes (demonstrated, per artifact type):** mutate one committed
//! golden (drop a statement entry / flip one dump row) → this gate goes red;
//! see the task sign-off for the captured red output.
//!
//! **Regeneration:** `REGENERATE_SQL_GOLDENS=1 cargo test -p
//! degenbot-pool-updater --test sql_golden_replay` rewrites the committed
//! files through the same writer the gate compares with. Only run it when the
//! chunk commit's SQL surface legitimately changed.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    clippy::panic
)]

mod common;

use common::forward;
use degenbot_db::sql_ledger::{dump_tables_golden_json, ledger_golden_json, LedgerDb};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use tempfile::TempDir;

fn regen_requested() -> bool {
    std::env::var("REGENERATE_SQL_GOLDENS").is_ok_and(|v| v != "0")
}

fn check_or_regen(name: &str, produced: &str, golden_path: &str) {
    if regen_requested() {
        std::fs::write(golden_path, produced).expect("write the regenerated golden");
        eprintln!("regenerated {name} at {golden_path}");
    } else {
        let committed = std::fs::read_to_string(golden_path)
            .unwrap_or_else(|e| panic!("the committed {name} golden must exist: {e}"));
        assert_eq!(
            produced, committed,
            "{name} drift: regenerate-and-diff must be byte-identical \
             (ADR-068 D4); if the chunk commit's SQL surface legitimately \
             changed, re-run with REGENERATE_SQL_GOLDENS=1"
        );
    }
}

/// live-invariant gate (ADR-087 D2): watches the forward chunk commit's statement ledger and DB dump against the committed goldens; not tripwire precedent.
#[test]
fn pool_chunk_ledger_and_db_dump_match_the_committed_goldens() {
    let capture = forward::surface_capture();
    let cassette = forward::committed_cassette();
    let chain_id = i64::try_from(cassette.chain_id).unwrap();
    let span = capture.span;

    // D5 injection: the replay transport presents as a live AlloyProvider.
    let provider = CassetteReplayTransport::new(cassette).as_alloy_provider();

    let dir = TempDir::new().unwrap();
    let (path, _exchange_id) =
        forward::seeded_db(dir.path(), chain_id, span.from_block, "golden.db");

    // The ledger wrapper IS the run's DB handle — the trace hooks ride the
    // connection the chunk commit actually uses (ADR-068 D3: the ledger is the
    // chunk apply's SQL trace, not a side-channel).
    let (ledger, _state) = LedgerDb::open_for_writes(&path).unwrap();
    let report =
        forward::ForwardRun::to(chain_id, span.to_block, span.to_block - span.from_block + 1)
            .run_on_fixture(ledger.db(), provider.provider_arc())
            .expect("the replayed run must commit cleanly");
    assert_eq!(report.chunks_committed, 1, "one chunk apply");
    let applied = capture
        .pool_applied()
        .expect("the authority states the pool capture's applied counts");
    assert_eq!(
        report.total_pools_written, applied.pools_written,
        "the applied pool count drifted — the corpus outcome is not the reviewed expectation"
    );
    assert_eq!(
        report.total_liquidity_applies, applied.liquidity_applies,
        "the applied liquidity count drifted — the corpus outcome is not the reviewed expectation"
    );

    // Gate 1: the statement-count assertion (the authority's reviewed
    // literal — the plain N+1 tripwire).
    let records = ledger.records().expect("the capture session is armed");
    assert_eq!(
        records.len(),
        capture.sql.statements,
        "statement count drifted — an N+1 regression added or removed a \
         statement per chunk commit"
    );

    // Gate 2: the ledger golden (byte-identical regen-and-diff).
    let ledger_json = ledger_golden_json(&records);
    check_or_regen(
        "statement ledger",
        &ledger_json,
        forward::LEDGER_GOLDEN_PATH,
    );

    // Gate 3: the canonical DB-dump golden (byte-identical regen-and-diff)
    // over the SAME connection the run wrote through.
    let conn = ledger.db().lock();
    let dump_json =
        dump_tables_golden_json(&conn, forward::DUMP_TABLES).expect("dump the touched tables");
    drop(conn);
    check_or_regen("db dump", &dump_json, forward::DUMP_GOLDEN_PATH);
}
