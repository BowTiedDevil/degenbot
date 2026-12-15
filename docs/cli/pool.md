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

Update pool metadata and liquidity positions for all activated exchanges.

```bash
degenbot pool update [--to-block BLOCK] [--follow]
```

#### Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--to-block` | none (drive until no pool is pending) | One-shot target CEILING, not one exchange-wide pin: each pool reaches it through its own snapshot and synced-through coverage. Accepts a block number or tag/offset (`latest:-64`, `safe:128`, …). Mutually exclusive with `--follow` |
| `--follow` | off | Follow every active exchange continuously until cooperative cancel/SIGINT; no target ceiling. Runs the same shared coordinator and returns a truthful durable partial report on cancellation |

Retired legacy width/verification/cadence flags (`--chunk`, `--max-block-range`,
`--checkpoint-cadence`, `--verify-all`, `--no-verify-all`,
`--verify-all-interval`, `--verify-chunk`, `--no-verify-chunk`) and the `pool
sync` command are unknown argv at the boundary and exit 2 loudly.

#### Behavior

`pool update` is driven by the pool-sync coordinator. For every active exchange it
builds the family adapter and cursor store and runs the coordinator toward the
requested ceiling:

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
6. **The report is derived from rows.** It states registered/pending counts by
state (discovered, snapshotting, catching up, resnapshot required, ready), the
target, the fresh pin, the minimum synced-through coverage, committed batch pins
and costs, and each exchange's terminal state. Differing pins are normal; a
single exchange stamp would misstate the registry.

A one-shot cooperative cancel is a terminal success: committed batches stay
durable and the report says what remains. A `--follow` run runs until cooperative
cancel/SIGINT (poll cadence 250 ms while idle), then exits 0 with the durable
partial report (`follow cancelled`, pending counts, coverage floor, exchange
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
degenbot pool update
degenbot pool update --to-block "latest:-128"
degenbot pool update --follow
```

#### Failure output

A failed coordinated run names the endpoint, the chain, and the derived
per-exchange state a rerun picks up from. The report never presents a requested
ceiling as reached when the per-pool coverage or the discovery census says work
remains.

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
| `exchanges` | `last_update_block`, `last_update_block_hash`, `cursor_origin`, `discovered_from_genesis` | Legacy exchange-marker metadata only (fixture doors may write it); never snapshot-seed, completion, or resume authority. `discovered_from_genesis` is a historical discovery-coverage fact, not a liquidity stamp |
| `pool_sync_cursors` | `state`, `snapshot_block`, `snapshot_hash`, `synced_through_block`, `synced_through_hash` | Per-pool liquidity progress and coverage truth, committed with the chunk |
| `pool_sync_event_receipts` | Applied event positions | Per-pool redelivery dedupe receipts committed with the cursor/coverage |
| `exchange_scan_frontiers` | `last_scanned_block`, `last_scanned_hash`, `origin` | Exchange discovery/event scan frontier, distinct from per-pool coverage |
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
