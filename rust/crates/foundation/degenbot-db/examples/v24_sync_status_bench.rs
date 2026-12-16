//! Q3DRQE v24 sync-status / migration / index-shape benchmark harness.
//!
//! Frozen procedure: benches/v24_sync_status_procedure.md
//! Mandatory arm SQL snapshot: benches/v24_mandatory_arm.sql

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::pedantic,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc
)]

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const FIXTURE_SEED: &str = "exch-v24-status-bench-seed-1";
const BASELINE_COMMIT: &str = "06d883b0d485570a83b4ac2c85b4de80bb0ba64e";
const HOST_CLASS: &str = "4 vCPU, 8 GiB RAM, local SSD";
const PROCEDURE_VERSION: &str = "v24-sync-status-bench/1";
const ACTIVE_EXCHANGE_ID: i64 = 17;
const ACTIVE_CHAIN_ID: i64 = 8453;
const ACTIVE_EXCHANGE_NAME: &str = "uniswap_v4";
const WRITE_EXCHANGE_ID: i64 = 16;
const PENDING_EXCHANGE_ID: i64 = 18;
const SNAPSHOT_BATCH_SIZE: usize = 8192;
const BENCH_BLOCK: i64 = 70_732_065;

const MANDATORY_ARM_SQL: &str = include_str!("../benches/v24_mandatory_arm.sql");
const PROCEDURE_DOC: &str = include_str!("../benches/v24_sync_status_procedure.md");

const SUBJECT_INDEX_DDL: &str =
    "CREATE INDEX IF NOT EXISTS ix_pools_exchange_id ON pools(exchange_id);\n\
CREATE INDEX IF NOT EXISTS ix_pool_managers_exchange_id ON pool_managers(exchange_id);";

const SUMMARY_INDEX_DDL: &str = "CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_summary ON pool_sync_cursors (exchange_id, state, snapshot_block, synced_through_block) WHERE state IN ('catching_up', 'ready');";

const NARROW_INDEX_DDL: &str = "CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_state_only ON pool_sync_cursors (exchange_id, state);";

const OPTIMIZED_VIEW_SQL: &str = r#"CREATE VIEW IF NOT EXISTS exchange_sync_status AS
WITH
subject_totals AS MATERIALIZED (
	SELECT e.id AS exchange_id,
		COALESCE((SELECT COUNT(*) FROM pools p WHERE p.exchange_id = e.id), 0)
		+ COALESCE((SELECT COUNT(*) FROM managed_pools m
			JOIN pool_managers pm ON pm.id = m.manager_id
			WHERE pm.exchange_id = e.id), 0) AS total_pools
	FROM exchanges e
),
cursor_json AS MATERIALIZED (
	SELECT e.id AS exchange_id,
		(SELECT json_group_object(state, json_array(cnt, min_snap, min_sync))
		 FROM (
			SELECT c.state AS state, COUNT(*) AS cnt,
				MIN(COALESCE(c.snapshot_block, -1)) AS min_snap,
				MIN(COALESCE(c.synced_through_block, -1)) AS min_sync
			FROM pool_sync_cursors c
			WHERE c.exchange_id = e.id AND c.state IN ('catching_up', 'ready')
			GROUP BY c.state
			UNION ALL
			SELECT 'pending', COUNT(*), 0, 0 FROM pool_sync_cursors c
			WHERE c.exchange_id = e.id AND c.state = 'pending'
			UNION ALL
			SELECT 'snapshotting', COUNT(*), 0, 0 FROM pool_sync_cursors c
			WHERE c.exchange_id = e.id AND c.state = 'snapshotting'
			UNION ALL
			SELECT 'resnapshot_required', COUNT(*), 0, 0 FROM pool_sync_cursors c
			WHERE c.exchange_id = e.id AND c.state = 'resnapshot_required'
		 )) AS summary
	FROM exchanges e
),
cursor_summary AS MATERIALIZED (
	SELECT exchange_id,
		COALESCE(CAST(json_extract(summary, '$.pending[0]') AS INTEGER), 0) AS pending_pools,
		COALESCE(CAST(json_extract(summary, '$.snapshotting[0]') AS INTEGER), 0) AS snapshotting_pools,
		COALESCE(CAST(json_extract(summary, '$.catching_up[0]') AS INTEGER), 0) AS catching_up_pools,
		COALESCE(CAST(json_extract(summary, '$.ready[0]') AS INTEGER), 0) AS ready_pools,
		COALESCE(CAST(json_extract(summary, '$.resnapshot_required[0]') AS INTEGER), 0) AS resnapshot_required_pools,
		COALESCE(CAST(json_extract(summary, '$.catching_up[1]') AS INTEGER), 0) AS catching_min_snap,
		COALESCE(CAST(json_extract(summary, '$.catching_up[2]') AS INTEGER), 0) AS catching_min_sync,
		COALESCE(CAST(json_extract(summary, '$.ready[1]') AS INTEGER), 0) AS ready_min_snap,
		COALESCE(CAST(json_extract(summary, '$.ready[2]') AS INTEGER), 0) AS ready_min_sync
	FROM cursor_json
),
liquidity AS MATERIALIZED (
	SELECT st.exchange_id AS exchange_id,
		st.total_pools AS total_pools,
		cs.pending_pools + CASE WHEN st.total_pools > (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools)
			THEN st.total_pools - (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools)
			ELSE 0 END AS pending_pools,
		CASE WHEN st.total_pools > (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools)
			THEN st.total_pools - (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools)
			ELSE 0 END AS missing_cursor_pools,
		cs.snapshotting_pools AS snapshotting_pools,
		cs.catching_up_pools AS catching_up_pools,
		cs.ready_pools AS ready_pools,
		cs.resnapshot_required_pools AS resnapshot_required_pools,
		st.total_pools - cs.ready_pools AS incomplete_pools,
		CASE WHEN st.total_pools > 0
			AND (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools) = st.total_pools
			AND (cs.catching_up_pools + cs.ready_pools) = st.total_pools
			AND cs.catching_min_snap >= 0 AND cs.catching_min_sync >= 0
			AND cs.ready_min_snap >= 0 AND cs.ready_min_sync >= 0
			THEN CASE
				WHEN cs.catching_up_pools = 0 THEN cs.ready_min_sync
				WHEN cs.ready_pools = 0 THEN cs.catching_min_sync
				ELSE MIN(cs.catching_min_sync, cs.ready_min_sync)
			END
			ELSE NULL END AS liquidity_coverage_floor,
		CASE WHEN st.total_pools > 0
			AND (cs.pending_pools + cs.snapshotting_pools + cs.catching_up_pools + cs.ready_pools + cs.resnapshot_required_pools) = st.total_pools
			AND (cs.catching_up_pools + cs.ready_pools) = st.total_pools
			AND cs.catching_min_snap >= 0 AND cs.catching_min_sync >= 0
			AND cs.ready_min_snap >= 0 AND cs.ready_min_sync >= 0
			THEN CASE
				WHEN cs.catching_up_pools = 0 THEN cs.ready_min_snap
				WHEN cs.ready_pools = 0 THEN cs.catching_min_snap
				ELSE MIN(cs.catching_min_snap, cs.ready_min_snap)
			END
			ELSE NULL END AS snapshot_floor
	FROM subject_totals st LEFT JOIN cursor_summary cs ON cs.exchange_id = st.exchange_id
)
SELECT e.id AS exchange_id, e.chain_id AS chain_id, e.name AS name, e.active AS active,
	CASE WHEN d.exchange_id IS NULL THEN 0 ELSE 1 END AS discovery_state_present,
	d.scanned_block AS discovery_scanned_block, d.scanned_hash AS discovery_scanned_hash, d.scanned_origin AS discovery_origin,
	CASE WHEN d.covered_from_genesis = 1 THEN 1 ELSE 0 END AS discovery_from_genesis,
	CASE WHEN d.scanned_block IS NOT NULL THEN 1 ELSE 0 END AS discovery_scanned,
	COALESCE(l.total_pools, 0) AS total_pools,
	COALESCE(l.pending_pools, 0) AS pending_pools,
	COALESCE(l.missing_cursor_pools, 0) AS missing_cursor_pools,
	COALESCE(l.snapshotting_pools, 0) AS snapshotting_pools,
	COALESCE(l.catching_up_pools, 0) AS catching_up_pools,
	COALESCE(l.ready_pools, 0) AS ready_pools,
	COALESCE(l.resnapshot_required_pools, 0) AS resnapshot_required_pools,
	COALESCE(l.incomplete_pools, 0) AS incomplete_pools,
	l.liquidity_coverage_floor AS liquidity_coverage_floor,
	l.snapshot_floor AS snapshot_floor,
	r.run_id AS run_id, r.writer_epoch AS writer_epoch, r.process_id AS process_id, r.record_origin AS record_origin,
	r.fence_device AS fence_device, r.fence_inode AS fence_inode, r.lifecycle AS run_lifecycle, r.mode AS run_mode,
	r.observed_head AS run_observed_head, r.stop_reason AS run_stop_reason, r.disposition AS run_disposition,
	r.heartbeat_at_ms AS run_heartbeat_at_ms, r.started_at_ms AS run_started_at_ms,
	r.record_version AS run_record_version, r.last_error AS run_last_error
FROM exchanges e
LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id
LEFT JOIN liquidity l ON l.exchange_id = e.id
LEFT JOIN updater_run_registry r ON r.projection_key = 'pool-exchange:' || e.chain_id || ':' || e.id"#;

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1).cloned())
}

fn require_flag(args: &[String], name: &str) -> Result<String, Box<dyn Error>> {
    flag(args, name).ok_or_else(|| format!("missing required flag {name}").into())
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_file(path: &Path) -> Result<String, Box<dyn Error>> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |metadata| metadata.len())
}

fn wal_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", db.to_string_lossy()))
}

fn remove_db_and_sidecars(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(wal_path(path));
    let _ = fs::remove_file(PathBuf::from(format!("{}-shm", path.to_string_lossy())));
    let _ = fs::remove_file(PathBuf::from(format!("{}-journal", path.to_string_lossy())));
}

fn peak_rss_kb() -> u64 {
    fs::read_to_string("/proc/self/status").map_or(0, |text| {
        text.lines()
            .find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .unwrap_or(0)
    })
}

fn host_info() -> Value {
    let cpu_model = fs::read_to_string("/proc/cpuinfo").map_or_else(
        |_| "unknown".to_string(),
        |text| {
            text.lines()
                .find_map(|line| line.strip_prefix("model name").map(str::trim))
                .and_then(|rest| rest.strip_prefix(':'))
                .map_or_else(|| "unknown".to_string(), |value| value.trim().to_string())
        },
    );
    let mem_total_kb = fs::read_to_string("/proc/meminfo").map_or_else(
        |_| 0u64,
        |text| {
            text.lines()
                .find_map(|line| {
                    line.strip_prefix("MemTotal:")
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|value| value.parse::<u64>().ok())
                })
                .unwrap_or(0)
        },
    );
    let logical_cpus = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map_or_else(|_| "unknown".to_string(), |value| value.trim().to_string());
    json!({
        "host_class": HOST_CLASS,
        "cpu_model": cpu_model,
        "logical_cpus": logical_cpus,
        "mem_total_kb": mem_total_kb,
        "mem_total_gib": (mem_total_kb as f64) / (1024.0 * 1024.0),
        "kernel": kernel,
        "profile": "release-tests (opt-level=3, lto=false, debug_assertions off)",
        "timestamp_unix_ms": now_unix_ms(),
    })
}

fn candidate_patch(arm: &str) -> Result<String, Box<dyn Error>> {
    match arm {
        "mandatory" => Ok(String::new()),
        "subject_indexes" => Ok(SUBJECT_INDEX_DDL.to_string()),
        "summary_current_view" => Ok(SUMMARY_INDEX_DDL.to_string()),
        "narrow_current_view" => Ok(NARROW_INDEX_DDL.to_string()),
        "optimized_summary_subject" => Ok(format!(
            "{SUBJECT_INDEX_DDL}\n{SUMMARY_INDEX_DDL}\nDROP VIEW IF EXISTS exchange_sync_status;\n{OPTIMIZED_VIEW_SQL};"
        )),
        "consolidated_partial_summary_replaces_coverage" => Ok(format!(
            "{SUBJECT_INDEX_DDL}\n{SUMMARY_INDEX_DDL}\nDROP INDEX IF EXISTS ix_pool_sync_cursors_exchange_coverage;\nDROP VIEW IF EXISTS exchange_sync_status;\n{OPTIMIZED_VIEW_SQL};"
        )),
        other => Err(format!("unknown benchmark arm {other:?}").into()),
    }
}

fn candidate_arms() -> [&'static str; 5] {
    [
        "subject_indexes",
        "summary_current_view",
        "narrow_current_view",
        "optimized_summary_subject",
        "consolidated_partial_summary_replaces_coverage",
    ]
}

fn stats(samples: &[f64]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let median = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
    };
    let p95_index = ((sorted.len() as f64) * 0.95).ceil() as usize;
    let p95 = sorted[p95_index.saturating_sub(1).min(sorted.len() - 1)];
    (median, p95)
}

fn stats_json(samples_ms: &[f64], median: f64, p95: f64) -> Value {
    json!({
        "samples_ms": samples_ms,
        "median_ms": median,
        "p95_ms": p95,
        "repetitions": samples_ms.len(),
    })
}

fn stats_bytes_json(samples_bytes: &[f64], median: f64, p95: f64) -> Value {
    json!({
        "samples_bytes": samples_bytes,
        "median_bytes": median,
        "p95_bytes": p95,
        "repetitions": samples_bytes.len(),
    })
}

fn digest_inputs() -> Result<Value, Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let harness_path = manifest_dir.join("examples/v24_sync_status_bench.rs");
    let harness = fs::read_to_string(&harness_path)?;
    let mandatory_sql_sha = sha256_hex(MANDATORY_ARM_SQL.as_bytes());
    let procedure_sha = sha256_hex(PROCEDURE_DOC.as_bytes());
    let harness_sha = sha256_hex(harness.as_bytes());
    let composite = sha256_hex(
        format!(
            "mandatory_sql:{mandatory_sql_sha}\nprocedure:{procedure_sha}\nharness:{harness_sha}\nversion:{PROCEDURE_VERSION}\nseed:{FIXTURE_SEED}\n"
        )
        .as_bytes(),
    );
    Ok(json!({
        "composite_digest": composite,
        "mandatory_sql_sha256": mandatory_sql_sha,
        "procedure_sha256": procedure_sha,
        "harness_sha256": harness_sha,
        "procedure_version": PROCEDURE_VERSION,
        "fixture_seed": FIXTURE_SEED,
    }))
}

// ---------------------------------------------------------------------------
// Fixture generator
// ---------------------------------------------------------------------------

fn valid_hash(seed: u64) -> String {
    format!("0x{:064x}", seed.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

fn generate_fixture(path: &Path) -> Result<Value, Box<dyn Error>> {
    remove_db_and_sidecars(path);
    let started = Instant::now();
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=OFF;",
    )?;
    conn.execute_batch(degenbot_db::migrations::V1_BASELINE_DDL)?;
    conn.execute_batch(
        "CREATE TABLE _degenbot_db_schema_version (schema_version INTEGER NOT NULL);
         DELETE FROM _degenbot_db_schema_version;
         INSERT INTO _degenbot_db_schema_version (schema_version) VALUES (23);",
    )?;

    {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "INSERT INTO erc20_tokens (id, chain, address, name, symbol, decimals) VALUES
             (1, 1, '0x0000000000000000000000000000000000000001', 'T1', 'T1', 18),
             (2, 1, '0x0000000000000000000000000000000000000002', 'T2', 'T2', 18),
             (3, 8453, '0x0000000000000000000000000000000000000003', 'T3', 'T3', 18),
             (4, 8453, '0x0000000000000000000000000000000000000004', 'T4', 'T4', 18);",
        )?;

        let exchanges: Vec<(i64, i64, &str, i64, Option<i64>, Option<&str>, Option<i64>)> = vec![
            (1, 1, "uniswap_v3", 1, Some(100), Some("forward"), None),
            (2, 1, "sushiswap_v3", 0, None, Some("cold_boot"), Some(1)),
            (3, 8453, "uniswap_v2", 1, Some(500), Some("forward"), None),
            (4, 8453, "pancakeswap_v3", 0, None, None, None),
            (5, 8453, "aerodrome_v2", 0, None, None, None),
            (6, 1, "exchange_6", 0, Some(10), Some("forward"), Some(1)),
            (7, 8453, "exchange_7", 0, Some(20), Some("continuous"), None),
            (8, 1, "exchange_8", 0, None, None, None),
            (9, 8453, "exchange_9", 0, None, None, None),
            (10, 1, "exchange_10", 0, None, None, None),
            (11, 8453, "exchange_11", 0, None, None, None),
            (12, 1, "exchange_12", 0, None, None, None),
            (13, 8453, "exchange_13", 0, None, None, None),
            (14, 1, "exchange_14", 0, None, None, None),
            (15, 8453, "exchange_15", 0, None, None, None),
            (16, 1, "uniswap_v4_write_cohort", 1, None, None, None),
            (17, 8453, "uniswap_v4", 1, None, None, Some(1)),
            (18, 8453, "uniswap_v4_pending", 0, None, None, Some(1)),
            (
                19,
                1,
                "sushiswap_v2_cursorless",
                0,
                Some(30),
                Some("forward"),
                None,
            ),
            (20, 1, "uniswap_v4_claim", 0, None, None, Some(1)),
        ];
        let mut insert_exchange = tx.prepare(
            "INSERT INTO exchanges (id, chain_id, name, active, last_update_block, factory, deployer,
             cursor_origin, last_update_block_hash, discovered_from_genesis)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, ?9)",
        )?;
        for (id, chain, name, active, marker, origin, genesis) in &exchanges {
            let factory = format!("0x{:040x}", id + 0xf0);
            let marker_hash = marker.map(|value| valid_hash((*id as u64) + (value as u64)));
            insert_exchange.execute(params![
                id,
                chain,
                name,
                active,
                marker,
                factory,
                origin,
                marker_hash,
                genesis
            ])?;
        }
        drop(insert_exchange);

        let frontiers: Vec<(i64, i64, &str)> = vec![
            (1, 100_000, "genesis"),
            (3, 200_000, "genesis"),
            (6, 300_000, "windowed"),
            (7, 400_000, "genesis"),
            (17, BENCH_BLOCK, "windowed"),
            (19, 70_730_000, "windowed"),
        ];
        let mut insert_frontier = tx.prepare(
            "INSERT INTO exchange_scan_frontiers (exchange_id, last_scanned_block, last_scanned_hash, origin)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (exchange_id, block, origin) in &frontiers {
            insert_frontier.execute(params![
                exchange_id,
                block,
                valid_hash(0x1000 + *exchange_id as u64),
                origin
            ])?;
        }
        drop(insert_frontier);

        let mut insert_manager = tx.prepare(
            "INSERT INTO pool_managers (id, address, chain, kind, state_view, exchange_id)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
        )?;
        for manager_id in 1..=16 {
            insert_manager.execute(params![
                manager_id,
                format!("0x{:040x}", 0x9000 + manager_id),
                8453,
                "uniswap_v4",
                ACTIVE_EXCHANGE_ID
            ])?;
        }
        insert_manager.execute(params![
            17,
            format!("0x{:040x}", 0x9011),
            8453,
            "uniswap_v4",
            PENDING_EXCHANGE_ID
        ])?;
        insert_manager.execute(params![
            18,
            format!("0x{:040x}", 0x9012),
            1,
            "uniswap_v4",
            20
        ])?;
        insert_manager.execute(params![
            19,
            format!("0x{:040x}", 0x9013),
            1,
            "uniswap_v4",
            WRITE_EXCHANGE_ID
        ])?;
        drop(insert_manager);

        const SNAP_HASH: &str =
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const SYNC_HASH: &str =
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mut insert_managed = tx.prepare(
            "INSERT INTO managed_pools (id, kind, manager_id) VALUES (?1, 'uniswap_v4', ?2)",
        )?;
        let mut insert_cursor = tx.prepare(
            "INSERT INTO pool_sync_cursors
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash)
             VALUES ('managed_pool', ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;

        // Exchange 17: 3,200,000 live managed-V4 subjects across 16 managers.
        for id in 1..=3_200_000i64 {
            let manager_id = ((id - 1) % 16) + 1;
            insert_managed.execute(params![id, manager_id])?;
            let state = if id <= 3_166_000 {
                "ready"
            } else {
                "catching_up"
            };
            let snapshot = 69_000_000 + (id % 1_000_000);
            let synced = 70_000_000 + ((id / 16) % 1_000_000);
            insert_cursor.execute(params![
                id,
                ACTIVE_EXCHANGE_ID,
                state,
                snapshot,
                SNAP_HASH,
                synced,
                SYNC_HASH
            ])?;
        }
        // Exchange 16: 250,000 live managed-V4 subjects; bulk coverage write cohort.
        for id in 3_200_001..=3_450_000i64 {
            insert_managed.execute(params![id, 19i64])?;
            let state = if id <= 3_440_000 {
                "ready"
            } else {
                "catching_up"
            };
            let snapshot = 68_000_000 + (id % 1_000_000);
            let synced = 69_000_000 + ((id / 16) % 1_000_000);
            insert_cursor.execute(params![
                id,
                WRITE_EXCHANGE_ID,
                state,
                snapshot,
                SNAP_HASH,
                synced,
                SYNC_HASH
            ])?;
        }
        // Exchange 18: 50,000 pending managed-V4 subjects with cursors + 5 cursor-less rows.
        for id in 3_450_001..=3_500_000i64 {
            insert_managed.execute(params![id, 17i64])?;
            let snapshot: Option<i64> = None;
            let snapshot_hash: Option<&str> = None;
            let synced: Option<i64> = None;
            let synced_hash: Option<&str> = None;
            insert_cursor.execute(params![
                id,
                PENDING_EXCHANGE_ID,
                "discovered",
                snapshot,
                snapshot_hash,
                synced,
                synced_hash
            ])?;
        }
        for id in 3_500_001..=3_500_005i64 {
            insert_managed.execute(params![id, 17i64])?;
        }
        // Exchange 20: 5 managed subjects, 3 cursors in mixed states, 2 cursor-less.
        for (offset, id) in (3_500_006..=3_500_010i64).enumerate() {
            insert_managed.execute(params![id, 18i64])?;
            if offset < 3 {
                let (state, snapshot, synced): (&str, Option<i64>, Option<i64>) = match offset {
                    0 => ("ready", Some(5_000_000), Some(5_100_000)),
                    1 => ("catching_up", Some(5_000_010), Some(5_100_010)),
                    _ => ("discovered", None, None),
                };
                let snapshot_hash = snapshot.map(|_| SNAP_HASH);
                let synced_hash = synced.map(|_| SYNC_HASH);
                insert_cursor.execute(params![
                    id,
                    20i64,
                    state,
                    snapshot,
                    snapshot_hash,
                    synced,
                    synced_hash
                ])?;
            }
        }
        drop(insert_managed);
        drop(insert_cursor);

        let mut insert_pool = tx.prepare(
            "INSERT INTO pools (id, address, chain, kind, token0_id, token1_id, exchange_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        let mut insert_pool_cursor = tx.prepare(
            "INSERT INTO pool_sync_cursors
             (subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash)
             VALUES ('pool', ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;

        let mut next_pool_id = 1i64;
        let insert_pool_group = |insert_pool: &mut rusqlite::Statement,
                                 insert_pool_cursor: &mut rusqlite::Statement,
                                 start_id: i64,
                                 exchange_id: i64,
                                 chain_id: i64,
                                 token0: i64,
                                 token1: i64,
                                 kind: &str,
                                 cursor_count: i64,
                                 state_fn: &dyn Fn(i64) -> &'static str|
         -> Result<i64, Box<dyn Error>> {
            for offset in 0..cursor_count {
                let id = start_id + offset;
                insert_pool.execute(params![
                    id,
                    format!("0x{:040x}", id + 0x10),
                    chain_id,
                    kind,
                    token0,
                    token1,
                    exchange_id
                ])?;
                let state = state_fn(offset);
                let snapshot = 10_000_000 + (id % 100_000);
                let synced = 11_000_000 + ((id * 3) % 100_000);
                let (snap_opt, snap_hash, sync_opt, sync_hash): (
                    Option<i64>,
                    Option<&str>,
                    Option<i64>,
                    Option<&str>,
                ) = if state == "discovered" {
                    (None, None, None, None)
                } else {
                    (
                        Some(snapshot),
                        Some(SNAP_HASH),
                        Some(synced),
                        Some(SYNC_HASH),
                    )
                };
                insert_pool_cursor.execute(params![
                    id,
                    exchange_id,
                    state,
                    snap_opt,
                    snap_hash,
                    sync_opt,
                    sync_hash
                ])?;
            }
            Ok(start_id + cursor_count)
        };

        // Exchange 1: 20,000 cursor-backed pools in every state + 20 cursor-less.
        let exchange1_next = insert_pool_group(
            &mut insert_pool,
            &mut insert_pool_cursor,
            next_pool_id,
            1,
            1,
            1,
            2,
            "uniswap_v3",
            20_000,
            &|offset| {
                if offset < 18_000 {
                    "ready"
                } else if offset < 19_000 {
                    "catching_up"
                } else if offset < 19_500 {
                    "discovered"
                } else if offset < 19_700 {
                    "snapshotting"
                } else {
                    "resnapshot_required"
                }
            },
        )?;
        next_pool_id = exchange1_next;
        for offset in 0..20i64 {
            let id = next_pool_id + offset;
            insert_pool.execute(params![
                id,
                format!("0x{:040x}", id + 0x10),
                1i64,
                "uniswap_v3",
                1i64,
                2i64,
                1i64
            ])?;
        }
        next_pool_id += 20;

        // Exchange 3: 10,000 cursor-backed pools in every state + 10 cursor-less.
        let exchange3_next = insert_pool_group(
            &mut insert_pool,
            &mut insert_pool_cursor,
            next_pool_id,
            3,
            8453,
            3,
            4,
            "uniswap_v2",
            10_000,
            &|offset| {
                if offset < 8_000 {
                    "ready"
                } else if offset < 9_000 {
                    "catching_up"
                } else if offset < 9_500 {
                    "discovered"
                } else if offset < 9_700 {
                    "snapshotting"
                } else {
                    "resnapshot_required"
                }
            },
        )?;
        next_pool_id = exchange3_next;
        for offset in 0..10i64 {
            let id = next_pool_id + offset;
            insert_pool.execute(params![
                id,
                format!("0x{:040x}", id + 0x10),
                8453i64,
                "uniswap_v2",
                3i64,
                4i64,
                3i64
            ])?;
        }
        next_pool_id += 10;

        // Exchange 2: claim-only, 90 cursors in mixed states + 10 cursor-less.
        let exchange2_next = insert_pool_group(
            &mut insert_pool,
            &mut insert_pool_cursor,
            next_pool_id,
            2,
            1,
            1,
            2,
            "sushiswap_v3",
            90,
            &|offset| {
                if offset < 80 {
                    "ready"
                } else if offset < 85 {
                    "catching_up"
                } else if offset < 88 {
                    "discovered"
                } else if offset < 89 {
                    "snapshotting"
                } else {
                    "resnapshot_required"
                }
            },
        )?;
        next_pool_id = exchange2_next;
        for offset in 0..10i64 {
            let id = next_pool_id + offset;
            insert_pool.execute(params![
                id,
                format!("0x{:040x}", id + 0x10),
                1i64,
                "sushiswap_v3",
                1i64,
                2i64,
                2i64
            ])?;
        }
        next_pool_id += 10;

        // Exchange 4: 50 ready pools.
        let exchange4_next = insert_pool_group(
            &mut insert_pool,
            &mut insert_pool_cursor,
            next_pool_id,
            4,
            8453,
            3,
            4,
            "pancakeswap_v3",
            50,
            &|_| "ready",
        )?;
        next_pool_id = exchange4_next;

        // Exchange 19: 10 cursors + 20 cursor-less V2/V3 rows.
        let exchange19_next = insert_pool_group(
            &mut insert_pool,
            &mut insert_pool_cursor,
            next_pool_id,
            19,
            1,
            1,
            2,
            "sushiswap_v2",
            10,
            &|_| "ready",
        )?;
        next_pool_id = exchange19_next;
        for offset in 0..20i64 {
            let id = next_pool_id + offset;
            insert_pool.execute(params![
                id,
                format!("0x{:040x}", id + 0x10),
                1i64,
                "sushiswap_v2",
                1i64,
                2i64,
                19i64
            ])?;
        }
        let _ = next_pool_id + 20;
        drop(insert_pool);
        drop(insert_pool_cursor);

        tx.execute_batch(
            "INSERT INTO updater_run_registry
             (projection_key, database_identity, run_id, writer_epoch, process_id, mode, fence_device, fence_inode,
              lifecycle, stop_reason, cursor, cursor_hash, cursor_origin, observed_head, observed_finalized,
              heartbeat_at_ms, started_at_ms, stopped_at_ms, evidence_rows, evidence_bytes, checkpoint_identity,
              continuous_eligibility, continuous_observed_finalized, continuous_observed_at_ms, last_error,
              disposition, record_origin, predecessor_run_id, superseded_origin, record_version,
              clear_ack_at_ms, clear_ack_reason, clear_ack_record_version, clear_ack_predecessor_run_id,
              clear_ack_record_origin, refused_target_spec, refused_family)
             VALUES ('pool-exchange:8453:17', 'bench-fixture', 1, 1, 4242, 'continuous', 1, 2,
                     'stopped', 'administrative_stop', NULL, NULL, NULL, 70732065, 70732065,
                     1700000000000, 1699999000000, 1700000000000, 0, 0, NULL,
                     'eligible', 70732065, 1700000000000, NULL,
                     'clean', 'run_owned', NULL, NULL, 1,
                     NULL, NULL, NULL, NULL, NULL, NULL, NULL),
                    ('pool-exchange:999:999', 'bench-fixture', NULL, NULL, NULL, NULL, NULL, NULL,
                     'stopped', 'administrative_stop', NULL, NULL, NULL, NULL, NULL,
                     NULL, NULL, NULL, NULL, NULL, NULL,
                     NULL, NULL, NULL, NULL,
                     'clean', 'diagnostic', NULL, NULL, 1,
                     NULL, NULL, NULL, NULL, NULL, NULL, NULL);",
        )?;
        tx.commit()?;
    }

    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    let fk_violations: i64 =
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    conn.execute_batch("VACUUM;")?;
    drop(conn);

    let cursor_by_state = {
        let conn = Connection::open(path)?;
        let mut statement = conn.prepare(
            "SELECT state, COUNT(*) FROM pool_sync_cursors GROUP BY state ORDER BY state",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let conn = Connection::open(path)?;
    let count = |sql: &str| -> Result<i64, Box<dyn Error>> {
        Ok(conn.query_row(sql, [], |row| row.get(0))?)
    };
    let row_counts = json!({
        "cursors": count("SELECT COUNT(*) FROM pool_sync_cursors")?,
        "cursors_by_state": cursor_by_state,
        "pools": count("SELECT COUNT(*) FROM pools")?,
        "managed_pools": count("SELECT COUNT(*) FROM managed_pools")?,
        "cursor_less_pools": count("SELECT COUNT(*) FROM pools p WHERE NOT EXISTS (SELECT 1 FROM pool_sync_cursors c WHERE c.subject_kind='pool' AND c.subject_id=p.id)")?,
        "cursor_less_managed_pools": count("SELECT COUNT(*) FROM managed_pools m WHERE NOT EXISTS (SELECT 1 FROM pool_sync_cursors c WHERE c.subject_kind='managed_pool' AND c.subject_id=m.id)")?,
        "exchanges": count("SELECT COUNT(*) FROM exchanges")?,
        "pool_managers": count("SELECT COUNT(*) FROM pool_managers")?,
        "run_registry_rows": count("SELECT COUNT(*) FROM updater_run_registry")?,
        "foreign_key_violations": fk_violations,
    });
    drop(conn);
    Ok(json!({
        "seed": FIXTURE_SEED,
        "size_bytes": file_size(path),
        "sha256": sha256_file(path)?,
        "basis": "frozen V1_BASELINE_DDL v23 schema + stamp 23",
        "generation_ms": started.elapsed().as_secs_f64() * 1000.0,
        "row_counts": row_counts,
    }))
}

// ---------------------------------------------------------------------------
// Child processes: isolated migration / read / write / production probe
// ---------------------------------------------------------------------------

fn child_migrate(args: &[String]) -> Result<Value, Box<dyn Error>> {
    let arm = require_flag(args, "--arm")?;
    let db = PathBuf::from(require_flag(args, "--db")?);
    let patch = candidate_patch(&arm)?;
    let mut conn = Connection::open(&db)?;
    conn.execute_batch(
        "PRAGMA busy_timeout=30000; PRAGMA synchronous=NORMAL; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=OFF;",
    )?;
    let started = Instant::now();
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(MANDATORY_ARM_SQL)?;
    let patch_started = Instant::now();
    if !patch.is_empty() {
        transaction.execute_batch(&patch)?;
    }
    let patch_ms = if patch.is_empty() {
        0.0
    } else {
        patch_started.elapsed().as_secs_f64() * 1000.0
    };
    transaction.execute_batch("UPDATE _degenbot_db_schema_version SET schema_version = 24;")?;
    transaction.commit()?;
    let migration_ms = started.elapsed().as_secs_f64() * 1000.0;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let stamp: i64 = conn.query_row(
        "SELECT schema_version FROM _degenbot_db_schema_version",
        [],
        |row| row.get(0),
    )?;
    drop(conn);
    let db_size = file_size(&db) + file_size(&wal_path(&db));
    Ok(json!({
        "arm": arm,
        "migration_ms": migration_ms,
        "patch_ms": patch_ms,
        "db_size_bytes": db_size,
        "stamp": stamp,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

const STATUS_QUERY: &str = "SELECT exchange_id, chain_id, name, active, \
    discovery_state_present, discovery_scanned_block, discovery_scanned_hash, \
    discovery_origin, discovery_from_genesis, discovery_scanned, \
    total_pools, pending_pools, missing_cursor_pools, snapshotting_pools, \
    catching_up_pools, ready_pools, resnapshot_required_pools, incomplete_pools, \
    liquidity_coverage_floor, snapshot_floor \
    FROM exchange_sync_status ORDER BY exchange_id";

fn drain_status_query(conn: &Connection) -> Result<usize, Box<dyn Error>> {
    let mut statement = conn.prepare(STATUS_QUERY)?;
    let mut rows = statement.query([])?;
    let mut count = 0usize;
    while let Some(row) = rows.next()? {
        let _exchange_id: i64 = row.get(0)?;
        let _chain_id: i64 = row.get(1)?;
        let _name: String = row.get(2)?;
        let _active: i64 = row.get(3)?;
        let _state_present: i64 = row.get(4)?;
        let _scanned_block: Option<i64> = row.get(5)?;
        let _scanned_hash: Option<String> = row.get(6)?;
        let _origin: Option<String> = row.get(7)?;
        for index in 8..=17 {
            let _value: i64 = row.get(index)?;
        }
        let _floor: Option<i64> = row.get(18)?;
        let _snap_floor: Option<i64> = row.get(19)?;
        count += 1;
    }
    Ok(count)
}

fn explain_plan(conn: &Connection, sql: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(3))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn plan_has_full_scan_of_target_tables(lines: &[String]) -> bool {
    let targets = [
        "p",
        "pools",
        "m",
        "managed_pools",
        "pm",
        "pool_managers",
        "c",
        "pool_sync_cursors",
    ];
    lines.iter().any(|line| {
        let Some(rest) = line.split("SCAN ").nth(1) else {
            return false;
        };
        let token = rest.split_whitespace().next().unwrap_or("");
        targets.contains(&token)
    })
}

fn child_read(args: &[String]) -> Result<Value, Box<dyn Error>> {
    let arm = require_flag(args, "--arm")?;
    let db = PathBuf::from(require_flag(args, "--db")?);
    let reps: usize = flag(args, "--reps")
        .map_or(Ok(5), |value| value.parse())
        .map_err(|error| format!("bad --reps: {error}"))?;
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let filtered_sql = format!(
        "{} WHERE exchange_id = {}",
        STATUS_QUERY.trim_end_matches(" ORDER BY exchange_id"),
        ACTIVE_EXCHANGE_ID
    );

    let mut full_samples = Vec::new();
    for rep in 0..=reps {
        let started = Instant::now();
        let rows = drain_status_query(&conn)?;
        if rows == 0 {
            return Err("status query returned no exchanges".into());
        }
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if rep > 0 {
            full_samples.push(elapsed);
        }
    }
    let mut filtered_samples = Vec::new();
    let mut filtered_rows = 0usize;
    for rep in 0..=reps {
        let started = Instant::now();
        let mut statement = conn.prepare(&filtered_sql)?;
        let mut rows = statement.query([])?;
        filtered_rows = 0;
        while let Some(row) = rows.next()? {
            let _exchange_id: i64 = row.get(0)?;
            let _total: i64 = row.get(10)?;
            filtered_rows += 1;
        }
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if rep > 0 {
            filtered_samples.push(elapsed);
        }
    }
    let full_plan = explain_plan(&conn, STATUS_QUERY)?;
    let filtered_plan = explain_plan(&conn, &filtered_sql)?;
    let full_joins_plan = explain_plan(
        &conn,
        "SELECT * FROM exchange_sync_status ORDER BY exchange_id",
    )?;
    let (full_median, full_p95) = stats(&full_samples);
    let (filtered_median, filtered_p95) = stats(&filtered_samples);
    Ok(json!({
        "arm": arm,
        "full_view": stats_json(&full_samples, full_median, full_p95),
        "filtered_view": stats_json(&filtered_samples, filtered_median, filtered_p95),
        "filtered_rows": filtered_rows,
        "explain_full": full_plan,
        "explain_filtered": filtered_plan,
        "explain_full_view_joins": full_joins_plan,
        "full_plan_has_target_table_scan": plan_has_full_scan_of_target_tables(&full_plan),
        "filtered_plan_has_target_table_scan": plan_has_full_scan_of_target_tables(&filtered_plan),
        "full_joins_plan_has_target_table_scan": plan_has_full_scan_of_target_tables(&full_joins_plan),
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn child_write(args: &[String]) -> Result<Value, Box<dyn Error>> {
    let arm = require_flag(args, "--arm")?;
    let db = PathBuf::from(require_flag(args, "--db")?);
    let pending_state = require_flag(args, "--pending-state")?;
    if pending_state != "pending" && pending_state != "discovered" {
        return Err(format!("bad pending state {pending_state:?}").into());
    }
    let reps: usize = flag(args, "--reps")
        .map_or(Ok(5), |value| value.parse())
        .map_err(|error| format!("bad --reps: {error}"))?;
    let mut conn = Connection::open(&db)?;
    conn.execute_batch(
        "PRAGMA busy_timeout=30000; PRAGMA synchronous=NORMAL; PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
    )?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;

    const SNAP_HASH: &str = "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let mut bulk_times = Vec::new();
    let mut bulk_wals = Vec::new();
    let mut bulk_rss = 0u64;
    for rep in 0..=reps {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let through_block = 100_000_000i64 + rep as i64;
        let through_hash = valid_hash(0x2000 + rep as u64);
        let started = Instant::now();
        let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut live_ids = Vec::<i64>::new();
        {
            let mut statement = transaction.prepare(
                "SELECT subject_id FROM pool_sync_cursors \
                 WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
                   AND subject_kind = ?2 ORDER BY subject_id",
            )?;
            let rows = statement.query_map(params![WRITE_EXCHANGE_ID, "pool"], |row| {
                row.get::<_, i64>(0)
            })?;
            for row in rows {
                live_ids.push(row?);
            }
        }
        let live_pool_count = live_ids.len() as i64;
        live_ids.clear();
        {
            let mut statement = transaction.prepare(
                "SELECT subject_id FROM pool_sync_cursors \
                 WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
                   AND subject_kind = ?2 ORDER BY subject_id",
            )?;
            let rows = statement.query_map(params![WRITE_EXCHANGE_ID, "managed_pool"], |row| {
                row.get::<_, i64>(0)
            })?;
            for row in rows {
                live_ids.push(row?);
            }
        }
        let live_managed_count = live_ids.len() as i64;
        drop(live_ids);

        let owned_pools: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors c \
             JOIN pools p ON p.id = c.subject_id \
             WHERE c.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
               AND c.subject_kind = 'pool' AND p.exchange_id = ?1",
            params![WRITE_EXCHANGE_ID],
            |row| row.get(0),
        )?;
        let owned_managed: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM pool_sync_cursors c \
             JOIN managed_pools m ON m.id = c.subject_id \
             JOIN pool_managers pm ON pm.id = m.manager_id \
             WHERE c.exchange_id = ?1 AND c.state IN ('catching_up', 'ready') \
               AND c.subject_kind = 'managed_pool' AND pm.exchange_id = ?1",
            params![WRITE_EXCHANGE_ID],
            |row| row.get(0),
        )?;
        if owned_pools != live_pool_count || owned_managed != live_managed_count {
            return Err("bulk coverage fixture ownership mismatch".into());
        }
        let probes = [
            "synced_through_block IS NULL OR synced_through_hash IS NULL",
            "synced_through_block > ?2",
            "synced_through_block = ?2 AND lower(synced_through_hash) != ?3",
            "snapshot_block IS NULL AND (synced_through_block != ?2 OR lower(synced_through_hash) != ?3)",
            "synced_through_block < 0 OR snapshot_block < 0",
        ];
        for predicate in probes {
            let sql = format!(
                "SELECT 1 FROM pool_sync_cursors \
                 WHERE exchange_id = ?1 AND state IN ('catching_up', 'ready') \
                   AND ({predicate}) LIMIT 1"
            );
            let found: Option<i64> = if predicate.contains("?3") {
                transaction
                    .query_row(
                        &sql,
                        params![WRITE_EXCHANGE_ID, through_block, through_hash],
                        |row| row.get(0),
                    )
                    .optional()?
            } else if predicate.contains("?2") {
                transaction
                    .query_row(&sql, params![WRITE_EXCHANGE_ID, through_block], |row| {
                        row.get(0)
                    })
                    .optional()?
            } else {
                transaction
                    .query_row(&sql, params![WRITE_EXCHANGE_ID], |row| row.get(0))
                    .optional()?
            };
            if found.is_some() {
                return Err(format!("bulk coverage probe triggered: {predicate}").into());
            }
        }
        let floor = through_block.saturating_sub(10_000);
        transaction.execute(
            "DELETE FROM pool_sync_event_receipts \
             WHERE block_number < ?1 \
               AND EXISTS ( \
                 SELECT 1 FROM pool_sync_cursors c \
                 WHERE c.exchange_id = ?2 \
                   AND c.state IN ('catching_up', 'ready') \
                   AND c.subject_kind = pool_sync_event_receipts.subject_kind \
                   AND c.subject_id = pool_sync_event_receipts.subject_id \
                   AND (c.synced_through_block != ?3 \
                        OR lower(c.synced_through_hash) != ?4) \
               )",
            params![floor, WRITE_EXCHANGE_ID, through_block, through_hash],
        )?;
        let changed = transaction.execute(
            "UPDATE pool_sync_cursors \
             SET state = ?1, \
                 synced_through_block = CASE \
                     WHEN synced_through_block = ?2 \
                          AND lower(synced_through_hash) = ?3 \
                     THEN synced_through_block ELSE ?2 END, \
                 synced_through_hash = CASE \
                     WHEN synced_through_block = ?2 \
                          AND lower(synced_through_hash) = ?3 \
                     THEN synced_through_hash ELSE ?3 END \
             WHERE exchange_id = ?4 AND state IN ('catching_up', 'ready') \
               AND (state != ?1 \
                    OR synced_through_block != ?2 \
                    OR lower(synced_through_hash) != ?3)",
            params!["ready", through_block, through_hash, WRITE_EXCHANGE_ID],
        )?;
        if changed == 0 {
            return Err("bulk coverage UPDATE changed no rows".into());
        }
        transaction.commit()?;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let wal_bytes = file_size(&wal_path(&db));
        if rep > 0 {
            bulk_times.push(elapsed);
            bulk_wals.push(wal_bytes as f64);
        }
        bulk_rss = bulk_rss.max(peak_rss_kb());
    }

    let pending_query = format!(
        "SELECT subject_kind, subject_id FROM pool_sync_cursors \
         WHERE exchange_id = ?1 AND state IN ('{pending_state}', 'resnapshot_required') \
         ORDER BY subject_kind, subject_id LIMIT ?2"
    );
    let mutate_query = format!(
        "UPDATE pool_sync_cursors SET state = 'snapshotting' \
         WHERE subject_kind = ?1 AND subject_id = ?2 AND exchange_id = ?3 \
         AND state IN ('{pending_state}', 'resnapshot_required')"
    );
    let mut begin_times = Vec::new();
    let mut commit_times = Vec::new();
    let mut cycle_times = Vec::new();
    let mut begin_wals = Vec::new();
    let mut commit_wals = Vec::new();
    let mut snapshot_rss = 0u64;
    for rep in 0..=reps {
        let batch: Vec<(String, i64)> = {
            let mut statement = conn.prepare(&pending_query)?;
            let rows = statement.query_map(
                params![PENDING_EXCHANGE_ID, SNAPSHOT_BATCH_SIZE as i64],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )?;
            let collected = rows.collect::<Result<Vec<_>, _>>()?;
            collected
        };
        if batch.len() != SNAPSHOT_BATCH_SIZE {
            return Err(format!(
                "snapshot batch has {} subjects, expected {SNAPSHOT_BATCH_SIZE}",
                batch.len()
            )
            .into());
        }
        for (kind, id) in &batch {
            let subject_exchange: i64 = if kind == "pool" {
                conn.query_row(
                    "SELECT exchange_id FROM pools WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )?
            } else {
                conn.query_row(
                    "SELECT pm.exchange_id FROM managed_pools m \
                     JOIN pool_managers pm ON pm.id = m.manager_id WHERE m.id = ?1",
                    params![id],
                    |row| row.get(0),
                )?
            };
            if subject_exchange != PENDING_EXCHANGE_ID {
                return Err("snapshot fixture subject exchange mismatch".into());
            }
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let begin_started = Instant::now();
        let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut update = transaction.prepare(&mutate_query)?;
            for (kind, id) in &batch {
                let changed = update.execute(params![kind, id, PENDING_EXCHANGE_ID])?;
                if changed != 1 {
                    return Err("snapshot begin did not move exactly one cursor".into());
                }
            }
        }
        transaction.commit()?;
        let begin_ms = begin_started.elapsed().as_secs_f64() * 1000.0;
        let begin_wal_bytes = file_size(&wal_path(&db));

        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let commit_started = Instant::now();
        let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut update = transaction.prepare(
                "UPDATE pool_sync_cursors \
                 SET state = 'catching_up', snapshot_block = ?1, snapshot_hash = ?2, \
                     synced_through_block = ?1, synced_through_hash = ?2 \
                 WHERE subject_kind = ?3 AND subject_id = ?4 AND exchange_id = ?5 \
                   AND state = 'snapshotting'",
            )?;
            let mut delete_receipts = transaction.prepare(
                "DELETE FROM pool_sync_event_receipts \
                 WHERE subject_kind = ?1 AND subject_id = ?2",
            )?;
            for (kind, id) in &batch {
                let changed = update.execute(params![
                    BENCH_BLOCK,
                    SNAP_HASH,
                    kind,
                    id,
                    PENDING_EXCHANGE_ID
                ])?;
                if changed != 1 {
                    return Err("snapshot commit did not move exactly one cursor".into());
                }
                delete_receipts.execute(params![kind, id])?;
            }
        }
        transaction.commit()?;
        let commit_ms = commit_started.elapsed().as_secs_f64() * 1000.0;
        let commit_wal_bytes = file_size(&wal_path(&db));
        if rep > 0 {
            begin_times.push(begin_ms);
            commit_times.push(commit_ms);
            cycle_times.push(begin_ms + commit_ms);
            begin_wals.push(begin_wal_bytes as f64);
            commit_wals.push(commit_wal_bytes as f64);
        }
        snapshot_rss = snapshot_rss.max(peak_rss_kb());
    }

    let (bulk_median, bulk_p95) = stats(&bulk_times);
    let (bulk_wal_median, bulk_wal_p95) = stats(&bulk_wals);
    let (begin_median, begin_p95) = stats(&begin_times);
    let (commit_median, commit_p95) = stats(&commit_times);
    let (cycle_median, cycle_p95) = stats(&cycle_times);
    let (begin_wal_median, begin_wal_p95) = stats(&begin_wals);
    let (commit_wal_median, commit_wal_p95) = stats(&commit_wals);
    Ok(json!({
        "arm": arm,
        "pending_state": pending_state,
        "bulk_coverage": {
            "latency": stats_json(&bulk_times, bulk_median, bulk_p95),
            "wal_bytes": stats_bytes_json(&bulk_wals, bulk_wal_median, bulk_wal_p95),
        },
        "snapshot_batch": {
            "begin_latency": stats_json(&begin_times, begin_median, begin_p95),
            "commit_latency": stats_json(&commit_times, commit_median, commit_p95),
            "cycle_latency": stats_json(&cycle_times, cycle_median, cycle_p95),
            "begin_wal_bytes": stats_bytes_json(&begin_wals, begin_wal_median, begin_wal_p95),
            "commit_wal_bytes": stats_bytes_json(&commit_wals, commit_wal_median, commit_wal_p95),
            "batch_size": SNAPSHOT_BATCH_SIZE,
        },
        "peak_rss_kb": bulk_rss.max(snapshot_rss),
    }))
}

fn child_vacuum(args: &[String]) -> Result<Value, Box<dyn Error>> {
    let db = PathBuf::from(require_flag(args, "--db")?);
    let conn = Connection::open(&db)?;
    conn.execute_batch("PRAGMA busy_timeout=30000; PRAGMA journal_mode=DELETE; VACUUM;")?;
    drop(conn);
    Ok(json!({"vacuumed": true, "db": db.to_string_lossy()}))
}

fn child_probe(args: &[String]) -> Result<Value, Box<dyn Error>> {
    let db = PathBuf::from(require_flag(args, "--db")?);
    let reps: usize = flag(args, "--reps")
        .map_or(Ok(5), |value| value.parse())
        .map_err(|error| format!("bad --reps: {error}"))?;
    let now_ms = 1_700_000_000_000i64;
    let mut samples = Vec::new();
    let mut rendered_bytes = 0usize;
    for rep in 0..=reps {
        let started = Instant::now();
        let snapshot = degenbot_db::exchange_status::read_exchange_status(
            &db,
            ACTIVE_CHAIN_ID,
            Some(ACTIVE_EXCHANGE_NAME),
            now_ms,
        )?;
        if snapshot.len() != 1 {
            return Err(format!(
                "production probe expected 1 exchange, got {}",
                snapshot.len()
            )
            .into());
        }
        let entry = &snapshot.entries()[0];
        let mut text = String::new();
        let sync = entry
            .exchange_sync
            .as_ref()
            .ok_or("production probe exchange missing sync status")?;
        text.push_str(&sync.discovery.text());
        text.push('|');
        text.push_str(&sync.liquidity.text());
        let value = json!({
            "exchange_id": entry.exchange_id,
            "chain_id": entry.chain_id,
            "name": entry.name,
            "active": entry.active,
            "orphan": entry.orphan,
            "run_health": format!("{:?}", entry.health),
            "projection_key": entry.projection_key,
            "discovery_state": sync.discovery.state.as_str(),
            "discovery_text": sync.discovery.text(),
            "liquidity_text": sync.liquidity.text(),
            "total_pools": sync.liquidity.total_pools,
            "ready_pools": sync.liquidity.ready_pools,
            "pending_pools": sync.liquidity.pending_pools,
            "missing_cursor_pools": sync.liquidity.missing_cursor_pools,
            "incomplete_pools": sync.liquidity.incomplete_pools,
            "liquidity_coverage_floor": sync.liquidity.liquidity_coverage_floor,
            "snapshot_floor": sync.liquidity.snapshot_floor,
        });
        let json_text = serde_json::to_string(&value)?;
        rendered_bytes = text.len() + json_text.len();
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if rep > 0 {
            samples.push(elapsed);
        }
    }
    let (median, p95) = stats(&samples);
    Ok(json!({
        "read_exchange_status": stats_json(&samples, median, p95),
        "rendered_text_json_bytes": rendered_bytes,
        "peak_rss_kb": peak_rss_kb(),
    }))
}

fn run_child(exe: &Path, args: &[String]) -> Result<Value, Box<dyn Error>> {
    let output = Command::new(exe).args(args).output()?;
    if !output.status.success() {
        return Err(format!(
            "child {:?} failed with status {:?}: {}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let text = String::from_utf8(output.stdout)?;
    let value: Value = serde_json::from_str(text.trim())
        .map_err(|error| format!("child JSON decode failed: {error}; stdout={text:?}"))?;
    Ok(value)
}

fn copy_file(from: &Path, to: &Path) -> Result<(), Box<dyn Error>> {
    remove_db_and_sidecars(to);
    fs::copy(from, to)?;
    Ok(())
}

struct MigrationMeasurement {
    kept_db: Option<PathBuf>,
    stats: Value,
}

fn measure_arm_migration(
    exe: &Path,
    work_dir: &Path,
    base_db: &Path,
    arm: &str,
    reps: usize,
    keep_last: bool,
) -> Result<MigrationMeasurement, Box<dyn Error>> {
    let mut migration_samples = Vec::new();
    let mut patch_samples = Vec::new();
    let mut size_samples = Vec::new();
    let mut rss_values = Vec::new();
    let mut kept_db = None;
    let mut raw_samples = Vec::new();
    for rep in 0..=reps {
        let target = work_dir.join(format!("{arm}_rep{rep}.db"));
        copy_file(base_db, &target)?;
        let value = run_child(
            exe,
            &[
                "--child".to_string(),
                "migrate".to_string(),
                "--arm".to_string(),
                arm.to_string(),
                "--db".to_string(),
                target.to_string_lossy().to_string(),
            ],
        )?;
        if value.get("stamp").and_then(Value::as_i64) != Some(24) {
            return Err(format!("arm {arm} did not stamp schema 24").into());
        }
        let migration_ms = value
            .get("migration_ms")
            .and_then(Value::as_f64)
            .ok_or("missing migration_ms")?;
        let patch_ms = value
            .get("patch_ms")
            .and_then(Value::as_f64)
            .ok_or("missing patch_ms")?;
        let size = value
            .get("db_size_bytes")
            .and_then(Value::as_u64)
            .ok_or("missing db_size_bytes")?;
        let rss = value
            .get("peak_rss_kb")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if rep > 0 {
            migration_samples.push(migration_ms);
            patch_samples.push(patch_ms);
            size_samples.push(size as f64);
            rss_values.push(rss);
            raw_samples.push(value.clone());
        }
        if rep == reps && keep_last {
            kept_db = Some(target);
        } else {
            remove_db_and_sidecars(&target);
        }
    }
    let (median, p95) = stats(&migration_samples);
    let (patch_median, patch_p95) = stats(&patch_samples);
    let (size_median_f, size_p95_f) = stats(&size_samples);
    let max_rss = rss_values.into_iter().max().unwrap_or(0);
    let stats_value = json!({
        "latency": stats_json(&migration_samples, median, p95),
        "patch_latency": stats_json(&patch_samples, patch_median, patch_p95),
        "db_size_bytes_median": size_median_f.round() as u64,
        "db_size_bytes_p95": size_p95_f.round() as u64,
        "size_samples_bytes": size_samples.iter().map(|value| *value as u64).collect::<Vec<_>>(),
        "peak_rss_kb": max_rss,
        "raw_samples": raw_samples,
    });
    Ok(MigrationMeasurement {
        kept_db,
        stats: stats_value,
    })
}

fn write_control(
    exe: &Path,
    work_dir: &Path,
    base_db: &Path,
    reps: usize,
) -> Result<Value, Box<dyn Error>> {
    let target = work_dir.join("v23_control_write.db");
    copy_file(base_db, &target)?;
    let _ = run_child(
        exe,
        &[
            "--child".to_string(),
            "vacuum".to_string(),
            "--db".to_string(),
            target.to_string_lossy().to_string(),
        ],
    )?;
    let value = run_child(
        exe,
        &[
            "--child".to_string(),
            "write".to_string(),
            "--arm".to_string(),
            "v23_control".to_string(),
            "--db".to_string(),
            target.to_string_lossy().to_string(),
            "--pending-state".to_string(),
            "discovered".to_string(),
            "--reps".to_string(),
            reps.to_string(),
        ],
    )?;
    remove_db_and_sidecars(&target);
    Ok(value)
}

fn read_and_write_candidate(
    exe: &Path,
    work_dir: &Path,
    arm: &str,
    migrated_db: &Path,
    reps: usize,
) -> Result<(Value, Value), Box<dyn Error>> {
    let read_value = run_child(
        exe,
        &[
            "--child".to_string(),
            "read".to_string(),
            "--arm".to_string(),
            arm.to_string(),
            "--db".to_string(),
            migrated_db.to_string_lossy().to_string(),
            "--reps".to_string(),
            reps.to_string(),
        ],
    )?;
    let write_db = work_dir.join(format!("{arm}_write.db"));
    copy_file(migrated_db, &write_db)?;
    let _ = run_child(
        exe,
        &[
            "--child".to_string(),
            "vacuum".to_string(),
            "--db".to_string(),
            write_db.to_string_lossy().to_string(),
        ],
    )?;
    let write_value = run_child(
        exe,
        &[
            "--child".to_string(),
            "write".to_string(),
            "--arm".to_string(),
            arm.to_string(),
            "--db".to_string(),
            write_db.to_string_lossy().to_string(),
            "--pending-state".to_string(),
            "pending".to_string(),
            "--reps".to_string(),
            reps.to_string(),
        ],
    )?;
    remove_db_and_sidecars(&write_db);
    Ok((read_value, write_value))
}

fn ensure_base_fixture(
    path: &Path,
    expected_sha: Option<&str>,
) -> Result<(bool, Value), Box<dyn Error>> {
    if let Some(expected) = expected_sha {
        if path.exists() && sha256_file(path)? == expected {
            return Ok((false, json!({"reused": true, "sha256": expected})));
        }
    }
    let fixture = generate_fixture(path)?;
    Ok((true, fixture))
}

fn get_f64(value: &Value, pointer: &str) -> f64 {
    value
        .pointer(pointer)
        .and_then(Value::as_f64)
        .unwrap_or(f64::NAN)
}

fn get_u64(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

fn within_10pct(candidate: f64, control: f64, higher_is_better: bool) -> bool {
    if control <= 0.0 || !candidate.is_finite() {
        return false;
    }
    if higher_is_better {
        candidate >= control * 0.90
    } else {
        candidate <= control * 1.10
    }
}

fn evaluate_budgets(candidate: &Value, mandatory: &Value, control: &Value) -> Value {
    let read_p95 = get_f64(candidate, "/read/full_view/p95_ms");
    let read_median = get_f64(candidate, "/read/full_view/median_ms");
    let explain_ok = !candidate
        .pointer("/read/full_plan_has_target_table_scan")
        .and_then(Value::as_bool)
        .unwrap_or(true)
        && !candidate
            .pointer("/read/filtered_plan_has_target_table_scan")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        && !candidate
            .pointer("/read/full_joins_plan_has_target_table_scan")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    let bulk_latency_p95 = get_f64(candidate, "/write/bulk_coverage/latency/p95_ms");
    let bulk_wal_p95 = get_f64(candidate, "/write/bulk_coverage/wal_bytes/p95_bytes");
    let snapshot_cycle_p95 = get_f64(candidate, "/write/snapshot_batch/cycle_latency/p95_ms");
    let snapshot_begin_wal_p95 =
        get_f64(candidate, "/write/snapshot_batch/begin_wal_bytes/p95_bytes");
    let snapshot_commit_wal_p95 = get_f64(
        candidate,
        "/write/snapshot_batch/commit_wal_bytes/p95_bytes",
    );
    let rss = get_u64(candidate, "/write/peak_rss_kb") as f64;
    let control_bulk_latency_p95 = get_f64(control, "/bulk_coverage/latency/p95_ms");
    let control_bulk_wal_p95 = get_f64(control, "/bulk_coverage/wal_bytes/p95_bytes");
    let control_snapshot_cycle_p95 = get_f64(control, "/snapshot_batch/cycle_latency/p95_ms");
    let control_snapshot_begin_wal_p95 =
        get_f64(control, "/snapshot_batch/begin_wal_bytes/p95_bytes");
    let control_snapshot_commit_wal_p95 =
        get_f64(control, "/snapshot_batch/commit_wal_bytes/p95_bytes");
    let control_rss = get_u64(control, "/peak_rss_kb") as f64;
    let migration_median = get_f64(candidate, "/migration/latency/median_ms");
    let patch_p95 = get_f64(candidate, "/migration/patch_latency/p95_ms");
    let mandatory_migration_median = get_f64(mandatory, "/latency/median_ms");
    let candidate_size = get_u64(candidate, "/migration/db_size_bytes_median") as f64;
    let mandatory_size = get_u64(mandatory, "/db_size_bytes_median") as f64;
    let added_bytes = candidate_size - mandatory_size;
    let added_pct = if mandatory_size > 0.0 {
        added_bytes / mandatory_size * 100.0
    } else {
        f64::INFINITY
    };
    let checks = json!({
        "read_warm_p95_ms": {
            "budget": 500.0,
            "measured": read_p95,
            "median_ms": read_median,
            "pass": read_p95.is_finite() && read_p95 <= 500.0,
        },
        "explain_no_full_table_scans": {
            "pass": explain_ok,
        },
        "bulk_coverage_p95_within_10pct_control": {
            "budget": control_bulk_latency_p95 * 1.10,
            "control": control_bulk_latency_p95,
            "measured": bulk_latency_p95,
            "pass": within_10pct(bulk_latency_p95, control_bulk_latency_p95, false),
        },
        "bulk_coverage_wal_p95_within_10pct_control": {
            "budget": control_bulk_wal_p95 * 1.10,
            "control": control_bulk_wal_p95,
            "measured": bulk_wal_p95,
            "pass": within_10pct(bulk_wal_p95, control_bulk_wal_p95, false),
        },
        "snapshot_batch_p95_within_10pct_control": {
            "budget": control_snapshot_cycle_p95 * 1.10,
            "control": control_snapshot_cycle_p95,
            "measured": snapshot_cycle_p95,
            "pass": within_10pct(snapshot_cycle_p95, control_snapshot_cycle_p95, false),
        },
        "snapshot_begin_wal_p95_within_10pct_control": {
            "budget": control_snapshot_begin_wal_p95 * 1.10,
            "control": control_snapshot_begin_wal_p95,
            "measured": snapshot_begin_wal_p95,
            "pass": within_10pct(snapshot_begin_wal_p95, control_snapshot_begin_wal_p95, false),
        },
        "snapshot_commit_wal_p95_within_10pct_control": {
            "budget": control_snapshot_commit_wal_p95 * 1.10,
            "control": control_snapshot_commit_wal_p95,
            "measured": snapshot_commit_wal_p95,
            "pass": within_10pct(snapshot_commit_wal_p95, control_snapshot_commit_wal_p95, false),
        },
        "write_peak_rss_within_10pct_control": {
            "budget": control_rss * 1.10,
            "control": control_rss,
            "measured": rss,
            "pass": within_10pct(rss, control_rss, false),
        },
        "optional_index_build_p95_within_2x_mandatory": {
            "budget": mandatory_migration_median * 2.0,
            "mandatory_median": mandatory_migration_median,
            "measured": patch_p95,
            "pass": patch_p95.is_finite() && patch_p95 <= mandatory_migration_median * 2.0,
        },
        "total_migration_p95_ms": {
            "budget": 60_000.0,
            "measured_median": migration_median,
            "measured_p95": get_f64(candidate, "/migration/latency/p95_ms"),
            "pass": get_f64(candidate, "/migration/latency/p95_ms").is_finite()
                && get_f64(candidate, "/migration/latency/p95_ms") <= 60_000.0,
        },
        "added_storage_pct_of_mandatory": {
            "budget_pct": 10.0,
            "mandatory_size_bytes": mandatory_size,
            "candidate_size_bytes": candidate_size,
            "added_bytes": added_bytes,
            "added_pct": added_pct,
            "pass": added_pct <= 10.0,
        },
    });
    let all_pass = checks
        .as_object()
        .map(|object| {
            object
                .values()
                .all(|entry| entry.get("pass").and_then(Value::as_bool).unwrap_or(false))
        })
        .unwrap_or(false);
    json!({
        "checks": checks,
        "all_pass": all_pass,
    })
}

fn load_artifact(path: &Path) -> Result<Value, Box<dyn Error>> {
    let text = fs::read_to_string(path)?;
    Ok(serde_json::from_str(&text)?)
}

fn write_artifact(path: &Path, artifact: &Value) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(artifact)?)?;
    Ok(())
}

fn stage_baseline(
    exe: &Path,
    work_dir: &Path,
    artifact_path: &Path,
    reps: usize,
) -> Result<Value, Box<dyn Error>> {
    fs::create_dir_all(work_dir)?;
    let base_db = work_dir.join("base_v23.db");
    eprintln!(
        "[baseline] generating pinned v23 fixture at {}",
        base_db.display()
    );
    let fixture = generate_fixture(&base_db)?;
    if fixture.get("sha256").and_then(Value::as_str).is_none() {
        return Err("fixture missing sha256".into());
    }
    let digest = digest_inputs()?;
    eprintln!(
        "[baseline] mandatory digest {:?}",
        digest.get("composite_digest")
    );
    let mandatory_measurement =
        measure_arm_migration(exe, work_dir, &base_db, "mandatory", reps, false)?;
    let mandatory_stats = mandatory_measurement.stats;
    let control = write_control(exe, work_dir, &base_db, reps)?;
    let artifact = json!({
        "schema": "degenbot-v24-sync-status-benchmark/1",
        "procedure_version": PROCEDURE_VERSION,
        "baseline_commit": BASELINE_COMMIT,
        "host": host_info(),
        "fixture": fixture,
        "repetitions": {"warmup": 1, "measured": reps, "statistic": "median and nearest-rank p95"},
        "mandatory_arm": {
            "sql_file": "rust/crates/foundation/degenbot-db/benches/v24_mandatory_arm.sql",
            "digest": digest,
            "recorded_unix_ms": now_unix_ms(),
            "latency": mandatory_stats.get("latency"),
            "patch_latency": mandatory_stats.get("patch_latency"),
            "db_size_bytes_median": mandatory_stats.get("db_size_bytes_median"),
            "size_samples_bytes": mandatory_stats.get("size_samples_bytes"),
            "peak_rss_kb": mandatory_stats.get("peak_rss_kb"),
            "raw_samples": mandatory_stats.get("raw_samples"),
        },
        "v23_write_control": control,
        "candidates": {},
        "selected": null,
        "production_probe": null,
    });
    write_artifact(artifact_path, &artifact)?;
    eprintln!("[baseline] wrote {}", artifact_path.display());
    Ok(artifact)
}

fn stage_candidates(
    exe: &Path,
    work_dir: &Path,
    artifact_path: &Path,
    reps: usize,
) -> Result<Value, Box<dyn Error>> {
    let mut artifact = load_artifact(artifact_path)?;
    let recorded_digest = artifact
        .pointer("/mandatory_arm/digest/composite_digest")
        .and_then(Value::as_str)
        .ok_or("baseline artifact missing mandatory digest")?
        .to_string();
    let current_digest = digest_inputs()?;
    let current_composite = current_digest
        .get("composite_digest")
        .and_then(Value::as_str)
        .ok_or("missing current digest")?;
    if current_composite != recorded_digest {
        return Err(format!(
            "mandatory arm digest drifted: recorded {recorded_digest}, current {current_composite}"
        )
        .into());
    }
    let fixture_sha = artifact
        .pointer("/fixture/sha256")
        .and_then(Value::as_str)
        .ok_or("artifact missing fixture digest")?
        .to_string();
    let base_db = work_dir.join("base_v23.db");
    let _ = ensure_base_fixture(&base_db, Some(&fixture_sha))?;
    let mandatory = artifact
        .pointer("/mandatory_arm")
        .cloned()
        .ok_or("artifact missing mandatory arm")?;
    let control = artifact
        .get("v23_write_control")
        .cloned()
        .ok_or("artifact missing v23 write control")?;
    let mut candidates = serde_json::Map::new();
    let mut selection_candidates = Vec::new();
    for arm in candidate_arms() {
        eprintln!("[candidates] arm {arm}");
        let migration = measure_arm_migration(exe, work_dir, &base_db, arm, reps, true)?;
        let migrated_db = migration.kept_db.ok_or("migration did not keep db")?;
        let (read_value, write_value) =
            read_and_write_candidate(exe, work_dir, arm, &migrated_db, reps)?;
        remove_db_and_sidecars(&migrated_db);
        let mut candidate = json!({
            "arm": arm,
            "patch_sql": candidate_patch(arm)?,
            "migration": migration.stats,
            "read": read_value,
            "write": write_value,
        });
        let budgets = evaluate_budgets(&candidate, &mandatory, &control);
        candidate
            .as_object_mut()
            .ok_or("candidate is not object")?
            .insert("budgets".to_string(), budgets.clone());
        let read_p95 = get_f64(&candidate, "/read/full_view/p95_ms");
        candidates.insert(arm.to_string(), candidate);
        selection_candidates.push((arm, budgets, read_p95));
    }
    let chosen = selection_candidates
        .iter()
        .filter(|(_, budgets, _)| budgets.get("all_pass").and_then(Value::as_bool) == Some(true))
        .min_by(|left, right| left.2.total_cmp(&right.2))
        .or_else(|| {
            selection_candidates.iter().min_by(|left, right| {
                let score = |budgets: &Value| {
                    budgets
                        .pointer("/checks")
                        .and_then(Value::as_object)
                        .map_or(0, |checks| {
                            checks
                                .values()
                                .filter(|entry| {
                                    entry.get("pass").and_then(Value::as_bool) == Some(true)
                                })
                                .count()
                        })
                };
                score(&right.1)
                    .cmp(&score(&left.1))
                    .then_with(|| left.2.total_cmp(&right.2))
            })
        });
    let selected_arm = chosen.map(|(arm, _, _)| *arm).unwrap_or("none");
    let selected_budgets = candidates
        .get(selected_arm)
        .and_then(|candidate| candidate.get("budgets"))
        .cloned()
        .unwrap_or(Value::Null);
    let all_pass = selected_budgets
        .get("all_pass")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let shape = match selected_arm {
        "consolidated_partial_summary_replaces_coverage" => json!({
            "indexes": [
                "ix_pool_sync_cursors_exchange_state (exchange_id, state, subject_kind, subject_id)",
                "ix_pool_sync_cursors_exchange_summary (exchange_id, state, snapshot_block, synced_through_block) WHERE state IN ('catching_up', 'ready')",
                "ix_pools_exchange_id (exchange_id)",
                "ix_pool_managers_exchange_id (exchange_id)"
            ],
            "removed_indexes": ["ix_pool_sync_cursors_exchange_coverage (exchange_id, synced_through_block, subject_kind, subject_id)"],
            "view": "optimized correlated subject totals + per-exchange JSON-packed partial-live cursor summary + exchange_state non-live counts",
        }),
        "optimized_summary_subject" => json!({
            "indexes": [
                "ix_pool_sync_cursors_exchange_state",
                "ix_pool_sync_cursors_exchange_coverage",
                "ix_pool_sync_cursors_exchange_summary",
                "ix_pools_exchange_id",
                "ix_pool_managers_exchange_id"
            ],
            "view": "optimized correlated subject totals + per-exchange JSON-packed grouped cursor summary",
        }),
        other => json!({"arm": other, "patch_sql": candidate_patch(other)?}),
    };
    if let Some(object) = artifact.as_object_mut() {
        object.insert("candidates".to_string(), Value::Object(candidates));
        object.insert(
            "selected".to_string(),
            json!({
                "arm": selected_arm,
                "shape": shape,
                "selection_rationale": format!(
                    "Selected {}: all hard read/write/migration/storage budgets {}; chosen by lowest warm read p95 among arms passing all budgets.",
                    selected_arm,
                    if all_pass { "passed" } else { "did not all pass (best partial)" }
                ),
                "budgets": selected_budgets,
                "all_pass": all_pass,
                "recorded_unix_ms": now_unix_ms(),
            }),
        );
    }
    write_artifact(artifact_path, &artifact)?;
    eprintln!("[candidates] selected {selected_arm} (all_pass={all_pass})");
    Ok(artifact)
}

fn stage_probe(
    exe: &Path,
    work_dir: &Path,
    artifact_path: &Path,
    reps: usize,
) -> Result<Value, Box<dyn Error>> {
    let mut artifact = load_artifact(artifact_path)?;
    let recorded_digest = artifact
        .pointer("/mandatory_arm/digest/composite_digest")
        .and_then(Value::as_str)
        .ok_or("artifact missing mandatory digest")?
        .to_string();
    let current = digest_inputs()?;
    if current.get("composite_digest").and_then(Value::as_str) != Some(recorded_digest.as_str()) {
        return Err("mandatory arm digest drifted before production probe".into());
    }
    let selected_arm = artifact
        .pointer("/selected/arm")
        .and_then(Value::as_str)
        .ok_or("artifact missing selected arm")?
        .to_string();
    let fixture_sha = artifact
        .pointer("/fixture/sha256")
        .and_then(Value::as_str)
        .ok_or("artifact missing fixture digest")?
        .to_string();
    let base_db = work_dir.join("base_v23.db");
    let _ = ensure_base_fixture(&base_db, Some(&fixture_sha))?;
    let migration = measure_arm_migration(exe, work_dir, &base_db, &selected_arm, 0, true)?;
    let migrated_db = migration.kept_db.ok_or("probe migration did not keep db")?;
    let probe_value = run_child(
        exe,
        &[
            "--child".to_string(),
            "probe".to_string(),
            "--db".to_string(),
            migrated_db.to_string_lossy().to_string(),
            "--reps".to_string(),
            reps.to_string(),
        ],
    )?;
    remove_db_and_sidecars(&migrated_db);
    if let Some(object) = artifact.as_object_mut() {
        object.insert("production_probe".to_string(), probe_value);
    }
    write_artifact(artifact_path, &artifact)?;
    eprintln!("[probe] production read_exchange_status recorded");
    Ok(artifact)
}

fn main() -> Result<(), Box<dyn Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("--child") {
        let mode = raw_args.get(1).ok_or("missing child mode")?;
        let rest = &raw_args[2..];
        let value = match mode.as_str() {
            "migrate" => child_migrate(rest)?,
            "vacuum" => child_vacuum(rest)?,
            "read" => child_read(rest)?,
            "write" => child_write(rest)?,
            "probe" => child_probe(rest)?,
            other => return Err(format!("unknown child mode {other:?}").into()),
        };
        println!("{}", serde_json::to_string(&value)?);
        return Ok(());
    }
    let stage = require_flag(&raw_args, "--stage")?;
    let work_dir = PathBuf::from(
        flag(&raw_args, "--work-dir")
            .unwrap_or_else(|| "/tmp/degenbot-v24-sync-status-bench".to_string()),
    );
    let artifact_path = PathBuf::from(require_flag(&raw_args, "--artifact")?);
    let reps: usize = flag(&raw_args, "--reps")
        .map_or(Ok(5), |value| value.parse())
        .map_err(|error| format!("bad --reps: {error}"))?;
    let exe = std::env::current_exe()?;
    let artifact = match stage.as_str() {
        "baseline" => stage_baseline(&exe, &work_dir, &artifact_path, reps)?,
        "candidates" => stage_candidates(&exe, &work_dir, &artifact_path, reps)?,
        "probe" => stage_probe(&exe, &work_dir, &artifact_path, reps)?,
        other => return Err(format!("unknown stage {other:?}").into()),
    };
    let summary = json!({
        "stage": stage,
        "artifact": artifact_path.to_string_lossy(),
        "selected": artifact.pointer("/selected/arm"),
        "all_pass": artifact.pointer("/selected/all_pass"),
        "production_probe": artifact.pointer("/production_probe/read_exchange_status/p95_ms"),
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
