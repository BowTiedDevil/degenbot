---
title: Aave CLI Commands
category: cli
tags:
  - state-management
  - liquidity
related_files:
  - ../rust-cli.md
  - ../../src/degenbot/db/__init__.py
  - ../../rust/crates/foundation/degenbot-db/src/schema.rs
complexity: complex
---

# Aave CLI Commands

## Overview

The Aave CLI provides commands for managing Aave V3 markets and updating position data. The main command `degenbot aave update` fetches blockchain events, processes them, and synchronizes the database with current user positions (collateral and debt). The argv vocabulary is Rust-owned (ADR-051) — see the [Rust CLI page](../rust-cli.md).

Milestones one and two of updater durability are **accepted** (ADR-111/ADR-112): `aave update` runs the
one engine under its bounded stopping policy, a run that needs a reset exits `69` naming it, and `degenbot aave reset` is
that run's declared clear — it writes the acknowledgement with the purge and the next `aave update`
is admitted. Continuous Aave sync (`degenbot aave sync`) is the foreground console over the reusable
`ContinuousSyncRunner` (ADR-111 D5-D8): its observation rounds are bounded — a provider that stops
answering, or a head whose finalized read came back null, pauses the run twice for the fixed retry
delay and stops it on the third consecutive strike (`ObservationExhausted`, retryable /
`FinalizedUnsupported`), while one canonical round resets both budgets. While it follows it prints
one status line on stderr per committed block (its applied deltas and the pre-commit verify gate's
numbers), per captured checkpoint, and a caught-up heartbeat per minute between blocks; `aave sync
--silent` detaches those surfaces and keeps the final report. Its flags and recovery behavior are on
the [Rust CLI page](../rust-cli.md). Evidence map:
[updater-durability-acceptance](../updater-durability-acceptance.md).

## Background: Aave V3 Architecture

Aave V3 uses **scaled balances** for tracking user positions:

- **aTokens** represent collateral deposits, scaled by a liquidity index
- **vTokens** (variable debt tokens) represent borrowed amounts, scaled by a borrow index
- Scaling indexes grow over time as interest accrues, ensuring users earn/pay proportional interest

When events occur (supply, withdraw, borrow, repay, transfer), the database stores scaled balances. The actual balance at any point is calculated as:

```
actual_balance = scaled_balance * index
```

The system tracks events from:
- **Pool contract**: Reserve configuration, E-Mode changes
- **aToken contracts**: Collateral operations (Mint/Burn/Transfer)
- **vToken contracts**: Borrow/repay operations (Mint/Burn)
- **GHO vToken**: Special debt token with discount mechanism for GHO borrowing

## GHO Token Support

GHO is Aave's stablecoin with discounted borrowing based on stkAAVE holdings. The CLI tracks GHO positions with revision-specific logic:

### GHO Tables

- **`AaveGhoTokenTable`**: Discount token address and rate strategy
- **`AaveV3UsersTable.gho_discount`**: User's discount percentage

### Revision Differences

- **Revision 1**: Uses `_accrueDebtOnAction()` for discount accounting
- **Revision 2**: Uses `_get_discounted_balance()` with enhanced balance calculation
- **Revision 4+**: Discount mechanism deprecated, uses different rounding for mint operations

### GHO V4+ Rounding Differences

**Critical**: GHO V4+ uses **different rounding** than standard vTokens V4+:

| Operation | Standard vToken V4+ | GHO vToken V4+ |
|-----------|---------------------|----------------|
| BORROW (mint) | `ray_div_ceil` (ceiling) | `ray_div_floor` (floor) |
| REPAY (burn) | `ray_div_floor` (floor) | `ray_div_floor` (floor) |

This difference exists because GHO deprecated the discount mechanism in revision 4, which changed the rounding requirements in the Pool contract.

When processing GHO BORROW events, the scaled amount must be pre-calculated
from the original borrow amount (extracted from the BORROW event) using
`calculate_mint_scaled_amount()` before being applied to the Mint event.
This rounding behaviour now lives in the Rust `degenbot-aave-updater` core
(see the *Writer implementation* section below); the Python
`TokenProcessorFactory` that previously exposed it was retired with the
rest of the Python enrichment/processing pipeline.

## Offline Position Calculation

The `degenbot aave update` command is designed to rebuild a complete database of collateral and debt positions by retrieving chronological events from several Aave contracts and decoding the underlying amounts that are stored in smart contract storage. This event-driven approach allows for fast offline calculation of positions without making any RPC calls to query live contract state. Once the database is synchronized, all position calculations can be performed locally using the stored scaled balances and index values.

## Commands

The command vocabulary is **Rust-owned**: [`degenbot-cli`](../../rust/crates/shells/degenbot-cli/src/argv.rs) declares it over `degenbot-cli-core`'s [aave arms](../../rust/crates/shells/degenbot-cli-core/src/aave.rs). The authoritative flag/exit-code reference is the [Rust CLI page](../rust-cli.md); the domain behaviour below is unchanged.

### `degenbot aave update`

Update positions for all active Aave V3 markets by processing blockchain events.

```bash
degenbot aave update [--chunk SIZE] [--max-block-range BLOCKS] [--to-block BLOCK]
```

#### Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--chunk` | 10,000 | Maximum number of blocks to process per database commit |
| `--max-block-range` | 10,000 | Maximum block range a single `eth_getLogs` request may span, independent of `--chunk`. Lower it for RPC providers that cap the `eth_getLogs` block range |
| `--to-block` | the finalized-bounded target (see below) | Last block in update range. Format: `TAG[:OFFSET]`. Omitted, the target is the lower of the chain's actual finalized block and 64 blocks behind its tip |

#### Block Identifiers

Valid block tags: `earliest`, `finalized`, `safe`, `latest`, `pending`

Examples:
- `latest` - Latest block
- `latest:-64` - exactly 64 blocks before chain tip (an explicit request: neither the default nor a finality guarantee)
- `safe:128` - 128 blocks after last safe block
- `12345678` - Specific block number

Omitting `--to-block` resolves the default target: the lower of the chain's
actual finalized block and 64 blocks behind its tip (the operator reorg horizon).
A bare tag resolves to that tag's actual block. A provider that cannot answer
`finalized` refuses the run (`FinalizedUnsupported` when the tag is not
supported, `FinalizedObservationFailed` when the observation itself fails)
rather than falling back to a tip-relative target.

#### Behavior

1. **Identify active markets**: Queries database for active Aave V3 markets on all chains
2. **Determine update range**: Starts from `last_update_block + 1` for each market
3. **Process in chunks**: Iteratively processes blocks up to `chunk_size`, committing after each chunk
4. **Track progress**: Displays progress bar showing blocks processed
5. **Skip up-to-date chains**: If no new blocks exist since last update, skips that chain

#### Example Usage

```bash
# Update all active markets to 128 blocks before latest
degenbot aave update --to-block "latest:-128"

# Update using smaller chunks for slower machines
degenbot aave update --chunk 5000

# Cap the per-request block range for an RPC whose eth_getLogs
# range limit is tighter than the commit chunk (e.g. dRPC free)
degenbot aave update --max-block-range 100

# Update to a specific block for historical analysis
degenbot aave update --to-block "18900000"
```

### `degenbot aave position show`

Show a user's position in a specific Aave market.

```bash
degenbot aave position show <ADDRESS> [--market MARKET] [--chain-id CHAIN_ID]
```

Displays collateral and debt positions for the given address.

### `degenbot aave position risk` / `degenbot aave market show`

Not part of the Rust console's argv (the authoritative command list is the
[Rust CLI page](../rust-cli.md)); only `aave position show` ships as a
position-inspection verb. The risk/health-factor and market-config domain
computations remain in the Rust `degenbot-aave` core.

### `degenbot aave activate`

Activate the Aave V3 market for the session chain (Ethereum default 1 when no
chain layer supplied a value).

```bash
degenbot aave activate [--chain-id CHAIN_ID]
```

Only activated markets are included in `degenbot aave update` runs.

### `degenbot aave deactivate`

Deactivate an Aave market (positions not updated).

```bash
degenbot aave deactivate [--name MARKET]
```

### `degenbot aave reset`

Purge one market's populated data, then re-run the cold-boot update a fresh
empty database takes for that market.

```bash
degenbot aave reset [--name MARKET] [--dry-run]
```

The purge removes every row the updater populated for the named market — its
reserves, users, collateral/debt positions, per-asset and per-user configs, eMode
categories and contract rows — and rewinds the market's cursor to the activation
block. It keeps the `aave_v3_markets` row itself, the `POOL_ADDRESS_PROVIDER`
contract row (the cold-boot bootstrap's fetch anchor), and the chain's GHO token
rows, so the market stays registered and active. Rows belonging to another market
and every table no market keys (`erc20_tokens`, `pools`, `exchanges`, price data)
are untouched, so a reset of one market never disturbs unrelated data.

The purge and the cold-boot re-seed commit inside ONE transaction (the
market-reset module composes both): a failure part-way through leaves the
database unchanged, and no kill can land between the two halves.

A reset is also the administrative clear a `ResetRequired` run record declares,
so the same transaction acknowledges that record: the `clear_ack` is pinned to
the record version the clear produced, and the next `aave update` is admitted
instead of refused. The clear is read and written under the reset's own
maintenance hold, so the cold-boot cursor and the clearance it authorizes can
never separate, and a record that moved under the hold rolls the whole reset
back. A market with no run record writes no acknowledgement, and a record that
declares another clear (`degenbot database clear-updater`) is reported as such
and left for that command. A record that stores a mode no run this binary can
advance under — a row a pre-cutover binary wrote — is acknowledged whatever its
disposition and declared clear, because a dead record declares nothing a run can
honour; the stored mode is left as the row spells it, and the acknowledgement is
what admits the run that follows. The re-seed
reads the on-chain market name and the GHO metadata through the configured RPC,
so a reset needs a working endpoint. `--dry-run` prints the per-table row counts
the purge would remove and writes nothing. An unknown market name is refused
rather than registered. Every durable write of one market takes that market's
writer lock — one advisory flock per (canonical database path, market id) — so two
resets of the same market, a reset racing an update, or a CLI run racing the PyO3
seam cannot interleave: the second writer is refused and told the lock path the
first holds. Another market of the same database proceeds independently, and the
lock file is never unlinked, so a crashed holder cannot wedge the next writer.

```bash
# Preview the blast radius
degenbot aave reset --dry-run

# Reset the market and re-sync it
degenbot aave reset --name "Aave Ethereum Market"
```

## Event Processing Details

### Reserve Initialization (`ReserveInitialized`)

Tracked from PoolConfigurator contract. Creates new asset entry with:
- Underlying ERC20 token address
- aToken and vToken addresses
- Token implementation revisions (for encoding compatibility)

**Rust tables updated**: `erc20_tokens`, `aave_v3_assets`

### Reserve Data Update (`ReserveDataUpdated`)

Emitted from Pool when interest rates change. Updates:
- `liquidity_rate`: Current supply rate (RAY precision)
- `borrow_rate`: Current variable borrow rate (RAY precision)
- `liquidity_index`: Index for converting collateral scaled balances
- `borrow_index`: Index for converting debt scaled balances
- `last_update_block`: Block of last rate update

**Rust table updated**: `aave_v3_assets`

### User E-Mode Set (`UserEModeSet`)

Emitted when user changes their efficiency mode category.

**Rust table updated**: `aave_v3_users.e_mode`

### Scaled Token Mint (`Mint`)

Mint events originate from three sources, identified by comparing `value` and `balanceIncrease`:

```
if value == balanceIncrease:     # _transfer - skip (BalanceTransfer handles this)
elif balanceIncrease > value:    # _burnScaled - interest accrual
else:                             # _mintScaled - user action (supply/borrow)
```

**User Operations:**

| Operation | Trigger |
|-----------|---------|
| `DEPOSIT` | aToken _mintScaled |
| `WITHDRAW` | aToken _burnScaled (interest > withdrawal) |
| `BORROW` | vToken _mintScaled |
| `REPAY` | vToken _burnScaled (interest > repayment) |
| `GHO BORROW` | GHO vToken mint |
| `GHO REPAY` | GHO vToken burn |

**Processing:**
- `_mintScaled`: `amount = value - balanceIncrease`, `amountScaled = ray_div(amount, index)`
- `_burnScaled`: Add `event_value` directly as interest
- All sources create user/position if needed

**Rust tables**: `aave_v3_users`, position tables, and `aave_gho_tokens` for GHO

### Scaled Token Burn (`Burn`)

Burn events always follow `_burn(amountScaled)` storage reduction.

**Processing:**
- Event `value` = `amount - balanceIncrease` (net after interest)
- Reconstruct: `amount = event_value + balance_increase`
- Convert: `amountScaled = ray_div(amount, index)`
- Subtract `amountScaled` from position balance
- Delete position if balance reaches zero

**GHO vToken**: Uses `_process_gho_debt_burn()` with revision-specific logic (1 or 2).

### Balance Transfer (`BalanceTransfer`)

Only occurs for aTokens (collateral). Transfers scaled amount directly:
- Decrements sender's collateral balance
- Increments recipient's collateral balance (creates user/position if needed)
- Deletes sender's position if balance reaches zero

**Rust tables updated**: `aave_v3_users`, `aave_v3_collateral_positions`

### Liquidation (`LiquidationCall`)

A `LiquidationCall` closes the sub-call whose legs it reports, so a liquidation
owns the scaled-token logs emitted **between the previous `LiquidationCall` in
the transaction and its own**. That window — not the `(user, collateral asset)`
pair alone — decides ownership: one transaction can liquidate the same user
twice against the same collateral asset, and each leg's `Burn`/`Mint` and
protocol-fee `BalanceTransfer` belong only to the sub-call that emitted them.

A liquidation's collateral debit is the `Burn` **or** an interest-exceeds
`Mint` (`value < balance_increase`): when the seized collateral is smaller than
the interest accrued since the position's last action, the aToken emits the
net-burn `Mint` instead of a `Burn`. Both are sized from the `LiquidationCall`'s
`liquidatedCollateralAmount` (data word 1) through the collateral-burn
`TokenMath` row (`ray_div_ceil` at revision 4+).

Debt legs use the same rule against data word 0 (`debtToCover`), with the
per-`(user, debt asset)` sequential matching that disambiguates
`SINGLE`/`COMBINED_BURN`/`SEPARATE_BURNS` patterns.

### Token Upgrade (`Upgraded`)

When aToken or vToken implementation changes:
- Detects which token type (aToken or vToken)
- Queries new implementation for revision number
- Updates revision in `aave_v3_assets`

**Rust table updated**: `aave_v3_assets.a_token_revision` or `aave_v3_assets.v_token_revision`

### GHO Discount Token Updated (`DiscountTokenUpdated`)

Emitted when the discount token for GHO vToken changes.

**Rust table updated**: `aave_gho_tokens.v_gho_discount_token`

### GHO Discount Rate Strategy Updated (`DiscountRateStrategyUpdated`)

Emitted when the discount rate strategy for GHO vToken changes. The strategy calculates discount percentages based on user's GHO debt and discount token balances.

**Rust table updated**: `aave_gho_tokens.v_gho_discount_rate_strategy`

## Error Handling & Validation

### Pre-update Checks

1. **Invalid block tag**: Raises `ValueError` if `to_block` tag not in valid set
2. **Unobservable finality**: a provider that cannot answer the `finalized` tag refuses with `FinalizedUnsupported` / `FinalizedObservationFailed` instead of falling back; no target is refused for its height, because the journal-free advance stops at the observed finalized watermark (ADR-111 D2)
3. **Another writer mid-run**: refuses with `AaveMarketMidUpdate`, naming the market and the held projection fence
4. **No new blocks**: Logs message and skips chain if `start_block >= end_block`

### Strategy admission runbook

A strategy declares the Aave market DB state it consumes through its facet's `aave_markets`
config key (unset declares nothing — the pool-only path). A declared strategy refuses to start,
and refuses new work, whenever the market's continuous updater does not admit a current read
(ADR-112 D7). The refusal is typed and names the remedy:

| Refusal reason | What the operator does |
|---|---|
| `no_status`, `starting`, `catching_up`, `recovering` | Start `degenbot aave sync` and wait for the market to reach following + live. |
| `paused` | Read the paused run's reason in `degenbot database status`; it resumes on its own or names the operator action. |
| `stopping`, `stopped` | Restart the continuous updater (`degenbot aave sync`) — a new run starts. |
| `failed` | Read the run's last error in `degenbot database status`, resolve it, restart the updater. |
| `stale` | The writer died or stalled: restart it. For a dead run whose process is gone, `degenbot database clear-updater` after stopping the old process. |
| `lagging` | Wait for the updater to catch up to the observed head. |
| `compromised` | The projection fence cannot be reconciled: stop the old process, then `degenbot database clear-updater`. |
| `observation_stale` | The chain observation aged out: the strategy retries under a fresh observation. |
| `read_failure` | The status read itself failed (a database or coordination refusal): inspect the error and retry. |

Work already admitted is never interrupted by a health loss: it finishes against the anchor and
market snapshot it pinned at admission, and nothing it holds re-reads current state. Every health
loss that blocks new work emits one bounded-label event on the `aave` telemetry domain and one on
the offline-review capture. The label set is closed: the thirteen labels above are every value the
event can carry.

A boot that declares Aave market DB state refuses with one typed category per fact, carried through
`BackrunBootError::AaveAdmission` rather than a rendered string:

| Boot-refusal category | What the operator does |
|---|---|
| missing database | The facet declares `aave_markets` but the process booted with no database handle: point the boot at the operator database. |
| untracked database | The declaration needs a file-backed database; an in-memory handle carries no run record or fence to admit against. |
| malformed declaration | One `aave_markets` entry is not a market id: name `aave_v3_markets.id` values. |
| declaration | The declaration names no market, or names one market twice. |
| unresolvable scope | The declared market's projection scope could not be named on that database (its path identity did not resolve). |
| observation | The startup chain observation could not be acquired: fix the endpoint, then restart. |
| startup | No declared market admitted a current read at startup; the table above names the remedy. |

### Event Processing Validation

1. **Asset existence**: Asserts asset exists in DB before processing events
2. **User existence**: Creates user entry if not found (for collateral operations)
3. **Position tracking**: Maintains invariant that position exists when processing operations
4. **Non-negative balances**: Asserts balances never go negative
5. **Revision compatibility**: Raises `ValueError` for unsupported aToken/vToken revisions

### Balance Verification

After each block, performs **balance checks** on modified users:
- Calls `scaledBalanceOf(address)` on contract
- Compares against stored `balance` value
- Raises assertion error on mismatch with detailed context

**GHO Discount Verification**:
- Calls `getDiscountPercent(address)` on GHO vToken contract
- Compares against stored `gho_discount` value in `AaveV3UsersTable`
- Raises assertion error on mismatch with detailed context

## Algorithm Details

### Chunk Processing

The update processes blocks in chunks to limit memory usage and enable incremental commits:

```python
while working_start_block <= last_block:
    # Calculate end of current chunk (minimum of constraints)
    working_end_block = min(
        last_block,
        working_start_block + chunk_size - 1,
        market.last_update_block for each market (if ahead)
    )

    # Update all markets ready for this chunk
    for market in markets_needing_update(start == market.last_update_block + 1):
        update_aave_v3_market(start, end, market)

    # Commit changes
    for market in updated_markets:
        market.last_update_block = working_end_block
    session.commit()

    # Advance to next chunk
    working_start_block = working_end_block + 1
```

### Market Selection Logic

A market is updated in a chunk if:
- `market.last_update_block is None` (never updated), OR
- `market.last_update_block + 1 == working_start_block` (ready for next segment)

This allows markets at different block heights to be synchronized gradually.

### Event Ordering

Events are processed in block number, then log index order:
```python
sorted(all_events, key=operator.itemgetter("blockNumber", "logIndex"))
```

This ensures chronological processing within each block.

## Token Revision Libraries

The code supports multiple Aave V3 token revisions. The wad/ray math (scaled-balance
multiplication with rounding) is **Rust-owned** (`degenbot-aave::wad_ray_math`,
exposed to the updater via `degenbot-aave::updater::processors`). The rounding
modes mirror the Solidity `WadRayMathLibrary`:

| Rounding Mode | Usage |
|--------------|-------|
| Default (no arg) | Half-up rounding (revisions 1-3) |
| `Rounding.FLOOR` | Round down (aToken mint rev 4+, vToken burn rev 4+) |
| `Rounding.CEIL` | Round up (aToken burn rev 4+, vToken mint rev 4+) |

### Rounding Functions by Revision

**All revisions**: `ray_div(a, b, rounding=...)` with the rounding mode
(`FLOOR` / `CEIL` / half-up default) — the Rust `processors` module selects
the mode per token revision + operation.

- `Rounding.FLOOR` - Round down
- `Rounding.CEIL` - Round up
- Default (no rounding arg) - half-up rounding

### Rounding by Token Type and Operation

| Token Type | Revision | Mint (Supply/Borrow) | Burn (Withdraw/Repay) |
|------------|----------|---------------------|---------------------|
| aToken | 1-3 | `ray_div` (half-up) | `ray_div` (half-up) |
| aToken | 4+ | `ray_div` (FLOOR) | `ray_div` (CEIL) |
| vToken | 1-3 | `ray_div` (half-up) | `ray_div` (half-up) |
| vToken | 4+ | `ray_div` (CEIL) | `ray_div` (FLOOR) |
| GHO vToken | 4+ | `ray_div` (FLOOR) ⚠️ | `ray_div` (FLOOR) |

⚠️ **Important**: GHO V4+ uses `ray_div_floor` for BORROW (mint), unlike standard vTokens V4+ which use `ray_div_ceil`.

## Writer implementation

The Aave V3 writer is **Rust-owned** (`degenbot-aave` core crate). The per-market chunk loop, RPC fetch+decode, DB writes, the per-chunk transaction, and the on-chain-truth verification all live in the Rust core, driven from the `degenbot aave update` arm of the Rust console (`degenbot-cli-core`; the Python driver reaches the same work through the `run_aave_update` PyO3 seam). The former Python writer pipeline (`update_aave_market`, `event_handlers._process_*`, `transaction_processor`/`operations_parser`/`token_processor`, `db_*.py`, the `verify_*` Python invariants) was retired by the §4.2 cutover (task `CZM7TI`) after the Rust path was proven GREEN to the live chain tip with full verification. The `Event Processing Details` and `Algorithm Details` sections above describe domain behavior that remains accurate; the implementation now lives in `rust/crates/integrations/degenbot-aave/`.

## Configuration

The command uses Web3 connections from the degenbot config file. Each active chain must have an RPC endpoint configured.

### Required Config

```toml
[rpc]
1 = "https://mainnet.example.com"  # Ethereum mainnet
# ... other chain IDs
```

## Environment Variables

### General

| Variable | Values | Description |
|----------|--------|-------------|
| `DEGENBOT_DEBUG` | `1`, `true`, `yes` | Enable debug-level logging output |
| `DEGENBOT_DEBUG_FUNCTION_CALLS` | `1`, `true`, `yes` | Enable function call trace logging |

## Dependencies

- **Database**: Rust `degenbot-db` owner, consumed through the stable `degenbot.db` Python mirror
- **Blockchain**: Web3.py for RPC calls
- **Math**: Rust `degenbot-aave::wad_ray_math` for scaled balance calculations with rounding mode support (the former Python `aave/libraries/` package was retired)
- **Logging**: the Rust console (`degenbot-cli`) renders operator output; the Rust core emits throttled `log`-level operator progress lines
- **Writer**: Rust `degenbot-aave-updater` core crate (the Python enrichment/processing pipeline was retired)

## Solidity Reference

The CLI interacts with Aave V3 contracts. Key implementation details in `rust/crates/integrations/degenbot-aave/src/updater/` + `degenbot-aave::wad_ray_math`:

### Scaled Balance Pattern

```solidity
// From ScaledBalanceTokenBase.sol
function _mintScaled(...) {
  uint256 amountScaled = amount.rayDiv(index);
  _mint(onBehalfOf, amountScaled.toUint128());  // Storage change
  emit Mint(..., amount + balanceIncrease, balanceIncrease, index);  // Event
}
```

Events are notifications only. Actual storage changes happen in `_mint()` and `_burn()` calls using `amountScaled`.

### Rounding

Solidity uses half-up rounding: `(a * b + HALF_RAY) / RAY`

The Rust port (`degenbot-aave::wad_ray_math`) matches this exactly for correct balance synchronization. The `processors` module in `degenbot-aave` selects `FLOOR`, `CEIL`, or half-up rounding per token revision + operation.

### Event Structure

Mint/Burn events include:
- `value`: Emitted amount (not storage amount)
- `balanceIncrease`: Interest since last action
- `index`: Current liquidity/borrow index

CLI derives storage amounts: `amountScaled = ray_div(user_amount, index)`
