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
2. **Classify** the file: a Rust-owned file at the current stamp is a no-op, a
   Rust-owned file stamped behind the binary applies the pending steps in
   order (each its own transaction; a failed step rolls back to the last-good
   stamp), an empty file is created fresh at the current schema, and a legacy
   `alembic_version`-marked file is healed out-of-place (preserving the old
   file as `*.bak`).
3. **Refuse a foreign file** — a `SQLite` file that is neither Rust-owned nor
   legacy-marked is never adopted.

Take a backup (`degenbot database backup`) first when the upgrade matters: the
operation does not take one automatically, and rollback is restoring that
backup.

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
projection's cursor says, what its current run record says, and what its fence
says, in one report.

```bash
degenbot database status
```

#### Behavior

1. **Take shared maintenance participation and the ordinary schema gate.** The
   report is a read like any other: an exclusive maintenance operation refuses
   it (`MaintenanceHeld`) instead of racing it, an unmigrated file refuses
   `MigrationRequired` (exit `69`), and a foreign `SQLite` file is refused. It
   never takes the exclusive maintenance hold, so it cannot interrupt a fleet.
2. **Read one snapshot.** One query-only transaction covers the registry
   (`updater_run_registry`) and the projection rows (`aave_v3_markets`,
   `exchanges`), with each scope's fence probe taken beside it. A projection's
   own row is authoritative for its cursor and continuous eligibility; the
   registry row is the run's record. A registry record whose projection row is
   gone is still reported, so an intervention cannot hide.
3. **Acquire no chain observation.** The capability has no provider to call, so
   the report issues no RPC. Health is derived from the fence probe and the
   record's own heartbeat; the cursor-lag axis needs a chain head this read never
   takes, and the report says so.
4. **Render** one block per projection: the `ProjectionId` and registered
   identity, the cursor (origin, block, hash), continuous eligibility with the
   finalized observation and time that produced it, the run record (lifecycle,
   disposition, stop reason, `record_version`, origin, and the mode it stores),
   the refused target spec/family, the pending operator action, the predecessor `RunId` and
   `superseded_origin`, the declared administrative clear, the pinned `clear_ack`,
   the recovery evidence usage, the last error, and the fence-derived health.
5. **Exit its most severe outstanding disposition** through the same table as
   every other arm: `0` clean, `75` retryable, `64` operator action required, `69`
   intervention required.

#### What the report will not overstate

- `not_evaluated` is reported as never evaluated, never as eligible.
- A stored eligibility claim whose finalized height or time is missing renders as
  `unavailable` with the reason, never as eligible.
- A `live` verdict names the fence and heartbeat it rests on and states that the
  cursor lag was not evaluated.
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
Updater status for /state/degenbot.db: 2 projection(s), 1 with a run record; snapshot at 1767225600000 ms.
aave-market:1 (AaveV3 Ethereum, chain 1, active)
  cursor: origin forward, block 23100000, hash 0x9f...
  continuous eligibility: eligible (observed finalized 23099990 at 1767225500000 ms)
  record: lifecycle stopped, disposition intervention_required, stop reason finalized_unsupported, version 4, origin run_owned, mode continuous
  refused request: target "finalized", family "aave"
  predecessor: runid-0000000017d1a0c3 (superseded run_owned)
  declared clear: clear-updater (degenbot database clear-updater --projection aave-market:1)
  health: not applicable (no active run)
pool-exchange:1:3 (uniswap-v3, chain 1, inactive)
  cursor: origin cold_boot, block none, hash none
  continuous eligibility: not_evaluated (no continuous evaluation recorded)
  record: none
  health: not applicable (no run record)
Most severe outstanding disposition: intervention_required (1 record(s)).
Read-only: projection rows, registry records, and fence probes only; no chain observation, no maintenance hold.
```

#### When to Use

As a supervisor's poll and an operator's first look after a stop: it answers what
is registered, where each projection stands, why its last run stopped, what clear
it declares, and whether its fence is intact — without a write, a lock hold, or
an RPC call.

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

**Maintenance contention**: the sibling `[database_path].maintenance.lock`
is the one global fence. Exclusive maintenance (`compact`, `cutover`, `heal`,
`upgrade`, and reset) holds it exclusively: it refuses a second maintenance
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

### Pool creation writes one atomic chunk per request

A pool-creation request IS one pool chunk: the rows its
`PoolCreated` batch decoded and the range end the request names are written in
ONE transaction, through the same `PoolChunkWriter` capability the native
pool updater drives (ADR-111 D3/D4, ADR-112 D5/D6). The rows and the exchange's
`last_update_block` therefore commit or roll back together — a refused batch
leaves neither a partial topology nor an advanced cursor for the next run to
skip.

| Door | Chunk |
| --- | --- |
| `db_apply_v2_pool_chunk(path, chain_id, kind, exchange_id, fee_denominator, first_block, terminal_block, rows)` | the V2 rows plus the exchange cursor at `terminal_block` |
| `db_apply_v3_pool_chunk(...)` | the same for a V3 family, with `tick_spacing` and the fee columns |
| `db_apply_v4_pool_chunk(path, chain_id, exchange_id, pool_manager_address, fee_denominator, first_block, terminal_block, rows)` | the `managed_pools`/`uniswap_v4_pools` rows plus the cursor; the scope is the explicit `exchange_id`, never inferred from the manager address |
| `db_advance_pool_cursor(path, chain_id, exchange_id, first_block, terminal_block)` | an EMPTY chunk: a range that produced no pool still advances the exchange to the range end |

An empty event batch is not a no-op. `degenbot.updater.pool_updater_configs`
calls `db_advance_pool_cursor` for it, because the request's range has been
processed whether or not it created a pool; returning without advancing would
leave the exchange re-scanning the same range forever while every later chunk
was refused as a gap.

```python
from degenbot.db import db_advance_pool_cursor, db_apply_v3_pool_chunk

db_apply_v3_pool_chunk(
    database_path=str(path),
    chain_id=chain_id,
    kind="uniswap_v3",
    exchange_id=exchange_id,
    fee_denominator=1_000_000,
    first_block=1_000,
    terminal_block=1_099,
    rows=rows,
)
```

Every door acquires that exchange's `PoolExchange` fence and admits one run,
commits the chunk, and records the run's terminal outcome before releasing the
fence: `target_complete` on success, `internal_failure` (carrying the refusal's
own text) on any post-acquisition failure. Nothing can acquire the exchange
while a chunk is in flight, and no run is left active. A failed chunk blocks the
next acquisition until the record is cleared (`degenbot database clear-updater`,
ADR-112 D10) — that is the point: a failure is an operator-visible state, not a
silent retry loop.

Chunk evidence is validated forward from the exchange's own claim before any
write. A fresh exchange that has processed nothing claims no position and starts
at block 1; a stored `forward` marker — the pre-unification vocabulary — is
adopted at the stored marker plus one, and the run states `continuous` from then
on (ADR-111 D7); a row whose `cursor_origin` is `unknown` — an ambiguous or
pre-cutover row — is refused with `an administrative reset is required` rather
than guessed at. Ranges must continue at the stored marker plus one, so a
replayed or overlapping range is refused as `does not advance past the stored
cursor`, and a chunk whose terminal sits below its first block is refused
before the apply.

There is no standalone stamp and no raw pool-upsert door beside these: a cursor
can only move as part of a chunk, and a chunk's rows can only land with its
cursor.

### Exchange and pool-manager configuration is one capability

The rows a pool projection is scoped to — the `exchanges` row, its `active`
flag, and a V4 `pool_managers` row — are written through one capability,
`ExchangeConfigWriter(database_path)`. No free function writes them:

| Method | What one transaction covers |
| --- | --- |
| `upsert_exchange(chain_id, name, factory, deployer)` | the `(chain_id, name)` lookup and the insert: a new row is `active=False`, `last_update_block=NULL`, `cursor_origin='cold_boot'`; an existing row comes back unchanged |
| `activate(seed)` | the get-or-create, the stored-cursor read and the flag write, and the V4 `pool_managers` row: ONE operator action |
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

Creation states the cold-boot origin. The coordinator (`pool update`) initializes
that exchange; the retained forward engine refuses it with `ColdBootRequired`
until it is initialized, so no direct cursor write is needed.

An activation of a row that is already active writes **nothing** and reports
`already_active=True`, the supplied manager row included: a re-stated activation
is not a manager repair. Register or repair the topology of an already-active
exchange with `upsert_pool_manager`. Every effect of a refused activation rolls
back together — no exchange row, no activation, and no manager row survive it.

`deactivate_named(chain_id, name)` answers in a typed outcome: `kind` is
`"no_entry"` (this chain holds no such name), `"already_inactive"`, or
`"deactivated"`, and `exchange_id` is the resolved `exchanges.id` (`None` only
for `"no_entry"`). The first two write nothing. Deactivation moves the flag
alone and preserves every stored cursor.

The capability owns its database handle and the shared maintenance hold
(ADR-112 D9) for its lifetime, and hands out neither: `degenbot database
upgrade` / `heal` / `compact` — the exclusive operations — raise `ValueError`
while a writer lives, and opening one raises `ValueError` while they run. No
observation is involved: a configuration row is a fact about a deployment, not
about a chain height.

Activation is a cursor state machine, because the pair it reads is the resume
claim the next chunk is validated against:

| Stored `(last_update_block, cursor_origin)` | `activate(...)` |
| --- | --- |
| `(NULL, NULL)` — a row that never claimed anything | stamps `cold_boot` beside the flag |
| `(NULL, cold_boot)` — a cold-boot start (coordinator initializes it) | accepted unchanged |
| `(marker, forward)` — exact forward progress | accepted unchanged |
| `(marker, continuous)` — the resume state an initialized forward run writes | accepted unchanged |
| `(marker, NULL)`, `(NULL, forward)`, `(NULL, continuous)`, `(marker, cold_boot)` | `ValueError`: an administrative reset is required |
| `unknown`, any other origin | `ValueError`: an administrative reset is required |

An absent `cursor_origin` is the schema's spelling of `unknown` — the chunk
validation reads it that way — so a marker without an origin is ambiguous
progress, not a cold-boot start. Nothing is guessed or erased: a refused
activation writes neither the flag nor the cursor, and deactivation
(`deactivate_named`) changes the flag alone, keeping an ambiguous cursor for
the operator's reset.

### Unified pool-sync contract (deferred; ADR-119 amendment 2026-12-15)

The unified target makes `pool_sync_cursors` (per-pool snapshot and
synced-through block + hash, state), `pool_sync_event_receipts`, and
snapshot/resnapshot state the only liquidity progress and completeness truth.
Exchange rows (`last_update_block`, `last_update_block_hash`, `cursor_origin`)
are configuration/metadata, not liquidity cursors; run records and
`ProjectionWriterGuard` fences are single-writer exclusion only.

A dedicated durable per-exchange scan frontier
`(last_scanned_block, last_scanned_hash, origin)` records discovery/event
scanning separately from per-pool coverage and is never a liquidity stamp;
its coordinates are canonical-hash-verified and rewind only after canonical
verification. `discovered_from_genesis` remains historical coverage evidence,
and `pool_sync_migration_checkpoints` is the legacy migration table, not
coordinator progress. Snapshot seed/bot resume consumers derive per-family
three-state anchors (empty / proven minimum `synced_through_block` /
unproven) over ready per-pool coverage and never read
`exchanges.last_update_block`; an absent family contributes nothing, while any
non-empty unproven family vetoes the seed (`S = None`) and the held cut
bypasses all per-pool DB maps so the resume is a genuine chain cold start.
Legacy exchange-marker columns remain reset metadata only. The forward-only
pool follower and exchange-marker restart semantics retire at cutover
(ADR-119 U10); shared Aave continuous machinery and shared transaction
primitives stay.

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
