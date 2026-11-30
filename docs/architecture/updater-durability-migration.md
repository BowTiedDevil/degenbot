# Updater durability schema migration

**Status: implemented and accepted with milestone one** (ADR-111, ADR-112). It is the migration
contract for the forward-only cutover, for reviewers, and for operators running it. The schema is
Rust-owned through `_degenbot_db_schema_version`; the head is version 11 (registry at 9, cursor
state at 10, projection-persistence retirement at 11), and the continuous recovery-evidence schema
(its own forward step, M2) is not part of this migration. Every branch the operator can meet is
rehearsed on database copies — v8 -> final and M1.1-only -> M1.4 sequences, the linked/rewind/Unknown
classification branches, compact under a stopped-participant copy, and the measured reset costs —
with the evidence map and gate ledger in
[docs/updater-durability-acceptance.md](../updater-durability-acceptance.md). This document is
still not a claim that an operator database has been migrated: the migration runs once, per
operator, under the procedure below.

## Contract summary

- The migration is **one-way, operator-driven, and backup-first**. There is no downgrade path and
  no binary that understands both shapes.
- **Ordinary opens never migrate.** An open against an older stamp refuses with
  `MigrationRequired`; only `degenbot database upgrade` migrates, under exclusive maintenance.
- **The classification uses stored evidence only.** No network lookup, no RPC-fabricated proof, no
  normalization of history. What the database can prove about itself decides the outcome.
- **Live relational projection state is preserved.** Market, asset, user, position, configuration,
  generation, and token rows are not rebuilt by the migration; only the retired
  projection-persistence tables disappear.
- **A market whose progress cannot be proved becomes `Unknown`**, which requires an explicit reset
  and a re-backfill. Preserving a numeric cursor never pretends that state is continuous-eligible.
- **Rollback is restoring the backup.** Post-migration writes are lost by that restoration, and
  that is the contract, not a defect to be worked around.
- **Compaction is a separate explicit operation.** The migration drops tables; it does not
  `VACUUM`.

## Preconditions

The first deployment is the coordinated cutover, and it must be run as such because **old binaries
do not know the new fence**. Any process still holding the old Aave per-market lock, an old heal or
backup lock, or an open write connection is outside the new exclusion hierarchy, so the operator
stops every database participant before starting:

1. Stop the bot, every updater, and every long-running reader or inspection process.
2. Confirm nothing holds the DB: `degenbot database status` after the new binary is installed
   reports no active run, and the operator confirms no old-binary process remains.
3. Take the backup (step 1 below).

A participant that starts mid-migration is either refused by the maintenance exclusion (new
binary) or is evidence that the coordinated stop was incomplete (old binary) and the migration must
be abandoned and restarted from the backup. Routine maintenance after the cutover follows the same
rule: stop updater and participant holders, or accept a typed refusal naming the blocking registered
participants. A `Paused` run retains its fence and blocks maintenance until an administrative stop
completes; a clean `Stopped` transition releases it.

## Step 1 — Back up

`degenbot database backup` under the ADR-106 contract: one pinned-snapshot page-image copy at one
committed snapshot, verified with `PRAGMA integrity_check`, published atomically as the sibling
`.db.bak`, with the disk preflight covering source bytes plus WAL plus the WAL-growth budget. The
backup is the rollback artifact and the migration refusal path: no backup, no migration.

The copy is also the rehearsal target. Every branch of step 3 is exercised on a copy of an operator
DB before it is exercised on the operator DB.

The copy runs under `BackupGuard`: the source's shared maintenance participation plus its
`.backup.lock`, both held for the copy's lifetime. A backup therefore cannot start under an
exclusive maintenance operation and cannot be running when one starts — the refusal is typed and
names the held fence.

## Step 2 — Upgrade under exclusive maintenance

`degenbot database upgrade` holds `MaintenanceGuard` with exclusive global maintenance for the
whole operation — the same global fence `database heal` takes (the retired per-operation
`.heal.lock` is gone), so a healer and an upgrade can never interleave on one file. Behaviour at
the boundary:

| Observed state | Result |
|---|---|
| stamp below the running binary | migrate (this document) |
| stamp equal to the running binary | no-op report; nothing written |
| stamp above the running binary | `SchemaAhead` refusal, verbatim from ADR-052 D2 — the binary is older than the database |
| ordinary open against a stamp below the binary | `MigrationRequired` refusal (69); the open does not mutate |

The implementation performs read-validate-write-drop in one transaction: it reads the legacy
evidence, validates it, writes the new cursor columns, and only then drops the retired tables. A
failure anywhere rolls back to the last-good stamp with the evidence intact and the file unchanged
apart from WAL mechanics. Continuous-eligibility columns are written with `NotEvaluated`/NULL
defaults and a NULL observation timestamp. No run history is fabricated: the registry starts empty.

The schema step registered today (v10 `updater_cursor_state`) is the cursor-state half only: it
classifies the stored evidence, adds the cursor columns where they are absent, and writes every
classification, while preserving the registry, every relational row, and the fifteen legacy tables.
The drop in step 4 belongs to the retirement change that removes those tables' writers and goldens,
so a schema bump never deletes evidence ahead of that change.

The Python `db_upgrade_database` function and the `degenbot.db` mirror are the same fenced
operation, and the retired-command error path is deleted in the same change.

## Step 3 — Extract and classify resume evidence

The classification is per Aave market and answers one question: what, exactly, can this database
prove about where the market's state is complete? Only stored evidence is consulted — the legacy
per-market cursor, the legacy ranges/checkpoints that establish hash linkage, the exact event
position of the last applied unit, and the informational asset stamps. No network lookup is used,
because a network answer would describe the chain now, not the state that was committed.

Three branches:

| Branch | Stored evidence | Result written |
|---|---|---|
| **Linked range-end** | The stored range-end anchor has stored parent hashes proving a chain path from that range end back to the market's own exact cursor anchor | keep `last_update_block` = range end, `last_update_block_hash` = that range end's hash, `cursor_origin = Forward` |
| **Event-position rewind** | No such path — the range end is a chunk boundary, not a proved chain position | move `last_update_block` back to the old exact event position, `last_update_block_hash` = that position's stored hash, `cursor_origin = Forward`; ordinary backfill reprocesses only the empty tail |
| **Unknown** | The exact evidence is missing, or the stored hashes do not form a chain path to the market's own cursor (ambiguous or cross-branch) | `cursor_origin = Unknown`; reset required before any forward work |

The rewind branch is not a repair of history: the exact position is where the market's state was
last proved complete, the intermediate range end was only a chunk boundary, and the blocks between
them contained no events for that market. Reprocessing an empty tail is idempotent.

Two rules keep the classification honest:

- **Asset stamps never exceed the new cursor.** Every informational `aave_v3_assets.last_update_block`
  must be at or below the market's new authoritative cursor. A later asset stamp makes the market
  `Unknown` rather than normalizing either value, because one of the two stamps is wrong and the
  database cannot say which.
- **Pool markers map by presence, not by hash.** `cursor_origin` is added to exchanges: a NULL
  marker becomes `ColdBoot`, a non-NULL marker becomes `Forward` with no new hash requirement and
  no rebuild. Pools receive no adoption protocol in this epic and keep range-end cursor semantics.

## Step 4 — Preserve relational state, drop the retired tables

Preserved in place, untouched by the migration: markets, assets and asset configurations, users,
positions and user collaterals, generations, GHO and discount links, e-mode categories, ERC-20 token
rows, and the pool/discovery tables. Their rows are the live projection; the migration is not a
rebuild and must not be used as one.

Dropped only after the new cursor columns have been written and validated inside the same upgrade
transaction, ahead of that transaction's single commit — the fifteen legacy projection-persistence
tables:

| Group | Tables |
|---|---|
| anchors (2) | `aave_v3_block_anchors`, `aave_v3_transaction_anchors` |
| generations | `aave_v3_generations` |
| journal | `aave_v3_delta_journal` |
| cursor | `aave_v3_projection_cursors` |
| checkpoint parent | `aave_v3_projection_checkpoints` |
| checkpoint children (9) | `aave_v3_checkpoint_assets`, `aave_v3_checkpoint_contracts`, `aave_v3_checkpoint_generations`, `aave_v3_checkpoint_gho`, `aave_v3_checkpoint_positions`, `aave_v3_checkpoint_users`, `aave_v3_checkpoint_asset_configs`, `aave_v3_checkpoint_user_collaterals`, `aave_v3_checkpoint_emode_categories` |

No legacy journal, checkpoint, or anchor row is copied into the new design. There is no translation
of old evidence into new evidence: the new evidence schema does not exist in this migration, and a
backfill cursor carries one hash, not a history.

Dropping the two anchor families is where the measured storage is returned: on the observed operator
DB, 3,577,270,272 of 3,913,641,984 bytes were block and transaction anchors and their indexes. The
rows become freelist pages that step 8 returns to the filesystem.

## Step 5 — Forward cursor repair

The cursor triple written in step 3 is the durable forward state after migration, per market:

- `aave_v3_markets.last_update_block` — the authoritative numeric completeness claim;
- `aave_v3_markets.last_update_block_hash` — the range-end hash for a linked or rewound `Forward`
  cursor, empty for `ColdBoot` and `Unknown`;
- `aave_v3_markets.cursor_origin` — `Forward`, `Unknown`, or (from reset only) `ColdBoot`;
- `aave_v3_markets.continuous_eligibility` — `NotEvaluated` after migration;
- `aave_v3_markets.continuous_observed_finalized` and its observation timestamp — NULL after
  migration.

The run registry mirrors these fields for status and is never their authority. The first
post-migration startup check is the ordinary one: a `Forward` cursor whose height/hash is not
canonical raises `ResetRequired`; `Unknown` raises `ResetRequired` before any catch-up; a
`Continuous` origin (impossible from this migration, possible from a later interrupted attempt)
raises `ModeMismatch` toward continuous sync; `ColdBoot` proceeds with the ordinary bootstrap.

Migration never writes `Continuous`. It cannot prove branch-exact continuous state, and claiming
eligibility it does not have would let a later continuous start resume from unproved progress. An
above-watermark `Forward` cursor may wait for finality and then backfill normally; immediate
continuous startup from such a cursor records `ContinuousResetRequired` and requires an explicit
Aave reset.

## Step 6 — Regenerate derived artifacts

Statement ledgers, DB dumps, and generated consumers that embed the retired schema are regenerated,
not hand-edited. Delta-stream goldens are retained: they are protocol semantics, not persistence,
and the cross-chunking oracle continues to assert them. Obsolete resume artifacts are deleted with
the suite that owns them — the retirement is the deletion (ADR-087), so no test, gate, or prose is
added whose purpose is keeping a removed name or table gone.

## Step 7 — No downgrade; rollback is restore

- There is no schema down-migration, no dual-shape binary, and no downgrade verb. An old binary
  against an upgraded database refuses with `SchemaAhead`; it does not attempt to interpret the
  new schema.
- **Rollback-by-restore contract.** Restoring the step-1 backup returns the database to the
  pre-migration shape, and an old binary can read it again. Everything written after the upgrade —
  backfilled chunks, reset progress, registry rows — is discarded by that restoration. The operator
  decides between a restore and a forward repair (reset and re-backfill) from `database status`,
  which names each market's origin and served decision.
- Because the upgrade transaction is atomic, the common failure mode needs no restore at all: a
  failed or interrupted upgrade leaves the pre-migration database and stamp in place.

## Step 8 — Compact separately

Dropping the anchor tables and the checkpoint children frees pages without shrinking the file.
`degenbot database compact` is a separate explicit operation, under exclusive maintenance, run
after the migration and after the operator has confirmed the new state. There is no automatic
`VACUUM` in the migration: it would double the operation's duration and its exclusive window, and
it cannot be interrupted and resumed safely. Compaction cost is rehearsed and measured on a DB copy;
on the observed operator DB it is the step that returns the ~3.4 GB of freelist pages.

## Migration oracle

The migration is accepted against a frozen oracle, not against a fresh empty database.

**Fixtures.** Pre-migration copies of a released-schema DB containing at least: a market with a
provable linked range-end path; a market requiring event-position rewind (chunk boundary with an
empty tail); a market whose hashes are missing, ambiguous, or cross-branch; a market with an asset
stamp above its cursor; and an empty market with a NULL cursor. Pool exchanges with NULL and
non-NULL markers are both present.

**Assertions.**

1. **Cursor triple per market** matches the branch table exactly, including an empty hash for
   `Unknown` and `NotEvaluated` eligibility with a NULL observation.
2. **Asset-stamp rule** — every preserved asset stamp is at or below its market's new cursor; the
   above-cursor fixture market is `Unknown`.
3. **First post-migration startup check** — canonical `Forward` proceeds, noncanonical `Forward`
   and `Unknown` stop with `ResetRequired`, and no market is `Continuous`.
4. **Relational preservation** — per-table row counts and versioned natural-key digests for the
   preserved tables are identical to the pre-migration database, excluding the new columns and the
   retired tables. Surrogate ids are excluded from ordering, and the field encoding is the existing
   digest encoding, not a new one.
5. **Current schema and typed-API validity** — the migrated database passes
   `PRAGMA integrity_check` and `PRAGMA foreign_key_check`; its tables, columns, and constraints
   match the schema head declared by the generated schema exactly; and every typed door the
   operator surface uses opens and answers on the migrated file: `Observe` through each family
   door, the `RequireCurrent`/`RequireFinalized` refusals, `database status`, the ordinary-open
   `MigrationRequired` boundary, and a backfill writer acquisition followed by a clean `Stopped`.
   Enforcement is positive — schema and typed-API behaviour on the migrated database — and never
   an absence assertion, retired-name grep, or tombstone test (ADR-087).
6. **No fabricated history** — the registry is empty, `database status` reports no active run, and
   no evidence rows exist.
7. **Sequence rehearsal** — `v8 -> final` and `explicit-upgrade-card-only -> forward-cutover`
   sequences preserve run records, resume anchors, and origins without losing a registry row.
8. **Interrupted upgrade** — killing the upgrade at each phase leaves the stamp and the file at the
   last-good state, with evidence intact.
9. **Repeated invocation** — a second `database upgrade` at the current stamp is a no-op report.
10. **Measured cost** — the migration and the subsequent compaction are timed and sized on a DB
    copy, and the Aave `Unknown` reset-plus-bootstrap-plus-re-backfill cost and the above-watermark
    reset path are rehearsed so the operator-facing runbook can state them.

The relational assertions reuse the cross-chunking oracle's digest surface: canonical delta streams
first, then per-table counts and natural-key hashes, with `aave_v3_markets.last_update_block` and
`aave_v3_assets.last_update_block` excluded from content hashes and asserted separately.

## Failure modes and operator runbook

| Failure | Behaviour | Operator action |
|---|---|---|
| no backup | migration refuses before any write | take the backup |
| active participant | typed refusal naming the blocking `ProjectionId`s and runs | stop them; retry |
| interrupted upgrade | transaction rolled back, last-good stamp intact | re-run the upgrade |
| classification is `Unknown` | migration succeeds; the market needs reset | `aave reset`, then backfill; accept the re-backfill cost |
| post-migration `ResetRequired` | run stops and releases its fence; the record declares `aave reset` | `aave reset` (the administrative clear, which acknowledges the record in the same transaction as the purge), then backfill |
| old binary against new schema | `SchemaAhead` refusal | use the current binary, or restore the backup |
| new binary against old schema | `MigrationRequired` refusal | run `degenbot database upgrade` |

Runbook:

1. Stop every participant; confirm none remains.
2. `degenbot database backup`.
3. Rehearse steps 4-6 on a copy of the DB.
4. `degenbot database upgrade`.
5. Inspect `degenbot database status` for origins and decisions.
6. Reset every `Unknown` market.
7. Backfill the reset markets, then the ordinary budget.
8. `degenbot database compact`.
9. Keep the backup until the new state has been exercised.

## Not proposed

- No automatic or in-place migration at open, and no migration as a side effect of any other verb.
- No downgrade, no dual-schema binary, and no compatibility layer for old binaries.
- No network-assisted classification and no fabricated anchor.
- No migration-time `VACUUM`, no automatic compaction, and no table rebuild of preserved state.
- No copying of legacy journals, checkpoints, or anchor rows into the new design.
- No retirement tripwire: the deleted tables stay deleted because nothing references them.
