//! The swap-event capture vocabulary behind the engine's composite inspector —
//! the V2 `Swap`, V3 `Swap`, and V4 `Swap` events the pools' own `swap()`
//! functions emit, decoded into [`CapturedSwap`]. The frame nesting that decides
//! which of those swaps a committed run keeps lives in
//! [`FrameStack`](super::call_trace::FrameStack).
//!
//! # The onchain-recompute replacement
//!
//! `execute()` drives real swaps into V2/V3/V4 pools; those pools emit
//! `Swap` LOG events the inspector surfaces via its `log` hook. The existing
//! `degenbot_decoders::{decode_v2_swap_log, decode_v3_swap_log,
//! decode_v4_swap_log}` decode them. So "did the solver's `hop_outputs[i]`
//! match reality" is `decode_swap_log(event).amount == solver.hop_outputs[i]`
//! — no Multicall3 re-fetch, no off-chain recompute, no tick-map fetch, no
//! storage-layout coupling. This is the swap-event capture that retires
//! `diagnostic.rs::fetch_onchain` / `recompute_v2/v3/v4_amount_out`.
//!
//! # V2 capture: `Swap` (amounts), not `Sync` (reserves)
//!
//! V2 pairs emit BOTH `Sync(uint112,uint112)` (reserves) and
//! `Swap(address,uint256,uint256,uint256,uint256,address)` (in/out amounts).
//! The capture keys on `Swap` — the in/out amounts map directly to the signed
//! `amount0`/`amount1` fields (`out - in`), so the captured amount IS the hop
//! output. Capturing `Sync` (as the prototype did) left the v2 amounts zeroed
//! and required a `getAmountOut` recompute from separately-fetched reserves,
//! which is the half `diagnostic.rs` the onchain-recompute retirement deletes.
//!
//! # Why `log_full` and not `log`
//!
//! For LOG opcodes, revm calls `Inspector::log_full` (with the `&mut
//! Interpreter`), NOT `Inspector::log`. `log` fires only for the frame-init
//! value-transfer path (the `interpreter = None` arm of `inspect_logs` in
//! `revm-inspector/src/handler.rs`). The inspector's emitter address is on
//! the `Log` itself (`.address`), so the interpreter is not strictly needed
//! for the address — but the hook that fires is `log_full`.
//!
//! # The Log-type conversion
//!
//! `Inspector::log_full` hands out `alloy_primitives::Log`, but the decoders
//! consume `alloy::rpc::types::Log` (an RPC wrapper around `primitives::Log`
//! plus optional block/tx metadata). The conversion happens here, at the
//! inspector boundary, by wrapping the captured `primitives::Log` into an RPC
//! `Log` (all metadata `None`) before decoding. The captured struct
//! [`CapturedSwap`] stores the DECODED fields — no `Log` type in the public
//! surface. Whether the decoders should be widened to accept `primitives::Log`
//! directly is a follow-on decision.

use alloy::primitives::{Address, Log, I256, U256};
use alloy::rpc::types::Log as RpcLog;
use degenbot_decoders::{
    v2_swap_decoder::{decode_v2_swap_log, V2_SWAP_TOPIC},
    v3_swap_decoder::{decode_v3_swap_log, V3_SWAP_TOPIC},
    v4_swap_decoder::{decode_v4_swap_log, V4_SWAP_TOPIC},
};
use serde::Serialize;

/// The Uniswap pool family a captured swap event belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SwapFamily {
    /// Uniswap-V2 (or V2-compatible) — `Sync(uint112,uint112)`.
    V2,
    /// Uniswap-V3 — `Swap(address,address,int256,int256,uint160,uint128,int24)`.
    V3,
    /// Uniswap-V4 PoolManager —
    /// `Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)`.
    ///
    /// **V4 capture correctness is proven** by the `swap_capture_correctness`
    /// mainnet probe — captured V4 swaps (emitter = the PoolManager address,
    /// the post-swap `sqrtPriceX96`/`liquidity`/`tick`, AND the `int128`
    /// amounts) byte-match the onchain receipt across V2/V3/V4 families. The
    /// V4 pool state is PERSISTENT (`_pools[poolId]` at slot 6, per
    /// `docs/architecture/v4_poolmanager_storage_layout.md`), cold-loaded
    /// through `BlockingAsyncDb` in production.
    ///
    /// **Reverted-frame over-capture (fixed):** `log_full` fires per LOG
    /// opcode BEFORE the enclosing frame's revert resolves, so a swap emitted
    /// in a reverting sub-call (common in V4's unlock/settle/take callback
    /// flow + router revert-retry) was over-captured vs the committed receipt.
    /// The [`FrameStack`] (open / stage / close, driven by the inspector's
    /// `call`/`call_end` hooks) now drops reverted-frame swaps — the committed
    /// sink holds only swaps from frames that closed with a success, matching
    /// revm's own journal flattening. The `log_full_count` counter is
    /// unchanged (it counts hook firings, including reverted-frame logs) so the
    /// parity tests asserting the hook fires stay green.
    ///
    /// [`FrameStack`]: super::call_trace::FrameStack
    V4,
}

impl SwapFamily {
    /// The registration family this captured swap belongs to.
    #[must_use]
    pub const fn registered_family(self) -> degenbot_pools::RegisteredPoolFamily {
        use degenbot_pools::RegisteredPoolFamily as Family;

        match self {
            Self::V2 => Family::V2,
            Self::V3 => Family::V3,
            Self::V4 => Family::V4,
        }
    }

    /// The internal family tag this capture spells — the registry's kebab
    /// vocabulary, so a captured-swap dict has one spelling whichever arm
    /// produced it.
    #[must_use]
    pub const fn as_tag(self) -> &'static str {
        self.registered_family().tag()
    }
}

/// The post-swap state a family's `Swap` event states — the family tag that
/// keeps a V2 row from being read as carrying a price, liquidity, or tick it
/// never had.
///
/// V2 pairs emit amounts only (`Swap` carries in/out amounts; the reserves live
/// in a separate `Sync`), while V3/V4 emit the post-swap price, active
/// liquidity, and tick. Carrying the difference in the type means a reader
/// cannot compare a V2 row's `0` against a real tick: the row states no
/// measurement there, and absence is spelled `AmountsOnly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PostSwapState {
    /// The family's event states amounts only — no post-swap price, liquidity,
    /// or tick exists in the row.
    AmountsOnly,
    /// The family's event states the post-swap concentrated-liquidity state.
    Concentrated(PostSwapScalars),
}

impl PostSwapState {
    /// The post-swap scalars, or `None` when the family's event states none.
    #[must_use]
    pub const fn scalars(&self) -> Option<PostSwapScalars> {
        match self {
            Self::AmountsOnly => None,
            Self::Concentrated(scalars) => Some(*scalars),
        }
    }
}

/// The post-swap concentrated-liquidity state a V3/V4 `Swap` event carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PostSwapScalars {
    /// Post-swap `sqrtPriceX96`.
    pub sqrt_price_x96: U256,
    /// Post-swap active liquidity.
    pub liquidity: U256,
    /// Post-swap tick.
    pub tick: i32,
}

/// A captured swap event — the decoded, pool-family-tagged shape consumed by
/// the settlement-arbitrage strategy's four-way classifier (Drift/SolverCalc/Encoding).
/// Engine-generic: no `SimulateContext`/`SimResult`/strategy vocabulary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CapturedSwap {
    /// The pool/PoolManager contract that emitted the event.
    pub emitter: Address,
    /// Which Uniswap family emitted the event.
    pub family: SwapFamily,
    /// Amount of token0/currency0 (signed — negative for exact-in).
    pub amount0: I256,
    /// Amount of token1/currency1 (signed — negative for exact-in).
    pub amount1: I256,
    /// The post-swap state the family's `Swap` event states (`None`-shaped for
    /// V2, which states amounts only).
    pub state: PostSwapState,
}

impl CapturedSwap {
    /// Decode a `primitives::Log` into a [`CapturedSwap`] if it is a V2/V3/V4
    /// swap-family event; `None` otherwise (a non-swap log, or a malformed
    /// swap log the decoder rejects). The conversion wraps the `primitives::Log`
    /// into an RPC `Log` (all metadata `None`) for the decoder boundary.
    ///
    /// The emitter is the log's own address in every family: V2/V3 pools emit
    /// their own `Swap`, and every V4 pool lives inside one shared
    /// `PoolManager` that emits on the pool's behalf. The V4 decoder carries
    /// the `poolId` (topic 1), not the manager, so the log address is the only
    /// statement of who emitted it.
    #[must_use]
    pub fn from_log(log: &Log) -> Option<Self> {
        let topic0 = log.topics().first()?;
        let rpc_log = RpcLog {
            inner: log.clone(),
            block_hash: None,
            block_number: None,
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };
        if *topic0 == V2_SWAP_TOPIC {
            // V2 `Swap(address,uint256,uint256,uint256,uint256,address)` —
            // the in/out amounts. Mapped to the V3 signed convention
            // (amount > 0 = token RECEIVED by the swapper): amount0 =
            // amount0_out - amount0_in, amount1 = amount1_out - amount1_in.
            // A V2 swap pays in exactly one direction (one non-zero *_in,
            // one non-zero *_out), so each difference fits in I256. This
            // retires `diagnostic.rs::recompute_v2_amount_out` — the
            // captured amount IS the hop output, no `getAmountOut` recompute.
            let ev = decode_v2_swap_log(&rpc_log)?;
            let amount0 = u256_to_signed_delta(ev.amount0_out, ev.amount0_in)?;
            let amount1 = u256_to_signed_delta(ev.amount1_out, ev.amount1_in)?;
            Some(Self {
                emitter: log.address,
                family: SwapFamily::V2,
                amount0,
                amount1,
                state: PostSwapState::AmountsOnly,
            })
        } else if *topic0 == V3_SWAP_TOPIC {
            let ev = decode_v3_swap_log(&rpc_log)?;
            Some(Self {
                emitter: log.address,
                family: SwapFamily::V3,
                amount0: ev.amount0,
                amount1: ev.amount1,
                state: PostSwapState::Concentrated(PostSwapScalars {
                    sqrt_price_x96: ev.sqrt_price_x96,
                    liquidity: U256::from(ev.liquidity),
                    tick: ev.tick,
                }),
            })
        } else if *topic0 == V4_SWAP_TOPIC {
            let ev = decode_v4_swap_log(&rpc_log)?;
            Some(Self {
                // V4 emits from the PoolManager, which is the log's address —
                // the decoder's `V4SwapEvent` carries `pool_id`, not the
                // emitter, so this is the only statement of it.
                emitter: log.address,
                family: SwapFamily::V4,
                amount0: ev.amount0,
                amount1: ev.amount1,
                state: PostSwapState::Concentrated(PostSwapScalars {
                    sqrt_price_x96: ev.sqrt_price_x96,
                    liquidity: U256::from(ev.liquidity),
                    tick: ev.tick,
                }),
            })
        } else {
            None
        }
    }
}

impl CapturedSwap {
    /// The amount the swapper RECEIVED — this hop's output.
    ///
    /// The signed `amount0`/`amount1` pair carries a FAMILY-SPECIFIC
    /// perspective, so "received" sits on a different sign side per family:
    ///
    /// - **V2**: [`CapturedSwap::from_log`] maps the pair to `out - in`
    ///   (positive = received), so the output is the POSITIVE side.
    /// - **V4**: the `PoolManager` amounts are the CALLER's delta (positive =
    ///   the caller received), so the output is the POSITIVE side.
    /// - **V3**: the `Swap` event amounts are the POOL's balance delta (positive
    ///   = the pool received, i.e. the swapper PAID IN; negative = the pool paid
    ///   out, i.e. the swapper received), so the output is the NEGATIVE side.
    ///   Reading the positive side there returns the INPUT — the previous hop's
    ///   output — which makes a correct V3 simulation look divergent.
    ///
    /// `None` when neither side carries a magnitude (a degenerate zero-zero
    /// swap states no measurement): never `0`, which would compare equal to a
    /// hop that produced nothing.
    #[must_use]
    pub fn output_amount(&self) -> Option<U256> {
        match self.family {
            SwapFamily::V3 => negative_side_magnitude(self.amount0, self.amount1),
            SwapFamily::V2 | SwapFamily::V4 => positive_side_magnitude(self.amount0, self.amount1),
        }
    }

    /// The amount the swapper PAID IN — the output's opposite side in the same
    /// family perspective (V3: the pool received, positive; V2/V4: the swapper
    /// paid, negative).
    ///
    /// `None` for a degenerate zero-zero swap, as [`Self::output_amount`].
    #[must_use]
    pub fn input_amount(&self) -> Option<U256> {
        match self.family {
            SwapFamily::V3 => positive_side_magnitude(self.amount0, self.amount1),
            SwapFamily::V2 | SwapFamily::V4 => negative_side_magnitude(self.amount0, self.amount1),
        }
    }

    /// The post-swap scalars this row carries — `None` for a family whose event
    /// states none (V2), never a zeroed stand-in.
    #[must_use]
    pub const fn post_swap_scalars(&self) -> Option<PostSwapScalars> {
        self.state.scalars()
    }
}

/// The magnitude of the POSITIVE side of a swap's signed delta pair.
fn positive_side_magnitude(amount0: I256, amount1: I256) -> Option<U256> {
    if amount0.is_positive() {
        Some(amount0.unsigned_abs())
    } else if amount1.is_positive() {
        Some(amount1.unsigned_abs())
    } else {
        None
    }
}

/// The magnitude of the NEGATIVE side of a swap's signed delta pair.
fn negative_side_magnitude(amount0: I256, amount1: I256) -> Option<U256> {
    if amount0.is_negative() {
        Some(amount0.unsigned_abs())
    } else if amount1.is_negative() {
        Some(amount1.unsigned_abs())
    } else {
        None
    }
}

/// Map a V2 swap in/out amount pair to the V3 signed-delta convention:
/// `out - in` (positive = token received by the swapper, negative = paid in).
///
/// Returns `None` if either operand exceeds `i256::MAX` (cannot fit a signed
/// delta) — in practice a V2 swap pays in one direction so one operand is zero
/// and the non-zero one is a `uint256` amount; only an adversarially-malformed
/// log with both directions set triggers the `None`.
#[must_use]
fn u256_to_signed_delta(amount_out: U256, amount_in: U256) -> Option<I256> {
    let out = I256::try_from(amount_out).ok()?;
    let inm = I256::try_from(amount_in).ok()?;
    Some(out - inm)
}

#[expect(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Bytes, B256};
    use degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC;

    fn v2_swap_log(
        pool: Address,
        sender: Address,
        to: Address,
        amount0_in: U256,
        amount1_in: U256,
        amount0_out: U256,
        amount1_out: U256,
    ) -> Log {
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&amount0_in.to_be_bytes::<32>());
        data.extend_from_slice(&amount1_in.to_be_bytes::<32>());
        data.extend_from_slice(&amount0_out.to_be_bytes::<32>());
        data.extend_from_slice(&amount1_out.to_be_bytes::<32>());
        Log::new_unchecked(
            pool,
            vec![V2_SWAP_TOPIC, sender.into_word(), to.into_word()],
            Bytes::from(data),
        )
    }

    #[test]
    fn non_swap_log_returns_none() {
        let log = Log::new_unchecked(
            Address::repeat_byte(0x42),
            vec![B256::repeat_byte(0xab)],
            Bytes::new(),
        );
        assert!(CapturedSwap::from_log(&log).is_none());
    }

    #[test]
    fn v2_swap_log_decodes_to_captured_swap_with_amounts() {
        // A V2 swap paying 1e18 token0 IN, receiving 3000e6 token1 OUT.
        // amount0 = out - in = 0 - 1e18 = -1e18 (paid in, negative).
        // amount1 = out - in = 3000e6 - 0 = +3000e6 (received, positive).
        let pool = Address::repeat_byte(0x42);
        let sender = Address::repeat_byte(0x11);
        let to = Address::repeat_byte(0x22);
        let amount0_in = U256::from(1_000_000_000_000_000_000_u64);
        let amount1_out = U256::from(3_000_000_000_u64);
        let log = v2_swap_log(
            pool,
            sender,
            to,
            amount0_in,
            U256::ZERO,
            U256::ZERO,
            amount1_out,
        );
        let swap = CapturedSwap::from_log(&log).expect("V2 Swap decodes");
        assert_eq!(swap.emitter, pool);
        assert_eq!(swap.family, SwapFamily::V2);
        assert_eq!(
            swap.amount0,
            I256::try_from(-1_000_000_000_000_000_000_i128).unwrap(),
            "amount0 = out - in = -1e18 (token0 paid in)"
        );
        assert_eq!(
            swap.amount1,
            I256::try_from(3_000_000_000_i128).unwrap(),
            "amount1 = out - in = +3000e6 (token1 received)"
        );
        assert_eq!(
            swap.post_swap_scalars(),
            None,
            "a V2 row states no post-swap tick, price, or liquidity"
        );
    }

    #[test]
    fn v2_swap_log_reverse_direction_negative_amount1() {
        // Reverse: paying token1 in, receiving token0 out.
        let pool = Address::repeat_byte(0x42);
        let sender = Address::repeat_byte(0x11);
        let to = Address::repeat_byte(0x22);
        let log = v2_swap_log(
            pool,
            sender,
            to,
            U256::ZERO,
            U256::from(500_u64),
            U256::from(2_u64),
            U256::ZERO,
        );
        let swap = CapturedSwap::from_log(&log).expect("V2 Swap decodes");
        assert_eq!(swap.amount0, I256::try_from(2_i128).unwrap(), "+2 received");
        assert_eq!(
            swap.amount1,
            I256::try_from(-500_i128).unwrap(),
            "-500 paid in"
        );
    }

    #[test]
    fn empty_log_with_no_topics() {
        let log = Log::new_unchecked(Address::repeat_byte(0x42), vec![], Bytes::new());
        assert_eq!(CapturedSwap::from_log(&log), None);
    }

    // ── the family-aware output/input convention ───────────
    //
    // The divergence localizer compares a captured swap's swapper-RECEIVED
    // amount to the solver's `hop_outputs[i]`. The sign side DIFFERS per
    // family — V2/V4 are swapper-perspective (output = POSITIVE side), V3 is
    // pool-perspective (output = NEGATIVE side) — so these pin the convention
    // per family on the type that owns the deltas, and the paired input side
    // with it.

    /// Every family's signed pair, the output it names, and the input it names.
    /// V2 is `out - in`, V4 is the caller's delta, V3 is the pool's delta.
    fn convention_table() -> [(SwapFamily, i128, i128, u128, u128); 4] {
        [
            // V2: paid 1e18 of token0, received 3000e6 of token1.
            (
                SwapFamily::V2,
                -1_000_000_000_000_000_000,
                3_000_000_000,
                3_000_000_000,
                1_000_000_000_000_000_000,
            ),
            // V4: received 997 of token0, paid 1000 of token1.
            (SwapFamily::V4, 997, -1000, 997, 1000),
            // V3: the pool received 1e18 of token0 (the swapper's input) and
            // paid 3000e6 of token1 (the swapper's output).
            (
                SwapFamily::V3,
                1_000_000_000_000_000_000,
                -3_000_000_000,
                3_000_000_000,
                1_000_000_000_000_000_000,
            ),
            // V3 reverse: the pool paid 2e6 of token0 and received 500 of
            // token1, so the output is still the negative side.
            (SwapFamily::V3, -2_000_000, 500, 2_000_000, 500),
        ]
    }

    fn swap_with_amounts(family: SwapFamily, amount0: i128, amount1: i128) -> CapturedSwap {
        CapturedSwap {
            emitter: Address::ZERO,
            family,
            amount0: I256::try_from(amount0).unwrap(),
            amount1: I256::try_from(amount1).unwrap(),
            state: PostSwapState::AmountsOnly,
        }
    }

    #[test]
    fn every_family_reads_its_own_output_and_input_side() {
        for (family, amount0, amount1, output, input) in convention_table() {
            let swap = swap_with_amounts(family, amount0, amount1);
            assert_eq!(
                swap.output_amount(),
                Some(U256::from(output)),
                "{family:?} output is the swapper-received side ({amount0}, {amount1})"
            );
            assert_eq!(
                swap.input_amount(),
                Some(U256::from(input)),
                "{family:?} input is the opposite side ({amount0}, {amount1})"
            );
        }
    }

    #[test]
    fn zero_amounts_state_no_measurement_for_any_family() {
        // A degenerate zero-zero swap carries no amount on either side, so both
        // accessors say "no measurement" rather than a zero that would compare
        // equal to a hop that produced nothing.
        for family in [SwapFamily::V2, SwapFamily::V3, SwapFamily::V4] {
            let swap = swap_with_amounts(family, 0, 0);
            assert_eq!(swap.output_amount(), None, "no output for {family:?}");
            assert_eq!(swap.input_amount(), None, "no input for {family:?}");
        }
    }

    /// A V2 capture states amounts only: no tick, price, or liquidity is
    /// readable from the row, so a reader cannot mistake absence for the
    /// perfectly legal V3/V4 tick `0`.
    #[test]
    fn v2_swap_row_states_no_post_swap_scalars() {
        let log = v2_swap_log(
            Address::repeat_byte(0x42),
            Address::repeat_byte(0x11),
            Address::repeat_byte(0x22),
            U256::from(1_000_000_000_000_000_000_u64),
            U256::ZERO,
            U256::ZERO,
            U256::from(3_000_000_000_u64),
        );
        let swap = CapturedSwap::from_log(&log).expect("V2 Swap decodes");
        assert_eq!(swap.state, PostSwapState::AmountsOnly);
        assert_eq!(
            swap.post_swap_scalars(),
            None,
            "a V2 row states no post-swap tick, price, or liquidity"
        );
    }

    #[test]
    fn v2_swap_topic_is_known_constant() {
        // Sanity: the topic0 the decoder keys on matches what an actual V2
        // Swap emits (keccak256("Swap(address,uint256,uint256,uint256,uint256,address)"))
        // — verified against `cast keccak`.
        assert_eq!(
            V2_SWAP_TOPIC,
            alloy::primitives::b256!(
                "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"
            )
        );
    }
}
