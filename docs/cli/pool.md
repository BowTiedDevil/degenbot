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

The command vocabulary is **Rust-owned**: [`degenbot-cli`](../../rust/crates/shells/degenbot-cli/src/argv.rs) declares it over `degenbot-cli-core`'s [pool](../../rust/crates/shells/degenbot-cli-core/src/pool.rs) and [exchange](../../rust/crates/shells/degenbot-cli-core/src/exchange.rs) arms. The authoritative flag/exit-code reference is the [Rust CLI page](../rust-cli.md); the domain behaviour below is unchanged.

### `degenbot pool update`

Update pool metadata and liquidity positions for all activated exchanges.

```bash
degenbot pool update [--chunk SIZE] [--max-block-range BLOCKS] [--to-block BLOCK] [--verify-all|--no-verify-all] [--verify-all-interval BLOCKS]
```

#### Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--chunk` | 10,000 | Maximum number of blocks to process per database commit |
| `--max-block-range` | 10,000 | Maximum block range a single `eth_getLogs` request may span, independent of `--chunk`. Lower it for RPC providers that cap the `eth_getLogs` block range |
| `--to-block` | the observed finalized watermark (see below) | Last block in update range. Format: `TAG[:OFFSET]`. Omitted, the target is the chain's actual finalized block |

#### Block Identifiers

Valid block tags: `earliest`, `finalized`, `safe`, `latest`, `pending`

Examples:
- `latest` - Latest block
- `latest:-64` - exactly 64 blocks before chain tip (an explicit request: neither the default nor a finality guarantee)
- `safe:128` - 128 blocks after last safe block
- `12345678` - Specific block number

Omitting `--to-block` resolves the default target to the chain's actual
finalized block. A bare tag resolves to that tag's actual block. A provider that
cannot answer `finalized` refuses the run (`FinalizedUnsupported` when the tag
is not supported, `FinalizedObservationFailed` when the observation itself
fails) rather than falling back to a tip-relative target.

No target is refused for its height: the run advances journal-free only up to the
observed finalized watermark, and the blocks between that watermark and the target
are follow-phase work (ADR-111 D2).

#### Behavior

The arm drives the unified pool engine
([`run_pool_sync`](../../rust/crates/foundation/degenbot-pool-updater/src/backfill.rs)
over one [`PoolSyncSpec`](../../rust/crates/foundation/degenbot-pool-updater/src/backfill.rs)
and the run's own
[`PoolUpdaterDb`](../../rust/crates/foundation/degenbot-db/src/pool_updater.rs) write
handle, which owns the ONE connection the run's reads and chunk commits use):

1. **Resolve the stop**: the console states the stopping policy (`update` names
   its `--to-block`, and the default is the observed finalized watermark), and
   the driver resolves it once against the latest/finalized pair it observes,
   capping it at that watermark.
2. **Classify every active exchange's cursor before any chain read**: a stored
   `Forward` cursor is adopted and resumes at its stored marker plus one, a
   `ColdBoot` cursor begins at block 1, and a claim the driver cannot continue
   (unknown origin, a marker without its origin) is refused without touching the
   chain. The run's first baseline states `continuous` beside the anchor it mints.
3. **Bind the endpoint to the chain once**: an endpoint serving another chain is
   refused before any chain-local evidence is fetched.
4. **Process in chunks**: each chunk commits one transaction carrying the pool
   upserts, the liquidity applies, every selected exchange's marker and
   `continuous` cursor origin (plus a followed block's anchor hash), every
   run-registry mirror, and every held fence.
   The shared verification gates run before that transaction opens.
5. **Skip covered exchanges**: exchanges already at or beyond a bounded
   policy's named block are excluded before any fence is taken, so a restart of
   an already-covered numeric target fetches nothing and commits no chunk.
6. **Record a terminal outcome**: completion, a clean no-op, a cooperative
   cancel, and every refusal leave the run registry's terminal disposition.

#### Refusals

Every refusal is typed and there is no fallback target:

| Refusal | Meaning | Exit |
|---|---|---|
| `FinalizedUnsupported` | The endpoint cannot answer the `finalized` tag at all | `1` |
| `FinalizedObservationFailed` | The `finalized` observation itself failed (transport, timeout, decode, null block) | `1` |
| Coordination refusal | A stored cursor state, a held fence, or a competing scope owner refused the run; nothing was written | `1` |
| Chain mismatch | The endpoint does not serve the configured chain | `1` |

A coordination refusal leaves the previous run's committed chunks intact and
states the refusal in the run registry, so a rerun resumes from exactly the
recorded cursors.

#### Entry points

- **Rust**: `degenbot_pool_updater::run_pool_sync(&handle, spec)` is the one
  driver, over a `degenbot_db::PoolUpdaterDb` the caller opens
  (`PoolUpdaterDb::open`, or the `sql-ledger`-only `borrow_fixture` for a
  ledger-armed replay).
  `run_pool_update(&handle, ...)` is the provider-injected form: it states one
  `PoolSyncSpec` internally and returns the same report.
- **Python**: `degenbot._ffi.pool.run_pool_update(...)` is the seam; `to_block=None`
  selects the observed finalized watermark, never the bare chain tip.

#### Example Usage

```bash
degenbot pool update --to-block "latest:-128"
degenbot pool update --chunk 5000

# Cap the per-request block range for an RPC whose eth_getLogs
# range limit is tighter than the commit chunk (e.g. dRPC free)
degenbot pool update --max-block-range 100
```

`--max-block-range` narrows the REQUEST, never the budget: an endpoint that
refuses `eth_getLogs` outright is not healed by shrinking the range. Base's
public endpoint (`https://mainnet.base.org`) is such an endpoint — it answers
`-32011 "request limit reached"` to `eth_getLogs` at every width and age
(including the single-block `blockHash` form), while `eth_blockNumber`, a
full-transaction `eth_getBlockByNumber`, `eth_getCode`, `eth_getBalance`, and
`eth_call` all answer normally at the same moment. That meter is method-scoped,
not a requests-per-second budget, so neither `--max-block-range` nor
`nodes.rate_limit_rps` pacing makes the public endpoint usable here; pool
update is entirely `eth_getLogs`, so it needs a provider that serves logs (a
keyed endpoint) or a node of your own. Base publishes no numeric public limit:
its docs state the public endpoints are "free, rate limited, and best effort"
and that a lower read-request limit took effect 2026-10-08.

#### Failure output

A failed run names the endpoint, the chain, and the requested block range.
When the failure is the RPC-connection class (a dropped or unreachable
transport — the `backend connection task has stopped` family), the report says
so directly, states that chunks already committed are kept, points at
rerunning from the recorded per-exchange cursors, and then lists the
per-exchange resume state (current at the requested target / behind with the
last committed block / never updated) read from `exchanges.last_update_block`
in the operator database. The updater commits per chunk, so this is the
authoritative outstanding-work record; there is no automatic transport retry
(retrying a dropped transport has partial-chunk correctness implications and
needs its own decision).

### `degenbot pool sync`

Follow the activated exchanges' liquidity state in the foreground.

```bash
degenbot pool sync [--chunk SIZE] [--max-block-range BLOCKS] [--checkpoint-cadence BLOCKS] [--verify-all|--no-verify-all] [--verify-all-interval BLOCKS]
```

`pool update` and `pool sync` are ONE engine under two stopping policies
(ADR-111 D1). `update` stops at a target it names, and `sync` stops only on the
caller's interrupt (SIGINT records an administrative stop and keeps every
committed chunk). Both fetch, resolve, verify, reduce, apply, and commit through
the same pipeline and the same durability contract, so either can continue what
the other left behind — the stopping policy is never a mode of the run.

`sync` takes no `--to-block`: the observed head bounds each pass, never the run.
It catches up journal-free to the observed finalized watermark, mints each
exchange's first hash-bearing baseline there, and then commits one block at a
time — frame, canonical deltas, hash-bearing anchor, and relational apply in one
transaction — so a branch change above the watermark is recoverable rather than a
reset. `--checkpoint-cadence` states how often a checkpoint is captured for that
recovery.

```bash
degenbot pool sync
degenbot pool sync --chunk 500 --checkpoint-cadence 16
```

### `degenbot pool bootstrap`

Populate the activated exchanges from a factory snapshot instead of a log scan.

```bash
degenbot pool bootstrap [--batch-size POOLS] [--block BLOCK] [--max-batches BATCHES]
```

A factory that keeps an append-only pool array answers its pool set as a READ,
so a bootstrap enumerates each exchange's pools, reads every enumerated pool's
state AT ONE BLOCK (`getReserves`/`token0`/`token1`/`stable`/`factory` for a
reserve pair, the whole tick map for a V3-family pool), and commits the rows as
synthesized chunks. It issues no `eth_getLogs` at all, so the endpoint that
refuses logs under `pool update` (see `--max-block-range` there) is not a
constraint on this arm: it needs a node that serves `eth_call`, which a pruned
node does.

The commit path is `pool update`'s, with one difference that matters: every
intermediate batch commits its rows and maps and states NO position, and only the
FINAL batch's transaction writes the marker (`last_update_block`,
`cursor_origin = continuous`, and that block's hash). A later `pool sync` adopts
the marker and resumes at its successor, so a bootstrap is a starting position,
never a mode the follower must know about.

Scale is the point. `uniswap_v2` on Base enumerates 3,090,576 pairs and the
operator's decision is to persist all of them; a run that size is measured in
batches, not seconds.

#### Progress and interruption

One line per COMMITTED batch states the pools that batch committed, the run's
running total, what the enumeration still owes, and the elapsed wall time.
`--batch-size` (default 1024 pools) is the width ONE transaction commits, summed
across every exchange the run holds, which is also the width the Multicall3 state
reads chunk at.

Enumeration reports its own progress, because a 3,090,576 pair scan is minutes of
work before the first batch exists: the factory's count is read once up front, so
the run paints a real percentage on the same console surface — throttled to a
readable line every couple of seconds, and always on the final leg, instead of one
line per 1024-entry leg. The scan is 1024-entry legs, and the cooperative cancel
flag is read BEFORE each leg, so Ctrl-C interrupts inside the enumeration rather
than at the next batch boundary. A cancelled enumeration commits nothing and
leaves the marker untouched; the report then states the factory's whole count as
the work still owed.

An interrupt (SIGINT) is cooperative and lands at a BATCH BOUNDARY: a batch in
flight commits whole or not at all, every committed batch stays durable, and the
run's report states the block it committed through and how many enumerated pools
are still owed. `--max-batches` stops the same way deliberately. A rerun
enumerates again but commits only the pools this database does not already hold,
so an interrupted bootstrap converges on the full set across as many runs as it
takes. Holding a row is not the end of its story, though: an existing row whose
fee is factory-owned mutable state (a reserve pair, a dynamic V3 pool) owes a
fresh identity/fee read at the rerun's block, map included — that read is taken
and validated during the run but WRITTEN only by the final anchored commit,
together with the marker. An interrupted rerun therefore binds no fresh fee to
an old map and leaves no mutable state staged behind the marker; staged
CREATION rows are the only durable partial state an interruption can leave.

One block is pinned for the whole run: every enumerated pool and every state
read answers at it, so a multi-batch bootstrap is still a single instant. `--block`
names it; omitted (or a bare `latest`), the run pins the lower of the observed
chain tip and its finalized block, and a pin above that ceiling is refused rather
than committed above finality.

The exchange marker is written by the FINAL batch's transaction only. An
interrupted or capped run therefore leaves its committed rows without a marker,
which is exactly the resume point: the next run enumerates again and skips every
pool already committed at this block's identity as CREATION work (a held row is
never inserted twice); held dynamic rows are still re-read for the final
commit's fee/map refresh, without being re-created. A run that ends with pools still
unprocessed is reported as `Unprocessed` — never as complete, and never with a
zero remaining count — and the console renders it as an incomplete snapshot on a
non-zero exit so a supervisor cannot read it as clean.

#### Staged rows and the downgrade gate

An interrupted or capped bootstrap leaves STAGED pool rows: the rows and their
maps are durable, while the exchange states the marker it already held — nothing,
on a cold boot, or an earlier height on a later re-run. An ordinary `pool sync` or
`pool update` resumes from that marker, re-reads the same history, and would then
insert a pool row the database already holds. It refuses instead, before the
chunk's transaction opens, and names both ends of the gate:

```text
exchange aerodrome_v2 holds bootstrap-staged pool rows at 0x… while it states no
completeness marker (a cold-boot claim) - this run would insert that row a second
time; remedy: complete the bootstrap (`degenbot pool bootstrap`) or reset the
exchange (`degenbot pool reset`)
```

Complete the bootstrap (a rerun commits only the pools this database does not
hold, refreshes held dynamic rows' mutable fee/map state in its final anchored
commit, claims every staged row with that marker, and the sync then resumes at
that marker's successor), or reset the exchange (the purge discards the
staged rows and the cold-boot substrate a fresh bootstrap starts from). The
refusal is recorded as an operator-action-required outcome, so a supervisor does
not retry the identical request, and neither remedy's own command is blocked by
the record.

```bash
degenbot pool bootstrap
degenbot pool bootstrap --block finalized --batch-size 512
degenbot pool bootstrap --max-batches 1
```

#### Entry points

- `degenbot_cli_core::pool` — the console arm this section documents.
- `degenbot._ffi.pool.run_pool_bootstrap` — the Python seam; it returns the
  `{status, chain_id, batches_committed, pools_committed,
  liquidity_maps_committed, committed_through, remaining, exchanges}` report and
  takes the same batch width, block pin, and cancel handle (progress lines are
  the console's surface).
- `degenbot_pool_updater::run_pool_bootstrap` — the driver both call.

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

The purge of that exchange's pools, tick maps, V4 managed pools, and continuous
evidence, and the re-seed of the cold-boot substrate a fresh activation writes
(the exchange row's identity, its `pool_managers` anchor, and the cold-boot
cursor triple), commit in ONE transaction under the database's exclusive
maintenance fence. `--dry-run` prints the per-relation row counts and touches
nothing. The run record a blocked exchange carries is acknowledged in the same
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
| `exchanges` | `last_update_block`, `last_update_block_hash`, `cursor_origin` | Every chunk commits the marker and the `continuous` origin together: a journal-free chunk clears the anchor hash (it proves no branch), and a followed block states its own |
| `erc20_tokens` | New rows created | For token0/token1/currency0/currency1 |
| `pools` | New rows created | V2/V3 pool metadata from factory events |
| `uniswap_v4_pools` | New rows created | V4 pool metadata from manager events |
| `pool_managers` | New rows created | V4 manager metadata (on activate) |
| `liquidity_positions` | `liquidity_net`, `liquidity_gross` | Upsert from V3 liquidity events |
| `initialization_maps` | `bitmap` | Upsert from V3 tick bitmap updates |
| `managed_pool_liquidity_positions` | `liquidity_net`, `liquidity_gross` | Upsert from V4 liquidity events |
| `managed_pool_initialization_maps` | `bitmap` | Upsert from V4 tick bitmap updates |

## Algorithm Details

### Chunk Processing

Blocks are processed in chunks to limit memory usage and enable incremental commits.
Each chunk names ONE common terminal height every selected exchange advances to:

1. Read every held exchange's next block from its own cursor (the lowest next
   block roots the chunk window).
2. Calculate `chunk_end` as the minimum of the run's target, the lowest next
   block plus `chunk_size - 1`, and floored at the highest next block so no
   exchange is named a terminal below its own first block.
3. Fetch the chunk's creations per exchange from that exchange's own next block,
   the whole-chain V3 liquidity scan from the lowest next block, and the V4
   per-`PoolManager` scans; compute every in-scope pool's map; run both
   verification gates; then commit one transaction that carries the relational
   apply plus every exchange's marker/origin, registry mirror, and fence.
4. Repeat until every exchange's next block is past the target.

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
