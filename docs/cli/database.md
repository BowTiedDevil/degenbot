---
title: Database CLI Commands
category: cli
tags:
  - state-management
  - database
  - cli
related_files:
  - ../rust-cli.md
  - ../../src/degenbot/db/__init__.py
  - ../../src/degenbot/_ffi/db.pyi
complexity: standard
---

# Database CLI Commands

## Overview

The Database CLI provides commands for managing the SQLite database used by degenbot to store pool metadata, liquidity positions, Aave market data, and other blockchain-derived information. Commands are available for creating, upgrading, backing up, compacting, inspecting, healing, and resetting the database. The argv vocabulary is Rust-owned (ADR-051) — see the [Rust CLI page](../rust-cli.md).

Milestone-one updater durability is **accepted** (ADR-111/ADR-112): `database status` reports every
registered updater run through one read-only snapshot (no RPC, no maintenance hold), `database
upgrade` is the one fenced migration path, and `database clear-updater` acknowledges only the
records that declare it. Continuous updater sync is **unimplemented** milestone-two work. Evidence
map: [updater-durability-acceptance](../updater-durability-acceptance.md).

## Background: Database Architecture

### SQLite with Write-Ahead Logging (WAL)

Degenbot uses SQLite with **WAL mode** for improved concurrency and performance:

- **WAL mode**: Allows simultaneous reads and writes
- **Journal file**: Stores changes before committing to main database
- **Auto vacuum**: Enabled to reclaim free space automatically
- **Checkpointing**: WAL checkpoint performed before backups for consistency

### Database Schema

The database contains multiple tables organized by domain:

- **ERC20 tokens**: `erc20_tokens` - Token metadata for all tracked assets
- **Pools**: `pools` plus the family-specific V2/V3/V4 tables for pool metadata
- **Liquidity positions**: `liquidity_positions` and managed-pool position tables for tick-level data
- **Initialization maps**: `initialization_maps` for tick bitmaps
- **Aave V3**: `aave_v3_markets`, `aave_v3_assets`, `aave_v3_users`, position tables, and `aave_v3_contracts`
- **Exchanges**: `exchanges` for tracking active DEX deployments
- **Pool managers**: `pool_managers` for Uniswap V4 pool managers

The Rust `degenbot-db` crate owns the schema and its typed row representations. Python callers use the stable mirror in `src/degenbot/db/`; there is no Python ORM or session layer.

### Schema ownership (Rust-owned)

The database schema is **Rust-owned** (ADR-052, ADR-112). The current schema
revision is stamped in `_degenbot_db_schema_version`; a legacy
`alembic_version` table marks the file as Alembic-era. There is no in-tree
migration-script directory and no step the user must apply by hand.

**Ordinary opens never migrate.** An open of a Rust-owned file stamped behind
the running binary refuses with `MigrationRequired` (exit 69) and writes
nothing; a file stamped ahead of the binary refuses with `SchemaAhead`.
Schema application is the one explicit operation,
[`degenbot database upgrade`](#degenbot-database-upgrade), which runs under an
exclusive sibling `.maintenance.lock` fence. A legacy Alembic-era file is
healed out-of-place to the current Rust `SCHEMA_HEAD` (preserving the old file
as a `*.bak`) by the explicit `database heal` / `database upgrade` arms, not by
merely opening it. Both take that one global maintenance fence; heal holds
no lock of its own. See
[ADR-052](../adr/ADR-052-db-auto-upgrade-alembic-retirement.md) and
[ADR-112](../adr/ADR-112-updater-aware-database-interface.md) for the
supersession, refusal texts, and the maintenance fence.

## Commands

The command vocabulary is **Rust-owned**: [`degenbot-cli`](../../rust/crates/shells/degenbot-cli/src/argv.rs) declares it over `degenbot-cli-core`'s [database arms](../../rust/crates/shells/degenbot-cli-core/src/database.rs). The authoritative flag/exit-code reference is the [Rust CLI page](../rust-cli.md); the domain behaviour below is unchanged.

### `degenbot database backup`

Back up the database to a `.bak` file.

```bash
degenbot database backup
```

#### Behavior

1. **Take the backup hold**: acquires the source's `BackupGuard` — shared
   maintenance participation (`[database_path].maintenance.lock`) plus the
   backup-specific `[database_path].backup.lock` — for the copy's whole
   lifetime. A backup therefore coexists with readers and writers, is refused
   while exclusive maintenance holds the fence, and blocks maintenance while it
   runs; two backups of one source serialize on the backup lock.
2. **Pin one snapshot**: opens the read transaction that freezes the WAL
   snapshot, so the copy never restarts and writers keep committing.
3. **Create backup**: copies the pinned page image to `[database_path].bak`,
   verifies it with `PRAGMA integrity_check`, and publishes it with an atomic
   rename; a failed or aborted copy leaves the previous `.bak` in place.
4. **Report WAL growth**: the source WAL grows while the snapshot is pinned and
   the copy reports the growth alongside pages, bytes, and restarts.
5. **Confirmation**: prompts to overwrite an existing backup if found.

#### Example Usage

```bash
degenbot database backup
```

#### Backup File Location

The backup file is created in the same directory as the database with a `.bak` suffix:
- Database: `/path/to/database.db`
- Backup: `/path/to/database.db.bak`

### `degenbot database restore`

Restore a verified pre-upgrade backup onto the destination database (the v23
rollback path), or run recovery-only manifest recovery with
`--recover <path>`. The v24 contraction is irreversible to older binaries
(`SchemaAhead` refusal), so restoring the verified pre-upgrade backup is the
only rollback. The destination is fenced and never mutated before the source
backup is digest/schema verified and the Stage-B golden is derived.

```bash
# Normal rollback restore (required flags shown; --force skips confirmation).
degenbot database restore \
  --source /state/degenbot.db.bak \
  --destination /state/degenbot.db \
  --expect-sha256 <64-hex-digest> \
  --expect-schema-version 23 \
  --row-probe probes.json \
  --previous-binary /path/to/previous/degenbot \
  --force --json

# Recovery-only after ANY interrupted restore (new binary; never opens the schema).
degenbot database restore --recover /state/degenbot.db [--json]
```

#### Required flags (normal mode)

| Flag | Meaning |
|---|---|
| `--source <PATH>` | Verified pre-upgrade backup (the documented backup path). |
| `--destination <PATH>` | Destination database path (main database; its sidecars are handled with it). |
| `--expect-sha256 <HEX>` | Expected SHA-256 of the backup (64 hex characters). |
| `--expect-schema-version <N>` | Expected schema version stamped in the backup. |
| `--row-probe <JSON_OR_FILE>` | Stage-A read-only row expectation: inline JSON or a JSON file; repeatable; at least one required. Object shape `{"sql":"SELECT ...","expected":<json>}` (aliases `query`/`statement` and `expect`/`value`/`rows`); an array of objects is also accepted. |
| `--previous-binary <PATH>` | **REQUIRED** previous release binary for Stage-B validation and automatic golden derivation. Omitting it rejects before any prompt, staging, or destination mutation (nonzero exit); there is no unvalidated rollback mode. |

Optional: `--force` (skip the normal-mode confirmation prompt) and `--json`
(one deterministic JSON object on stdout). No `--status-golden` flag exists:
the canonical normalized Stage-B golden is derived automatically from a
manifest-free copy of the digest-verified backup source using the required
previous binary before any staging or destination mutation.

#### Behavior

1. **Validate and reject pre-mutation.** All required flags, the row-probe
   JSON, and `--previous-binary` are validated before any prompt, staging,
   or destination mutation; an unresolved sibling restore manifest refuses with
   `RecoveryRequired` (exit `69`).
2. **Fence both sides and stage the complete file set.** Acquires the source
   `BackupGuard` and the destination exclusive `MaintenanceGuard`; a live
   destination writer/participant is refused (`MaintenanceHeld`, nonzero) and
   the destination stays byte-identical. Copies the backup into a
   same-filesystem staging main + build file, fsyncs, verifies the expected
   digest, schema version, and `PRAGMA integrity_check` read-only.
3. **Derive the golden automatically.** Copies the digest-verified source to a
   manifest-free sibling, runs exactly
   `<previous-binary> --database <copy> database status`, canonicalizes the
   output (header path, snapshot/continuous/clear-ack/heartbeat times, health
   verdict line, fence device/inode and live fence health conditions become
   fixed placeholders while projection/cursor/continuous/run-record/
   disposition/footer fields stay exact), and removes the source copy. An
   active-run-record shape that cannot be normalized deterministically rejects
   before any staging/destination mutation with typed
   `RestoreUnsupportedValidation`.
4. **Write-ahead phase manifest, quarantine, publish.** Writes and fsyncs the
   durable sibling `<destination>.restore-manifest.json` before any destination
   mutation. Phases `STAGED -> QUARANTINING -> QUARANTINED -> PUBLISHING ->
   PUBLISHED -> VERIFIED -> COMMITTED` are recorded before their mutations.
   Original destination main + every sidecar (`-wal`, `-shm`, `-journal`, stale
   temp files) are renamed into a same-filesystem quarantine directory with
   digests recorded; nothing is deleted before validation succeeds. The staged
   file is renamed onto the destination and fsynced.
5. **Stage A and Stage B while the live destination remains fenced.** Stage A
   checks schema version, `PRAGMA integrity_check`, and ALL row probes on the
   published image with a raw read-only connection. Stage B copies the
   published image to a manifest-free disposable validation directory, runs the
   exact previous-binary status command on that copy, and compares exact exit
   code plus normalized deterministic fields against the derived golden. The
   live destination remains fenced, quarantined, and manifest-tracked
   (`PUBLISHED`) for both stages; the disposable copy never carries a manifest.
6. **Commit and clean up.** Only after both stages pass: manifest `VERIFIED`,
   then `COMMITTED`; delete quarantine and the complete staging/validation copy
   sets and directories first, fsync, remove the manifest last, fsync, release
   the fence. Success leaves the destination main at the backup digest and no
   `.restore-*` artifacts.
7. **Fail-closed validation hold.** Any Stage-A or Stage-B failure (including a
   wrong deterministic cursor/disposition field) exits nonzero, leaves the
   published image + manifest in `PUBLISHED` + quarantine intact, records no
   `VERIFIED`, and performs no automatic rollback. Normal open/commands then
   refuse with `RecoveryRequired` until the operator runs
   `database restore --recover <destination>`. Pre-publish failures
   auto-rollback via the manifest phase table: originals restored
   byte-for-byte, complete staging/validation artifacts and directories
   removed, manifest removed last; if rollback/cleanup itself fails the
   manifest and recovery copy are retained and reported.

#### Outcomes, JSON output, and exit codes

- **Success (text):** restore source/destination + digest/schema, Stage A
  (schema/integrity/row probes), Stage B (golden and validation exits), and
  cleanup/fence release lines.
- **Success (`--json`):** one deterministic JSON object with keys
  `command` (`"database restore"`), `outcome` (`"restored"`), `source`,
  `destination`, `backup_sha256`, `schema_version`, `stage_a` (`"passed"`),
  `stage_a_probes`, `stage_b` (`"passed"`), `golden_exit_code`,
  `stage_b_exit_code`, `normalized_golden`, `commit_phase` (`"VERIFIED->COMMITTED"`), `staging` (`"removed"`),
  `validation_copy` (`"removed"`), `quarantine` (`"removed"`), `manifest`
  (`"removed"`), `fence` (`"released"`).
- **Exit codes:** `0` success/`NoManifest` recovery; `1` missing/invalid flags
  (including omitted `--previous-binary`), declined prompt, digest/schema/
  Stage-A/Stage-B validation failure, recovery failure, or a retained
  `PUBLISHED` hold; `69` `RecoveryRequired` when an unresolved manifest
  blocks a normal open/command.

#### Recovery-only mode: `degenbot database restore --recover <PATH>`

Acquires the destination exclusive `MaintenanceGuard` and performs ONLY the
manifest phase-table recovery/roll-forward/cleanup — never a schema open or
fresh create. `<PATH>` is the destination database path (a sibling
`.restore-manifest.json` path is normalized to its database path). Idempotent outcomes: `no_manifest`, `rolled_back` (pre-commit
phases restore originals and clean complete staging/validation/quarantine/
directories), `completed_committed` (commit-point phases finish cleanup and
keep the published image). It exits nonzero on failure with the manifest and
recovery copy retained. `--recover` is mutually exclusive with normal restore
flags and never prompts; `--json` emits `command`, `outcome`, `destination`,
`manifest_path`, `manifest` (`"removed"` or `"absent"`), and `fence`
(`"released"`).

#### Launcher guard and old-binary ordering

- The canonical launcher (`run_bot.sh`) refuses **any** old/new-driver launch
  whose resolved database path has a sibling `.restore-manifest.json`
  (checking passthrough `--database`, `DEGENBOT_DB_PATH`, or the typed config)
  with a `RecoveryRequired` error naming the path and the recovery command.
- The new binary's normal opens and normal `database` commands (and the
  database-backed command groups through their schema-gated opens) refuse an
  unresolved manifest with `RecoveryRequired` (exit `69`), before any fresh
  create, write, or schema open.
- The previous release binary may run ONLY against the manifest-free disposable
  Stage-B validation copy (or the manifest-free golden source copy) that
  `database restore` creates; never against the live destination while the
  restore manifest exists.

#### Restore runbook and operator checklist

**Owner:** the database/state owner (the `degenbot-db` restore core plus the
console operator) executes rollback; the upgrade owner records the backup path
and digest before upgrading. Keep the **new binary** available until recovery
removes the manifest.

Checklist:

1. Stop every bot/writer and confirm no live participant holds the destination
   fence. Keep the verified pre-upgrade backup path and its SHA-256 digest
   (`degenbot database backup` writes `<database>.db.bak`).
2. Run normal restore with the new binary, passing `--source`,
   `--destination`, `--expect-sha256`, `--expect-schema-version`,
   `--row-probe` (at least one Stage-A expectation), and the REQUIRED
   `--previous-binary` path. Use `--json` for machine consumption; confirm
   interactively or pass `--force`.
3. On success (`restored`), verify the printed Stage A/Stage B/cleanup lines
   and that no `.restore-*` artifacts remain beside the destination.
4. On ANY failure or interruption, do **not** start any bot or previous binary
   and do **not** delete `.restore-manifest.json` or `.restore-quarantine`
   manually. Run the NEW binary:
   `degenbot database restore --recover <destination>`. Repeat until it
   reports `rolled_back` or `completed_committed`, then confirm the manifest is
   gone before any old-binary invocation or normal open.
5. If recovery itself fails, leave the manifest/quarantine intact and rerun
   `--recover`; the retained manifest names the recovery path. Only after the
   manifest is removed is the destination authoritative (restored originals on
   rollback, published image on committed cleanup).
6. The previous binary is used only by `database restore` on its disposable
   manifest-free validation copy. The external launcher guard must stay in
   place while any manifest exists; never invoke a previous binary directly
   against a path carrying one.

### `degenbot database reset`

Remove and recreate the database with an empty schema.

```bash
degenbot database reset
```

#### Behavior

1. **Confirmation**: Prompts user to confirm deletion
2. **Remove database**: Deletes the existing database file
3. **Create new database**: Initializes with current schema
4. **Configure SQLite**: Sets WAL mode, auto vacuum, and creates all tables
5. **Stamp schema version**: Writes `_degenbot_db_schema_version` at the Rust `SCHEMA_HEAD`
6. **Initial vacuum**: Performs VACUUM to optimize storage

#### Example Usage

```bash
degenbot database reset
```

### `degenbot database upgrade`

Apply the pending Rust schema steps to the database — the one explicit schema
application (ADR-112 D11/D13). Prompts unless `--force`.

```bash
degenbot database upgrade --force
```

#### Behavior

1. **Acquire the maintenance fence**: takes the exclusive sibling
   `[database_path].maintenance.lock`. A concurrent holder is refused with a
   typed contention error (`another maintenance operation holds …`) rather
   than waited out or raced; the lock file is created if absent and never
   unlinked.
2. **Shape-preflight before trusting the stamp.** A Rust-owned database whose
   actual tables/columns/view/indexes match the verified current target is
   a true no-op (no writes, no re-stamp). A well-formed Rust-owned database
   stamped behind the binary applies the pending steps in order (each its own
   transaction; a failed step rolls back to the last-good stamp). A recognized
   legacy/pre-v24 shape mismatch — notably the baseline bare-stamped v23 over a
   v22-shaped database whose `exchange_scan_frontiers` is absent — routes through
   the shared maintenance-fenced full target transformation: absent frontier is
   treated as absent frontier, legacy claims/frontiers backfill
   `exchange_discovery_state`, `discovered` cursor state rewrites to `pending`,
   legacy objects contract, claims/data/FKs are preserved (verified by
   `PRAGMA foreign_key_check` and the status view), and the v24 stamp is written
   last. An empty file is created fresh at the current schema, and a legacy
   `alembic_version`-marked file is healed out-of-place (preserving the old
   file as `*.bak`).
3. **Refuse a malformed or foreign shape without mutation.** A foreign
   `SQLite` file is never adopted (`UnrecognizedSchema` / foreign refusal). A
   current-stamped or unrecognized shape that matches neither the target nor a
   recognized legacy shape returns typed `SchemaShapeMismatch` (exit 1) and
   leaves the stamp/schema untouched. The documented repair path is to restore
   the verified pre-upgrade backup, then rerun `database upgrade` (or
   `database heal` for a recognized legacy shape).

**Schema v25 legacy adoption surface (ADR-119 amendment 2026-12-16).** The v25
step upgrades the v24 target with the legacy adoption baseline/provenance,
preservation staging, and resolution/invalidation state. For a pre-existing
v24 file it creates the new surface without losing discovery or cursor rows;
for a v23 file the v24 step preserves the legacy exchange marker, discovery
claim/frontier, and cursor provenance in the staging relation before the
legacy columns/table are dropped, and v25 owns the adoption surface. Migration
never seeds `pool_sync_cursors`, never writes `legacy_adopted_block`/
`legacy_adopted_hash`, and never certifies discovery or a genesis claim; an
active exchange with preserved unadopted evidence and no valid baseline
surfaces `legacy_adoption_required`, and an adopted-but-invalidated baseline
surfaces `legacy_baseline_invalidated`. Recovery is
`degenbot pool adopt-legacy --resnapshot-unresolved`, never manual SQLite
surgery. On a pre-existing v24 file the v25 step records the unresolved
`legacy_adoption_required` disposition only for active exchanges with subjects,
no baseline/claim/frontier, no live/ready cursors, and surviving evidence of
prior legacy/fixed-pin state; a brand-new never-scanned all-pending exchange
and an active exchange with authoritative ready cursors/discovery facts are not
flagged.

Take a backup (`degenbot database backup`) first when the upgrade matters: the
operation does not take one automatically, and rollback is restoring that
backup.

### `degenbot database migrate-pool-sync`

Classify an exchange's legacy per-pool sync rows and migrate them to the
coordinator's per-pool cursor vocabulary. The command stays **local/offline**
(no RPC).

#### Behavior

- It never carries legacy adoption state across the migration: an exchange
  carrying legacy adoption staging evidence, an adopted legacy baseline or
  provenance membership, an invalidation state, or a resolution state is
  **refused** with a typed error naming the exchange, directing the operator to
  `degenbot pool adopt-legacy` (unadopted/staged evidence) or
  `degenbot pool adopt-legacy --resnapshot-unresolved` (invalidated/adopted/
  resolved state) as applicable, and writing **zero cursors**. `--dry-run` and
  apply refuse identically; contract tests cover adopted and invalidated
  fixtures (ADR-119 W5).
- It never seeds cursors from an exchange marker, never fabricates a legacy
  baseline, and never drops or rewrites legacy adoption facts. Legacy evidence
  belongs to the explicit `degenbot pool adopt-legacy` door, not to this
  migration.

### `degenbot database cutover`

Shape-preflighted one-way ownership conversion into the current Rust target
(ADR-010). Prompts unless `--force`; `--dry-run` preflights and writes nothing.

```bash
degenbot database cutover --dry-run
degenbot database cutover --force
```

#### Behavior

1. **Preflight the shape before prompting or writing**: a verified current
   target Rust-owned DB is a true no-op (`already Rust-owned`, no re-stamp); a
   well-formed Rust-owned DB stamped behind the binary refuses
   `MigrationRequired` (exit 69) and leaves schema/stamp/legacy objects
   unchanged — run `degenbot database upgrade`; a recognized legacy-shaped
   Rust-owned mismatch is reported as a shape repair; malformed/unrecognized
   shapes refuse typed `SchemaShapeMismatch` (exit 1) without stamp mutation; a
   fresh/empty file is refused as nothing to do; a foreign file is refused.
2. **Transform under the maintenance fence**: LegacyAlembic conversion and a
   recognized legacy-shaped mismatch route through the shared full target
   transformation in one atomic transaction (discovery backfill from
   claims/frontiers, pending cursor rewrite, legacy contraction, status
   view/indexes, target-shape and count/FK/view verification) and write the v24
   stamp last inside that transaction. A failure rolls back to the original
   marker/schema/stamp and leaves the original file un-stamped.
3. **Refuse bare stamps**: a fresh standalone file is never bare-restamped.

### `degenbot database heal`

Out-of-place dump-and-restore rebuild into the current Rust target (ADR-011),
under the exclusive sibling `.maintenance.lock`. Prompts unless `--force`;
`--dry-run` writes nothing.

```bash
degenbot database heal --dry-run
degenbot database heal --force
```

#### Behavior

1. **Shape-preflight the source**: a verified current target is a no-op (no
   copy, no `*.bak`); a well-formed Rust-owned database stamped behind refuses
   `MigrationRequired` (exit 69) without writes; a recognized legacy-shaped
   Rust-owned mismatch is repaired; a malformed current-stamped shape refuses
   `SchemaShapeMismatch` without writes; a foreign file refuses.
2. **Legacy transformation before verification**: the fresh target is built
   without stamping; rows are copied through the column mapping with
   `pool_sync_cursors.state` `discovered` rewritten to `pending`;
   `exchange_discovery_state` is derived from old claims/frontiers
   (frontier-only, claim-only, both, neither, and an absent frontier table
   treated as no frontier); existing discovery rows are preserved.
3. **Verify before stamping**: per-table transformed counts, foreign-key
   integrity, and the `exchange_sync_status` view are verified; only then is
   the v24 stamp written into the temp database, which is atomically swapped
   into place with the old database preserved as `*.bak`.

### `degenbot database compact`

Compact the database to reclaim free space.

```bash
degenbot database compact
```

#### Behavior

1. **Acquire the maintenance fence**: takes the exclusive sibling
   `[database_path].maintenance.lock`, so no reader, writer, backup, or other
   maintenance operation is active while the file is rebuilt.
2. **Connect to database**: Opens SQLite connection
3. **Run VACUUM**: Rebuilds database file, removing free space and defragmenting
4. **Log completion**: Records compaction completion in logs

An in-memory database (`:memory:`) takes the in-memory hold instead: no lock
file is created and the compaction is the documented no-op.

#### Example Usage

```bash
degenbot database compact
```

#### When to Use

Use after large deletions, before backups, or when database has grown significantly with many deletions.

### `degenbot database clear-updater`

Acknowledge a blocked updater run record so the next acquisition is admitted
(ADR-112 D10). Never an automatic takeover: stop the old process first.

```bash
degenbot database clear-updater --projection aave-market:1
degenbot database clear-updater --projection pool-exchange:8453:1 --reason "stopped the old process"
```

#### Behavior

1. **Resolve the projection** the `--projection` key names on the configured
   canonical database: `aave-market:<id>` or
   `pool-exchange:<chain>:<exchange>`. Any other spelling is refused as an
   invalid argument before any fence is taken.
2. **Hand the clear to the run registry**, whose `acknowledge_updater` owns the
   whole guarded operation: it acquires the exclusive sibling
   `[database_path].maintenance.lock` BEFORE reading the record, so no reader,
   writer, backup, or other maintenance operation is active while the clear
   runs (a live holder refuses the command with the typed contention error),
   opens the database for writes, and reads the current record under that hold.
3. **Acknowledge the version it read**: the expected-version compare-and-swap
   carries the `clear-updater` declared clear, the operator's `--reason`
   (default: `operator cleared the updater record`), and the current timestamp,
   so a clear can never acknowledge blind.
4. **Reconcile the fence and write the acknowledgement**, both owned by the
   registry: a missing lock file is recreated, a foreign device+inode is
   re-recorded without replacing the file, and an intact fence is acknowledged
   untouched. The acknowledgement pins the `record_version` it produces.
5. **Report** the acknowledgement: the projection, the pinned record version, the
   acknowledged record's origin (`run_owned` or `diagnostic`), the predecessor run
   it names, the fence identity, and the recorded reason.

A record that stores a mode no run this binary can advance under — a row a
pre-cutover binary wrote — is acknowledged on the operator's word, whatever its
disposition and declared clear: such a record declares nothing a run can honour,
and the clear is the only remedy it admits. The acknowledgement never rewrites
the stored mode, and it is what admits the next acquisition after the clear.

An absent lock file never authorizes a clear on its own: the record's
`InterventionRequired` disposition still refuses any acquisition. Every later
record write of either origin increments `record_version` and invalidates the
acknowledgement, so the same record needs the clear again — and rerunning this
command acknowledges the new version.

#### Refusals

A record that needs no clear (`NothingToClear`), a record whose outcome declares
a different administrative clear (`ClearMismatch` — an `aave` reset record needs
`degenbot aave reset`, which writes that acknowledgement inside its own purge
transaction), a projection with no record, and a record that moved between the
read and the write (`RecordChanged`, exit `75`) are all refused loudly, and the
record is left exactly as the read found it.

The refusals keep the family that answered them: a held maintenance fence or an
unreadable database is a database failure, while every record-level refusal above
is a coordination failure. The registry's staged clear carries that split in its
own error type, so a refusal reads the same through this command as it would
stage by stage.

### `degenbot database status`

The read-only updater status snapshot (ADR-112 D11): what every registered
projection's cursor says, what its discovery/liquidity summary says, what its
current run record says, and what its fence says, in one report.

```bash
degenbot database status [--json]
```

| Flag | Meaning |
|---|---|
| `--json` | Emit one deterministic JSON object on one line covering configured entries and explicit orphan registry entries; text output is the default. |

#### Behavior

1. **Take shared maintenance participation and the ordinary schema gate.** The
   report is a read like any other: an exclusive maintenance operation refuses
   it (`MaintenanceHeld`) instead of racing it, an unmigrated file refuses
   `MigrationRequired` (exit `69`), and a foreign `SQLite` file is refused. It
   never takes the exclusive maintenance hold, so it cannot interrupt a fleet.
2. **Read one snapshot.** One query-only transaction covers the registry
   (`updater_run_registry`), the projection rows (`aave_v3_markets`,
   configuration-only `exchanges`), and the derived `exchange_sync_status`
   view, with each scope's fence probe taken beside it. A projection's own row
   is authoritative for its cursor and continuous eligibility; the registry row
   is the run's record. A registry record whose projection row or exchange
   configuration row is gone is still reported as an orphan so an intervention
   cannot hide.
3. **Compose pool-exchange status from the view, not an inner join.** Every
   configured exchange appears once with its real discovery-state classification
   from the total ordered table in ADR-119 W11
   (`legacy_baseline_invalidated`, `legacy_adoption_required`, `baseline_scanned`,
   `claim_baseline`, `baseline_only`, `resolved_by_resnapshot`, `scanned`,
   `claim_only`, `frontier_unavailable`, `never_scanned`), plus the independent
   legacy/discovery fields,
   per-pool counts, missing-cursor count, and sticky coverage/snapshot floors —
   including a configured exchange that has never run (run fields null,
   `run_health` `not_applicable`). An orphan registry entry preserves its run
   identity, lifecycle, stop reason, disposition, and fence health while its
   discovery/liquidity fields are null/unknown and its text says
   `exchange configuration missing (orphan run)`. The inner-join view is never
   the supervision source.
4. **Acquire no chain observation.** The capability has no provider to call, so
   the report issues no RPC. Health is derived from the fence probe and the
   record's own heartbeat for pool-exchange and Aave projections alike:
   `RunRecord::health(probe, None, now_ms)` is used and cursor lag is never
   judged (the observation-backed read sessions keep their cursor-based Aave
   health separately). A legacy or stale inherited registry cursor never makes a
   pool exchange report `lagging`; genuine liquidity lag is visible only in the
   per-pool counts and coverage floor.
5. **Render** one block per projection: the `ProjectionId` and registered
   identity, the pool-exchange discovery/liquidity lines when applicable, the
   cursor (origin, block, hash), continuous eligibility with the finalized
   observation and time that produced it, the run record (lifecycle,
   disposition, stop reason, `record_version`, origin, and the mode it stores),
   the refused target spec/family, the pending operator action, the predecessor `RunId` and
   `superseded_origin`, the declared administrative clear, the pinned `clear_ack`,
   the recovery evidence usage, the last error, and the fence-derived health.
6. **Exit its most severe outstanding disposition** through the same table as
   every other arm: `0` clean, `75` retryable, `64` operator action required, `69`
   intervention required. Text and `--json` use the same folded disposition and
   exit code.

#### JSON schema

`--json` emits one deterministic line (keys sorted, entries ordered by
projection family). Top-level keys are `command` (`"database status"`),
`path`, `snapshot_at_ms`, `projections`, `records`, `disposition`
(string or `null` when no record exists), and `entries`.

Each entry carries:

- Projection identity: `projection_key`, `family` (`aave_market` or
  `pool_exchange`), `orphan`, `chain_id`, `exchange_id`, `market_id`,
  `name`, `active`.
- Discovery/liquidity (pool exchanges; all `null` for Aave and orphans):
  `discovery_state`, `discovery_state_present`, `discovery_from_genesis`,
  `discovery_scanned`, `discovery_scanned_block`, `discovery_scanned_hash`,
  `discovery_origin`, `legacy_baseline_block`, `legacy_baseline_hash`,
  `legacy_baseline_source`, `legacy_baseline_verification`,
  `legacy_baseline_invalidated`, `legacy_adoption_required`,
  `resolved_by_resnapshot`, `baseline_covered`,
  `total_pools`, `pending_pools`,
  `missing_cursor_pools`, `snapshotting_pools`, `catching_up_pools`,
  `ready_pools`, `resnapshot_required_pools`, `incomplete_pools`,
  `liquidity_coverage_floor`, `snapshot_floor`.
- Cursor/continuous (Aave rows; `null` for pool exchanges and orphans):
  `cursor_origin`, `cursor_block`, `cursor_hash`,
  `continuous_eligibility`, `continuous_observed_finalized`,
  `continuous_observed_at_ms`, `continuous_evidence`.
- Run and health: `run` (`null` when no record, otherwise the full stored
  record including `run_id`, `writer_epoch`, `process_id`,
  `record_origin`, `fence_device`/`fence_inode`, `record_version`,
  lifecycle, stop reason, disposition, observed head/finalized, cursor mirror,
  timestamps, error, predecessor, and clear satisfaction), `run_health`
  (`not_applicable|live|stale|compromised|lagging`; never `lagging` for pool
  or Aave reads here), flattened `run_id`, `writer_epoch`, `process_id`,
  `record_origin`, `fence_device`, `fence_inode`, `record_version`,
  `run_lifecycle`, `run_mode`, `run_observed_head`, `run_stop_reason`,
  `run_disposition`, `run_heartbeat_at_ms`, `run_started_at_ms`,
  `run_last_error`, `supervisor_disposition`, `heartbeat_age_ms`,
  `fence_state`, `fence_probe_device`, and `fence_probe_inode`.

For `claim_only`, `discovery_from_genesis` is `true`, `discovery_scanned` is
`false`, and the scanned block/hash/origin fields are `null`. The independent
legacy fields report baseline provenance/facts regardless of classification:
`legacy_baseline_block`/`legacy_baseline_hash` are null when no baseline,
`legacy_baseline_source` is `v25_staging`, `legacy_backup`,
`operator_attestation`, or null, `legacy_baseline_verification` is the stored
six-value verification result (only `verified` at baseline creation, `mismatch`
on durable invalidation, null without a baseline), `legacy_baseline_invalidated`,
`legacy_adoption_required`, and `resolved_by_resnapshot` are booleans, and
`baseline_covered` is the ADR-120 stored forward-complete predicate for this
read-only surface (false for `legacy_baseline_invalidated`/
`legacy_adoption_required`). Read-only status performs no RPC, so "verified
legacy baseline" means the durable baseline's stored
`legacy_baseline_verification = verified` and not durably invalidated; it does
not assert target/head reach or live canonical re-verification (those belong to
coordinator/run reports, ADR-120 R3/R5). A legacy baseline
never sets `discovery_from_genesis`; a baseline-anchored scan records its real
non-genesis origin (`windowed`). An orphan entry
has `orphan: true`, parsed `chain_id`/`exchange_id` when available, null
discovery/liquidity fields, and all run/disposition/health fields preserved.

#### What the report will not overstate

- `not_evaluated` is reported as never evaluated, never as eligible.
- A stored eligibility claim whose finalized height or time is missing renders as
  `unavailable` with the reason, never as eligible.
- A `live` verdict names the fence and heartbeat it rests on and states that the
  cursor lag was not evaluated.
- A claim-only discovery row renders `from genesis: yes; scan frontier
  unavailable (claim retained)` and is never reported as `never scanned`.
- A legacy adoption baseline renders `legacy baseline at block N` and is never
  reported as genesis coverage: it never sets `covered_from_genesis=1` and a
  baseline-only or baseline+scanned row renders `from genesis: no` unless an
  independent genesis claim coexists (`claim_baseline`). `baseline_covered=true`
  in this read-only report is the stored forward-completeness fact from the
  baseline floor through the stored scan frontier — not block-0 coverage, not
  liquidity completeness, and not a live chain verification or target/head
  claim (coordinator/run reports perform live canonical re-verification and
  target/head reach).
- `legacy_adoption_required` and `legacy_baseline_invalidated` outrank every
  frontier classification (including `frontier_unavailable`) and render the
  actionable command (`degenbot pool adopt-legacy` or
  `degenbot pool adopt-legacy --resnapshot-unresolved`); `resolved_by_resnapshot`
  outranks the frontier categories so the durable resolution stays observable
  even when an independent frontier/claim was preserved.
- A configured exchange that has never run still reports real discovery and
  liquidity data with `run: none` / `run_health: not_applicable`.
- A record whose declared clear is acknowledged at its current `record_version`
  still reports its own disposition, but it no longer blocks the next
  acquisition, so it does not raise the report's exit code. Every later record
  write invalidates that acknowledgement and the block returns.
- A row a pre-cutover binary wrote renders the mode it stores, as-is, marked
  `(historical)` (for example `mode backfill (historical)`): one such row never
  refuses the cross-family report, and the marking is why no run advances under
  it. The mode a run stores is never rewritten by a read.

Example output:

```text
Updater status for /state/degenbot.db: 3 projection(s), 2 with a run record; snapshot at 1767225600000 ms.
aave-market:1 (AaveV3 Ethereum, chain 1, active)
  cursor: origin forward, block 23100000, hash 0x9f...
  continuous eligibility: eligible (observed finalized 23099990 at 1767225500000 ms)
  record: lifecycle stopped, disposition intervention_required, stop reason finalized_unsupported, version 4, origin run_owned, mode continuous
  refused request: target "finalized", family "aave"
  predecessor: runid-0000000017d1a0c3 (superseded run_owned)
  declared clear: clear-updater (degenbot database clear-updater --projection aave-market:1)
  health: not applicable (no active run)
pool-exchange:1:3 (uniswap_v3, chain 1, active)
  discovery:  scanned through 100 (genesis, from genesis: yes)
  liquidity:  1 ready, 0 catching up, 0 pending, 0 snapshotting, 0 resnapshot required, 0 missing cursor, incomplete 0, coverage floor 100
  cursor: origin unclassified, block none, hash none
  continuous eligibility: not_evaluated (no continuous evaluation recorded)
  record: none
  health: not applicable (no run record)
pool-exchange:1:4 (no projection row; exchange configuration missing (orphan run))
  discovery:  unavailable (exchange configuration missing (orphan run))
  liquidity:  unavailable (exchange configuration missing (orphan run))
  cursor: none (no projection row)
  continuous eligibility: none (no projection row)
  record: lifecycle stopped, disposition intervention_required, stop reason reset_required, version 3, origin run_owned, mode continuous
  declared clear: pool reset (degenbot pool reset)
  health: not applicable (no active run)
Most severe outstanding disposition: intervention_required (2 record(s)).
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
```

#### When to Use

As a supervisor's poll and an operator's first look after a stop: it answers what
is registered, where each projection stands, why its last run stopped, what clear
it declares, and whether its fence is intact — without a write, a lock hold, or
an RPC call. Use `degenbot pool status --chain <CHAIN>` when you want only one
chain's pool exchanges with their three discovery/liquidity/run groups.

## Database Initialization

When a new database is created (via `reset` or programmatically), the Rust
`degenbot-db` core performs the same steps the Python path once did, with no
Alembic stamp:

1. Create/connect the SQLite file.
2. Enable WAL journal mode for concurrent reads/writes.
3. Enable `auto_vacuum=FULL` to reclaim space.
4. Create every table at the current Rust `SCHEMA_HEAD`.
5. `VACUUM` once for a compact initial file.
6. Stamp `_degenbot_db_schema_version` with `SCHEMA_HEAD`.

The stable Python mirror in
[`src/degenbot/db/__init__.py`](../../src/degenbot/db/__init__.py)
delegates to the same Rust ops over the `degenbot._ffi.db_*` seam.

## Database Schema Changes

### Explicit, fenced schema application (Rust-owned)

Schema changes are Rust-owned (ADR-052 D2 as amended, ADR-112 D11/D12). A binary
whose `RUST_SCHEMA_VERSION` is ahead of the file's stamp does **not** apply
anything at open: the open refuses `MigrationRequired` carrying both versions
and writes nothing. The pending embedded `ALTER` steps apply strictly in order
under `degenbot database upgrade` (each step in its own transaction; a failed
step rolls back to the last-good stamp and refuses loudly). A file stamped
**newer** than the running binary is refused (`schema N > binary M`), so an old
reader never silently misreads a new database. There is no Alembic revision to
generate and no separate migration script to run: the console verb is the one
entry point.

## Configuration

The database path is configured via settings:

```python
# From degenbot.config.settings
settings.database.path  # pathlib.Path to database file
```

Default database location depends on the platform and configuration.

## Error Handling

**BackupExists**: Raised when backup file already exists. User can choose to overwrite or abort.

**Schema newer than the binary**: The open refuses with "the binary is older
than the database (schema N > binary M)" — upgrade the binary, never the file.

**Schema behind the binary** (`MigrationRequired`, exit 69): the open refuses and
writes nothing. Run `degenbot database upgrade` — the explicit, fenced
application.

**Schema shape mismatch** (`SchemaShapeMismatch`): the file's stamp is not
trusted over incompatible actual objects. Nothing is written; restore the
verified pre-upgrade backup via `degenbot database restore`, then run
`degenbot database upgrade` (or `degenbot database heal` for a recognized
legacy/pre-v24 shape).

**Unresolved restore manifest** (`RecoveryRequired`, exit 69): an interrupted
`database restore` left a sibling `.restore-manifest.json`. Normal opens and
commands refuse instead of fresh-creating or opening the destination; run
`degenbot database restore --recover <destination>` with the new binary before
any other open or any previous-binary invocation.

**Maintenance contention**: the sibling `[database_path].maintenance.lock`
is the one global fence. Exclusive maintenance (`compact`, `cutover`, `heal`,
`upgrade`, `restore`/`restore --recover`, and reset) holds it exclusively: it refuses a second maintenance
operation and every participant — read sessions, metadata writers, backups —
with the typed contention error (`another maintenance operation holds …`,
naming the held fence). A backup holds the fence shared: it refuses exclusive
maintenance while it runs and is refused by it. Resolve the other operation
and rerun; nothing was migrated, swapped, or published. Heal takes this one
global fence and holds no lock of its own.

A stale Alembic-era file is healed by `database heal` or `database upgrade`
(ADR-052 D1), never by an ordinary open.

## Related Functions

### Database operations and typed reads

The stable Python mirror in [`src/degenbot/db/__init__.py`](../../src/degenbot/db/__init__.py) is a thin delegation to the Rust `degenbot-db` operations:

- `db_backup_database(src, dst)` - Create an online backup of a database
- `db_compact_database(path)` - Reclaim free space with `VACUUM`
- `db_heal_database(path)` - Perform an out-of-place dump-and-restore rebuild (ADR-011)
- `db_upgrade_database(path)` - The explicit, maintenance-fenced schema upgrade;
  returns `"already_current"`, `"migrated"`, `"created_fresh"`, or `"healed_legacy"`
- `db_inspect_schema_state(path)` - Inspect schema ownership without writing

Database creation has no Python mirror entry: the Rust `degenbot-db` core
materialises the parent directory, the file, and the schema on first open, so
an operator points the bot at the resolved `settings.database.path` (see
[Configuration](#configuration)) and reads the result with
`db_inspect_schema_state(path)` or `degenbot database inspect`. There is no
Python function to call to create the file.

For a typed read, open one `DatabaseChainReader` over the file and ask it for
the row. The result is a Rust-backed row, not an ORM instance:

```python
from degenbot.config import resolve_http_rpc_uri
from degenbot.db import DatabaseChainReader, db_inspect_schema_state

schema_state = db_inspect_schema_state(database_path)
reader = DatabaseChainReader(database_path, chain_id, resolve_http_rpc_uri(chain_id))
pool_row = reader.get_pool_row(pool_address)
```

There is no `bot.db()` session API. The database schema upgrades itself at
open, and the `degenbot.db` mirror is the only supported Python database
interface.

### Chain-wide row reads

Every row read belongs to one chain, and every row read is answered from one
read session, so the reader is constructed once per chain rather than once per
row (ADR-112 D3/D4; M1.7f):

```python
from pathlib import Path

from degenbot.config import resolve_chain_id, resolve_http_rpc_uri
from degenbot.db import DatabaseChainReader

reader = DatabaseChainReader(
    Path("bot.db"),
    resolve_chain_id(),
    resolve_http_rpc_uri(resolve_chain_id()),
)
catalog = reader.get_token_catalog()
```

Construction acquires ONE chain observation (the latest/finalized pair) from
`rpc_url` before the database is opened — no RPC runs inside a `SQLite`
transaction — and every later call reuses that observation instead of minting
one per read. A build carrying no `rpc` feature refuses loudly instead of
fabricating a chain head, and an unopenable database reports its open with the
path named.

Each method opens one read session over a chain-only scope, so the answer is one
coherent cut and the session's shared maintenance participation excludes
maintenance for its lifetime:

| Method | Answer |
| --- | --- |
| `get_discovery_rows()` | every candidate pool: the V2/V3 rows (ascending `pools.id`) then the V4 rows (ascending `managed_pools.id`), each carrying its family's detail columns |
| `get_token_catalog()` | `{"token_ids": {checksummed_address: id}, "native_sentinel_ids": [id, ...]}` — the chain's token rows, the address index over them, and its protocol-sentinel rows (V4 `address(0)`, Curve all-Es) as DISTINCT ids in protocol order (ADR-097 D4), all from one cut |
| `get_graph_edition()` | `(v2v3_count, v2v3_max_id, v4_count, v4_max_id)` for the chain, the managed-pool half scoped through its pool manager's chain |
| `get_exchange(exchange_id)` | the typed `ExchangeRow`, or `None` — an id that resolves a row on another chain is not this chain's exchange |
| `get_exchange_by_name(name)` | the chain's typed `ExchangeRow` under that name, or `None` |
| `get_pool_row(address)` | the typed `LiquidityPoolRow` stored at the address on this chain, or `None`; the address is normalized at the boundary |

There is no per-field raw read beside these: callers use the reader, and the
row shapes it returns are the mirror's own (`DiscoveryPoolRow`,
`ExchangeRow`, `LiquidityPoolRow`). Pathfinding and discovery both resolve
through it — an empty boundary-token input opens no database and dials no
endpoint, and a nonempty one resolves the ERC-20 ids and the native sentinels
from ONE catalog so the two arms cannot come from different cuts.

### Typed read sessions and coherent aggregates

A multi-fact read goes through a closure-scoped read session rather than a
sequence of independent calls (ADR-112 D3/D4). The session holds one SQLite
read transaction for its whole lifetime and a policy decides what the scope
must prove before any row reaches it:

- **Observe** returns coherent data plus status without an availability
  requirement. This is what position inspection uses; a stale projection is
  reported, never refused.
- **RequireCurrent** admits only a following, live scope.
- **RequireFinalized** admits only state at or below the actual finalized
  watermark.

Related facts whose separate reads would be unsafe come back as one typed
aggregate per session: a pool's liquidity map with its update stamp, a chain's
token catalog, a path graph with its candidate-token set, and — for Aave — a
market's read population (`users_with_debt`, `oracle_address`,
`asset_addresses`) and one account's whole read (`collateral`, `debt`,
`collateral_config`). The chain evidence a policy judges against is acquired
by the caller before the transaction opens, so no RPC runs inside SQLite.

The address-keyed position read keeps the same participation contract. A
file-backed position read holds shared maintenance participation for its whole
closure, so an exclusive maintenance operation (`compact`, `cutover`, `heal`,
`upgrade`, and reset) refuses it with the typed contention error instead of
reshaping a file a reader is mid-cut on. An in-memory handle has no file
identity to fence or join: its exploratory position read is unchanged, and its
current read still fails closed (`UntrackedHandle`) because no run record or
projection fence exists to admit it against.

One read is database-wide rather than scope-keyed and takes no observation at
all: `degenbot_db::read_updater_status` answers every registered projection's
status — its authoritative cursor row, its current run record, and the health
its fence probe derives — from ONE query-only transaction under shared
maintenance participation. Because it takes no chain observation it issues no
RPC and judges no cursor lag, and because it never takes the exclusive
maintenance hold a running fleet can keep serving writes while a supervisor
polls it. `degenbot database status` is its console surface.

The Python Aave position reader is that seam's first consumer:

```python
from pathlib import Path

from degenbot.aave.analysis.orchestrator import DatabasePositionQuery
from degenbot.config import (
    resolve_chain_id,
    resolve_database_path,
    resolve_http_rpc_uri,
)

query = DatabasePositionQuery(
    Path(resolve_database_path()),
    resolve_http_rpc_uri(resolve_chain_id()),
)
market = query.get_market_snapshot(market_id, limit=100)
account = query.get_account(market_id, market["users_with_debt"][0]["id"])
```

Construction acquires one chain observation from `rpc_url` before the database
is opened and keeps it for every later call, so a query is one observation and
one `Observe` session per aggregate. `get_account` returns `None` for a user id
the market does not hold — including one that belongs to another market on the
same database. There are no independent per-field read methods.

### Pool snapshots read one chain family at a time

A pool snapshot spans **every** pool-exchange writer scope on one chain, so it
cannot be a single-scope read: no exchange id names the family, and inventing
one would fabricate a fence no updater ever holds. The reader therefore opens a
read-only chain-family session (`PoolChainScope { database, chain_id, family }`)
instead of a `ProjectionId` scope. That session holds shared maintenance
participation, one SQLite read transaction, and the caller's chain observation —
and nothing else: no run-registry status, no `RequireCurrent` or
`RequireFinalized` admission, no writer acquisition, no raw connection. The
scope is not a projection family, is not accepted by a writer or a registry
record, and cannot mint a current or finalized proof.

The Python snapshot source is that seam's consumer:

```python
from pathlib import Path

from degenbot.config import resolve_chain_id
from degenbot.uniswap.v3_snapshot import DatabaseSnapshot

# Construction stays lazy and chain-configured: the Rust handle (and its one
# chain observation) opens on the first read, over the chain's own endpoint.
snapshot = DatabaseSnapshot(chain_id=resolve_chain_id(), database_path=Path("bot.db"))
pool = snapshot.get_liquidity_map(pool_address)
```

Each read is one coherent aggregate:

- `get_liquidity_map(pool)` is one pool's tick data **with that pool's own**
  `update_block`, read in the same SQLite cut. The ticks carry the pool's own
  block, never a separately read chain-wide newest block: two pools stamped at
  different blocks are two different clocks, and a pool whose own row carries no
  stamp reports none rather than inheriting one. Both halves resolve against the
  scope's chain, so one address (or manager/hash pair) stored on two chains never
  answers for the other; a chain holding no such pool reads `None`.
- `get_newest_block()` and `get_pools()` read the cheap chain metadata
  aggregate (`newest_block` and `pools` from one transaction). It touches no
  liquidity row, so it stays cheap on a chain with millions of positions.
- `get_all_liquidity_maps()` reads the bulk chain liquidity aggregate
  (`liquidity_maps` with the `chain_id` it was read for, from one transaction).
  This is the one read that scans every pool's ticks.
- Neither aggregate is cached across calls: a later call would otherwise answer
  from an earlier instant. The two are separate doors precisely so a clock or
  membership read never pays for the scan.

The engine handle behind the source takes the endpoint explicitly —
`DatabaseSnapshot(chain_id, database_path, rpc_url)`, with `rpc_url` resolved
from the chain's configured endpoint by the lazy wrapper — and exposes
`get_pool_snapshot_v3` / `get_pool_snapshot_v4`, `get_chain_snapshot_v3` /
`get_chain_snapshot_v4` (newest stamp + membership, no maps), and
`get_chain_liquidity_snapshot_v3` / `get_chain_liquidity_snapshot_v4` (maps +
`chain_id`, the only scanning doors). A V4 `(pool manager, pool hash)` reference
under a V3 scope is refused rather than answered from the other family's rows.

The observation comes from the shell's `ChainObservationAdapter`, gated by the
binding's `rpc` feature: one production adapter observes the chain for every read
family, and a build without `rpc` raises instead of fabricating a head.

### Pool progress is coordinator-only

Python exposes no pool-creation chunk, exchange-marker advance, or liquidity-map
write door. Pool discovery and liquidity progress are written only by the Rust
``degenbot-pool-updater`` coordinator (``run_exchange_sync`` /
``run_exchange_forever``) behind ``degenbot pool update``. Its progress truth is
per-pool ``pool_sync_cursors``, ``pool_sync_event_receipts``, and the durable
``exchange_discovery_state`` row (independent ``covered_from_genesis`` claim and
canonical-hash-bearing scanned triple, with chain-qualified doors). At schema v24
``exchanges`` is configuration only (``id, chain_id, name, active, factory, deployer``);
the legacy marker columns and ``exchange_scan_frontiers`` table are dropped. The derived ``exchange_sync_status`` view and probe-backed ``pool
status`` / ``database status --json`` surfaces read the same vocabulary.

The surviving Python database write surface is configuration and maintenance:
``ExchangeConfigWriter`` owns exchange activation/deactivation and pool-manager
registration under the shared maintenance fence, while ``db_upgrade_database``,
``db_backup_database``, ``db_compact_database``, and ``db_heal_database`` cover
schema and file maintenance. Python tests seed read-model topology rows as
fixtures through the typed fixture doors; no pool progress or discovery-state
writer is exposed.

### Exchange and pool-manager configuration is one capability

The rows a pool projection is scoped to — the `exchanges` row, its `active`
flag, and a V4 `pool_managers` row — are written through one capability,
`ExchangeConfigWriter(database_path)`. No free function writes them:

| Method | What one transaction covers |
| --- | --- |
| `upsert_exchange(chain_id, name, factory, deployer)` | the `(chain_id, name)` lookup and the configuration insert: a new row is `active=False` and configuration only; an existing row comes back unchanged |
| `activate(seed)` | the get-or-create, the flag write, and the V4 `pool_managers` row: ONE operator action |
| `deactivate_named(chain_id, name)` | the name lookup on this chain and the flag write |
| `upsert_pool_manager(address, chain, kind, state_view, exchange_id)` | the exchange-on-this-chain check and the `ON CONFLICT(address, chain)` upsert; a missing or cross-chain exchange writes no manager row |

`upsert_exchange` and `upsert_pool_manager` stay independently meaningful
beside the atomic `activate`: the first pre-registers an inactive exchange
(handing back its row), and the second is the idempotent V4 topology write and
the explicit repair path for a manager row.

```python
from degenbot.db import ExchangeActivationSeed, ExchangeConfigWriter, PoolManagerRegistration

writer = ExchangeConfigWriter(str(path))
activation = writer.activate(
    ExchangeActivationSeed(
        chain_id=chain_id,
        name="uniswap_v4",
        factory=pool_manager,
        deployer=None,
        pool_manager=PoolManagerRegistration(address=pool_manager, state_view=state_view),
    )
)
print(activation.exchange_id, activation.already_active)
del writer  # the shared maintenance hold ends here
```

Activation writes only configuration: the exchange row's identity and `active`
flag plus the optional V4 manager row. No cursor origin, marker, or discovery
state is written; the coordinator (`pool update`) initializes discovery state
and per-pool progress on its first run. There is no retained forward engine and
no direct cursor write is needed.

An activation of a row that is already active writes **nothing** and reports
`already_active=True`, the supplied manager row included: a re-stated activation
is not a manager repair. Register or repair the topology of an already-active
exchange with `upsert_pool_manager`. Every effect of a refused activation rolls
back together — no exchange row, no activation, and no manager row survive it.

`deactivate_named(chain_id, name)` answers in a typed outcome: `kind` is
`"no_entry"` (this chain holds no such name), `"already_inactive"`, or
`"deactivated"`, and `exchange_id` is the resolved `exchanges.id` (`None` only
for `"no_entry"`). The first two write nothing. Deactivation moves the flag
alone and preserves every discovery-state row, per-pool cursor, receipt, and
continuous-evidence row.

The capability owns its database handle and the shared maintenance hold
(ADR-112 D9) for its lifetime, and hands out neither: `degenbot database
upgrade` / `heal` / `compact` — the exclusive operations — raise `ValueError`
while a writer lives, and opening one raises `ValueError` while they run. No
observation is involved: a configuration row is a fact about a deployment, not
about a chain height.

Activation is a configuration transaction, not a cursor state machine:
`activate` get-or-creates the configuration row, sets `active`, and registers
the manager row in one transaction; an already-active row writes nothing and
reports `already_active`. Nothing is guessed or erased for progress, and
deactivation (`deactivate_named`) changes the flag alone while preserving the
exchange's discovery state, per-pool cursors, receipts, and continuous evidence
for the operator's reset. There is no `last_update_block`/`cursor_origin`
activation claim to validate at v24.

### Exchange-sync consolidation (implemented; schema v24, ADR-119 amendment 2026-12-16)

Schema v24 drops the legacy exchange-marker columns and `exchange_scan_frontiers`:
`exchanges` is configuration only (`id, chain_id, name, active, factory,
deployer`). Per-pool `pool_sync_cursors` (snapshot and synced-through block +
hash, state), `pool_sync_event_receipts`, and snapshot/resnapshot state are the
only liquidity progress and completeness truth, with initial state `pending` and
the aggregate non-ready count `incomplete`. Discovery completeness has one home
per exchange: `exchange_discovery_state` (`covered_from_genesis DEFAULT 0`,
`scanned_block`, `scanned_hash`, `scanned_origin`), preserving the genesis claim
and scanned triple independently through column-preserving upserts. Every
discovery-state read/write door is chain-qualified against `exchanges(chain_id, id)`
in the same transaction and returns typed `MissingRow` for a wrong-chain or
absent exchange; absent row means never scanned, and claim-only is a valid
positive state rendered `claim_only`, never `never scanned`. Run records and
`ProjectionWriterGuard` fences are single-writer exclusion only, never liquidity
authority.

`exchange_sync_status` is the derived read-only view over configured `exchanges`
LEFT JOIN `exchange_discovery_state`, the registered subject union (`pools` plus
managed-V4 pools through `pool_managers`) LEFT JOIN `pool_sync_cursors`, and
`updater_run_registry`: every configured exchange appears exactly once including
a never-run one, while orphan registry rows whose exchange configuration was
deleted are composed outside the view by the reader spine. A registered subject
with no cursor row counts as `pending`, increments `missing_cursor` and
`incomplete`, and forces both floors NULL; chain floors are sticky-unknown when
any non-empty exchange floor is unknown, while an empty exchange does not poison
them. The view is a SQL read model and is never liveness evidence;
`degenbot pool status --chain CHAIN` and `degenbot database status [--json]` run
the shared `read_updater_status` spine with live fence probes and
`RunRecord::health(probe, None, now_ms)` (pool-exchange and Aave status never
judge cursor lag; observation-backed read sessions keep cursor-based Aave
health). `degenbot pool reset` clears the exchange's pools, maps,
`exchange_discovery_state`, cursors, receipts, and continuous evidence while
keeping configuration and managers; snapshot seed/bot resume consumers derive
per-family three-state anchors from ready per-pool coverage and never read an
exchange marker. The v24 contraction is irreversible to older binaries, so
production upgrade requires a verified `degenbot database backup` and rollback
uses the restore runbook above; `pool_sync_migration_checkpoints` remains a
legacy migration table, not coordinator progress.

### Legacy sync adoption (schema v25 contract, ADR-119 amendment 2026-12-16)

Schema v25 adds the legacy adoption baseline/provenance, preservation staging,
and invalidation/resolution surface on the discovery-state home plus a durable
preservation relation for pre-v24 exchange markers, discovery claim/frontier,
and cursor provenance. The baseline is independent of `covered_from_genesis`
and the scanned frontier (`scanned_block`, `scanned_hash`, `scanned_origin`): it
never sets a genesis claim, never writes a `genesis` scan origin, and never
fabricates a marker hash. Migration preserves legacy evidence into staging with
no cursor seeding and no baseline write (the legacy step-25 disposition marks
only eligible pre-existing v24 exchanges `legacy_adoption_required`).

`degenbot pool adopt-legacy` (and its local/offline recovery mode
`--resnapshot-unresolved`) is the only writer of legacy adoption facts (ADR-119
W1–W10); `degenbot database migrate-pool-sync` refuses exchanges carrying any
legacy adoption staging, baseline/provenance, invalidation, or resolution state
and directs the operator to that door with zero cursor writes. An exchange
surfaced as `legacy_adoption_required` or `legacy_baseline_invalidated` is
refused by the coordinator instead of scanning from block 0; recovery clears
only unadopted staged evidence or the invalidated/adopted baseline and
preserves independent real cursors and discovery claim/frontier. `degenbot pool
status` and `degenbot database status --json` expose the total ordered
classification (`legacy_baseline_invalidated` > `legacy_adoption_required` >
`baseline_scanned` > `claim_baseline` > `baseline_only` >
`resolved_by_resnapshot` > `scanned` > `claim_only` > `frontier_unavailable` >
`never_scanned`) and independent legacy/discovery fields (`legacy_baseline_*`,
`baseline_covered`, etc.). `pool reset` and `database reset` purge all new
staging/membership/baseline/resolution state with the exchange; no manual
SQLite surgery is required for any recovery state. See ADR-119 W9–W11 and
ADR-120 R1–R5.

## Dependencies

- **Database**: SQLite 3.x
- **Python interface**: stable `degenbot.db` typed mirror over Rust `degenbot-db`
- **Schema**: Rust `degenbot-db` (`SCHEMA_HEAD`, explicit fenced upgrade, explicit heal)
- **CLI**: the Rust `degenbot` console (`degenbot-cli`)
- **Logging**: degenbot logging module

## Example Workflows

**Initial Setup**: Reset database, activate exchanges, then run updates.

**Regular Maintenance**: Backup before updates, then compact if database grew significantly.

**Schema Upgrade**: An ordinary open refuses an unmigrated file, so run `degenbot database upgrade` (backup first). Use `degenbot database inspect` to read the schema state and `degenbot database heal` for an explicit out-of-place repair.
