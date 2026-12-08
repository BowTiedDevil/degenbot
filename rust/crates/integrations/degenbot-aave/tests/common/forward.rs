//! The forward backfill seam the converted replay suites drive (ADR-111 D1-D4):
//! one `BackfillSpec` per run, the chain facts a numeric target's authoritative
//! ceiling check needs, and the header a stored `Forward` cursor claim is proved
//! against.
//!
//! Nothing here is a harness hook: every helper states a fact the SUPPORTED entry
//! point (`run_aave_sync`) reads, exactly as the console and the `PyO3`
//! seam do. A capture recorded by the numeric-cursor pipeline never read its own
//! cursor's block, so a converted arm states that height's identity itself — the
//! same deliberate synthesis the fixture's own span states — and the
//! authoritative latest/finalized pair the numeric target's post-acquisition
//! recheck reads.

#![expect(clippy::expect_used, clippy::panic)]
#![expect(
    dead_code,
    reason = "one shared seam, and each integration binary compiles only the subset of \
              it that binary drives"
)]

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::network::Ethereum;
use alloy::primitives::keccak256;
use alloy::providers::Provider;
use degenbot_aave::updater::{
    run_aave_sync, AaveSyncSpec, CheckpointCadence, ContinuousSyncError, ContinuousSyncReport,
    NoProgress, PollPolicy, ProgressSink, VerifyPolicy,
};
use degenbot_db::aave_updater::AaveUpdaterDb;
use degenbot_db::fixture::FixtureDb;
pub use degenbot_db::sync::CursorOrigin;
use degenbot_db::sync::{
    EvidenceLimits, Lifecycle, ProjectionId, RunRegistry, StopReason, StoppingPolicy,
    TerminalDisposition,
};
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::cassette::{entry_digest, entry_key, Cassette, CassetteEntry, CassetteResponse};
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use serde_json::{json, Value};

/// The clock every forward run states its registry writes against: a run's own
/// elapsed time advances from here, so a converted arm's dump and ledger hold
/// still under the test clock.
pub const RUN_NOW_MS: i64 = 1_000;

/// One forward run's knobs, with the replay suites' defaults stated once: a
/// ten-thousand-block grant window, the default verification policy, no chunk
/// cap, and a sink that reports nothing.
pub struct ForwardRun {
    chain_id: i64,
    market_id: i64,
    /// The numeric target, or `None` for a request that states no `--to-block`
    /// and therefore resolves the finalized-bounded ceiling itself.
    target: Option<u64>,
    chunk_size: u64,
    max_block_range: u64,
    max_chunks: Option<usize>,
    verify: VerifyPolicy,
    progress: Arc<dyn ProgressSink>,
}

impl ForwardRun {
    /// A run to one numeric target, in chunks of `chunk_size` blocks.
    #[must_use]
    pub fn to(chain_id: i64, market_id: i64, target: u64, chunk_size: u64) -> Self {
        Self::new(chain_id, market_id, Some(target), chunk_size)
    }

    /// A run that reads NO `--to-block`: the driver resolves the ceiling from the
    /// `latest`/`finalized` pair it reads itself (ADR-111 D2's default target).
    #[must_use]
    pub fn to_the_default_target(chain_id: i64, market_id: i64, chunk_size: u64) -> Self {
        Self::new(chain_id, market_id, None, chunk_size)
    }

    fn new(chain_id: i64, market_id: i64, target: Option<u64>, chunk_size: u64) -> Self {
        Self {
            chain_id,
            market_id,
            target,
            chunk_size,
            max_block_range: 10_000,
            max_chunks: None,
            verify: VerifyPolicy::default(),
            progress: Arc::new(NoProgress),
        }
    }

    /// The per-chunk progress sink a converted arm observes the run through.
    #[must_use]
    pub fn with_progress(mut self, progress: Arc<dyn ProgressSink>) -> Self {
        self.progress = progress;
        self
    }

    /// The run's pre-commit verification policy.
    #[must_use]
    pub const fn with_verify(mut self, verify: VerifyPolicy) -> Self {
        self.verify = verify;
        self
    }

    /// Stop after committing `max_chunks` chunks.
    #[must_use]
    pub const fn with_max_chunks(mut self, max_chunks: usize) -> Self {
        self.max_chunks = Some(max_chunks);
        self
    }

    /// The spec this run drives: the RAW NUMERIC target (exact, so the advisory
    /// preview reads no tag) with its own text so a repeated request is
    /// recognized, the injected ERASED provider, and the suites' fixed clock.
    #[must_use]
    pub fn spec(&self, provider: Arc<dyn Provider<Ethereum>>) -> AaveSyncSpec {
        let provider = AlloyProvider::from_provider(provider);
        AaveSyncSpec {
            chain_id: self.chain_id,
            market_id: self.market_id,
            stopping: self
                .target
                .map_or_else(StoppingPolicy::update_now, StoppingPolicy::update_at),
            observe: Arc::new(AlloyObservationProvider::with_clock(
                provider.clone(),
                RUN_NOW_MS,
            )),
            provider,
            cancel: Arc::new(AtomicBool::new(false)),
            poll: PollPolicy::production(),
            chunk_size: self.chunk_size,
            max_block_range: self.max_block_range,
            max_chunks: self.max_chunks,
            cadence: CheckpointCadence::every(32)
                .unwrap_or_else(|_| unreachable!("32 is non-zero")),
            limits: EvidenceLimits::DEFAULT,
            verify: self.verify,
            progress: Arc::clone(&self.progress),
            now_ms: RUN_NOW_MS,
        }
    }

    /// Drive the run over an already-open handle — the caller's own, so a suite
    /// that armed the statement ledger runs against that connection.
    ///
    /// # Errors
    ///
    /// Every refusal the driver's epilogue reports: the typed target refusals, the
    /// stored-state refusals, the coordination refusals, and the stage refusals.
    #[expect(clippy::result_large_err)]
    pub fn run(
        &self,
        db: &FixtureDb,
        provider: Arc<dyn Provider<Ethereum>>,
    ) -> Result<ContinuousSyncReport, ContinuousSyncError> {
        run_aave_sync(&AaveUpdaterDb::borrow_fixture(db), self.spec(provider))
    }
}

/// The two full-header answers a numeric target's AUTHORITATIVE ceiling
/// observation reads after the writer is acquired (ADR-111 D2): `finalized` and
/// `latest`, both stated above `target` and the reorg horizon, so the target is
/// admissible on either arm. No recorded answer changes — the committed captures
/// carry no tag read, because the legacy numeric driver never made one.
#[must_use]
pub fn with_target_ceiling(cassette: &Cassette, target: u64, domain: &str) -> Cassette {
    with_ceiling_pair(
        cassette,
        domain,
        target + 10,
        target + DEFAULT_REORG_HORIZON + 10,
    )
}

/// The ceiling pair a request that states NO target resolves to: `finalized` AT
/// `target` and `latest` one reorg horizon above it, so the default target IS
/// `target` (`min(finalized, latest - horizon)`).
#[must_use]
pub fn with_default_target_ceiling(cassette: &Cassette, target: u64, domain: &str) -> Cassette {
    with_ceiling_pair(cassette, domain, target, target + DEFAULT_REORG_HORIZON)
}

/// The ledger extended with the two identities a chunk's start needs: `first_block - 1`
/// (the header a stored `Forward` cursor claim is proved against) and `first_block` itself
/// (the anchor its first commit names). A multi-chunk arm states each further boundary's
/// first block the same way; the heights a run reads only as a TERMINAL keep whatever the
/// corpus records, so a deliberately removed terminal stays removed.
///
/// A recorded header's own hash wins, and so does the hash a recorded header states for
/// its PARENT: a capture names a predecessor height it never answered as a height read,
/// and the chunk's parent-continuity fence compares against that exact hash rather than
/// against a fresh identity. Only a height neither header names gets the deterministic
/// synthesis a numeric-cursor pipeline states for its unread pre-span block.
#[must_use]
pub fn with_block_chain(cassette: &Cassette, domain: &str, first_block: u64) -> Cassette {
    let named = named_hashes(cassette);
    let synthesized = |number: u64| {
        format!(
            "0x{}",
            alloy::hex::encode(keccak256(format!("{domain}:derived-block:{number}")))
        )
    };
    let hash_of = |number: u64| {
        named
            .get(&number)
            .cloned()
            .unwrap_or_else(|| synthesized(number))
    };
    let mut out = cassette.clone();
    for number in first_block.saturating_sub(1)..=first_block {
        let Some(parent_hash) = number.checked_sub(1) else {
            continue;
        };
        let response = CassetteResponse::Success {
            result: json!({
                "number": format!("0x{number:x}"),
                "hash": hash_of(number),
                "parentHash": hash_of(parent_hash),
            }),
        };
        out.entries
            .entry(entry_key(
                "eth_getBlockByNumber",
                &json!([format!("0x{number:x}"), false]),
            ))
            .or_insert(CassetteEntry {
                digest: entry_digest(&response),
                response,
            });
    }
    out
}

/// The height a recorded header states: one-prefixed hex, or decimal when no
/// prefix is present. A second prefix names nothing rather than a height.
fn recorded_height(text: &str) -> Option<u64> {
    match degenbot_core::hex_utils::strip_hex_prefix(text) {
        Err(_) => None,
        Ok(body) if body.len() == text.len() => text.parse().ok(),
        Ok(body) => u64::from_str_radix(body, 16).ok(),
    }
}

/// Every height the ledger's recorded headers name: a header's own height, and the parent
/// height its `parentHash` names. A height stated twice keeps the first identity.
fn named_hashes(cassette: &Cassette) -> std::collections::BTreeMap<u64, String> {
    let mut named = std::collections::BTreeMap::new();
    for entry in cassette.entries.values() {
        let CassetteResponse::Success { result } = &entry.response else {
            continue;
        };
        let (Some(number), Some(hash), Some(parent_hash)) = (
            result["number"].as_str().and_then(recorded_height),
            result["hash"].as_str(),
            result["parentHash"].as_str(),
        ) else {
            continue;
        };
        named.entry(number).or_insert_with(|| hash.to_string());
        if let Some(parent) = number.checked_sub(1) {
            named
                .entry(parent)
                .or_insert_with(|| parent_hash.to_string());
        }
    }
    named
}

fn with_ceiling_pair(cassette: &Cassette, domain: &str, finalized: u64, latest: u64) -> Cassette {
    let mut out = cassette.clone();
    for (tag, number) in [("finalized", finalized), ("latest", latest)] {
        let response = CassetteResponse::Success {
            result: tagged_block(domain, number),
        };
        out.entries.insert(
            entry_key("eth_getBlockByNumber", &json!([tag, false])),
            CassetteEntry {
                digest: entry_digest(&response),
                response,
            },
        );
        out = with_request_header(&out, domain, number);
    }
    out
}

/// A COMPLETE block body for a tag's height: alloy's RPC block deserialization
/// requires every header field, while a numeric height read needs only its
/// identity. The tag reads are the only full-body reads a converted arm states.
#[must_use]
pub fn tagged_block(domain: &str, number: u64) -> Value {
    let hash = |height: u64| {
        format!(
            "0x{}",
            alloy::hex::encode(keccak256(format!("{domain}:tag-block:{height}")))
        )
    };
    json!({
        "number": format!("0x{number:x}"),
        "hash": hash(number),
        "parentHash": hash(number.saturating_sub(1)),
        "sha3Uncles": format!("0x{}", "11".repeat(32)),
        "miner": format!("0x{}", "ee".repeat(20)),
        "stateRoot": format!("0x{}", "22".repeat(32)),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
    })
}

/// The exact header `cassette` states at `number`.
///
/// # Panics
///
/// When the ledger names no header at that height — a fixture gap, never a
/// silent substitution.
#[must_use]
pub fn recorded_header_hash(cassette: &Cassette, number: u64) -> String {
    let key = entry_key(
        "eth_getBlockByNumber",
        &json!([format!("0x{number:x}"), false]),
    );
    let entry = cassette
        .entries
        .get(&key)
        .unwrap_or_else(|| panic!("the ledger records the header at {number}"));
    let CassetteResponse::Success { result } = &entry.response else {
        panic!("the recorded header at {number} is an answer");
    };
    result["hash"]
        .as_str()
        .expect("a stated header names its hash")
        .to_string()
}

/// The ledger extended with the header a `Forward` cursor claim at `number` is
/// proved against.
///
/// The claim's hash is read from the corpus wherever the corpus can state it: a
/// recorded header at `number` wins, and otherwise the recorded header at
/// `number + 1` names its own predecessor — the exact hash the chunk's
/// parent-continuity fence demands of the claim. Only a height neither header
/// names gets the deterministic identity a numeric-cursor pipeline states for its
/// unread pre-span block.
#[must_use]
pub fn with_request_header(cassette: &Cassette, domain: &str, number: u64) -> Cassette {
    let synthesized = |height: u64| {
        format!(
            "0x{}",
            alloy::hex::encode(keccak256(format!("{domain}:cursor:{height}")))
        )
    };
    if has_header(cassette, number) {
        return cassette.clone();
    }
    let hash = if has_header(cassette, number.saturating_add(1)) {
        recorded_parent_hash(cassette, number.saturating_add(1))
    } else if let Some(parent) = recorded_child_parent(cassette, number) {
        parent
    } else {
        synthesized(number)
    };
    let parent = number.saturating_sub(1);
    let parent_hash = if has_header(cassette, parent) {
        recorded_header_hash(cassette, parent)
    } else {
        synthesized(parent)
    };
    with_tagged_header_entry(cassette, number, &hash, &parent_hash)
}

pub fn with_cursor_header(cassette: &Cassette, domain: &str, number: u64) -> Cassette {
    let synthesized = |height: u64| {
        format!(
            "0x{}",
            alloy::hex::encode(keccak256(format!("{domain}:cursor:{height}")))
        )
    };
    let hash = if has_header(cassette, number) {
        recorded_header_hash(cassette, number)
    } else if has_header(cassette, number.saturating_add(1)) {
        recorded_parent_hash(cassette, number.saturating_add(1))
    } else {
        synthesized(number)
    };
    with_header_entry(
        cassette,
        number,
        &hash,
        &synthesized(number.saturating_sub(1)),
    )
}

/// State a seed market's cursor triple — the numeric range end, its terminal hash,
/// and the `Forward` origin — against the ledger's own header at `number`, and
/// report the hash the claim names.
///
/// A numeric target resolves no tag and reads no head, but the driver proves a
/// stored `Forward` claim canonical BEFORE it compares any target (ADR-111 D2,
/// D4), so the seed states its claim and its evidence together: a seed whose hash
/// the corpus cannot answer is `ResetRequired`, never a cheaper start.
///
/// # Panics
///
/// When the seed carries no market row of that id, or the ledger names no header
/// at `number`.
pub fn point_market_forward(
    db: &FixtureDb,
    market_id: i64,
    cassette: &Cassette,
    number: u64,
) -> String {
    let hash = recorded_header_hash(cassette, number);
    let conn = db.lock();
    let changed = conn
        .execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = ?2, \
             cursor_origin = 'forward' WHERE id = ?3",
            rusqlite::params![
                i64::try_from(number).expect("a test height fits i64"),
                hash,
                market_id
            ],
        )
        .expect("the seed's cursor triple is writable");
    assert_eq!(changed, 1, "the seed states its own cursor");
    hash
}

/// The committed evidence a forward run leaves behind: the numeric/hash/`Forward`
/// cursor triple, the run registry's terminal record, and NO journal, checkpoint,
/// or global-anchor row (ADR-111 D3/D4).
///
/// # Panics
///
/// When the cursor's numeric end is not `target`, when the terminal anchor is not
/// the block it names, or when a journaled-evidence table carries a row.
pub fn assert_forward_evidence(
    db: &FixtureDb,
    path: &Path,
    market_id: i64,
    target: u64,
    reason: StopReason,
    origin: CursorOrigin,
) {
    {
        let conn = db.lock();
        let triple: (Option<i64>, Option<String>, String) = conn
            .query_row(
                "SELECT last_update_block, last_update_block_hash, cursor_origin \
                 FROM aave_v3_markets WHERE id = ?1",
                rusqlite::params![market_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("the market row is readable");
        assert_eq!(
            triple.0,
            Some(i64::try_from(target).expect("a test height fits i64")),
            "the run's cursor stops at its policy's target block"
        );
        assert!(
            triple.1.is_some(),
            "a continuous cursor carries its hash-bearing baseline anchor"
        );
        assert_eq!(
            triple.2,
            origin.as_str().to_string(),
            "the row still states the claim its mode is: a bounded catch-up advances a forward claim\
             and mints no baseline, so only the baseline commit converts the origin (ADR-111 D3)"
        );
    }
    let record = run_record(db, path, market_id);
    assert_eq!(
        record.cursor,
        Some(i64::try_from(target).expect("a test height fits i64"))
    );
    assert!(
        record.cursor_hash.is_some(),
        "the registry mirror carries the cursor's anchor"
    );
    assert_eq!(record.cursor_origin, Some(origin));
    assert_eq!(record.stop_reason, Some(reason));
    assert_eq!(record.lifecycle, Lifecycle::Stopped);
    assert_eq!(record.disposition, TerminalDisposition::Clean);
}

/// The run registry's terminal record for `market_id`.
///
/// # Panics
///
/// When the registry cannot be read or records no terminal outcome — a run that
/// did its work but recorded nothing is not a state a suite may pass over.
#[must_use]
pub fn run_record(db: &FixtureDb, path: &Path, market_id: i64) -> degenbot_db::sync::RunRecord {
    let registry = RunRegistry::new(path).expect("the run registry opens beside the database");
    let projection =
        ProjectionId::aave_market(path, market_id).expect("the market's projection identity");
    let conn = db.lock();
    registry
        .load(&conn, &projection)
        .expect("the registry record is readable")
        .expect("the forward run records its terminal outcome")
}

fn has_header(cassette: &Cassette, number: u64) -> bool {
    cassette.entries.contains_key(&entry_key(
        "eth_getBlockByNumber",
        &json!([format!("0x{number:x}"), false]),
    ))
}

/// The `parentHash` the ledger states in the header at `number`.
fn recorded_parent_hash(cassette: &Cassette, number: u64) -> String {
    let key = entry_key(
        "eth_getBlockByNumber",
        &json!([format!("0x{number:x}"), false]),
    );
    let entry = cassette
        .entries
        .get(&key)
        .unwrap_or_else(|| panic!("the ledger records the header at {number}"));
    let CassetteResponse::Success { result } = &entry.response else {
        panic!("the recorded header at {number} is an answer");
    };
    result["parentHash"]
        .as_str()
        .expect("a stated header names its parent")
        .to_string()
}

fn with_tagged_header_entry(
    cassette: &Cassette,
    number: u64,
    hash: &str,
    parent_hash: &str,
) -> Cassette {
    let mut out = with_header_entry(cassette, number, hash, parent_hash);
    let response = CassetteResponse::Success {
        result: json!({
            "number": format!("0x{number:x}"),
            "hash": hash,
            "parentHash": parent_hash,
        }),
    };
    out.entries.insert(
        entry_key("eth_getBlockByNumber", &json!([number.to_string(), false])),
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        },
    );
    out
}

/// The hash `number` must carry because a RECORDED child names it as its parent:
/// a synthesized header may never contradict a linkage the corpus already states.
fn recorded_child_parent(cassette: &Cassette, number: u64) -> Option<String> {
    cassette.entries.values().find_map(|entry| {
        let CassetteResponse::Success { result } = &entry.response else {
            return None;
        };
        let child = result.get("number")?.as_str()?;
        let parent = result.get("parentHash")?.as_str()?;
        let child_height = recorded_height(child)?;
        (child_height == number.saturating_add(1)).then(|| parent.to_string())
    })
}

fn with_header_entry(cassette: &Cassette, number: u64, hash: &str, parent_hash: &str) -> Cassette {
    let mut out = cassette.clone();
    let response = CassetteResponse::Success {
        result: json!({
            "number": format!("0x{number:x}"),
            "hash": hash,
            "parentHash": parent_hash,
        }),
    };
    out.entries.insert(
        entry_key(
            "eth_getBlockByNumber",
            &json!([format!("0x{number:x}"), false]),
        ),
        CassetteEntry {
            digest: entry_digest(&response),
            response,
        },
    );
    out
}
