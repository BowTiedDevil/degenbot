//! The forward backfill seam every converted pool replay suite drives
//! (ADR-111 D1-D4): one `PoolSyncSpec` per run, the committed cassette's OWN
//! recorded target evidence, and the in-memory mutations each negative arm
//! states.
//!
//! Nothing here is a harness hook: every helper states a fact the SUPPORTED entry
//! point (`run_pool_sync`) reads. A pool cursor is origin-first and
//! hash-free, so a seed states only the numeric marker and the `Forward` origin
//! it resumes from, and the target evidence a numeric run is judged against is
//! the committed capture's own recorded `latest`/`finalized` pair.

#![expect(clippy::expect_used, clippy::panic)]
#![expect(
    dead_code,
    reason = "one shared seam, and each integration binary compiles only the subset of it that \
              binary drives"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{keccak256, Address};
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sync::{ProjectionId, RunRecord, RunRegistry, StoppingPolicy};
use degenbot_db::PoolUpdaterDb;
use degenbot_pool_updater::{
    run_pool_sync, NoProgress, PoolSyncError, PoolSyncReport, PoolSyncSpec, ProgressSink,
};
use degenbot_rpc::block_target::TargetObservations;
use degenbot_rpc::cassette::{
    entry_digest, entry_key, read_artifact, verify_cassette_bytes, Cassette, CassetteEntry,
    CassetteResponse,
};
use degenbot_rpc::provider::AlloyProvider;
use degenbot_rpc::replay_surface::{ReplayCapture, ReplaySurface, POOL_UPDATE_CAPTURE};
use serde_json::{json, Value};

/// The clock every forward run states its registry writes against: a run's own
/// elapsed time advances from here, so a suite's registry rows stay readable
/// under the test clock.
pub const RUN_NOW_MS: i64 = 1_000;

/// The Uniswap V3 factory the capture was recorded against (the recorder's
/// documented `--factory` for this corpus file).
pub const V3_FACTORY: &str = "0x1F98431c8aD98523631AE4a59f267346ea31F984";

/// The tables one pool-chunk apply touches, in the dump's fixed (alphabetical)
/// order. `exchanges` is the chunk's commit stamp and cursor origin;
/// `erc20_tokens` the token rows the pool upsert creates; the v4/managed tables
/// stay in the list (empty for this corpus) so a pool family accidentally
/// writing them cannot drift silently.
pub const DUMP_TABLES: &[&str] = &[
    "erc20_tokens",
    "exchanges",
    "liquidity_positions",
    "managed_pool_liquidity_positions",
    "managed_pools",
    "pools",
    "uniswap_v2_pools",
    "uniswap_v3_pools",
    "uniswap_v4_pools",
];

/// The committed statement-ledger golden (SQL half of the golden capture).
pub const LEDGER_GOLDEN_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../../tests/fixtures/sql_goldens/pool_update_chunk_26102622-26102626.statement-ledger.json"
);

/// The committed canonical DB-dump golden (post-run DB state).
pub const DUMP_GOLDEN_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../../tests/fixtures/sql_goldens/pool_update_chunk_26102622-26102626.db-dump.json"
);

/// The workspace nests every crate manifest four levels under the repository
/// root.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..")
}

/// The capture's entry in the committed replay-surface authority
/// (`tests/fixtures/replay_surfaces/manifest.json`): the one reviewed home of
/// the RPC counters, the SQL statement count, and the applied deltas — shared
/// with the other replay suites and `updater_replay_bench`.
pub fn surface_capture() -> ReplayCapture {
    let surface = ReplaySurface::load_committed(&repo_root())
        .expect("the committed replay-surface authority must load");
    surface
        .capture(POOL_UPDATE_CAPTURE)
        .expect("the authority governs the pool capture")
        .clone()
}

/// The committed golden capture's logical path.
pub fn cassette_path() -> PathBuf {
    repo_root().join(surface_capture().cassette)
}

/// The committed golden capture: the Uniswap V3 factory's `PoolCreated` logs,
/// the whole-chain V3 Mint/Burn scan, the pre-commit gate's tick/bitmap reads,
/// and the forward run's own chain binding plus latest/finalized pair, all
/// recorded against the live node by `record_updater_cassette --kind pool`.
pub fn committed_cassette() -> Cassette {
    let path = cassette_path();
    let bytes = read_artifact(&path).unwrap_or_else(|e| panic!("cassette {}: {e}", path.display()));
    verify_cassette_bytes(&bytes).expect("the committed cassette must pass the drift gate");
    Cassette::from_json_bytes(&bytes).expect("a valid v1 cassette")
}

/// The authoritative latest/finalized pair the capture records: the window's own
/// end is finalized, and the tip sits one reorg horizon above it, so the ceiling
/// `min(finalized, latest - horizon)` IS the window end.
pub fn recorded_ceiling(cassette: &Cassette) -> TargetObservations {
    cassette
        .recorded_ceiling()
        .expect("the capture's recorded pair states one ceiling")
        .expect("the capture records both latest and finalized")
}

/// One forward run's knobs, with the replay suites' defaults stated once.
pub struct ForwardRun {
    chain_id: i64,
    /// The numeric target, or `None` for a request that states no `--to-block`
    /// and therefore resolves the finalized-bounded ceiling itself.
    target: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    max_chunks: Option<usize>,
    progress: Arc<dyn ProgressSink>,
}

impl ForwardRun {
    /// A run to one numeric target, in chunks of `chunk_size` blocks.
    #[must_use]
    pub fn to(chain_id: i64, target: u64, chunk_size: u64) -> Self {
        Self::new(chain_id, Some(target), chunk_size)
    }

    /// A run that reads NO `--to-block`: the driver resolves the ceiling from
    /// the `latest`/`finalized` pair it reads itself (ADR-111 D2).
    #[must_use]
    pub fn to_the_default_target(chain_id: i64, chunk_size: u64) -> Self {
        Self::new(chain_id, None, chunk_size)
    }

    fn new(chain_id: i64, target: Option<u64>, chunk_size: u64) -> Self {
        Self {
            chain_id,
            target,
            chunk_size,
            max_block_range: 10_000,
            max_chunks: None,
            progress: Arc::new(NoProgress),
        }
    }

    /// The per-chunk progress sink a converted arm observes the run through.
    #[must_use]
    pub fn with_progress(mut self, progress: Arc<dyn ProgressSink>) -> Self {
        self.progress = progress;
        self
    }

    /// Stop after committing `max_chunks` chunks.
    #[must_use]
    pub const fn with_max_chunks(mut self, max_chunks: usize) -> Self {
        self.max_chunks = Some(max_chunks);
        self
    }

    /// The spec this run drives: the RAW NUMERIC target (exact, so the advisory
    /// preview reads no tag) with its own text, the injected ERASED provider, and
    /// the suites' fixed clock.
    #[must_use]
    pub fn spec(&self, provider: AlloyProvider) -> PoolSyncSpec {
        PoolSyncSpec {
            chain_id: self.chain_id,
            stopping: self
                .target
                .map_or_else(StoppingPolicy::update_now, StoppingPolicy::update_at),
            chunk_size: self.chunk_size,
            max_block_range: self.max_block_range,
            max_chunks: self.max_chunks,
            verify_all_interval: None,
            verify_all_at_completion: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::clone(&self.progress),
            provider,
            now_ms: RUN_NOW_MS,
            poll_ms: 0,
            checkpoint_cadence: 0,
        }
    }

    /// Drive the run over an already-open write handle — the caller's own, so a
    /// suite that armed the statement ledger runs against that connection.
    ///
    /// # Errors
    ///
    /// Every refusal the driver's epilogue reports: the typed target refusals,
    /// the stored-state refusals, the coordination refusals, and the stage
    /// refusals.
    pub fn run(
        &self,
        db: &PoolUpdaterDb<'_>,
        provider: AlloyProvider,
    ) -> Result<PoolSyncReport, PoolSyncError> {
        run_pool_sync(db, self.spec(provider))
    }

    /// Drive the run over a seeded write-capable handle: the fixture lane's own
    /// construction, which borrows that handle rather than opening a second one.
    ///
    /// # Errors
    ///
    /// See [`Self::run`].
    pub fn run_on_fixture(
        &self,
        db: &FixtureDb,
        provider: AlloyProvider,
    ) -> Result<PoolSyncReport, PoolSyncError> {
        run_pool_sync(&PoolUpdaterDb::borrow_fixture(db), self.spec(provider))
    }
}

/// A temp DB with one ACTIVE `uniswap_v3` exchange stating a `Forward` cursor at
/// `from - 1`, so the run's fetch window is exactly the cassette's recorded span.
pub fn seeded_db(dir: &Path, chain_id: i64, from: u64, file_name: &str) -> (PathBuf, i64) {
    let path = dir.join(file_name);
    let (db, _state) = FixtureDb::open_for_writes(&path).expect("the harness DB opens");
    let factory: Address = V3_FACTORY.parse().expect("the corpus factory parses");
    let exchange = db
        .upsert_exchange(chain_id, "uniswap_v3", factory, None)
        .expect("the exchange row is writable");
    let conn = rusqlite::Connection::open(&path).expect("the harness DB reopens");
    conn.execute(
        "UPDATE exchanges SET active = 1, last_update_block = ?1, cursor_origin = 'forward' \
         WHERE id = ?2",
        rusqlite::params![
            i64::try_from(from - 1).expect("the span start fits i64"),
            exchange.id
        ],
    )
    .expect("the seed states the resume claim");
    (path, exchange.id)
}

/// One exchange row's `(marker, cursor origin)` — the authoritative claim a
/// chunk commits.
pub fn cursor_row(path: &Path, exchange_id: i64) -> (Option<i64>, Option<String>) {
    let conn = read_only(path);
    conn.query_row(
        "SELECT last_update_block, cursor_origin FROM exchanges WHERE id = ?1",
        rusqlite::params![exchange_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("the exchange row is readable")
}

/// The run registry's record for one exchange scope.
pub fn run_record(path: &Path, chain_id: i64, exchange_id: i64) -> Option<RunRecord> {
    let registry = RunRegistry::new(path).expect("the run registry opens beside the database");
    let projection =
        ProjectionId::pool_exchange(path, chain_id, exchange_id).expect("the scope's identity");
    let conn = read_only(path);
    registry
        .load(&conn, &projection)
        .expect("the registry record is readable")
}

/// How many registry rows the database carries — a diagnostic leaves one per
/// scope, and a refused run leaves none.
pub fn registry_rows(path: &Path) -> i64 {
    scalar(path, "SELECT COUNT(*) FROM updater_run_registry", [])
}

/// A `SELECT` over the harness database, opened read-only so a suite can never
/// write through an assertion.
pub fn scalar(path: &Path, sql: &str, params: impl rusqlite::Params) -> i64 {
    let conn = read_only(path);
    conn.query_row(sql, params, |row| row.get(0))
        .expect("the assertion query runs")
}

/// The harness database opened read-only.
pub fn read_only(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("the harness DB reopens read-only")
}

/// The canonical dump of the tables one pool-chunk apply touches.
pub fn dump_tables(path: &Path) -> String {
    let conn = read_only(path);
    degenbot_db::sql_ledger::dump_tables_golden_json(&conn, DUMP_TABLES).expect("the dump renders")
}

/// The committed DB-dump golden's bytes.
pub fn committed_dump() -> String {
    std::fs::read_to_string(DUMP_GOLDEN_PATH).expect("the committed dump golden")
}

/// The ledger key one ceiling tag's request states.
pub fn tag_key(tag: &str) -> String {
    entry_key("eth_getBlockByNumber", &json!([tag, false]))
}

/// The ceiling pair's recorded answer for `tag`.
pub fn tag_response(cassette: &Cassette, tag: &str) -> CassetteResponse {
    cassette
        .entries
        .get(&tag_key(tag))
        .unwrap_or_else(|| panic!("the capture records the {tag} tag"))
        .response
        .clone()
}

/// Rebuild a cassette with one entry's response replaced (the write digest is
/// recomputed so the in-memory cassette stays self-coherent; the replay
/// transport serves the mutated answer verbatim).
pub fn with_entry_response(
    cassette: &Cassette,
    target_key: &str,
    mutate: impl Fn(&CassetteResponse) -> CassetteResponse,
) -> Cassette {
    let mut out = cassette.clone();
    let entry = out
        .entries
        .get_mut(target_key)
        .expect("the mutated entry is recorded");
    entry.response = mutate(&entry.response);
    entry.digest = entry_digest(&entry.response);
    out
}

/// Rewrite ONE row of the cassette's canonical `aggregate3` answer.
///
/// The verification gate reads its tick rows out of a single canonical batch, so
/// faulting the standalone direct `eth_call` no longer reaches it: the probe must
/// fault the row the gate actually consumes. This locates the batch envelope,
/// decodes its call array (request order is response order), finds the first
/// sub-call whose calldata opens with `selector`, and hands that row's return
/// data to `mutate` before re-encoding the whole `(bool,bytes)[]`.
pub fn with_batch_row_response(
    cassette: &Cassette,
    selector: [u8; 4],
    mutate: impl Fn(&[u8]) -> Vec<u8>,
) -> Cassette {
    let (target_key, row) = batch_envelope_row(cassette, selector);
    with_entry_response(cassette, &target_key, |response| {
        let CassetteResponse::Success { result } = response else {
            panic!("the batch entry replays a success");
        };
        let hex = result.as_str().expect("hex result");
        let payload = hex_decode(hex);
        let returns: DynSolType = "(bool,bytes)[]"
            .parse()
            .expect("the aggregate3 return type parses");
        let DynSolValue::Array(mut rows) = returns
            .abi_decode(&payload)
            .expect("a (bool,bytes)[] answer")
        else {
            panic!("the aggregate3 return is an array");
        };
        let DynSolValue::Tuple(fields) = &mut rows[row] else {
            panic!("a batch row is a (bool,bytes) tuple");
        };
        let DynSolValue::Bytes(return_data) = &mut fields[1] else {
            panic!("a batch row carries bytes");
        };
        *return_data = mutate(return_data);
        CassetteResponse::Success {
            result: Value::String(format!(
                "0x{}",
                alloy::hex::encode(DynSolValue::Array(rows).abi_encode())
            )),
        }
    })
}

/// The ledger key of the cassette's single canonical `aggregate3` envelope and the
/// index of the first sub-call whose calldata opens with `selector`.
fn batch_envelope_row(cassette: &Cassette, selector: [u8; 4]) -> (String, usize) {
    for key in cassette.entries.keys() {
        let parsed: Value = serde_json::from_str(key).expect("a canonical ledger key");
        if parsed[0].as_str() != Some("eth_call") {
            continue;
        }
        // Two calldata spellings exist in the corpus: alloy's unpinned shape
        // states `input`, the EIP-1898 pinned shape states `data`.
        let Some(input) = parsed[1][0]
            .get("input")
            .or_else(|| parsed[1][0].get("data"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let calldata = hex_decode(input);
        if !calldata.starts_with(&degenbot_rpc::multicall3::AGGREGATE3_SELECTOR) {
            continue;
        }
        let calls: DynSolType = "(address,bool,bytes)[]"
            .parse()
            .expect("the aggregate3 argument type parses");
        let DynSolValue::Array(calls) = calls
            .abi_decode(&calldata[4..])
            .expect("the batch calldata decodes")
        else {
            panic!("the aggregate3 argument is a call array");
        };
        let row = calls
            .iter()
            .position(|call| {
                let DynSolValue::Tuple(fields) = call else {
                    return false;
                };
                let DynSolValue::Bytes(data) = &fields[2] else {
                    return false;
                };
                data.starts_with(&selector)
            })
            .unwrap_or_else(|| {
                panic!(
                    "the canonical batch carries a 0x{} sub-call",
                    alloy::hex::encode(selector)
                )
            });
        return (key.clone(), row);
    }
    panic!("the cassette records a canonical aggregate3 envelope");
}

/// Hex (with or without the `0x` prefix) to bytes, through the sanctioned
/// reader so the corpus's spellings stay one decoder's business.
fn hex_decode(hex: &str) -> Vec<u8> {
    degenbot_core::hex_utils::decode_hex(hex).expect("a corpus hex body decodes")
}

/// Rebuild a cassette with one ceiling tag answered as `response` — the
/// `FinalizedUnsupported` and `FinalizedObservationFailed` arms state exactly
/// one mutated tag answer and nothing else.
pub fn with_tag_response(cassette: &Cassette, tag: &str, response: CassetteResponse) -> Cassette {
    let mut out = cassette.clone();
    out.entries.insert(
        tag_key(tag),
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        },
    );
    out
}

/// A JSON-RPC "this tag is not supported" failure answer.
pub fn unsupported_tag_response() -> CassetteResponse {
    CassetteResponse::Failure {
        error: json!({
            "code": -32_602,
            "message": "invalid params: unknown block tag: finalized",
        }),
    }
}

/// A null-result answer: the tag was answered, but with no block.
pub fn null_response() -> CassetteResponse {
    CassetteResponse::Success {
        result: Value::Null,
    }
}

/// Rebuild a cassette whose recorded ceiling pair states `finalized`/`latest`
/// at new heights: the bodies keep the recorded header's shape and state the
/// requested height under a deterministic hash, so the pair stays a complete
/// block body with an admissible or inadmissible ceiling exactly as asked.
pub fn with_ceiling_pair(cassette: &Cassette, finalized: u64, latest: u64) -> Cassette {
    let mut out = cassette.clone();
    for (tag, number) in [("finalized", finalized), ("latest", latest)] {
        let CassetteResponse::Success { result } = tag_response(&out, tag) else {
            panic!("the recorded {tag} answer is a block");
        };
        let mut header = result;
        let hash = |height: u64| {
            format!(
                "0x{}",
                alloy::hex::encode(keccak256(format!("pool-replay:tag-block:{height}")))
            )
        };
        header["number"] = Value::String(format!("0x{number:x}"));
        header["hash"] = Value::String(hash(number));
        header["parentHash"] = Value::String(hash(number.saturating_sub(1)));
        let response = CassetteResponse::Success { result: header };
        out.entries.insert(
            tag_key(tag),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
    }
    out
}
