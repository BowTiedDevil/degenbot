# ADR-117: The profit-asset set and the per-shape currency-bridge contract

**Status: accepted (design; implementation tracked by epic `QISN7B`).** A path's
entry/close asset becomes an operator-declared set instead of the hard WETH
pin, and every command-grammar shape takes on one uniform contract for the
native-ETH/WETH representation gap: bridge it or refuse it, never encode around
it.

## Context

WETH and native Ether are economically one asset but distinct settlement
currencies: V4 tracks them as distinct delta currencies, V2/V3 pools hold the
WETH ERC-20, and nothing in the swap opcodes converts between them
(`docs/architecture/rust-owned-bot.md` §10.3). A path crossing the
representation boundary needs an explicit wrap/unwrap step — the
`WETH_DEPOSIT`/`WETH_WITHDRAW` command pair, classified per boundary by
`CurrencyBridge` (`degenbot-pathfinding/src/directions.rs`,
`degenbot-executor/src/composers.rs`).

Three findings from the mixed-path review put the current shape in question:

- **The bridge is emitted by shape, inconsistently.** The 2-hop V4-led shapes,
  the 2-hop seed-V4 shapes, and the pure-V4 `v4v4v4` 3-hop arm emit
  `v4_bridge_steps` at their gaps; the fourteen other 3-hop arms emit nothing
  (one refuses any non-WETH lead outright), so a mixed WETH/Ether path in those
  shapes cannot compose. The only witness is the observation probe
  `scan_for_v4_v2_boundary_bridge` (`DEGENBOT_BRIDGE_PROBE`), which has recorded
  zero materializations across ~148 mainnet blocks — evidence the pathfinder
  rarely pairs these pools, not evidence the shapes are correct.
- **The profit asset is pinned.** Backrun discovery rotates cycles to the exact
  WETH token id (`weth_entry_cycles`, `NON_WETH_CYCLE` refusal); the backrun
  quote gate is the literal `[WETH, USDC, USDT]`; the settlement crawl carries
  one `profit_token`. The strategy facet docs call the shape "WETH-entry
  cycles" and "the WETH stake pin".
- **The profit floor is denominated in ETH wei** and priced at the block base
  fee (`degenbot-bot/src/arb_engine/admission_floor.rs`,
  `degenbot-pools/src/solve/gas_floor.rs`): exact only for an 18-decimal
  ether-equivalent terminal, and wrong for any other declared asset.

## Decision

### D1 — Every shape bridges every native/WETH boundary, or refuses typed

A command-grammar shape either emits the **Currency bridge** at every
native/WETH boundary of its path — the seed boundary, every interior boundary,
and the capture boundary, as the directions resolver records them (`bridges[0]`
through `bridges[n]`) — or refuses the path with a typed decline. No shape
encodes a path whose representation gap it cannot bridge.

An arm whose callback accounting cannot carry the bridge refuses the gap loudly
(the derivation decline vocabulary, with walker/derive guard-ladder parity).
The interim posture while the arms land in batches is exactly this: a
not-yet-ported arm refuses a gap typed. Refusing is the honest answer; the
status quo's silent encode-fail is not.

When every arm bridges or refuses typed, `scan_for_v4_v2_boundary_bridge`, the
`aave.bridge_probe` config key, and `DEGENBOT_BRIDGE_PROBE` are deleted —
deletion is the complete retirement (ADR-087).

### D2 — The profit asset is one operator-declared set behind one shared key

The pathfinder's entry/close asset is a typed, chain-scoped declared set:
ERC-20 addresses plus the conceptual **NativeToken** spelled through the
ADR-097 D1 vocabulary (never a raw protocol sentinel). All three strategy arms
consume the SAME set through ONE shared config key — the pathfinder is
strategy-neutral, and per-facet copies of a market axis drift. The default
preserves behavior: `[WETH]` on Ethereum.

Discovery rotates a cycle to any declared entry asset (the `NON_WETH_CYCLE`
refusal generalizes to a no-declared-asset refusal); the settlement crawl's
`profit_token` and its `start_tokens`/`end_tokens` boundary axis reconcile into
this one set as the single source of truth. The backrun's normalization/quote
narrowing, where it is narrower than the set, is DECLARED — never implied by a
WETH pin.

### D3 — Native Ether is a profit asset; native/WETH stays the only bridgeable pair

The set may name the conceptual **NativeToken**: native Ether is a valid profit
asset for UniswapV4 paths (V4's `address(0)` currency). The V4 and Curve
sentinel rows stay distinct database ids resolving to the one conceptual token
(ADR-097 D4 stands) — the set names the conceptual token, never a sentinel row.
native/WETH remains the ONE pair any path may bridge; no other pairing bridges.

### D4 — The bridge is fee-free; profit accounting carries no bridge term

Wrap/unwrap at the WETH contract is 1:1 and fee-free, so a **Currency bridge**
never changes an amount. Profit math carries no bridge-fee term.

### D5 — Every profit declaration is uniform: min net profit + explicit margin, checked with modeled gas

Every member of the set — WETH and native Ether included — declares (a) a
minimum NET profit in its own units and (b) an explicit margin in its own
units. Nothing is derived automatically from gas alone; there is no
ether-equivalent special case.

The check runs against the transaction with expected gas costs modeled, for
every asset uniformly (the in-tree model: per-hop gas profile times the block
base fee). Net is gross in the asset minus the expected gas cost expressed in
that asset, and the requirement is `net >= min_net_profit + margin`, enforced at
the admission and bid seams.

Cross-unit mechanism: the declaration names exactly ONE conversion source for
its asset — either a fixed rate (asset units per ETH) or an operator-declared
price feed (the tree's Chainlink integration). There is no fallback and no
failover: a declared feed that goes stale or missing fails the check LOUDLY —
a typed refusal of the frame's candidates — because tolerating downtime is
cheaper than executing against a bad conversion. WETH and native Ether need no
source: they are 1:1 by construction (the WETH9 wrap is exact and fee-free).
The gas model invents no prices (`gas_floor.rs` stands); conversion is
declared, never derived.

Units are atomic: declarations are compared in the asset's smallest unit — wei
for WETH and native Ether — which is the unit the solver already emits, so the
check needs no decimals scaling. Decimals metadata exists only to validate and
render declarations: `NativeTokenFacts` for the native asset (the chain-facts
manifest), the token table's decimals for WETH and other ERC-20s; a
declaration naming an asset with no known decimals refuses typed at load.

## Considered Options

- **Restrict the set to 18-decimal ether-equivalent assets** (keeps today's
  exact ETH-wei floor comparison). Rejected: the set must carry arbitrary
  declared assets on declared terms — consistency over special cases.
- **Per-facet profit-asset keys.** Rejected: three copies of one market axis
  drift apart; the pathfinder is strategy-neutral.
- **Automatic pricing inside the gas model** (the model inventing a
  conversion). Rejected: the gas model invents none; the conversion source is
  DECLARED per asset — a fixed rate or an operator-named feed (D5). A feed the
  operator names is declaration, not invention.
- **Oracle with a fixed-rate fallback or failover chain.** Rejected by the
  manager: a fallback turns a feed outage into silent trades against a stale
  world. A declared feed that goes stale or missing fails loudly; the downtime
  is the accepted cost of never bidding on a bad conversion.
- **Auto-derived minimums from the gas model alone** (today's floor semantics:
  default 1 wei, "solve everything and let the net-of-gas bid gate decide").
  Rejected: every declaration carries its own floor and margin explicitly.
- **A flat declared gas allowance in asset units instead of a declared gas
  basis rate.** Equivalent in effect, but replaces modeled gas with a constant;
  the rate form keeps the "checked with expected gas costs modeled" property, so
  the rate is recorded.

## Consequences

- The config schema gains one shared profit-asset declaration key (each entry:
  asset, minimum net profit, margin, gas basis); the strategy facet doc strings
  ("WETH-entry cycles", "the WETH stake pin") reword to the profit-asset
  vocabulary; the `non_weth_cycle` trace label becomes `non_profit_cycle` and
  its consumers follow.
- The 3-hop arms land in batches under D1's interim posture; golden and
  byte-pin updates are limited to paths that previously refused — a path that
  composed before composes identically.
- Orthogonal and unchanged: the mixed-solver family-set composition refusals
  (ADR-107) — a family axis, not a currency axis.
