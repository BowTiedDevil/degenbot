# Gas estimation — the measured per-hop decomposition behind the pre-sim admission floor

The coefficient rig, the fits, and the error analysis behind `degenbot_pools::solve::gas_floor`. The module carries the data and the pure arithmetic; this page carries where the numbers came from and which direction they err.

## The question

A solved candidate's execution cost is not a constant. It is dominated by how far the swap walk travelled through each pool's tick map — a fact the solver already knows when it produces the result. So admission can price a candidate before simulating it, and skip the simulation of a path whose profit window the gas alone closes.

The model is:

```text
gas(path) = settlement_fixed
          + Σ_hops ( leg_gas(hop) + transfer_warm )

leg_gas(V2)       = v2_fixed
leg_gas(V3)       = min(v3_fixed, concentrated_intercept_p10)
                  + v3_per_crossing · initialized_ticks_crossed
                  + v3_per_word      · bitmap_words_walked
leg_gas(V4)       = min(v4_fixed, concentrated_intercept_p10)
                  + v4_per_crossing · initialized_ticks_crossed
                  + v4_per_word      · bitmap_words_walked
leg_gas(measured) = the leg's own measured quote-frame gas
```

`legs_gas` sums the legs alone — that is the quantity the corpus's measured quote-frame gas is the truth set for. `path_gas` adds one warm transfer per hop and the settlement frame once.

## The rig

`rust/crates/engine/degenbot-simulation/tests/evm2_gas_decomposition.rs` executes real swaps on evm2 over archive mainnet state and answers one question: what does a real swap cost, and what drives the cost?

**Every leg runs through the pool's own bytecode, never through the white-box walk under test.**

| Family | Frame |
|---|---|
| V3 (and any V3 fork) | a quote caller that invokes `pool.swap` and answers the callback by REVERTING with `(amount0Delta, amount1Delta, sqrtPriceX96After, tickAfter)`. The revert means nothing settles, which is what makes the frame address-agnostic — Pancake/Sushi/forks all answer `swap` — and it is the thinnest frame that still runs the real crossing loop. Post-swap words come from a `slot0()` staticcall *inside* the callback, where the pool has already written its new price. |
| V4 | no quoter census exists, so the axes come from the frame's touched slot set: one bitmap-word slot per word marched, one tick-info slot per `cross()`. |

The rig also settles two questions the floor's accuracy depends on:

1. **The chain's own crossing count.** Deployed `QuoterV2` returns `initializedTicksCrossed`; the rig compares it against its own bitmap census between the pre-swap and post-swap tick, so the endpoint convention is measured rather than assumed.
2. **Which crossing source admission can afford.** (a) carry the count on the walk's outcome, (b) recompute it from the in-memory tick map, (c) approximate as `|tick_final − tick_initial| / spacing`. The rig measures (c)'s drift against the census on the phantom corpus. (a) is what production does: the solver records the census at the evaluation that produced the result, so admission reads it without walking again.

## The measured table

`MEASURED_GAS_FLOOR` at the fit anchor (block 26,335,759):

| Term | Gas | Meaning |
|---|---:|---|
| `v2_fixed` | 30,862 | V2's flat leg cost — the router frame's marginal over the 21,000 intrinsic; flat across 10^15…10^21 input |
| `v3_fixed` | 118,594 | V3's FITTED family intercept (the median pool, **not** the floor's term) |
| `v3_per_crossing` | 24,824 | marginal per initialized tick crossed (`Tick.cross`) |
| `v3_per_word` | 7,373 | marginal per bitmap word walked |
| `v4_fixed` | 72,232 | V4's fitted family intercept |
| `v4_per_crossing` | 14,254 | marginal per initialized tick crossed |
| `v4_per_word` | 5,684 | marginal per bitmap word walked (77% of V3's rate — the manager's storage layout makes a V4 word cheaper) |
| `concentrated_intercept_p10` | 81,947 | p10 of the corpus's measured per-pool intercepts; the cap on every concentrated-liquidity leg's fixed term |
| `transfer_cold` | 41,056 | one ERC-20 transfer into a recipient with a zero balance (cold SSTORE) |
| `transfer_warm` | 23,956 | one ERC-20 transfer into a recipient that already holds a balance |
| `settlement_fixed` | 25,672 | 21,000 intrinsic + 4,672 measured caller plumbing the batch frame carries once |

A pool's intercept is a POOL property, not a family constant — measured 96.9k…151.1k across the corpus — which is why the fixed term is a cap on the family fit rather than the family fit itself. Numbers drift with the anchor block; the shape of the model does not.

## Every choice is the under-predicting one

A candidate that clears the floor and fails verification costs one wasted simulation. A candidate suppressed wrongly is lost alpha. The asymmetry decides every ambiguity:

- the concentrated-liquidity fixed term is capped at the corpus p10 intercept, because the family median over-predicts the cheap pools;
- a per-hop transfer is charged at the WARM marginal, and the cold first-touch is charged once per path;
- a census that ran out of modelled range (`SwapWalkCensus::bounded_tail`) reports lower bounds, and the floor takes them as given — the true cost is higher;
- a hop with no census contributes its fixed term only: the leg ran, its crossings are unknown, which is the under-predicting direction;
- a family with no measured row reports NO floor rather than a guessed one (`HopGasProfile::Unmodeled`), and no floor suppresses nothing.

## The hooked leg no row can see

A V4 pool with an amount-modifying hook runs arbitrary bytecode inside the swap (`beforeSwap`/`afterSwap` deltas), so its true cost is not a family row: the row is hookless by construction, and a hooked leg clears the floor only to fail net-of-hook-gas at verification.

Once the finalist re-quote has priced that leg black-box at the solve's anchor, the leg's profile becomes `HopGasProfile::Measured` and the floor charges the measured frame gas. That measurement **replaces** the row rather than adding to it: the V4 row was fitted on that same quote frame's gas (`V4BlackBoxQuote::gas_used` — the whole `unlock`/delta path), so the figure already contains the manager swap, the tick walk, and the hook. Adding both would charge the swap twice. A refused re-quote leaves the row in place: the honest under-prediction, already reported as the path's caveat.

The quoter's `gasEstimate` word is deliberately NOT this figure — it scales with the frame's gas limit and is diagnostic only.

## Verification on the corpus

The phantom corpus's closed-loop candidate margins span 1.0e12 … 2.4e12 wei, and **6 of 6 floor** at the anchor block's base fee (175,374,373 wei): every candidate in that range is excluded before simulation, and none of them could have paid for its own gas. That is the floor doing its job rather than a recall claim — the corpus is small and deliberately adversarial, so the number to trust is the direction (under-predict) plus the corpus drift measurement, not the count.

## Units and limits

The floor is gas, and `GasFloorModel::floor_wei` prices it at the block's base fee, so the result is ETH wei. It is comparable to a solver result's `profit` only when that profit is denominated in an 18-decimal ether-equivalent token (the settlement engine's WETH-terminated paths). A path whose profit token is not comparable must scale the floor itself: this module has no price oracle and invents none.

## Owner

- **Maintainer:** the `degenbot-pools` solve owner (the model, the table, and the arithmetic), with the `degenbot-simulation` owner owning the measurement rig.
- **Truth of the numbers:** `MEASURED_GAS_FLOOR` in `rust/crates/foundation/degenbot-pools/src/solve/gas_floor.rs`, and the rig that produced it. A re-measurement updates the constant and this table in one change.
- **Truth of the black-box re-quote:** ADR-090 (the hooked-leg re-quote and its learned slot sets) and ADR-089 (the evm2 simulation kernel the rig runs on).
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
