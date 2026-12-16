CREATE TABLE IF NOT EXISTS exchange_discovery_state (
	exchange_id INTEGER NOT NULL,
	covered_from_genesis INTEGER NOT NULL DEFAULT 0 CHECK (covered_from_genesis IN (0, 1)),
	scanned_block INTEGER,
	scanned_hash TEXT,
	scanned_origin TEXT CHECK (scanned_origin IN ('genesis', 'windowed')),
	legacy_adopted_block INTEGER,
	legacy_adopted_hash VARCHAR(66),
	legacy_adopted_source TEXT CHECK (legacy_adopted_source IS NULL OR legacy_adopted_source IN ('v25_staging', 'legacy_backup', 'operator_attestation')),
	legacy_baseline_verification TEXT CHECK (legacy_baseline_verification IS NULL OR legacy_baseline_verification IN ('verified', 'mismatch', 'unavailable', 'missing_hash', 'malformed_hash', 'wrong_chain')),
	legacy_baseline_invalidated INTEGER NOT NULL DEFAULT 0 CHECK (legacy_baseline_invalidated IN (0, 1)),
	resolved_by_resnapshot INTEGER NOT NULL DEFAULT 0 CHECK (resolved_by_resnapshot IN (0, 1)),
	PRIMARY KEY (exchange_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK ((scanned_block IS NULL) = (scanned_hash IS NULL)),
	CHECK ((scanned_block IS NULL) = (scanned_origin IS NULL)),
	CHECK (scanned_block IS NULL OR scanned_block >= 0),
	CHECK (scanned_hash IS NULL OR (substr(scanned_hash, 1, 2) = '0x' AND length(scanned_hash) = 66)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_adopted_hash IS NULL)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_adopted_source IS NULL)),
	CHECK ((legacy_adopted_block IS NULL) = (legacy_baseline_verification IS NULL)),
	CHECK (legacy_adopted_block IS NULL OR legacy_adopted_block >= 0),
	CHECK (legacy_adopted_hash IS NULL OR (substr(legacy_adopted_hash, 1, 2) = '0x' AND length(legacy_adopted_hash) = 66)),
	CHECK (legacy_baseline_invalidated = 0 OR legacy_adopted_block IS NOT NULL)
);
CREATE TABLE IF NOT EXISTS legacy_exchange_sync_evidence (
	exchange_id INTEGER NOT NULL,
	marker_block INTEGER,
	marker_hash VARCHAR(66),
	cursor_origin TEXT,
	discovered_from_genesis INTEGER CHECK (discovered_from_genesis IS NULL OR discovered_from_genesis IN (0, 1)),
	scanned_block INTEGER,
	scanned_hash VARCHAR(66),
	scanned_origin TEXT,
	cursor_provenance TEXT,
	captured_at_ms INTEGER NOT NULL CHECK (captured_at_ms >= 0),
	source TEXT NOT NULL CHECK (source IN ('v25_staging', 'legacy_backup', 'operator_attestation')),
	resolution_state TEXT NOT NULL DEFAULT 'unresolved' CHECK (resolution_state IN ('unresolved', 'adopted', 'resolved_by_resnapshot')),
	adopted_block INTEGER,
	adopted_hash VARCHAR(66),
	PRIMARY KEY (exchange_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id),
	CHECK (marker_block IS NULL OR marker_block >= 0),
	CHECK (scanned_block IS NULL OR scanned_block >= 0),
	CHECK ((adopted_block IS NULL) = (adopted_hash IS NULL)),
	CHECK (adopted_block IS NULL OR adopted_block >= 0),
	CHECK (adopted_hash IS NULL OR (substr(adopted_hash, 1, 2) = '0x' AND length(adopted_hash) = 66))
);
CREATE TABLE IF NOT EXISTS legacy_baseline_subjects (
	subject_kind TEXT NOT NULL CHECK (subject_kind IN ('pool', 'managed_pool')),
	subject_id INTEGER NOT NULL,
	exchange_id INTEGER NOT NULL,
	adopted_block INTEGER NOT NULL CHECK (adopted_block >= 0),
	adopted_hash VARCHAR(66) NOT NULL CHECK (substr(adopted_hash, 1, 2) = '0x' AND length(adopted_hash) = 66),
	PRIMARY KEY (subject_kind, subject_id),
	FOREIGN KEY(exchange_id) REFERENCES exchanges (id)
);
CREATE INDEX IF NOT EXISTS ix_legacy_baseline_subjects_exchange ON legacy_baseline_subjects (exchange_id);
CREATE INDEX IF NOT EXISTS ix_pools_exchange_id ON pools (exchange_id);
CREATE INDEX IF NOT EXISTS ix_pool_managers_exchange_id ON pool_managers (exchange_id);
CREATE VIEW IF NOT EXISTS exchange_sync_status AS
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
	d.legacy_adopted_block AS legacy_baseline_block,
	d.legacy_adopted_hash AS legacy_baseline_hash,
	d.legacy_adopted_source AS legacy_baseline_source,
	d.legacy_baseline_verification AS legacy_baseline_verification,
	COALESCE(d.legacy_baseline_invalidated, 0) AS legacy_baseline_invalidated,
	CASE WHEN e.active = 1 AND d.legacy_adopted_block IS NULL
		AND EXISTS (SELECT 1 FROM legacy_exchange_sync_evidence ev
			WHERE ev.exchange_id = e.id AND ev.resolution_state = 'unresolved')
		THEN 1 ELSE 0 END AS legacy_adoption_required,
	COALESCE(d.resolved_by_resnapshot, 0) AS resolved_by_resnapshot,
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
LEFT JOIN updater_run_registry r ON r.projection_key = 'pool-exchange:' || e.chain_id || ':' || e.id;
