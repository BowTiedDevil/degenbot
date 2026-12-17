---
title: Pool CLI Commands
category: cli
tags:
  - state-management
  - uniswap-v2
  - uniswap-v3
  - uniswap-v4
  - aerodrome
  - pancakeswap
  - sushiswap
  - swapbased
  - liquidity
related_files:
  - ../rust-cli.md
  - ../../src/degenbot/db/__init__.py
  - ../../rust/crates/foundation/degenbot-db/src/schema.rs
  - ../../src/degenbot/uniswap/v3_liquidity_pool.py
  - ../../src/degenbot/uniswap/v4_liquidity_pool.py
complexity: complex
---

## Overview

The Pool CLI provides commands for managing liquidity pool metadata and tracking liquidity positions across multiple DEX versions (Uniswap 2, 3, and 4) on Base and Ethereum mainnet. The main command `pool update` fetches blockchain events for pool discovery and liquidity updates, synchronizing database with current pool states.

## Background: Pool Architecture

### Uniswap V2 Architecture

V2 pools use a **constant product AMM** (x*y=k) formula. All liquidity is distributed evenly across entire price range. Pools are created by factories with a `PairCreated` event containing token addresses and pool address.

### Uniswap V3 Architecture

V3 introduces **concentrated liquidity** - liquidity providers can allocate capital to custom price ranges using tick boundaries. This requires tracking tick-level liquidity with:

- **Tick bitmap**: 256-bit words mapping initialized tick positions
- **Liquidity mapping**: Net and gross liquidity at each tick for price traversal
- **Tick spacing**: Constraints on allowed tick positions per fee tier

Pools emit `Mint` and `Burn` events for liquidity changes.

### Uniswap V4 Architecture

V4 uses a **centralized pool manager** (instead of per-pool contracts) with hooks for custom logic:

- **PoolManager**: Single contract managing all pools
- **PoolKey**: Keccak256 hash identifying pools (currency0, currency1, fee, tickSpacing, hooks)
- **Hooks**: Customizable behavior at pool boundaries
- **ModifyLiquidity**: Single event type for liquidity operations

V4 uses separate `ManagedPool` database tables with PoolManager contract references.

## Commands

The command vocabulary is **Rust-owned**: [`degenbot-cli`](../../rust/crates/shells/degenbot-cli/src/argv.rs) declares it over `degenbot-cli-core`'s [pool](../../rust/crates/shells/degenbot-cli-core/src/pool.rs) and [exchange](../../rust/crates/shells/degenbot-cli-core/src/exchange.rs) arms. The authoritative flag/exit-code reference is the [Rust CLI page](../rust-cli.md); the domain behaviour below is the current
contract.

### `degenbot pool update`

Update pool metadata and liquidity positions for every activated exchange on
every chain with active exchanges, or on one chain selected with `--chain-id`.

```bash
degenbot pool update [--chain-id CHAIN_ID] [--to-block BLOCK] [--follow] [--silent]
```

#### Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--chain-id <CHAIN_ID>` | all chains with active exchanges | Global session chain selector. When explicitly passed on the command line, `pool update` advances only that chain. Without it, every chain that has at least one active exchange is updated in ascending chain-id order; `DEGENBOT_DEFAULT_CHAIN_ID` and the config `session.chain_id` default do not narrow the run |
| `--to-block` | none (drive until no pool is pending) | One-shot target CEILING, not one exchange-wide pin: each pool reaches it through its own snapshot and synced-through coverage. Accepts a block number or tag/offset (`latest:-64`, `safe:128`, …). Mutually exclusive with `--follow`. Resolved per chain against that chain's node for tag targets |
| `--follow` | off | Follow every active exchange on every selected chain continuously until cooperative cancel/SIGINT; no target ceiling. Multi-chain follow runs each selected chain concurrently and returns a truthful durable partial report on cancellation |
| `--silent` | off | Detach the console's progress bar and progress lines for the whole run. The run's final report still renders on stdout. |

Retired legacy width/verification/cadence flags (`--chunk`, `--max-block-range`,
`--checkpoint-cadence`, `--verify-all`, `--no-verify-all`,
`--verify-all-interval`, `--verify-chunk`, `--no-verify-chunk`) and the `pool
sync` command are unknown argv at the boundary and exit 2 loudly.

#### Behavior

`pool update` is driven by the pool-sync coordinator. Without an explicit
`--chain-id` it enumerates the chains that have active exchanges (after the
supported-registration pass) and updates each chain with that chain's own node
endpoint and coordinator run; an explicit `--chain-id` updates only the named
chain. When no chain has an active exchange the run is a success no-op that says
so. A single selected chain keeps the single-chain report; multiple chains report
one chain block per chain in ascending chain-id order. For every active exchange
on each selected chain it builds the family adapter and cursor store and runs the
coordinator toward the requested ceiling:

1. **Each pool owns its cursor.** A snapshot batch reads its pools at one
explicit pin and commits that batch atomically; a pool's synced-through
coordinate records the events accounted for since its snapshot. Different pools
(and different batches) legitimately sit at different heights.
2. **Catch-up is chunked.** Live pools scan toward the fresh head in bounded
catch-up chunks of `CATCH_UP_SCAN_CHUNK_BLOCKS` (100,000 blocks), committing
receipts and synced-through coverage atomically per chunk; snapshot batches
wait until catch-up reaches the fresh head. A long historical range therefore
shows durable progress and resumes from the last committed chunk.
3. **The target is a ceiling.** The run stops when every pool is ready to the
target or no pool is pending; it does not mint one exchange-wide stamp.
4. **Discovery is part of the run.** Creations come from each family's factory
census and creation-event scan. The V4 `PoolManager` exposes no factory census,
so V4 discovery rests on its `Initialize` scan and the scanned interval
(ADR-120 known limit 5: a withheld `Initialize` is not detectable). Canonical
   V3 factories expose no `allPools` enumerator; V3 falls back to its committed
   rows on that revert. V2/V3 discovery scans filter on the factory alone, and
   live pool-event scans omit the per-pool address filter and match emitters
   locally; pending pools need no historical pool events because their fresh
   snapshot includes that history. `LogFetcher` also splits address filters into
   chunks of at most 1000 and halves them on a node address-cap refusal.
5. **No separate bootstrap step exists.** A cold start is the first coordinator
run for that exchange; there is no bootstrap command, preparation pass, or
registry manifest.
6. **The report is derived from rows.** It derives from the same registered
subject union as `exchange_sync_status` (`pools` plus managed-V4 pools through
`pool_managers`, LEFT JOIN `pool_sync_cursors`) and states incomplete counts by
state (`pending`, `snapshotting`, catching up, resnapshot required, ready, plus
`missing_cursor`), the target, the fresh pin, the minimum synced-through
coverage, committed batch pins and costs, and each exchange's terminal state.
A registered subject with no cursor row counts as `pending`, increments
`missing_cursor`, counts as `incomplete`, and forces the floors unknown.
Differing pins are normal; a single exchange stamp would misstate the registry.

7. **Legacy-synced exchanges refuse or anchor honestly.** An active exchange with unadopted legacy evidence refuses with typed `legacy_adoption_required` naming `degenbot pool adopt-legacy` and `--resnapshot-unresolved` instead of scanning from block 0; an invalidated legacy baseline refuses `legacy_baseline_invalidated`. A verified canonical legacy baseline anchors discovery at `after_block = baseline_block - family_lookback` (never 0), completes forward discovery without setting `covered_from_genesis=1` (ADR-120 `baseline_covered`), and defensively excludes live cursors below the baseline or floor by marking them `resnapshot_required` (see `degenbot pool adopt-legacy`).

#### Live progress

`pool update` reports phase-aware progress on stderr as it runs. On a terminal
it draws one live bar per active chain (one row per chain during multi-chain
follow): census enumeration, catch-up blocks (`through / head`, blocks/s, ETA),
and snapshot batches (`ready / total` pools, pin, pools/s, ETA, plus per-batch
subphase detail such as V4/V3 bitmap words or ticks). Indeterminate phases
(census before the factory count, follow catch-up, a slow single-pool read) use
a spinner and elapsed timer instead of a fake percentage. Completed exchanges
and chains print a milestone line above the bar.

When stderr is not a terminal, the same phases render as throttled plain lines
on stderr (milestones plus periodic progress/heartbeat lines) and stdout stays
reserved for the final report. `--silent` detaches every progress surface while
leaving the report and log records intact.

A one-shot cooperative cancel is a terminal success: committed batches stay
durable and the report says what remains. A `--follow` run runs until cooperative
cancel/SIGINT (poll cadence 250 ms while idle), then exits 0 with the durable
partial report (`follow cancelled`, incomplete counts including pending and missing cursor, coverage floor, exchange
terminal states, scan frontiers, last heads); committed batches stay durable and
a restart resumes from per-pool cursors. A one-shot step-budget exhaustion or
unreconciled discovery census is a typed failure (exit `1`), never a completed
report.

#### Entry points

- **Rust**: `degenbot_pool_updater::run_chain_sync` is the shared chain-level
  coordinator entry with `ChainSyncPolicy::OneShot`/`Follow`; the console's
  `run_coordinated_update` delegates to it.
- **Python**: `degenbot.updater.run_pool_update` routes one-shot/follow through
  the same shared coordinator entry via `py.detach` (one implementation; no
  Python co-implementation). Retired width/verification kwargs are rejected at
  the Python call boundary. On Unix the binding installs a SIGINT-to-cancel
  bridge for detached follow runs, so Ctrl+C cancels at the next safe boundary
  rather than appearing stuck; the cancelled report dict is returned when
  Python's SIGINT handler returns normally (install a handler that calls
  `CancelHandle.cancel()` or returns), while the default handler raises
  `KeyboardInterrupt` after the run has stopped.

#### Example usage

```bash
degenbot pool update                         # every chain with active exchanges
degenbot pool update --chain-id 1            # only chain 1
degenbot pool update --to-block "latest:-128"
degenbot pool update --follow
```

#### Failure output

A failed coordinated run names the endpoint, the chain, and the derived
per-exchange state a rerun picks up from. The report never presents a requested
ceiling as reached when the per-pool coverage or the discovery census says work
remains.

### `degenbot pool adopt-legacy`

One-time explicit adoption of an existing legacy-synced exchange that has no per-pool coordinator cursors (ADR-119 amendment 2026-12-16, W1–W10). It verifies a hash-bearing exchange marker, admits only V3/V4 subjects with a consistent non-NULL family stamp at or below the marker, and records a durable legacy adoption baseline separate from `covered_from_genesis`; it never fabricates a genesis claim, a marker hash, or a V2 baseline.

```bash
degenbot pool adopt-legacy --chain <CHAIN> --name <NAME> \
    [--legacy-db <PATH> | --anchor-block <BLOCK> --anchor-hash <HASH>] \
    --rpc-url <URL> [--dry-run] [--force]

degenbot pool adopt-legacy --chain <CHAIN> --name <NAME> \
    --resnapshot-unresolved [--dry-run] [--force]
```

#### Parameters

| Flag | Required | Description |
|---|---|---|
| `--chain <CHAIN>` | yes | Chain selector (slug or numeric chain id); chain-qualifies the exchange. |
| `--name <NAME>` | yes | Exchange name slug for that chain. |
| `--legacy-db <PATH>` | source | Read-only pre-v24 (schema-21) backup carrying the legacy marker; provenance `legacy_backup`. Never modified. |
| `--anchor-block <BLOCK>` + `--anchor-hash <HASH>` | source | Explicit operator-attested marker pair (both required together); provenance `operator_attestation`. |
| `--rpc-url <URL>` | adoption modes | Canonical-hash verification endpoint. Verified BEFORE the maintenance/writer fence and SQLite transaction (no RPC inside a DB transaction). Not used by `--resnapshot-unresolved`. |
| `--resnapshot-unresolved` | mode | Local/offline recovery disposition (no RPC required or issued); mutually exclusive with `--legacy-db` and `--anchor-*`. |
| `--dry-run` | no | Compute and report the plan/refusal/resolution counts; writes nothing. |
| `--force` | no | Skip interactive confirmation of an already-valid plan only; never bypasses verification, admission, schema, lookback, evidence, or any refusal outcome. |

With **no source flag**, the v25 staged evidence is used (`v25_staging`). Sources are mutually exclusive; conflicting flags or a partial `--anchor-*` pair are argv usage errors (exit 2). The command requires schema v25; an older schema returns typed `MigrationRequired` naming `degenbot database upgrade` (exit 69, zero writes). Ordinary opens never auto-upgrade.

#### Behavior

1. **Verify the marker before touching state.** The marker hash must be supplied by the evidence class; family stamps are eligibility corroboration only and never a source of branch hash (a hashless stamp cannot seed a cursor or synthesize a hash). `canonicalVerification` is exactly one of `verified`, `mismatch`, `unavailable`, `missing_hash`, `malformed_hash`, or `wrong_chain`. Only `verified` may plan or apply; every other value is a whole-run typed refusal with nonzero exit and zero cursor/baseline/staging/discovery writes (dry-run reports it but presents no appliable plan). See the [Rust CLI page](../rust-cli.md) and ADR-119 W2 for RPC-before-fence ordering.
2. **Admit subjects.** Registered subjects come from the shared subject union. V2 subjects are never marker-adopted (`family_no_per_subject_stamp`); V3/V4 subjects are adoptable only with a non-NULL family stamp block `<= marker.block` and a consistent stamped map. NULL/absent stamps (`null_stamp`, and `ambiguous_family_state` when the map is non-empty or the pair is unreadable/conflicting), stamps above the marker (`stamp_after_anchor`), and independent cursor conflicts (`evidence_ahead` preserved; `evidence_behind` preserved and live/ready/snapshotting -> `resnapshot_required`, pending stays pending) are named per-subject in `refusals[]`; `evidence_ahead` never aborts a run that adopts other eligible subjects. Adoptable subjects are seeded at `snapshot = synced_through = (marker.block, marker.hash)`, state `catching_up`.
3. **Zero adoptable subjects refuses cleanly.** Any apply with an empty adoptable set (V2-only, all-NULL V3/V4, or mixed with no eligible subject) records no baseline, writes zero cursors, leaves staged evidence intact, and returns typed `no_adoptable_subjects` pointing to `--resnapshot-unresolved`. Staged V2/all-NULL evidence clears only through that resolution.
4. **One transaction under the writer fence.** Apply commits all cursor updates, the legacy baseline `(legacy_adopted_block, legacy_adopted_hash)`, provenance membership bound to that coordinate/hash, and `evidence_behind` transitions in ONE SQLite transaction under maintenance participation and the `pool-exchange:<chain>:<exchange>` writer fence. A failure or interruption at the cursor-write or baseline-write boundary leaves zero changed cursors, no baseline, and no partial live cohort. A valid baseline at the same `(block, hash)` is idempotent: baseline members are already adopted (never `evidence_ahead`/`evidence_behind`/`no_adoptable_subjects`) and only unadopted conflicts reconcile.
5. **Recovery disposition.** `--resnapshot-unresolved` is local/offline and records `resolved_by_resnapshot` in one fenced transaction: it clears only unadopted staged evidence or the invalidated/adopted legacy baseline and its provenance, and preserves independent canonical real cursors, independent discovery claim/frontier, and independent `snapshotting` rows. Transition table: baseline-dependent adopted `catching_up`/`ready`/`snapshotting` -> `resnapshot_required`; independent `snapshotting` preserved for normal stale-snapshotting recovery; `pending`/unproven subjects stay `pending` (never marked `resnapshot_required`; `Pending -> ResnapshotRequired` is `IllegalTransition`). The report gives preserved-vs-reset counts. After resolution, normal coordinator snapshots proceed without a legacy baseline or genesis claim.

Refusal classes (complete table in ADR-119 W4): whole-run `missing_marker_hash`, `malformed_marker_hash`, `canonical_mismatch`, `canonical_unavailable`, `wrong_chain_rpc`, `anchor_within_lookback` (marker block at or below family discovery lookback; would force a block-0 scan/genesis claim), `no_legacy_evidence`, `schema_migration_required`, `no_adoptable_subjects`, `exchange_evidence_conflict`; per-subject `evidence_ahead`, `evidence_behind`, `family_no_per_subject_stamp`, `null_stamp`, `stamp_after_anchor`, `ambiguous_family_state`. Exit codes: usage 2; `canonical_unavailable` 75 (retryable); `schema_migration_required` 69; other whole-run refusals 64; per-subject exclusions do not fail an apply that adopts eligible subjects.

#### Report fields

The authoritative flag/exit-code reference `docs/rust-cli.md` must carry this command's row, flags, and exit codes with the CLI implementation card (CQ3ER3); until then this page and ADR-119 W5–W6 are the contract.

Dry-run and apply emit the same deterministic report: `command`, `mode` (`adopt` | `resnapshot_unresolved`), `dryRun`, `chainId`, `exchangeId`, `name`, `evidenceSource` (`v25_staging` | `legacy_backup` | `operator_attestation` | null), `markerBlock`, `markerHash`, `canonicalVerification`, `adoptableCount`, `pendingCount`, `resnapshotRequiredCount`, `refusals[]` (each `{subject, class, reason, scope}`; whole-run first then subjects sorted), `baseline` (`{label:"legacy_baseline", block, hash, source, alreadyPresent}` or null), and `resolution` (`{label:"resolved_by_resnapshot", preservedCount, resetCount, clearedStagedEvidence, clearedBaseline}` in recovery mode, else null). Dry-run writes nothing.

#### Example usage

```bash
degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --dry-run
degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --legacy-db ~/.local/state/degenbot/db/degenbot.db.pre-b14-live-backup --rpc-url "$ETH_RPC_URL" --dry-run
degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --legacy-db ~/.local/state/degenbot/db/degenbot.db.pre-b14-live-backup --rpc-url "$ETH_RPC_URL" --force
degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --resnapshot-unresolved --dry-run
degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --resnapshot-unresolved --force
```

#### Failure output

A refusal names the exchange, the refusal class, and the next action: unadopted staged/V2/all-NULL evidence points to `degenbot pool adopt-legacy --resnapshot-unresolved`; a reorged/invalidated baseline points to the same recovery; a schema-v24 database points to `degenbot database upgrade`. No refusal writes cursors, baseline, provenance, or discovery state, and `--force` never converts a refusal into a write.

#### Operator runbook: chain-1 V4 legacy recovery

This is the rehearsed chain-1 live-DB sequence for exchange 7
(`ethereum`/`uniswap_v4`). The schema-21 pre-b14 backup
(`~/.local/state/degenbot/db/degenbot.db.pre-b14-live-backup`) is only ever
opened read-only; all rehearsal writes ran on a scrubbed copy.

1. Stop the bot/supervisor and take a maintenance backup. On a copy, clear any
   inherited live run-registry rows to stopped (`administrative_stop`) because
   their recorded fence device/inode belongs to the live database directory.
2. Upgrade explicitly; ordinary opens never migrate:
   `degenbot database upgrade --force`. Confirm schema 25 plus
   `legacy_exchange_sync_evidence` and `legacy_baseline_subjects`; exchange 7
   holds an unresolved `v25_staging` row and keeps all 221,352 cursors pending.
3. Inspect read-only status:
   `degenbot pool status --chain ethereum --name uniswap_v4 --json` reports
   `legacy_adoption_required`, 221,352 total/pending pools, and no baseline.
4. Dry-run adoption against the read-only pre-b14 backup:
   ```bash
   degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 \
       --legacy-db ~/.local/state/degenbot/db/degenbot.db.pre-b14-live-backup \
       --rpc-url "$ETH_RPC_URL" --dry-run
   ```
   Expect `canonicalVerification: verified`, `markerBlock: 26575116`, marker
   hash `0xcf0db8f1b2c7a8825007f16b39ba001040268d2c941ed8d5f39e2c6c281b1dcb`,
   `adoptableCount: 208902`, `pendingCount: 12450`, 12,450 subject
   `null_stamp` refusals, `baseline.alreadyPresent: false`, and zero writes.
5. Apply the same command with `--force` in place of `--dry-run`. Exchange 7
   records the verified `legacy_backup` baseline at
   `26575116`/`0xcf0db8...1dcb`; 208,902 subjects seed `catching_up` cursors at
   the marker with provenance membership, while the 12,450 NULL-stamp subjects
   remain `pending` with named reasons. Re-running apply is idempotent
   (`alreadyPresent: true`, no write).
6. Run the bounded one-shot update (`degenbot pool update --to-block latest` or
   an explicit ceiling) and observe RSS. The coordinator verifies the baseline
   against canonical head, anchors V4 discovery at
   `after_block = 26575116 - 5000 = 26570116` (never block 0), and advances the
   live cohort without setting `covered_from_genesis`. Status keeps the baseline
   and reports the remaining pending/resnapshot counts.
7. Recovery disposition (staged/unadopted or invalidated baseline):
   `degenbot pool adopt-legacy --chain ethereum --name uniswap_v4 --resnapshot-unresolved --dry-run`
   then `--force`. The report names `resolved_by_resnapshot`; the baseline and
   provenance are cleared, baseline-dependent `catching_up`/`ready`/
   `snapshotting` subjects become `resnapshot_required`, pending subjects stay
   `pending`, and independent cursors/claim/frontier are preserved. Status then
   renders `resolved_by_resnapshot`.
8. Legacy refusals record retryable `anchor_unavailable` (non-blocking), so
   after `pool adopt-legacy` or `--resnapshot-unresolved` clears the exchange
   state the next `pool update` is admitted without `pool reset` or
   `database clear-updater`. Adopt or resolve before updating a staged exchange
   so the run does not stop on the refusal.

The reusable rehearsal harness is
`scripts/rehearse_v4_legacy_recovery.py`: the fixture phase exercises the
refusal/recovery matrix against small v25 fixtures and a deterministic local
JSON-RPC mock, and the big-db phase copies the live database, upgrades, adopts,
runs the bounded update with RSS/request-range observation, and verifies
recovery plus live/backup immutability.

### `degenbot pool status`

Probe-backed, read-only status for one chain's pool exchanges: discovery
completeness, per-pool liquidity summary, and run ownership plus fence-derived
health, including orphan registry records whose exchange configuration row is
gone.

```bash
degenbot pool status --chain CHAIN [--name NAME] [--json]
```

| Flag | Required | Meaning |
|---|---|---|
| `--chain <CHAIN>` | yes | Chain selector (a chain slug such as `base`/`ethereum`, or a numeric chain id). |
| `--name <NAME>` | no | Restrict to one DEX name slug stored in the database. A name filter matches only configured exchanges, never an orphan. |
| `--json` | no | Emit one deterministic JSON object on one line. |

The arm uses the shared `read_updater_status` spine (one query-only snapshot
transaction under shared maintenance participation plus live fence probes) and
attaches `exchange_sync_status` rows by projection key. It takes no exclusive
maintenance hold and no chain observation: no RPC is issued, and pool-exchange
health uses `RunRecord::health(probe, None, now_ms)` so an inherited registry
cursor can never produce a false `lagging` verdict.

Text output renders three groups per exchange:

```text
<chain> <exchange> active|inactive
  discovery:  scanned through <block> (<origin>, from genesis: yes|no)
              | from genesis: yes; scan frontier unavailable (claim retained)
              | from genesis: no; scan frontier unavailable
              | never scanned
              | legacy baseline at <block>; scanned through <block> (<origin>, from genesis: yes|no)
              | legacy baseline at <block>; from genesis: yes; scan frontier unavailable (claim retained)
              | legacy baseline at <block>; from genesis: no; scan frontier unavailable (baseline retained)
              | legacy_adoption_required (legacy evidence staged; run degenbot pool adopt-legacy or --resnapshot-unresolved)
              | legacy_baseline_invalidated (legacy baseline at <block> invalidated; run degenbot pool adopt-legacy --resnapshot-unresolved)
              | resolved_by_resnapshot (forward scan may proceed; not genesis coverage)
  liquidity:  <ready> ready, <catching_up> catching up, <pending> pending,
              <snapshotting> snapshotting, <resnapshot_required> resnapshot
              required, <missing_cursor> missing cursor, incomplete <N>,
              coverage floor <block|unknown>
  run:        <rendering below>
  health:     <run_health>
```

Discovery categories are the total ordered classification from ADR-119 W11 (first match wins): `legacy_baseline_invalidated` > `legacy_adoption_required` > `baseline_scanned` > `claim_baseline` > `baseline_only` > `resolved_by_resnapshot` > `scanned` > `claim_only` > `frontier_unavailable` > `never_scanned`. Blocking legacy states outrank every frontier; all legacy/baseline/resolution states outrank `frontier_unavailable`, which outranks only `never_scanned`. A claim-only row is the valid ADR-120 completeness state
`from genesis: yes; scan frontier unavailable (claim retained)` and is never
rendered as `never scanned`. A legacy baseline never renders `from genesis: yes`
unless an independent genesis claim coexists (`claim_baseline`); a resolved
exchange with a preserved NULL frontier renders `resolved_by_resnapshot`, never
`frontier_unavailable`. Read-only status performs no RPC: "verified legacy
baseline" in the baseline rows means the durable baseline's stored
`legacy_baseline_verification = verified` and not durably invalidated, and
`baseline_covered` is the stored forward-completeness fact (stored verified,
not invalidated, baseline block above family lookback, stored non-null scan
frontier with no stored gap, no blocking legacy state) without asserting
target/head reach; coordinator/run reports perform the live canonical
re-verification and target/head reach check (ADR-120 R3/R5).

Liquidity counts come from the subject union of `pools` and managed V4 pools
through their manager's exchange. A registered subject with no cursor row is
counted in `pending`, `missing_cursor`, and `incomplete`; the coverage and
snapshot floors are `unknown` (NULL in JSON) whenever any registered subject is
not live with complete coordinates. A configured exchange that has never run
still appears exactly once with its real discovery/liquidity data and
`run: none` / `health: not_applicable`.

Run-owner renderings:

- No run record: `run: none` and `health: not_applicable`; JSON `run: null`,
  `run_health: "not_applicable"`.
- Diagnostic-only record (`record_origin=diagnostic`, no `run_id`):
  `run: none (diagnostic record)` and `health: not_applicable`.
- Stopped/failed record: `run: <lifecycle> (<stop_reason>, <disposition>)`
  plus the owner ids `[run <run_id> epoch <writer_epoch> pid <process_id>]`
  when present; `health: not_applicable`.
- Owned active record:
  `run: <lifecycle> health <run_health> [run <run_id> epoch <writer_epoch> pid <process_id>] observed head <block|unknown> heartbeat age <age> ms|unknown`,
  with the fence state appended when health is `compromised` or `stale`
  (`fence missing`, `fence replaced`, `fence free`, or `fence held`). A
  first `starting` run with no observed head renders `observed head unknown`;
  a record with no heartbeat renders `heartbeat age unknown` and reports its
  actual stale/compromised health.
- An orphan registry row (exchange configuration deleted outside the view)
  renders as
  `<chain> pool-exchange:<exchange_id> [orphan] exchange configuration missing (orphan run)`,
  with unavailable discovery/liquidity lines, the preserved run record,
  disposition, and fence health, and contributes its outstanding disposition to
  the exit code.

`--json` schema (deterministic, keys sorted; entries ordered by exchange id
then projection key):

```json
{
  "command": "pool status",
  "chain_id": 8453,
  "name": null,
  "snapshot_at_ms": 1767225600000,
  "exchanges": 1,
  "records": 0,
  "disposition": null,
  "entries": [
    {
      "projection_key": "pool-exchange:8453:1",
      "orphan": false,
      "chain_id": 8453,
      "exchange_id": 1,
      "name": "uniswap_v3",
      "active": true,
      "discovery_state": "scanned",
      "discovery_state_present": true,
      "discovery_from_genesis": true,
      "discovery_scanned": true,
      "discovery_scanned_block": 100,
      "discovery_scanned_hash": "0x...",
      "discovery_origin": "genesis",
      "legacy_baseline_block": null,
      "legacy_baseline_hash": null,
      "legacy_baseline_source": null,
      "legacy_baseline_verification": null,
      "legacy_baseline_invalidated": false,
      "legacy_adoption_required": false,
      "resolved_by_resnapshot": false,
      "baseline_covered": false,
      "total_pools": 1,
      "pending_pools": 0,
      "missing_cursor_pools": 0,
      "snapshotting_pools": 0,
      "catching_up_pools": 0,
      "ready_pools": 1,
      "resnapshot_required_pools": 0,
      "incomplete_pools": 0,
      "liquidity_coverage_floor": 100,
      "snapshot_floor": 100,
      "run": null,
      "run_health": "not_applicable",
      "run_id": null,
      "writer_epoch": null,
      "process_id": null,
      "record_origin": null,
      "fence_device": null,
      "fence_inode": null,
      "record_version": null,
      "run_lifecycle": null,
      "run_mode": null,
      "run_observed_head": null,
      "run_stop_reason": null,
      "run_disposition": null,
      "run_heartbeat_at_ms": null,
      "run_started_at_ms": null,
      "run_last_error": null,
      "supervisor_disposition": null,
      "heartbeat_age_ms": null,
      "fence_state": "missing",
      "fence_probe_device": null,
      "fence_probe_inode": null
    }
  ]
}
```

For `claim_only`, `discovery_from_genesis` is `true`,
`discovery_scanned` is `false`, and the scanned block/hash/origin fields are
`null`. The legacy fields are independent of `discovery_state`:
`legacy_baseline_block`/`legacy_baseline_hash` are null when no baseline,
`legacy_baseline_source` is the provenance enum (`v25_staging`, `legacy_backup`,
`operator_attestation`) or null, `legacy_baseline_verification` is the stored
six-value verification result (only `verified` at baseline creation,
`mismatch` on durable invalidation, null without a baseline), and
`baseline_covered` is the ADR-120 stored forward-complete boolean for
read-only status (false for any `legacy_baseline_invalidated` or
`legacy_adoption_required` row; run/lifecycle reports evaluate the full live
predicate with target/head reach). A baseline never sets
`discovery_from_genesis`; an independent genesis claim may coexist
(`claim_baseline`). For an orphan, `orphan` is `true`, discovery/liquidity fields are
`null`, `chain_id`/`exchange_id` are parsed from the projection key, and the
run/disposition/health fields are preserved. When present, `run` carries the
full stored record (`run_id`, `writer_epoch`, `process_id`,
`record_origin`, `fence_device`/`fence_inode`, `record_version`,
lifecycle, stop reason, disposition, observed head/finalized, cursor mirror,
timestamps, error, predecessor, and clear satisfaction).

Exit codes fold the most severe outstanding disposition over the reported
entries through the shared table: `0` clean or no records, `75` retryable,
`64` operator action required, `69` intervention required (including an orphan
record whose clear is not acknowledged). Read failures use the ordinary console
failure codes.

### `degenbot pool reset`

Reset ONE exchange: the pool family's disaster door (ADR-111 D15).

```bash
degenbot pool reset --chain CHAIN --name NAME [--dry-run]
```

`--chain` and `--name` are both required and together name exactly one
exchange: there is no batch form and no all-exchanges selection. Reset exists
for a state no evidence can restore — the operator decides, the projection
returns to `ColdBoot`, and a new run starts from there. It is not a phase of
ordinary operation and it is not a repair tool for a refused chunk.

The purge of that exchange's pools, tick maps, V4 managed pools, continuous
evidence, `exchange_discovery_state` (including any legacy adoption baseline,
provenance membership, invalidation, and resolution state), legacy adoption
staging evidence, `pool_sync_cursors`, and
`pool_sync_event_receipts`, and the re-seed of the configuration substrate a
fresh activation writes (the exchange row's identity and its `pool_managers`
anchor), commit in ONE transaction under the database's exclusive maintenance
fence. The exchange row is configuration only (`id, chain_id, name, active,
factory, deployer`); no cold-boot cursor triple is written. `--dry-run` prints
the per-relation row counts and touches nothing. The run record a blocked exchange carries is acknowledged in the same
transaction when it declares this clear, so a supervisor's retry sees the
resolution. A record that stores a mode no run this binary can advance under — a
row a pre-cutover binary wrote — is acknowledged in that same transaction
whatever its disposition and declared clear, because a dead record declares
nothing a run can honour and the reset is the door for the state it describes;
the stored mode is left as the row spells it, and the acknowledgement is what
admits the run that follows.

```bash
degenbot pool reset --chain base --name uniswap_v3 --dry-run
degenbot pool reset --chain base --name uniswap_v3
```

The capability behind the arm is
[`PoolLifecycleWriter::reset_exchange`](../../rust/crates/foundation/degenbot-db/src/pool_lifecycle.rs).

### `degenbot exchange activate`

Activate an exchange for pool tracking. Creates the database entry if it does
not exist; idempotent when already active.

```bash
degenbot exchange activate --chain <CHAIN> --name <NAME>
```

`CHAIN` is a chain slug (`base`, `ethereum`) or a numeric chain id; `NAME` is the
DEX slug (`aerodrome_v2`, `uniswap_v3`, `uniswap_v4`, …). ADR-051 D5 collapses
the retired per-`(chain, DEX)` click verbs onto this one data-driven pair.
V4 exchanges additionally create a `pool_managers` row.

### `degenbot exchange deactivate`

Deactivate an exchange (its pools are not updated).

```bash
degenbot exchange deactivate --chain <CHAIN> --name <NAME>
```

## Supported Exchanges

### Base Mainnet
- Aerodrome V2, V3
- Pancakeswap V2, V3
- Sushiswap V2, V3
- Swapbased V2
- Uniswap V2, V3, V4

### Ethereum Mainnet
- Pancakeswap V2, V3
- Sushiswap V2, V3
- Uniswap V2, V3, V4

## Fee Structure

### V2 Fees
Fixed fee per pool:
- **Uniswap V2**: 0.3% (3/1000)
- **Sushiswap V2**: 0.3% (3/1000)
- **Swapbased V2**: 0.3% (3/1000)
- **Pancakeswap V2**: 0.25% (25/10000)
- **Aerodrome V2**: Variable (queried from factory via `getFee()`), includes stable pair flag

### V3 Fees
Tiered fee structure (basis points, denominator = 1,000,000):
- **500 bps** (0.05%) - Stable pairs
- **3000 bps** (0.3%) - Standard pairs
- **10000 bps** (1.0%) - Exotic pairs

### V4 Fees
Dynamic fee support:
- Range: 0 to 1,000,000 bps (0% to 100%)
- Specified per pool in PoolKey

## Pool Discovery Events

### V2: PairCreated Event

**Event Hash**: `0x0d3648bd0f6ba80134a33ba9275ac585d9d315f0ad8355cddefde31afa28d0e9`

Used by: Uniswap V2, Pancakeswap V2, Sushiswap V2, Swapbased V2

### V3: PoolCreated Event

**Event Hash**: `0x783cca1c0412dd0d695e784568c96da2e9c22ff989357a2e8b1d9b2b4e6b7118`

Used by: Uniswap V3, Pancakeswap V3, Sushiswap V3, Aerodrome V3. **Aerodrome V3**: Fetches fee from factory after discovery.

### V4: PoolCreated Event

**Event Hash**: `0xdd466e674ea557f56295e2d0218a125ea4b4f0f6f3307b95f85e6110838d6438`

## Liquidity Update Processing

### V3 Mint Event

**Event Hash**: `0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde`

**Processing**: Adds `liquidity_gross` and `liquidity_net` across tick range. Updates tick bitmap at word boundaries.

### V3 Burn Event

**Event Hash**: `0x0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c`

**Processing**: Subtracts `liquidity_gross` and `liquidity_net` across tick range. Deletes position if balance reaches zero.

### V4 ModifyLiquidity Event

**Event Hash**: `0xf208f4912782fd25c7f114ca3723a2d5dd6f3bcc3ac8db5af63baa85f711d5ec`

**Processing**: Single event with signed `liquidityDelta` (positive for add, negative for remove). Updates managed pool tables.

## Mock Pool Helpers

Mock pool classes (`MockV3LiquidityPool`, `MockV4LiquidityPool`) are lightweight pool implementations used to simulate liquidity updates and validate tick calculations without expensive operations (state locking, notifications, caching).

**Simplifications**:
- No-op `_state_lock`, empty `_notify_subscribers()`, `_invalidate_range_cache_for_ticks()`
- `_initial_state_block` set to `MAX_UINT256` to skip in-range modifications
- Full (non-sparse) liquidity mapping

**Usage**: Load state from database → create mock → process events chronologically → export validated mappings back to database.

## Data Model Updates

The Rust `degenbot-db` schema owns the tables below. Python callers receive typed
row mirrors from `degenbot.db`; the updater writes through Rust-owned seams:

| Table | Fields Updated | Notes |
|-------|----------------|-------|
| `exchanges` | `active` (plus configuration identity `chain_id`, `name`, `factory`, `deployer`) | Configuration only (schema v24): no progress-looking columns; never snapshot-seed, completion, or resume authority |
| `exchange_discovery_state` | `covered_from_genesis`, `scanned_block`, `scanned_hash`, `scanned_origin`, plus v25 legacy adoption facts (`legacy_adopted_block`, `legacy_adopted_hash`, provenance source, invalidation/resolution state) | Per-exchange discovery completeness: independent historical genesis claim plus durable canonical-hash scan frontier; absent row = never scanned, claim-only row is valid (rendered `claim_only`, never `never scanned`). The legacy adoption baseline is independent of the claim/frontier and never claims block-0 coverage (ADR-119 W9, ADR-120 R1–R3) |
| legacy adoption preservation / provenance relations (schema v25, schema card names them) | staged marker/discovery evidence, per-subject adoption provenance bound to the adopted snapshot coordinate/hash | Preserved unadopted legacy evidence (including V2/all-NULL staging) and baseline membership; cleared only by adoption or `--resnapshot-unresolved`; reset/purge removes them with the exchange |
| `exchange_sync_status` | Derived read-only view | One row per configured exchange (LEFT JOIN discovery, subject/cursor aggregate, run registry): discovery/liquidity counts and sticky floors plus run record; not liveness evidence and never a writable summary table |
| `pool_sync_cursors` | `state`, `snapshot_block`, `snapshot_hash`, `synced_through_block`, `synced_through_hash` | Per-pool liquidity progress and coverage truth, committed with the chunk; initial state `pending`, aggregate non-ready count `incomplete` |
| `pool_sync_event_receipts` | Applied event positions | Per-pool redelivery dedupe receipts committed with the cursor/coverage |
| `erc20_tokens` | New rows created | For token0/token1/currency0/currency1 |
| `pools` | New rows created | V2/V3 pool metadata from factory events |
| `uniswap_v4_pools` | New rows created | V4 pool metadata from manager events |
| `pool_managers` | New rows created | V4 manager metadata (on activate) |
| `liquidity_positions` | `liquidity_net`, `liquidity_gross` | Upsert from V3 liquidity events |
| `initialization_maps` | `bitmap` | Upsert from V3 tick bitmap updates |
| `managed_pool_liquidity_positions` | `liquidity_net`, `liquidity_gross` | Upsert from V4 liquidity events |
| `managed_pool_initialization_maps` | `bitmap` | Upsert from V4 tick bitmap updates |

## Algorithm Details

### Batch and chunk processing

The coordinator processes snapshot batches and bounded
`CATCH_UP_SCAN_CHUNK_BLOCKS` catch-up scans; each step commits family rows, per-pool
cursors/coverage, receipts, and its scan frontier in one transaction.

### Event Ordering

Events are processed in block number, then log index order to ensure chronological processing within blocks:

```python
sorted(all_events, key=operator.itemgetter("blockNumber", "logIndex"))
```

Invariants enforced by assertions:
- New event block ≥ last update block
- Same block events must have increasing log index

### SQLite Variable Limits

Upsert operations are chunked to stay below SQLite's 32,766 variable limit per batch statement:

- **Liquidity positions**: 30,000 rows per chunk (4 keys/row)
- **Initialization maps**: 30,000 rows per chunk (3 keys/row)

Zero-bitmap words (all ticks uninitialized) are excluded from upserts to reduce database size.

## Configuration

The command uses Web3 connections from degenbot config file. Each active chain must have an RPC endpoint configured.

### Required Config

```toml
[rpc]
1 = "https://mainnet.example.com"  # Ethereum mainnet
8453 = "https://base.example.com"    # Base mainnet
```

## Dependencies

- **Database**: Rust `degenbot-db` owner, consumed through the stable `degenbot.db` Python mirror
- **Blockchain**: Rust `degenbot-rpc` / `degenbot-pool-updater` for RPC calls
- **Math**: Rust `degenbot-math` + `degenbot-pools` (tick bitmap, tick math, liquidity math)
