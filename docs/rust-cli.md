---
title: Rust CLI (the degenbot console)
category: cli
tags:
  - cli
  - rust-owned
  - database
related_files:
  - ../rust/crates/shells/degenbot-cli/src/argv.rs
  - ../rust/crates/shells/degenbot-cli-core/src/command.rs
  - ../rust/crates/shells/degenbot-cli-core/src/error.rs
  - ../rust/crates/foundation/degenbot-config/src/resolvers.rs
complexity: standard
---

# Rust CLI (the degenbot console)

The `degenbot` console is a **Rust binary** (ADR-051). Milestones one and two of updater durability
are **accepted** (ADR-111/ADR-112) and the exit-code table below is their supervisor contract;
continuous updater sync (`aave sync`) is live over the reusable `ContinuousSyncRunner` (bounded
observation rounds, evidence caps, reaper, and reorg recovery), with committed market-scale recovery
[measurements](updater-durability-measurements.md) and the concurrent acceptance soak
(`just concurrent-soak`) as its evidence. Evidence map:
[updater-durability-acceptance](updater-durability-acceptance.md).

One argv declaration
exists — the clap v4 tree in `degenbot-cli`
(`rust/crates/shells/degenbot-cli/src/argv.rs`) over the clap-free command model in
`degenbot-cli-core` (`rust/crates/shells/degenbot-cli-core/src/command.rs`). The
Python console script is a five-line passthrough to the same binary
(`degenbot._ffi.cli_main`), so Python and Rust operators run the same program
with the same vocabulary. Invoke it as `uv run degenbot <command>` (the
console script) or `uv run python -m degenbot <command>` — both route through
the same `cli_main`; `uv run degenbot` is the primary entry point.

After a Rust change, rebuild the extension before driving the console (`just
dev`); at startup the console warns on stderr when the loaded extension
predates the source tree.

Rendering, prompting, progress, and SIGINT are the façade's job; execution returns typed reports and one `CliError → ExitCode`
mapping (ADR-051 D1/D2/Q1).

This page is the authoritative command/flag/exit-code reference. Per-domain
background lives in the sibling pages: [database](cli/database.md),
[pool](cli/pool.md), [aave](cli/aave.md).

## Global options

Accepted before **or** after the subcommand (clap `global = true`).

| Option | Resolved value / cascade |
|---|---|
| `--database <PATH>` | SQLite database path: `--database` > `DEGENBOT_DB_PATH` > `~/.local/state/degenbot/db/degenbot.db` (XDG state home) |
| `--chain-id <CHAIN_ID>` | Session chain id: `--chain-id` > `DEGENBOT_DEFAULT_CHAIN_ID` |
| `--node <URI>` (repeatable) | Node RPC endpoint. The value classifies its own transport (`ws://`/`wss://`, `http://`/`https://`, `ipc://` or a socket path), which is what lets a feed consumer take an IPC or WS value and refuse an HTTP one. A value no transport can serve (e.g. `ftp://host`) is a usage error, exit 2. The explicit layer outranks the per-chain `DEGENBOT_RPC_CHAINID_<id>` env name and the `nodes.endpoints` file list. |
| `-h, --help` | Print help and exit 0. |
| `-V, --version` | Print the workspace version and exit 0. |

These value options are the **driver-domain resolvers** (ADR-051 D8), owned
by `degenbot-config` (`rust/crates/foundation/degenbot-config/src/resolvers.rs`): each is a
cascade over an explicit argument, the environment, and the `database.path` /
`session.chain_id` / `nodes.*` file tables, with the winning layer reported as
provenance, with the file the BASE layer. The pre-0.6 `[rpc]`/`[ws]`/
`[database] filepath`/`default_chain_id` spellings stay refused (see
[config-migration](config-migration.md)).

## Commands

### `degenbot database`

| Command | Flags | Behaviour |
|---|---|---|
| `database backup` | — | Write the `.db.bak` sibling; prompts for confirmation only when the backup target already exists. The copy holds the source's `BackupGuard` (shared maintenance participation plus the source's `.backup.lock`), so exclusive maintenance is refused while it runs and the copy is refused while maintenance is exclusive. |
| `database reset` | `--force` | Remove and recreate the database at the current schema (prompts unless `--force`). |
| `database restore` | `--source <PATH>`, `--destination <PATH>`, `--expect-sha256 <HEX>`, `--expect-schema-version <N>`, `--row-probe <JSON_OR_FILE>` (repeatable), `--previous-binary <PATH>` (REQUIRED), `--force`, `--json` | Normal rollback path for the irreversible v24 contraction: restore the verified pre-upgrade backup onto the destination under the destination maintenance fence. Required flags all validate before prompt/staging/mutation; omitting `--previous-binary` rejects nonzero before any mutation (no unvalidated mode). Stages the complete file set + fsyncs, derives the canonical normalized Stage-B golden automatically from a manifest-free copy of the digest-verified source using the exact `<previous-binary> --database <copy> database status` invocation, quarantines originals/sidecars with a write-ahead phase manifest, publishes atomically, runs Stage A (schema/integrity/all row probes) and Stage B (normalized previous-binary status contract) while the live destination remains fenced/quarantined/manifest-tracked, then VERIFIED/COMMITTED cleanup (staging/validation/quarantine removed, manifest last, fence released). Stage-A/B failure holds `PUBLISHED` + manifest + quarantine (no VERIFIED, no auto rollback) and requires `--recover`. Pre-publish failures auto-rollback originals byte-for-byte. `--json` emits one deterministic object; prompts unless `--force`. Details/runbook: [database CLI](cli/database.md#restore-runbook-and-operator-checklist). |
| `database restore --recover <PATH>` | `--recover <PATH>`, `--json` | Recovery-only mode (mutually exclusive with normal restore flags): under the destination maintenance fence, perform ONLY manifest phase-table recovery/roll-forward/cleanup (never opens or creates the schema), idempotently returning `no_manifest`, `rolled_back`, or `completed_committed`; nonzero with manifest/quarantine retained on failure. |
| `database upgrade` | `--force` | Apply the pending Rust schema steps (ADR-112 D11) — the only operation that migrates, under an exclusive sibling `.maintenance.lock`. Shape-preflights before trusting any stamp: a verified current v24 target is a true no-op (no writes/re-stamp); a well-formed Rust-owned schema stamped behind the binary applies the ordered steps; a recognized legacy/pre-v24 shape mismatch (for example a baseline bare-stamped v23 over a v22 shape missing `exchange_scan_frontiers`) routes through the shared full target transformation (absent frontier treated as absent, claims/data/FKs preserved, target verified, v24 stamp written last); an empty file is created fresh; a legacy Alembic-marker file is healed; a malformed/unrecognized shape refuses typed `SchemaShapeMismatch` with no stamp mutation (restore the verified pre-upgrade backup, then rerun upgrade/heal); a foreign file is refused; a concurrent maintenance holder is refused. Prompts unless `--force`. |
| `database compact` | — | `VACUUM` the database under the exclusive sibling `.maintenance.lock`; never prompts. |
| `database cutover` | `--dry-run`, `--force` | One-way shape-preflighted conversion into Rust schema ownership at the current v24 target (ADR-010), under the exclusive sibling `.maintenance.lock`. A verified current target is a true no-op (`already Rust-owned`, no re-stamp); a well-formed Rust-owned database stamped behind refuses `MigrationRequired` (exit 69; run `database upgrade`) leaving schema/stamp unchanged; a LegacyAlembic or recognized legacy-shaped Rust-owned mismatch runs the shared full target transformation (discovery backfill, pending rewrite, view, legacy contraction) in one atomic transaction with target verification and the v24 stamp written last — failure rolls back to the original marker/schema; a fresh/empty file is refused as nothing to do; malformed shapes refuse typed `SchemaShapeMismatch` without stamp mutation; foreign files are refused. Dry-run preflights and writes nothing. Prompts unless `--force`. |
| `database heal` | `--dry-run`, `--force` | Out-of-place dump-and-restore rebuild into the current Rust target (ADR-011), under that same exclusive `.maintenance.lock` fence (it holds no lock of its own). Legacy heal transforms before verification: rewrites `discovered` cursor state to `pending`, derives `exchange_discovery_state` from legacy claims/frontiers (frontier-only, claim-only, both, neither, absent frontier table treated as absent frontier), preserves counts/FKs, verifies counts/FKs/status view, and writes the v24 stamp last before the atomic swap. Current verified target is a no-op; well-formed Rust-owned behind refuses `MigrationRequired`; a recognized legacy-shaped Rust-owned mismatch is repaired; malformed shapes refuse `SchemaShapeMismatch`; a legacy Alembic-marker DB is accepted; a foreign file is refused. Prompts unless `--force`. |
| `database inspect` | — | Read-only schema-state report (`legacy_alembic` / `fresh_standalone` / `rust_owned` / `unrecognized`); never writes. |
| `database status` | `--json` | Read-only updater status report (ADR-112 D11): every registered projection's `ProjectionId`, cursor (origin/block/hash), continuous eligibility with the finalized observation and time that produced it, current run record (lifecycle, disposition, stop reason, refused target spec/family, pending operator action, predecessor `RunId` and `superseded_origin`, declared administrative clear, `record_version`, pinned `clear_ack`, evidence usage, last error), pool-exchange discovery/liquidity summary from `exchange_sync_status`, and the fence-derived health. Configured never-run exchanges appear once with real discovery/liquidity and `run: null`/`run_health: not_applicable`; orphan registry rows whose exchange configuration was deleted stay visible with null discovery/liquidity and preserved run/disposition/fence health. Health uses `RunRecord::health(probe, None, now_ms)` for pool and Aave projections and never judges cursor lag. One query-only snapshot under shared maintenance participation: no RPC, no maintenance hold. `--json` emits one deterministic object (sorted keys, entries by family) covering configured and orphan entries with the same vocabulary and exit parity. Exits its most severe outstanding disposition (0/75/64/69). Pool-exchange discovery uses the W11 total ordered vocabulary (`legacy_baseline_invalidated` > `legacy_adoption_required` > `baseline_scanned` > `claim_baseline` > `baseline_only` > `resolved_by_resnapshot` > `scanned` > `claim_only` > `frontier_unavailable` > `never_scanned`) and exposes `legacy_baseline_block`/`legacy_baseline_hash`/`legacy_baseline_source`/`legacy_baseline_verification`/`legacy_baseline_invalidated`/`legacy_adoption_required`/`resolved_by_resnapshot`/`baseline_covered` alongside the independent discovery fields. JSON schema and text example: [database CLI](cli/database.md#degenbot-database-status). |
| `database migrate-pool-sync` | `--exchange <ID>`, `--target <BLOCK>`, `--resnapshot-unit <N>`, `--dry-run`, `--force` | Classify and apply one exchange's legacy fixed-pin rows into per-pool cursors (local/offline); refuses any exchange carrying legacy adoption staging, baseline/provenance membership, invalidation, or resolution state with typed `LegacyAdoptionRefusal` (exit 64), zero cursor writes, and direction to `degenbot pool adopt-legacy` (unadopted/staged evidence) or `degenbot pool adopt-legacy --resnapshot-unresolved` (adopted/invalidated/resolved state); dry-run and apply refuse identically before any prompt/fence. |
| `database clear-updater` | `--projection <KEY>`, `--reason <TEXT>` | Acknowledge a blocked updater run record under the exclusive sibling `.maintenance.lock` (ADR-112 D10): a missing fence is recreated, a foreign inode is re-recorded without replacing the file, an intact fence is acknowledged untouched. `KEY` is `aave-market:<id>` or `pool-exchange:<chain>:<exchange>`; the acknowledgement reports the pinned record version, the record origin, the predecessor run, and the fence identity. Never an automatic takeover — stop the old process first. |

### `degenbot exchange`

| Command | Flags | Behaviour |
|---|---|---|
| `exchange activate` | `--chain <CHAIN>` `--name <NAME>` (both required) | Activate a DEX deployment: resolve `(chain, name)` through the `degenbot-uniswap` deployments registry and write the discovery row. Idempotent: an already-active pair reports `Exchange is already activated.` |
| `exchange deactivate` | `--chain <CHAIN>` `--name <NAME>` (both required) | Deactivate a DEX deployment. Idempotent: an already-inactive pair reports `Exchange is already deactivated.` |

`CHAIN` is a chain slug (`base`, `ethereum`) or a numeric chain id; `NAME` is the
DEX name slug stored in the database (`aerodrome_v2`, `uniswap_v3`,
`uniswap_v4`, …). ADR-051 D5 collapses the retired 34 click verbs onto this
one data-driven pair.

### `degenbot pool`

| Command | Flags | Behaviour |
|---|---|---|
| `pool update` | `--chain-id <CHAIN_ID>` (global; explicit single-chain selection), `--to-block <BLOCK>`, `--follow` (mutually exclusive with `--to-block`), `--silent` | Shared coordinator-driven: without an explicit CLI `--chain-id`, updates every chain with active exchanges in ascending chain-id order (env/config session-chain defaults do not narrow it); an explicit `--chain-id` updates only that chain. One-shot advances every activated exchange through per-pool snapshot/synced-through cursors toward the target ceiling with fresh per-batch pins; `--follow` follows continuously until cooperative cancel/SIGINT (selected chains concurrently) and returns a truthful durable partial report. Reports derive from the shared subject union (including cursor-less registered subjects as `pending`/`missing_cursor`/`incomplete`), coverage floor, committed batches, durable `exchange_discovery_state` (scanned frontier/claim), and last head; no exchange-wide stamp. Retired `--chunk`, `--max-block-range`, `--checkpoint-cadence`, verification flags, and `pool sync` are unknown argv. Discovery uses each family’s factory census and creation-event scan; no bootstrap command or registry manifest exists. A terminal gets a phase-aware progress bar on stderr (census, catch-up blocks, snapshot pools/pin/subphase, one row per active chain); non-terminal stderr gets throttled plain progress lines; `--silent` detaches both while stdout keeps the final report. |
| `pool status` | `--chain <CHAIN>` (required), `--name <NAME>`, `--json` | Probe-backed read-only status for one chain's pool exchanges: three groups per exchange — discovery using the W11 total ordered classification (`legacy_baseline_invalidated` > `legacy_adoption_required` > `baseline_scanned` > `claim_baseline` > `baseline_only` > `resolved_by_resnapshot` > `scanned` > `claim_only` > `frontier_unavailable` > `never_scanned`; claim-only renders `from genesis: yes; scan frontier unavailable (claim retained)`, never `never scanned`; `baseline_covered` is the stored forward-completeness fact separate from any genesis claim), liquidity (ready/catching up/pending/snapshotting/resnapshot required/missing cursor counts, incomplete, coverage floor or unknown from the subject union including cursor-less V2/V3 and managed-V4 subjects), and run (none, diagnostic-only, stopped/failed with owner ids, or owned with run id/epoch/pid, observed head or unknown, heartbeat age or unknown, fence state when compromised/stale). Configured never-run exchanges appear once; orphan registry rows render `exchange configuration missing (orphan run)` with unavailable discovery/liquidity, preserved run/disposition/fence health, and worst-disposition exit contribution. Health is `RunRecord::health(probe, None, now_ms)` and never cursor-lagging. `--json` emits one deterministic object with `discovery_state`/`discovery_state_present`/`discovery_from_genesis`/`discovery_scanned`/`discovery_scanned_block`/`discovery_scanned_hash`/`discovery_origin`/`legacy_baseline_block`/`legacy_baseline_hash`/`legacy_baseline_source`/`legacy_baseline_verification`/`legacy_baseline_invalidated`/`legacy_adoption_required`/`resolved_by_resnapshot`/`baseline_covered`, liquidity summary, run fields, and explicit `run_health`; exit codes fold the most severe outstanding disposition through 0/75/64/69. Read-only: no RPC, no maintenance hold. Schema: [pool CLI](cli/pool.md#degenbot-pool-status). |
| `pool adopt-legacy` | `--chain <CHAIN>` and `--name <NAME>` (required); source: `--legacy-db <PATH>` or `--anchor-block <BLOCK> --anchor-hash <HASH>` (mutually exclusive, default `v25_staging`); `--rpc-url <URL>` (adoption modes); `--resnapshot-unresolved` (local/offline recovery, mutually exclusive with `--legacy-db`/`--anchor-*`; supplied `--rpc-url` ignored); `--dry-run`, `--force` | One-time atomic adoption of a legacy-synced exchange (ADR-119 W1-W10) or the local/offline `--resnapshot-unresolved` recovery disposition. Requires schema v25 (behind returns typed `MigrationRequired` naming `degenbot database upgrade`, exit 69); ordinary opens never auto-upgrade. Marker canonical hash is verified through `--rpc-url` BEFORE the writer fence and SQLite transaction; `canonicalVerification` is one of `verified`/`mismatch`/`unavailable`/`missing_hash`/`malformed_hash`/`wrong_chain` (only `verified` may plan/apply). Admission adopts only V3/V4 subjects with non-NULL family stamps at/below the marker, seeds `catching_up` at the marker, transitions `evidence_behind` live rows to `resnapshot_required` with D7 receipt invalidation, preserves `evidence_ahead`/independent cursors, and names each non-adoptable subject (`evidence_ahead`, `evidence_behind`, `family_no_per_subject_stamp`, `null_stamp`, `stamp_after_anchor`, `ambiguous_family_state`) in `refusals[]` sorted after any whole-run entry. Whole-run refusals: `missing_marker_hash`, `malformed_marker_hash`, `canonical_mismatch`, `canonical_unavailable` (exit 75), `wrong_chain_rpc`, `anchor_within_lookback`, `no_legacy_evidence`, `schema_migration_required` (exit 69), `no_adoptable_subjects`, `exchange_evidence_conflict` (exit 64). `--force` skips only interactive confirmation of an already-valid plan and never overrides any refusal. Apply commits baseline, provenance membership, cursor seeding/transitions, and staging update in ONE writer-fenced transaction (any fault rolls back all cursors/baseline); a valid same-coordinate baseline is idempotent (`alreadyPresent:true`). Dry-run writes nothing. Deterministic JSON report keys: `command`, `mode` (`adopt`/`resnapshot_unresolved`), `dryRun`, `chainId`, `exchangeId`, `name`, `evidenceSource`, `markerBlock`, `markerHash`, `canonicalVerification`, `adoptableCount`, `pendingCount`, `resnapshotRequiredCount`, `refusals[]` (`subject`/`class`/`reason`/`scope`), `baseline` (`label`/`block`/`hash`/`source`/`alreadyPresent` or null), `resolution` (`label`/`preservedCount`/`resetCount`/`clearedStagedEvidence`/`clearedBaseline` or null). |
| `pool reset` | `--chain <CHAIN>` and `--name <NAME>` (both required), `--dry-run` | Reset exactly ONE exchange: purge its pools, liquidity maps, continuous evidence, `exchange_discovery_state`, `pool_sync_cursors`, and `pool_sync_event_receipts`, then re-seed the configuration substrate (exchange identity plus `pool_managers` anchor; no cursor triple) in one transaction under the exclusive maintenance fence. There is no all-exchanges form. |
| `pool verify` | `--rpc-url <URL>`, `--chain <CHAIN_ID>`, `--block <BLOCK>`, `--pool <POOL>`, `--family <v3\|v4>` (all required), `--pool-manager <ADDRESS>` (V4 only) | Compare a pool's committed liquidity map against on-chain truth at `--block`; prints GREEN/RED with named divergences. |

`BLOCK` is a block tag (`earliest`, `finalized`, `safe`, `latest`, `pending`,
`<number>`) with an optional `:offset`, e.g. `latest:-64` or `safe:128`.
`aave update` accepts the same vocabulary.

`pool update` is coordinator-driven through the shared `run_chain_sync` entry:
one-shot (an omitted `--to-block` or a bare `latest` drives until no pool is
pending; a numeric target or other tag resolves to an exact target ceiling) and
`--follow` (continuous until cooperative cancel/SIGINT, returning the durable
partial report; exit 0 on operator cancel, typed nonzero on a coordinator
failure). The Python `degenbot.updater.run_pool_update` entry routes the same
one-shot/follow policies through that shared entry and installs a Unix
SIGINT-to-cancel bridge around detached follow runs. The legacy forward pool-sync
engine, its knobs, and the exchange-marker liquidity authority are gone; reports
derive from per-pool rows plus scan frontier/last-head evidence. Shared Aave
continuous machinery and shared transaction primitives stay.

### `degenbot aave`

| Command | Flags | Behaviour |
|---|---|---|
| `aave activate` | — | Activate the Aave V3 market for the session chain (Ethereum default 1 when no chain layer supplied a value). |
| `aave deactivate` | `--name <MARKET>` (default `Aave Ethereum Market`) | Deactivate a market. |
| `aave reset` | `--name <MARKET>` (default `Aave Ethereum Market`), `--dry-run` | Purge one market's populated state, then re-run the cold-boot update a fresh empty database takes for it. |
| `aave update` | `--chunk`, `--max-block-range`, `--to-block`, the verify group, `--verify-all-interval`, `--one-chunk`, `--dry-run`, `--backup` / `--no-backup` | Advance Aave V3 position state for active markets, reporting each market's own terminal disposition. |
| `aave sync` | `--name <MARKET>` (default `Aave Ethereum Market`), `--chunk`, `--max-block-range`, `--checkpoint-cadence` (default `32`), `--max-unfinalized-blocks` (default `256`), `--max-evidence-bytes` (default `268435456`), the verify group, `--verify-all-interval`, `--silent` | Follow one market's continuous branch in the foreground: classify the stored state, run the journal-free catch-up to the finalized baseline when required, then prove the branch and process every block up to the observed head, capturing a checkpoint at the cadence. Every pass first proves the run's own block against the chain's canonical block at that height, bounded by the observed head; a mismatch — including a branch the head sits below — takes the recovery pass described under [Continuous reorg recovery](#continuous-reorg-recovery). A candidate that would leave more than `--max-unfinalized-blocks` blocks above the observed finalized watermark, or whose projected post-reaper evidence would exceed `--max-evidence-bytes`, records `Paused` instead: the run keeps its fence, branch, cursor, and evidence, waits a bounded interruptible interval, and retries the same block under a fresh observation once finality or a prune admits it. Runs until interrupted; `Ctrl+C` records an administrative stop and exits cleanly, including while paused, and external supervision owns the restart. No `--to-block`: the observed head bounds the loop. Observation rounds are bounded (ADR-111 D8): a provider that stops answering pauses the run for the fixed retry delay twice and stops it `ObservationExhausted` (retryable) on the third consecutive spent round, a head whose finalized read came back null pauses twice and stops `FinalizedUnsupported` on the third, and one canonical round resets both budgets. Startup is fail-fast, and a provider failure while fetching a block or resolving a terminal anchor stops immediately with `ObservationExhausted`. The console renders the run's [status lines](#continuous-status) as it works; `--silent` detaches them. |

#### Continuous status

An unbounded follow loop has no percentage to paint, so `aave sync` renders one status line per event
the run reports, on stderr: its opening position (`aave continuous: following from_block=…`), each
committed block with the pre-commit verify gate's own numbers (`aave continuous: block committed
block=… events_applied=… touched_users=… verify_ms=…`), each checkpoint the cadence captured, each
branch recovery and evidence reap. The two lines that report NO progress are throttled to one per
minute, because both otherwise repeat on every one-second poll: `aave continuous: caught up
branch=… head=… finalized=…` while the chain serves no block above the branch — how a live run is
told apart from a wedged one — and `aave continuous: candidate paused at an evidence cap` with the
cap it waits on and the evidence it retains. A paused observation round states its retry delay once
per strike (`aave continuous: round paused; retrying after the fixed delay`), and the three-strike
exhaustion ends the run as a refusal rather than a status line. During the catch-up phase the chunk
percentage still paints through the bar (`aave update`'s own surface).

`--silent` is this command's own switch: it detaches every console surface the run declared — the
status lines and the catch-up bar — and leaves the run's final report on stdout and its log records
untouched (a WARN or ERROR is never a status line). Nothing is lost by silencing: the same events are
ordinary `degenbot::aave` INFO records, so `RUST_LOG=degenbot::aave=info` shows them through any sink,
including Python's driver console.

#### Continuous reorg recovery

A continuous branch is exact block identity, so a replaced block invalidates it. Each following pass
takes ONE canonical header read at the branch cursor's height and compares it to the cursor's hash;
a match is a no-op. A mismatch (or a cursor above the observed head, which no anchor can prove)
persists `Recovering` and then, outside every database transaction:

1. reads the market's retained frames and checkpoints with the read-only retained-anchor lookup,
   bounded below by the observed finalized watermark and above by `min` of the old branch and the
   observed head;
2. walks that staircase deepest-first, one header read per height, until a retained position matches
   the chain — the common ancestor;
3. acquires the linked canonical segment from the common ancestor through the lower of the observed
   head and the branch's next height (one anchor when that height IS the ancestor), and hands the
   writer the separated heights: the segment starts at the ancestor, and the first replaced height is
   the block above it. No header is acquired for a height no retained position occupies and none for a
   block above the branch's next one, so a branch that has fallen a long way behind the head pays the
   unfinalized window rather than the lag on every recovery, and the ordinary one-block path
   re-processes the rest. Proving that one extra height is what tells a no-progress recovery apart: a
   candidate whose own header does not link is the chain answering inconsistently, and it stays the
   typed unlinked-segment refusal rather than a silent retry.

The writer then restores the newest retained checkpoint at or below the ancestor and replays the
retained span through the ordinary relational apply, deletes the abandoned evidence, installs the
recovered branch and numeric cursor, and records `CatchingUp` — all in one fenced transaction. The
console rebuilds the fetch plan from the rows that transaction restored, clears the endpoint-dirty
state, and continues one block at a time on the replacement branch in the same process, re-judging the
evidence caps and the per-block verification for every replacement candidate.

A restart is classified by the caller's own verdict about the stored branch. A branch the chain no
longer serves is a resume that has proved nothing yet, so the classification states no continuous
eligibility and no observation: the first pass takes the recovery path below, and that transaction's
commit is what claims the restored branch `Eligible` with its own observation. A recovery the evidence
cannot base therefore leaves the market's stored claim untouched, exactly as it leaves every relational
and evidence row.

A canonical match AT the finalized watermark is a valid recovery base. When nothing retained at or
above the watermark is canonical, no automatic recovery may move relational state: the run records the
typed `ResetRequired` stop (exit code 69, intervention required) and releases its fence with the
relational rows, the recovery evidence, the continuous claim, and the numeric cursor byte-identical —
the noncanonical branch is preserved for the operator's reset. A candidate whose header names another parent between
the pass's branch proof and its own exact anchor read is a typed branch discontinuity, not a failure:
the next pass takes a fresh observation and the recovery pass under it, so no stale observation can
silently retry. A structural refusal — a header, evidence-decode, plan, or coverage defect — stays a
nonretryable run failure, because a retry re-reads the same rows. An operational fault inside the
recovery transaction (the connection, the file, a held maintenance fence, the abandoned-row deletes)
records `AnchorUnavailable` instead: exit code 75, a retryable disposition, the fenced run's
noncanonical branch, and every relational row as it was, so the supervisor's restart re-plans against
the same evidence.
| `aave position show` | `<ADDRESS>` (positional), `--market <MARKET>` (default `Aave Ethereum Market`) | Print a user's collateral and debt positions. |

#### Aave-dependent strategy admission

A strategy declares the Aave market DB state it consumes through its facet's
`aave_markets` config key (`strategy.mevblocker_backrun.aave_markets` /
`strategy.txpool_backrun.aave_markets`, comma-separated market ids; unset = pool-only). The
backrun driver's boot runs the startup admission before any driver starts
(`BackrunDriver::start` refuses with its typed `AaveAdmission` boot error, whose payload is the
typed boot-refusal category — missing database, untracked database, malformed declaration,
incoherent declaration, unresolvable scope, failed observation, or the startup admission's own
refusal — never a rendered string), and every new frame
crosses the same judgment at `run_frame` — the work-admission seam — before any pipeline stage
reads state: a refusal ends the pass with the `aave_work_refused` decision reason and a bounded
`HealthLossReason` label on the `aave` telemetry domain, while a frame already admitted runs
against the `PinnedAaveState` its own admission took (the pin's chain anchor is the work unit's
anchor and its market snapshot facts ride the frame's `stages` trace). The decision-facing
position reads — the settlement and backrun arms' `read_position` through the session registry —
read through the boot-bound `AaveCurrentPositionObserver`: every read is a `RequireCurrent` read
against a fresh chain observation, so it is refused while no healthy continuous updater serves the
market. Exploratory `aave position show` and the offline analysis keep their own `Observe` reads.
A SIGKilled writer's free projection fence refuses immediately (no 30-second heartbeat wait), a
missing fence under an active run refuses as compromised, and pool-only strategies — which declare
nothing — impose no updater requirement at all: their `Observe` construction snapshots, live chain
feed, and pinned anchors are unchanged. Expected updater advancement is not a warning anywhere:
the updater advancing the database is its job.

### `degenbot fleet` / `degenbot path` (live operator channel)

These are a JSON-lines Unix-domain-socket client (ADR-051 D6); the running
bot's `OperatorServer` is the authority. `--socket` resolves through
`--socket` > `DEGENBOT_OPERATOR_SOCKET` > `~/.config/degenbot/operator.sock`.

| Command | Flags | Behaviour |
|---|---|---|
| `fleet posture show` | `--socket <PATH>` | Echo the live cordon posture (thresholds + Nominal/Cordoned). |
| `fleet posture set` | `--socket <PATH>`, `--cordon-enter-events <COUNT>`, `--cordon-duty-percent <PERCENT>`, `--cordon-enter-window-ms <MS>`, `--cordon-duty-window-ms <MS>`, `--cordon-exit-clean-ms <MS>`, `--cordon-sim-intake-floor <COUNT|null>` | Apply a partial patch to the live cordon thresholds. |
| `path add` | `--hop <FAMILY:ADDRESS[:HASH]>` (repeatable, required), `--direction <zfo\|ozf>`, `--socket <PATH>` | Add one specific path to the live bot mid-run. |
| `path discover` | `--bound <COUNT>`, `--socket <PATH>` | Trigger a bounded on-demand discovery sweep. |

### `degenbot config`

The read and write surface over the operator file (ADR-062 D6/D12). The
mutating arms confirm unless `--force`; every rendered value is redacted.

| Command | Flags | Behaviour |
|---|---|---|
| `config show` | — | The driver-domain values the operator FILE declares: `database.path`, `session.chain_id`, and the `[nodes.endpoints]` ordered lists, one line per value and no layer column. |
| `config show --resolved` | `--resolved` | The same keys as the process resolves them, each annotated with its winning layer: `cli` > `env` > `file` > `default`. A key no layer supplied renders `(unresolved)` rather than disappearing. A chain's list renders as one line, `nodes.endpoints[8453] = ipc:///run/node.ipc, https://rpc.example (file)`, because the entry order IS the content; an explicit `--node` renders as `nodes.endpoints[ws] = wss://… (cli)`. |
| `config get <key>` | — | Resolve one key (`session.chain_id`, `database.path`, `nodes.endpoints.1`) with its winning layer. |
| `config set <key> <value>` | `--force` | Write one declared key or table entry through the validate-before-write writer; a list entry takes a comma-separated ordered value (`config set nodes.endpoints.1 "ipc:///run/n.ipc,https://rpc.example"`). Reports `Shadowed { env: DEGENBOT_RPC_CHAINID_<id> }` when the environment will win for that chain. |
| `config unset <key>` | `--force` | Remove one key's or entry's override so the declared default (or a shadowing env var) applies again. |
| `config path` | — | Print the config file the mutating arms read and write: `--config` > `DEGENBOT_CONFIG` > the XDG config home. |

Credentials never appear in a rendered line: userinfo (`user:secret@`) and the
credential-bearing query parameters (`api_key`, `apikey`, `key`, `token`,
`secret`, `password`, `access_token`) are redacted in `config show`, `config
get`, write reports, and config error text. The file on disk keeps what the
operator wrote, so an operator who writes
`config set nodes.endpoints.1 'https://user:secret@host/x?api_key=abc'` sees
`nodes.endpoints[1] = https://host/x?api_key=REDACTED (file)` on the next read.

```console
$ degenbot --config ./config.toml config show --resolved
config = ./config.toml
database.path = /home/you/.local/state/degenbot/db/degenbot.db (default)
session.chain_id = 8453 (file)
nodes.endpoints[1] = ws://127.0.0.1:8546 (env)
```

## Exit codes

Execution returns typed results and cli-core declares the one
`CliError → ExitCode` site (`rust/crates/shells/degenbot-cli-core/src/error.rs`); the
façade returns the code (`exit = "deny"` — a library never aborts the host).

| Code | Meaning |
|---|---|
| `0` | Success — the command completed (including a `--dry-run`, which writes nothing, and a cooperatively cancelled updater run, whose committed chunks stay durable), or every entry of a multi-market report carried the `Clean` disposition. `--help`/`--version` also exit 0. |
| `1` | A diagnosed failure: a declined confirmation prompt, a schema state refusal (foreign/nothing-to-do), an unclassified database/op failure, or the invocation verdicts `InvalidBlockTag`, `InvalidArgument`, and `OperatorRefused` (ADR-112 D11). |
| `2` | argv/usage error: unknown or missing subcommand (clap's usage exit), or a refused typed config at boot. |
| `64` | `EX_USAGE` (sysexits): the `OperatorActionRequired` disposition — the request is coherent but not eligible, so nothing is retried automatically and a person must choose a different value: a `ModeMismatch` run stop, or an `OperatorActionPending` record whose pending action the current request does not resolve (the message names the CURRENT request — ADR-111 D2, ADR-112 D11). |
| `69` | `EX_UNAVAILABLE` (sysexits): the `InterventionRequired` disposition — the database or the run's record needs an explicit operator action: `MigrationRequired` (run `degenbot database upgrade`), `RecoveryRequired` (an interrupted restore left a sibling `.restore-manifest.json`; run `degenbot database restore --recover <path>` with the new binary before any open or previous-binary invocation), a `ClearRequired` record and the declared administrative clear, an acquisition `FenceCompromised`, a node that cannot answer `FinalizedUnsupported`, or a `ResetRequired` run stop (ADR-112 D11). |
| `75` | `EX_TEMPFAIL` (sysexits): the `Retryable` disposition — a supervisor re-reads and retries instead of escalating: a moved record (`RecordChanged`), a fence another writer holds (`MarketHeld`, rendered as the Aave mid-update refusal), a superseded writer (`StaleWriter`), a failed `FinalizedObservationFailed`, or a run stop whose transport/observation class was exhausted (ADR-112 D11). |
| `78` | `EX_CONFIG` (sysexits): the typed fleet boot refusal — the host cannot host the fleet configuration (FF-T1). |

Every terminal disposition and acquisition refusal reaches its code through that one site:
`Clean`=0, `Retryable`=75, `OperatorActionRequired`=64, `InterventionRequired`=69.
`degenbot database status` and `degenbot pool status` fold the same table over their
snapshot's most severe outstanding record disposition (including orphan registry entries), so a
supervisor can poll either text or `--json` output and act on the code alone; a record whose
declared clear is acknowledged at its current version no longer blocks, and so no longer raises the
code.
(`rust/crates/foundation/degenbot-db/src/sync/lifecycle.rs` holds the disposition table;
`rust/crates/shells/degenbot-cli-core/src/error.rs` holds the one mapping). A completed run
report routes through the same table, so `aave update` renders a stopped market as
`stopped <from>-><to> …: <stop reason> (<disposition>)` and exits its most severe entry's
disposition — a stopped market is never reported as an advance, and never exits 0.

## Interaction policy

Prompt policy is declared data per command (ADR-051 D4): `--force` skips the
unless-force confirmations, and `database backup` confirms only when the target
backup exists. `database restore` confirms unless `--force`; its distinct
`--recover <path>` mode is recovery-only and never prompts. An unresolved
restore manifest blocks normal opens/commands with `RecoveryRequired`; the
canonical `run_bot.sh` launcher refuses any driver launch while the destination
carries one, and the previous binary runs only on restore's manifest-free
disposable validation copy. SIGINT is Rust-owned on both entry paths (ADR-051 D7): the first
Ctrl+C sets the cooperative cancel flag the updaters poll at chunk boundaries
(committed chunks stay durable); a second Ctrl+C restores the default
disposition and aborts. The handler is registered before the command's first
work, and the pending host exception the chained interpreter handler would
otherwise leave behind is discarded at the Python seam, so an interrupted run
prints its own verdict and exits with its own code instead of a traceback.

## The no-Python gate

The console is proven Python-free by a dedicated CI job and a local recipe:

```bash
just ci-no-python-cli-gate
```

`.github/workflows/cli-no-python-gate.sh` builds `degenbot-cli` (Rust only),
runs `--help`, `--version`, `database inspect` over committed Alembic-stamped
fixtures, and `exchange activate`/`deactivate` idempotence on a fresh DB copy,
then diffs the machine-checkable stdout against the checked-in oracle
`.github/workflows/cli-no-python-expected.txt`. Two `DEGENBOT_CLI_GATE_SEED`
modes prove the comparator can fail (a mutated oracle line, and a live
Rust-owned-state divergence). The CI job `cli-no-python` provisions no Python
toolchain and never invokes `uv`.
