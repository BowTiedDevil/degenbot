-- Immutable v24-mandatory migration SQL snapshot for the Q3DRQE benchmark.
-- This is the mandatory v23->v24 DDL/backfill/view/legacy-contraction body
-- (exchange_discovery_state + backfill, pool_sync_cursors rebuild with pending
-- CHECK + existing cursor indexes, exchanges contraction, legacy frontier
-- drop, and the mandatory subject-union exchange_sync_status view), without
-- optional read-optimization index/view reshaping. Do not edit after the
-- v24-mandatory digest is recorded in the benchmark artifact.

CREATE TABLE IF NOT EXISTS exchange_discovery_state (
	exchange_id INTEGER NOT NULL,
	covered_from_genesis INTEGER NOT NULL DEFAULT 0 CHECK (covered_from_genesis IN (0, 1)),
	scanned_block INTEGER,
	scanned_hash TEXT,
	scanned_origin TEXT CHECK (scanned_origin IN ('genesis', 'windowed')),
	PRIMARY KEY (exchange_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK ((scanned_block IS NULL) = (scanned_hash IS NULL)),
	CHECK ((scanned_block IS NULL) = (scanned_origin IS NULL)),
	CHECK (scanned_block IS NULL OR scanned_block >= 0),
	CHECK (scanned_hash IS NULL OR (substr(scanned_hash, 1, 2) = '0x' AND length(scanned_hash) = 66))
);
CREATE VIEW IF NOT EXISTS exchange_sync_status AS
WITH subjects AS (
	SELECT 'pool' AS subject_kind, p.id AS subject_id, p.exchange_id AS exchange_id
	FROM pools p
	UNION ALL
	SELECT 'managed_pool' AS subject_kind, m.id AS subject_id, pm.exchange_id AS exchange_id
	FROM managed_pools m
	JOIN pool_managers pm ON pm.id = m.manager_id
),
enriched AS (
	SELECT s.exchange_id AS exchange_id,
		c.state AS state,
		c.snapshot_block AS snapshot_block,
		c.synced_through_block AS synced_through_block,
		CASE WHEN c.subject_id IS NULL THEN 1 ELSE 0 END AS missing_cursor
	FROM subjects s
	LEFT JOIN pool_sync_cursors c
		ON c.subject_kind = s.subject_kind
		AND c.subject_id = s.subject_id
		AND c.exchange_id = s.exchange_id
),
aggregate AS (
	SELECT exchange_id,
		COUNT(*) AS total_pools,
		SUM(CASE WHEN state IS NULL OR state = 'pending' THEN 1 ELSE 0 END) AS pending_pools,
		SUM(missing_cursor) AS missing_cursor_pools,
		SUM(CASE WHEN state = 'snapshotting' THEN 1 ELSE 0 END) AS snapshotting_pools,
		SUM(CASE WHEN state = 'catching_up' THEN 1 ELSE 0 END) AS catching_up_pools,
		SUM(CASE WHEN state = 'ready' THEN 1 ELSE 0 END) AS ready_pools,
		SUM(CASE WHEN state = 'resnapshot_required' THEN 1 ELSE 0 END) AS resnapshot_required_pools,
		COUNT(*) - SUM(CASE WHEN state = 'ready' THEN 1 ELSE 0 END) AS incomplete_pools,
		CASE WHEN COUNT(*) > 0
			AND SUM(CASE WHEN state IN ('catching_up', 'ready') AND synced_through_block IS NOT NULL THEN 0 ELSE 1 END) = 0
			THEN MIN(synced_through_block) ELSE NULL END AS liquidity_coverage_floor,
		CASE WHEN COUNT(*) > 0
			AND SUM(CASE WHEN state IN ('catching_up', 'ready') AND snapshot_block IS NOT NULL THEN 0 ELSE 1 END) = 0
			THEN MIN(snapshot_block) ELSE NULL END AS snapshot_floor
	FROM enriched
	GROUP BY exchange_id
)
SELECT
	e.id AS exchange_id,
	e.chain_id AS chain_id,
	e.name AS name,
	e.active AS active,
	CASE WHEN d.exchange_id IS NULL THEN 0 ELSE 1 END AS discovery_state_present,
	d.scanned_block AS discovery_scanned_block,
	d.scanned_hash AS discovery_scanned_hash,
	d.scanned_origin AS discovery_origin,
	CASE WHEN d.covered_from_genesis = 1 THEN 1 ELSE 0 END AS discovery_from_genesis,
	CASE WHEN d.scanned_block IS NOT NULL THEN 1 ELSE 0 END AS discovery_scanned,
	COALESCE(a.total_pools, 0) AS total_pools,
	COALESCE(a.pending_pools, 0) AS pending_pools,
	COALESCE(a.missing_cursor_pools, 0) AS missing_cursor_pools,
	COALESCE(a.snapshotting_pools, 0) AS snapshotting_pools,
	COALESCE(a.catching_up_pools, 0) AS catching_up_pools,
	COALESCE(a.ready_pools, 0) AS ready_pools,
	COALESCE(a.resnapshot_required_pools, 0) AS resnapshot_required_pools,
	COALESCE(a.incomplete_pools, 0) AS incomplete_pools,
	a.liquidity_coverage_floor AS liquidity_coverage_floor,
	a.snapshot_floor AS snapshot_floor,
	r.run_id AS run_id,
	r.writer_epoch AS writer_epoch,
	r.process_id AS process_id,
	r.record_origin AS record_origin,
	r.fence_device AS fence_device,
	r.fence_inode AS fence_inode,
	r.lifecycle AS run_lifecycle,
	r.mode AS run_mode,
	r.observed_head AS run_observed_head,
	r.stop_reason AS run_stop_reason,
	r.disposition AS run_disposition,
	r.heartbeat_at_ms AS run_heartbeat_at_ms,
	r.started_at_ms AS run_started_at_ms,
	r.record_version AS run_record_version,
	r.last_error AS run_last_error
FROM exchanges e
LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id
LEFT JOIN aggregate a ON a.exchange_id = e.id
LEFT JOIN updater_run_registry r
	ON r.projection_key = 'pool-exchange:' || e.chain_id || ':' || e.id;

INSERT OR IGNORE INTO exchange_discovery_state
	(exchange_id, covered_from_genesis, scanned_block, scanned_hash, scanned_origin)
SELECT e.id,
	CASE WHEN e.discovered_from_genesis = 1 THEN 1 ELSE 0 END,
	f.last_scanned_block, f.last_scanned_hash, f.origin
FROM exchanges e
LEFT JOIN exchange_scan_frontiers f ON f.exchange_id = e.id
WHERE e.discovered_from_genesis = 1 OR f.exchange_id IS NOT NULL;

ALTER TABLE pool_sync_cursors RENAME TO pool_sync_cursors__v23;
CREATE TABLE pool_sync_cursors (
	subject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),
	subject_id INTEGER NOT NULL,
	exchange_id INTEGER NOT NULL,
	state TEXT NOT NULL CHECK (state IN ('pending', 'snapshotting', 'catching_up', 'ready', 'resnapshot_required')),
	snapshot_block INTEGER,
	snapshot_hash VARCHAR(66),
	synced_through_block INTEGER,
	synced_through_hash VARCHAR(66),
	PRIMARY KEY (subject_kind, subject_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK ((snapshot_block IS NULL) = (snapshot_hash IS NULL)),
	CHECK ((synced_through_block IS NULL) = (synced_through_hash IS NULL)),
	CHECK (snapshot_block IS NULL OR snapshot_block >= 0),
	CHECK (synced_through_block IS NULL OR synced_through_block >= 0),
	CHECK (snapshot_hash IS NULL OR (substr(snapshot_hash, 1, 2) = '0x' AND length(snapshot_hash) = 66)),
	CHECK (synced_through_hash IS NULL OR (substr(synced_through_hash, 1, 2) = '0x' AND length(synced_through_hash) = 66))
);
INSERT INTO pool_sync_cursors
	(subject_kind, subject_id, exchange_id, state, snapshot_block, snapshot_hash, synced_through_block, synced_through_hash)
SELECT subject_kind, subject_id, exchange_id,
	CASE state WHEN 'discovered' THEN 'pending' ELSE state END,
	snapshot_block, snapshot_hash, synced_through_block, synced_through_hash
FROM pool_sync_cursors__v23;
DROP TABLE pool_sync_cursors__v23;
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_state ON pool_sync_cursors (exchange_id, state, subject_kind, subject_id);
CREATE INDEX IF NOT EXISTS ix_pool_sync_cursors_exchange_coverage ON pool_sync_cursors (exchange_id, synced_through_block, subject_kind, subject_id);

DROP VIEW IF EXISTS exchange_sync_status;
CREATE TABLE exchanges__v24 (
	id INTEGER NOT NULL,
	chain_id INTEGER NOT NULL,
	name TEXT NOT NULL,
	active BOOLEAN NOT NULL,
	factory VARCHAR(42) NOT NULL,
	deployer VARCHAR(42),
	PRIMARY KEY (id)
);
INSERT INTO exchanges__v24 (id, chain_id, name, active, factory, deployer)
	SELECT id, chain_id, name, active, factory, deployer FROM exchanges;
DROP TABLE exchanges;
ALTER TABLE exchanges__v24 RENAME TO exchanges;
DROP TABLE IF EXISTS exchange_scan_frontiers;
CREATE VIEW IF NOT EXISTS exchange_sync_status AS
WITH subjects AS (
	SELECT 'pool' AS subject_kind, p.id AS subject_id, p.exchange_id AS exchange_id
	FROM pools p
	UNION ALL
	SELECT 'managed_pool' AS subject_kind, m.id AS subject_id, pm.exchange_id AS exchange_id
	FROM managed_pools m
	JOIN pool_managers pm ON pm.id = m.manager_id
),
enriched AS (
	SELECT s.exchange_id AS exchange_id,
		c.state AS state,
		c.snapshot_block AS snapshot_block,
		c.synced_through_block AS synced_through_block,
		CASE WHEN c.subject_id IS NULL THEN 1 ELSE 0 END AS missing_cursor
	FROM subjects s
	LEFT JOIN pool_sync_cursors c
		ON c.subject_kind = s.subject_kind
		AND c.subject_id = s.subject_id
		AND c.exchange_id = s.exchange_id
),
aggregate AS (
	SELECT exchange_id,
		COUNT(*) AS total_pools,
		SUM(CASE WHEN state IS NULL OR state = 'pending' THEN 1 ELSE 0 END) AS pending_pools,
		SUM(missing_cursor) AS missing_cursor_pools,
		SUM(CASE WHEN state = 'snapshotting' THEN 1 ELSE 0 END) AS snapshotting_pools,
		SUM(CASE WHEN state = 'catching_up' THEN 1 ELSE 0 END) AS catching_up_pools,
		SUM(CASE WHEN state = 'ready' THEN 1 ELSE 0 END) AS ready_pools,
		SUM(CASE WHEN state = 'resnapshot_required' THEN 1 ELSE 0 END) AS resnapshot_required_pools,
		COUNT(*) - SUM(CASE WHEN state = 'ready' THEN 1 ELSE 0 END) AS incomplete_pools,
		CASE WHEN COUNT(*) > 0
			AND SUM(CASE WHEN state IN ('catching_up', 'ready') AND synced_through_block IS NOT NULL THEN 0 ELSE 1 END) = 0
			THEN MIN(synced_through_block) ELSE NULL END AS liquidity_coverage_floor,
		CASE WHEN COUNT(*) > 0
			AND SUM(CASE WHEN state IN ('catching_up', 'ready') AND snapshot_block IS NOT NULL THEN 0 ELSE 1 END) = 0
			THEN MIN(snapshot_block) ELSE NULL END AS snapshot_floor
	FROM enriched
	GROUP BY exchange_id
)
SELECT
	e.id AS exchange_id,
	e.chain_id AS chain_id,
	e.name AS name,
	e.active AS active,
	CASE WHEN d.exchange_id IS NULL THEN 0 ELSE 1 END AS discovery_state_present,
	d.scanned_block AS discovery_scanned_block,
	d.scanned_hash AS discovery_scanned_hash,
	d.scanned_origin AS discovery_origin,
	CASE WHEN d.covered_from_genesis = 1 THEN 1 ELSE 0 END AS discovery_from_genesis,
	CASE WHEN d.scanned_block IS NOT NULL THEN 1 ELSE 0 END AS discovery_scanned,
	COALESCE(a.total_pools, 0) AS total_pools,
	COALESCE(a.pending_pools, 0) AS pending_pools,
	COALESCE(a.missing_cursor_pools, 0) AS missing_cursor_pools,
	COALESCE(a.snapshotting_pools, 0) AS snapshotting_pools,
	COALESCE(a.catching_up_pools, 0) AS catching_up_pools,
	COALESCE(a.ready_pools, 0) AS ready_pools,
	COALESCE(a.resnapshot_required_pools, 0) AS resnapshot_required_pools,
	COALESCE(a.incomplete_pools, 0) AS incomplete_pools,
	a.liquidity_coverage_floor AS liquidity_coverage_floor,
	a.snapshot_floor AS snapshot_floor,
	r.run_id AS run_id,
	r.writer_epoch AS writer_epoch,
	r.process_id AS process_id,
	r.record_origin AS record_origin,
	r.fence_device AS fence_device,
	r.fence_inode AS fence_inode,
	r.lifecycle AS run_lifecycle,
	r.mode AS run_mode,
	r.observed_head AS run_observed_head,
	r.stop_reason AS run_stop_reason,
	r.disposition AS run_disposition,
	r.heartbeat_at_ms AS run_heartbeat_at_ms,
	r.started_at_ms AS run_started_at_ms,
	r.record_version AS run_record_version,
	r.last_error AS run_last_error
FROM exchanges e
LEFT JOIN exchange_discovery_state d ON d.exchange_id = e.id
LEFT JOIN aggregate a ON a.exchange_id = e.id
LEFT JOIN updater_run_registry r
	ON r.projection_key = 'pool-exchange:' || e.chain_id || ':' || e.id;

