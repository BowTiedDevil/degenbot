//! 2-hop + N-hop command-stream path composers.
//!
//! The composer layer combines the primitive `enc_*` opcode builders from
//! [`crate::encoders`] into a complete `cmd_executor` command-stream `bytes`
//! payload per path type, returning [`None`] on unsupported or failing paths.
//!
//! ## Sign conventions (`docs/architecture/rust-owned-bot.md` §10.2)
//!
//! * V3 `amountSpecified` is a positive `uint96` exact-input (the contract
//!   negates it internally).
//! * V4 compact amounts are positive `uint96`; the contract negates for
//!   exact-input direction.
//!
//! ## Native ETH / WETH (`docs/architecture/rust-owned-bot.md` §10.3)
//!
//! `NATIVE_CURRENCY_ADDRESS` (`address(0)`) is the V4 native-ETH currency.
//! WETH and native ETH are distinct PM delta currencies — when a path crosses
//! the WETH↔native boundary, an explicit `WETH_DEPOSIT` (wrap) or
//! `WETH_WITHDRAW` (unwrap) bridges the representation gap inside `V4_UNLOCK`.

// `emit_currency_bridge` (the only user of these) survives only as a
// unit-test fixture.
#[cfg(test)]
use crate::encoders::{self, SENTINEL_SELF};
use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

use degenbot_execution::{HopInfo, PathInfo, V4HopInfo};
// The V2/V3 hop payloads are constructed only by the composer fixtures below.
#[cfg(test)]
use degenbot_execution::{V2HopInfo, V3HopInfo};

/// `NATIVE_CURRENCY_ADDRESS` — V4's native-ETH currency is `address(0)`.
///
/// Mirrors `degenbot.uniswap.v4_liquidity_pool.NATIVE_CURRENCY_ADDRESS` and
/// the encoders' [`NATIVE_ADDRESS`] (the same `Address::ZERO`).
pub const NATIVE_CURRENCY_ADDRESS: Address = Address::ZERO;

alloy::sol! {
    /// The `cmd_executor` entry point: one command stream plus the packed
    /// profit-check/bribe config word.
    interface ICommandExecutor {
        function execute(bytes commands, uint256 config) external;
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// V4 native helpers
// ═══════════════════════════════════════════════════════════════════════════

/// True if the V4 swap's **input** currency is native ETH (`address(0)`).
///
/// `zfo=True` ⇒ input is `currency0`; `zfo=False` ⇒ input is `currency1`.
#[must_use]
pub fn v4_input_is_native(hop: &V4HopInfo) -> bool {
    let input_currency = if hop.zfo {
        hop.currency0_address
    } else {
        hop.currency1_address
    };
    input_currency == NATIVE_CURRENCY_ADDRESS
}

/// True if the V4 swap's **output** currency is native ETH (`address(0)`).
///
/// `zfo=True` ⇒ output is `currency1`; `zfo=False` ⇒ output is `currency0`.
#[must_use]
pub fn v4_output_is_native(hop: &V4HopInfo) -> bool {
    let output_currency = if hop.zfo {
        hop.currency1_address
    } else {
        hop.currency0_address
    };
    output_currency == NATIVE_CURRENCY_ADDRESS
}

// ═══════════════════════════════════════════════════════════════════════════
// Currency-bridge helpers (native-ETH ↔ WETH representation gap)
// ═══════════════════════════════════════════════════════════════════════════

/// The representation-bridge action needed at a V4↔X currency boundary.
///
/// V4 tracks native ETH and WETH as distinct delta currencies. When a
/// path's hop A outputs one and hop B's input expects the other, an explicit
/// `WETH_DEPOSIT` (wrap native→WETH) or `WETH_WITHDRAW` (unwrap WETH→native)
/// must bridge the gap inside `V4_UNLOCK` before hop B runs. See `docs/architecture/rust-owned-bot.md` §10.3 +
/// `tests/foundry_executor/test/CmdExecutorV4V4WrapUnwrap.t.sol`
/// for the canonical on-chain pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurrencyBridge {
    /// No bridge — both sides agree (both native or both WETH/ERC20).
    None,
    /// V4 output is native ETH, hop B needs WETH → `V4_TAKE_COMPACT(native)` + `WETH_DEPOSIT`.
    Wrap,
    /// V4 output is WETH, hop B needs native ETH → `V4_TAKE_COMPACT(weth)` + `WETH_WITHDRAW`.
    Unwrap,
}

impl CurrencyBridge {
    /// `true` when a wrap or unwrap is required at this boundary.
    #[must_use]
    pub const fn needs_bridge(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Classify the boundary from the mid-currencies of two adjacent hops.
    ///
    /// `output_currency_a` is the currency hop A *delivers* (its output
    /// currency); `input_currency_b` is the currency hop B *consumes* (its
    /// input currency). Only native-ETH (`address(0)`) vs anything-else is
    /// the distinguishing axis — WETH addresses and other ERC-20s are all
    /// "non-native" from the bridge's perspective.
    #[must_use]
    pub fn at_boundary(output_currency_a: Address, input_currency_b: Address) -> Self {
        let a_native = output_currency_a == NATIVE_CURRENCY_ADDRESS;
        let b_native = input_currency_b == NATIVE_CURRENCY_ADDRESS;
        match (a_native, b_native) {
            (true, false) => Self::Wrap,
            (false, true) => Self::Unwrap,
            _ => Self::None,
        }
    }

    /// The address-table indices a bridge boundary needs: `(take_idx,
    /// settle_idx)`.
    ///
    /// `take_idx` is the currency to `V4_TAKE_COMPACT` *from* the PoolManager
    /// (the source side of the representation gap: native for `Wrap`, WETH
    /// for `Unwrap`). `settle_idx` is the currency to `V4_SETTLE_DELTA` *into*
    /// the PoolManager after the downstream swap runs (the consumed side:
    /// WETH for `Wrap`, native for `Unwrap`) — the swap debited the opposite
    /// representation, so the executor settles the one it now holds.
    ///
    /// Returns `None` for [`Self::None`]: there is no bridge boundary, so no
    /// table index is meaningful (index 0 is a live address-table entry, not a
    /// placeholder). `weth_idx` / `native_idx` are the address-table
    /// sentinels (typically `SENTINEL_WETH` / `SENTINEL_NATIVE`).
    #[must_use]
    pub const fn bridge_indices(self, weth_idx: u8, native_idx: u8) -> Option<(u8, u8)> {
        match self {
            Self::None => None,
            // Wrap: take native out, deposit as WETH, swap consumes WETH → settle WETH.
            Self::Wrap => Some((native_idx, weth_idx)),
            // Unwrap: take WETH out, withdraw to native, swap consumes native → settle native.
            Self::Unwrap => Some((weth_idx, native_idx)),
        }
    }
}

/// Emit the `V4_TAKE_COMPACT` + `WETH_DEPOSIT`/`WETH_WITHDRAW` bridge bytes
/// for a [`CurrencyBridge`] into `inner`.
///
/// `currency_idx` is the address-table index of the currency to take from
/// the PoolManager: the native-ETH index (`SENTINEL_NATIVE` or a registered
/// table entry) for [`CurrencyBridge::Wrap`], or the WETH index
/// (`SENTINEL_WETH`) for [`CurrencyBridge::Unwrap`]. `amount` is the
/// forward output hop A produced (the quantity to wrap or unwrap).
///
/// Returns `None` (for `?` propagation) only if `V4_TAKE_COMPACT` fails to
/// encode (uint96 overflow — the walker's int128 guard bounds the amounts).
/// [`CurrencyBridge::None`] emits nothing.
#[cfg(test)]
pub(crate) fn emit_currency_bridge(
    inner: &mut Vec<u8>,
    bridge: CurrencyBridge,
    currency_idx: u8,
    amount: u128,
) -> Option<()> {
    match bridge {
        CurrencyBridge::None => {}
        CurrencyBridge::Wrap => {
            inner.extend_from_slice(
                &encoders::enc_v4_take_compact(currency_idx, SENTINEL_SELF, amount).ok()?,
            );
            inner.extend_from_slice(&encoders::enc_weth_deposit(U256::from(amount)));
        }
        CurrencyBridge::Unwrap => {
            inner.extend_from_slice(
                &encoders::enc_v4_take_compact(currency_idx, SENTINEL_SELF, amount).ok()?,
            );
            inner.extend_from_slice(&encoders::enc_weth_withdraw(U256::from(amount)));
        }
    }
    Some(())
}

// ═══════════════════════════════════════════════════════════════════════════
// Top-level dispatcher
// ═══════════════════════════════════════════════════════════════════════════

/// Tuning knobs for [`encode_cmd_stream`]. Bool flags default to `false`;
/// economic axes default to `InitialCapital::Held`, `FundingSource::InPathFlash`,
/// `ProfitCapture::Custody`, and `Bribe::None` (see each field).
///
/// **Per-path output axes (ADR-029 D1):** `funding`, `capture`, and
/// `bribe` carry the runtime economic choices the strategy/operator makes per
/// path. Whether a family's builder actually branches an axis IN THE STREAM is
/// **declared per family** on the family→producer dispatch row
/// ([`crate::grammar_shape::family_axis_support`]) — read that, not builder
/// bodies. Today: `funding` is branched only by `v2_v3` + any-N all-V2 (their
/// rows declare `{funding}`); every other family derives it (`InPathFlash`).
/// `capture` is branched only by the pure-V4 families `v4_v4` / `v4_v4_v4`
/// (their rows declare `{capture}`); V2/V3-only and V4-involving-but-not-
/// pure-V4 streams reach `capture` only via the on-chain `profit_mode` config
/// (a different seam), NOT the stream bytes. `bribe` is branched by no family —
/// it rides the `execute()` config word ([`config_for_options`] →
/// [`crate::config::pack_config`]), never the stream. Spreading an axis across more
/// families is separate follow-up work, not this surface's claim.
#[derive(Clone, Copy, Debug, Default)]
pub struct EncodeOptions {
    /// If `true`, use `V4_BATCH` instead of individual `V4_SWAP_COMPACT`/`_DYNAMIC`
    /// for pure-V4 paths (single PM extcall).
    pub use_v4_batch: bool,
    /// The **capital-validation policy** the built Plan's ledger is evaluated
    /// under ([`InitialCapital`](crate::grammar_ledger::InitialCapital)).
    ///
    /// A validation stance, not a stream axis: it never reaches the bytes.
    /// [`InitialCapital::Held`](crate::grammar_ledger::InitialCapital::Held) (the
    /// default) is the production model — a `SelfFund` seed names capital the
    /// executor genuinely holds — while
    /// [`InitialCapital::Zero`](crate::grammar_ledger::InitialCapital::Zero)
    /// withholds that seed, so the ONE evaluation inside the Plan's ledger pass
    /// answers what the path's own credit graph funds and returns a typed
    /// [`InsolventZeroCapital`](crate::grammar_ledger::InsolventZeroCapital)
    /// deficit instead of a family-specific refusal.
    ///
    /// Deliberately a separate field from the `funding` axis: `funding` says
    /// where a family's stream declares its entry capital
    /// ([`FundingSource::SelfFund`](crate::grammar_ledger::FundingSource::SelfFund)
    /// vs `InPathFlash`) and IS a stream axis, while this says what the validator
    /// grants. The session's composition seam projects ONE mode onto both
    /// (`ProbeCapital::initial_capital`), and a stream the policy finds solvent
    /// encodes exactly the production bytes.
    pub initial_capital: crate::grammar_ledger::InitialCapital,
    /// Declared origin of the stream's entry (seed) capital (ADR-029 D1).
    /// Branched IN THE BYTES only by the families whose dispatch row declares
    /// `funding` ([`crate::grammar_shape::family_axis_support`]); every other
    /// family derives `InPathFlash` there.
    ///
    /// The axis is honored by EVERY family in the one place that is not a byte:
    /// a `SelfFund` stream's Plan declares the held entry capital its payments
    /// leave uncovered
    /// ([`crate::grammar_plan::declare_held_seed`]), which is what the capital
    /// override installs. A family that funds itself in-path declares nothing
    /// under either value, so the bytes are its only difference.
    pub funding: crate::grammar_ledger::FundingSource,
    /// Declared destination of the stream's terminal profit (ADR-029 D1).
    /// `Erc6909` uses `V4_MINT_COMPACT` instead of `V4_TAKE_DELTA` on pure-V4
    /// paths (saves ~20K gas; needs `profit_mode=2`).
    pub capture: crate::grammar_ledger::ProfitCapture,
    /// Whether/how a builder bribe is paid (ADR-029 D1/Q3).
    ///
    /// A **config-seam** axis that never reaches the command stream:
    /// [`config_for_options`] packs it into the `execute()` config word
    /// (`bribe_bips` bits 8–23, `bribe_recipient_idx` bits 24–31), which the
    /// contract applies to the measured gross profit, so every family's stream
    /// is byte-identical across bribe values. `recipient_idx = 0` pays
    /// `block.coinbase`; `1..=31` indexes the address table. `bips = 0` requests
    /// a zero share — the same packed word as
    /// [`Bribe::None`](crate::grammar_ledger::Bribe::None) — and out-of-range
    /// values (`bips > 10_000`, `recipient_idx >= 32`) are refused with a typed
    /// [`ConfigError`](crate::config::ConfigError) rather than packed.
    pub bribe: crate::grammar_ledger::Bribe,
}

/// Resolve the per-path output axes (ADR-029 D1) from [`EncodeOptions`].
///
/// Every axis passes through unchanged. Resolution is not where the axes are
/// consumed: a family's stream axes are read off its declaration
/// ([`crate::grammar_shape::family_axis_support`]), while the config seam reads
/// `capture`/`bribe` through [`config_for_options`] — `bribe` rides the
/// `execute()` config word and never a stream byte.
#[must_use]
pub fn resolve_axes(
    opts: EncodeOptions,
) -> (
    crate::grammar_ledger::FundingSource,
    crate::grammar_ledger::ProfitCapture,
    crate::grammar_ledger::Bribe,
) {
    (opts.funding, opts.capture, opts.bribe)
}

// ═══════════════════════════════════════════════════════════════════════════
// Encode intake: EncodeContext (session) + EncodeRequest (per path, ADR-033)
// ═══════════════════════════════════════════════════════════════════════════

/// The session-scoped deployment addresses shared by every encode request in
/// one session (ADR-033). Built once per session (the strategy), never per
/// path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeContext {
    /// The `cmd_executor` contract the stream executes on.
    pub executor: Address,
    /// The Uniswap-V4 `PoolManager` (the pool-key / delta-claim home).
    pub pool_manager: Address,
    /// The session's WETH (the seed + wrap/unwrap bridge currency).
    pub weth: Address,
}

impl EncodeContext {
    #[must_use]
    pub fn new(executor: Address, pool_manager: Address, weth: Address) -> Self {
        Self {
            executor,
            pool_manager,
            weth,
        }
    }
}

/// The per-path encode intake (ADR-033): the path + the solver's amount
/// triple + the declared axes, as one unit.
///
/// Built exactly once at each producing site (the strategy's candidate
/// projection; the declarative harness chain runners) and handed to
/// [`encode_cmd_stream`] together with an [`EncodeContext`]. A request
/// without its path is the shape that lets amounts be synthesized blind to
/// what the path constrains — so path and amounts are one unit.
///
/// **The concentrated liquidity overfeed-clamp invariant (path-5000 EMPTY-HALT) attaches
/// to this value**: `consumed_inputs[i]` is the *executable* input fed to hop
/// `i`. For a non-over-fed concentrated liquidity hop (and for V2/Balancer/Curve/Solidly hops) it
/// equals `hop_outputs[i − 1]`; for an over-fed concentrated liquidity hop the producer clamps it
/// to `input_consumed − 1` (the solver's `clamp_concentrated_liquidity_hop_capacity`, whose bound
/// is the pools-layer `exact_input_clamp_bound` rule) so the on-chain
/// exact-in loop terminates on `amountRemaining == 0` instead of marching
/// empty bitmap words. Building the request is where that invariant is owned;
/// it is not re-derived by the encoder.
#[derive(Clone, Debug)]
pub struct EncodeRequest {
    /// The resolved path hops (the encode's shape selector).
    pub path: PathInfo,
    /// The flash/optimal input amount (u128; the `cmd_executor` int128
    /// convention).
    pub optimal_input: u128,
    /// Per-hop output amounts. `hop_outputs[i]` = the output after hop `i`
    /// (`[forward_out, final_output]` for a 2-hop path).
    pub hop_outputs: Vec<u128>,
    /// Per-hop executable input amounts (the concentrated-liquidity-clamp swap-in — see the type
    /// doc for the invariant).
    pub consumed_inputs: Vec<u128>,
    /// The declared per-path axes (funding / capture / bribe + the opcode
    /// toggles).
    pub opts: EncodeOptions,
}

impl EncodeRequest {
    /// Build a request, checking the hop-alignment invariants.
    ///
    /// `hop_outputs` and `consumed_inputs` are per-hop arrays: each must have
    /// exactly one entry per hop in `path`, or the encode would index
    /// misaligned amounts silently.
    ///
    /// # Panics
    ///
    /// If `hop_outputs.len()` or `consumed_inputs.len()` differs from
    /// `path.hops.len()` (a programmer error — the arrays are per-hop, aligned
    /// with the path). The panic names the mismatched arrays.
    #[must_use]
    pub fn new(
        path: PathInfo,
        optimal_input: u128,
        hop_outputs: Vec<u128>,
        consumed_inputs: Vec<u128>,
        opts: EncodeOptions,
    ) -> Self {
        let n = path.hops.len();
        assert_eq!(
            hop_outputs.len(),
            n,
            "EncodeRequest: hop_outputs has {} entries for a {}-hop path",
            hop_outputs.len(),
            n
        );
        assert_eq!(
            consumed_inputs.len(),
            n,
            "EncodeRequest: consumed_inputs has {} entries for a {}-hop path",
            consumed_inputs.len(),
            n
        );
        Self {
            path,
            optimal_input,
            hop_outputs,
            consumed_inputs,
            opts,
        }
    }
}

/// Bundled context every composer needs beyond the hops.
///
/// Built once per path (in [`encode_cmd_stream`] / [`encode_cmd_3_hop`]) and
/// passed by reference to each composer, collapsing every signature to
/// `(hops.., &ComposerInputs)` so no composer trips `too_many_arguments`.
#[derive(Clone, Copy)]
pub struct ComposerInputs<'a> {
    pub executor_address: Address,
    pub pool_manager_address: Address,
    pub weth_address: Address,
    pub optimal_input: u128,
    pub hop_outputs: &'a [u128],
    /// The per-hop executable input fed into each pool, as set by the solver's
    /// concentrated-liquidity-hop clamp (`consumed_inputs[i]`). For a non-over-fed concentrated liquidity hop (and for
    /// V2/Curve/Balancer/Solidly hops) this equals `hop_outputs[i-1]`; for an
    /// over-fed concentrated liquidity hop the clamp reduces it to `input_consumed - 1` so the
    /// on-chain exact-in loop terminates on `amountRemaining == 0` instead of
    /// marching empty bitmap words (path-5000 EMPTY-HALT).
    pub consumed_inputs: &'a [u128],
    pub opts: EncodeOptions,
}

/// Encode an arbitrage path as a `cmd_executor` command stream.
///
/// Produces a `bytes` payload for `execute(commands)` on the `cmd_executor`
/// contract. Uses compact command encoding (`V2_SWAP_COMPACT`, `V2_SWAP_CALC`,
/// `V4_SWAP_COMPACT`, …) with an address table for minimal calldata size.
///
/// The intake contract is the pair [`EncodeContext`] (session-scoped
/// deployment addresses) + [`EncodeRequest`] (per path: the path + the
/// solver's amount triple + the declared axes — ADR-033). The concentrated liquidity
/// overfeed-clamp invariant attaches to the request (`consumed_inputs[i]`
/// is the executable input to hop `i`) — it is owned where the request is
/// built, not re-derived here. Bribes never ride the stream: the caller
/// passes them through `pack_config` at the call site.
///
/// Returns `None` if encoding declines for this path type. A validator
/// `Reject` (a Plan was built but violated the ledger invariants) is fatal
/// by contract (ADR-030) — it panics rather than folding into `None`.
///
/// # Path-type routing
///
/// * all-V2 hops (≥2): [`crate::grammar_shape::derive_all_v2`] — the Plan +
///   validator path
/// * every other 2/3-hop mix: the shape-class walker
///   ([`crate::grammar_shape::derive_shape`])
#[must_use]
pub fn encode_cmd_stream(ctx: &EncodeContext, req: &EncodeRequest) -> Option<Vec<u8>> {
    crate::grammar_shape::derive_option(encode_cmd_stream_detailed(ctx, req))
}

/// The grammar inputs one encode request names: the request's amount triple
/// plus the context's deployment identities.
///
/// Both intakes below read THIS, so the Plan whose bytes an adapter emits and
/// the external capital that Plan declares can never be derived from different
/// inputs.
fn grammar_inputs<'a>(ctx: &EncodeContext, req: &'a EncodeRequest) -> ComposerInputs<'a> {
    ComposerInputs {
        executor_address: ctx.executor,
        pool_manager_address: ctx.pool_manager,
        weth_address: ctx.weth,
        optimal_input: req.optimal_input,
        hop_outputs: &req.hop_outputs,
        consumed_inputs: &req.consumed_inputs,
        opts: req.opts,
    }
}

/// The external initial capital the Plan behind `req` declares: the seed
/// currencies and amounts the stream needs the execution target to hold before
/// it runs.
///
/// This is the capital-requirement half of the SAME build `encode_cmd_stream`
/// performs — one grammar walk, read from
/// [`crate::grammar_plan::plan_external_capital`] — so a simulation override can
/// install a self-funded stream's entry without restating a single grammar rule.
/// Pure computation: no EVM state, no node read, and no command bytes.
///
/// Empty means "this stream declares no external entry capital": an in-path
/// flash stream, one whose own credit graph already covers every payment it
/// makes, or a path with no producer at all. None installs anything, and none is
/// a claim that the path needs nothing — a [`EncodeOptions::funding`] of
/// `SelfFund` is the axis that makes a stream declare the capital it spends
/// ([`crate::grammar_plan::declare_held_seed`]).
#[must_use]
pub fn encode_cmd_stream_capital(
    ctx: &EncodeContext,
    req: &EncodeRequest,
) -> Vec<degenbot_execution::CapitalRequirement> {
    let inputs = grammar_inputs(ctx, req);
    match crate::grammar_walker::build_walk(&req.path, &inputs) {
        Some((_, plan, _)) => crate::grammar_plan::plan_external_capital(&plan),
        None => Vec::new(),
    }
}

/// Detailed intake for adapters that distinguish an unsupported path from a
/// primitive encoding failure.
pub(crate) fn encode_cmd_stream_detailed(
    ctx: &EncodeContext,
    req: &EncodeRequest,
) -> crate::grammar_shape::Derive {
    let num_hops = req.path.hops.len();
    let inputs = grammar_inputs(ctx, req);

    // All-V2 any-N uses the Plan + validator path (`derive_all_v2` →
    // `build_walk` → gate → `plan_to_bytes`); other 2/3-hop paths use the
    // combo grammar walk.
    if num_hops >= 2 && req.path.hops.iter().all(|h| matches!(h, HopInfo::V2(_))) {
        crate::grammar_shape::derive_all_v2_detailed(&req.path, &inputs)
    } else {
        crate::grammar_shape::derive_shape_detailed(&req.path, &inputs)
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// ABI wrap: execute(bytes, uint256)
// ═══════════════════════════════════════════════════════════════════════════

/// A single EVM call ready for on-chain submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedCall {
    /// Target contract address.
    pub to: Address,
    /// ABI-encoded calldata (selector + parameters).
    pub data: Vec<u8>,
    /// ETH value to send with the call.
    pub value: U256,
}

/// Build the `execute(bytes,uint256)` `config` uint256 matching an
/// [`EncodeOptions`] (the axis-aware config builder). Reads the full
/// per-path axis set:
///   - `capture` → `profit_mode`: `Erc6909` = 2 (verify via PM.balanceOf),
///     every other capture
///     (`Custody`/`Native`/`Owner`/`BalancerVault`) = 1 (WETH+ETH combined
///     balance assert — active by default). Resolved through
///     [`resolve_axes`], the same resolution the stream's own capture branch
///     uses.
///   - `bribe` → `bribe_bips` + `bribe_recipient_idx`: `None` = (0, 0) (no bribe);
///     `Some{bips, recipient_idx}` is forwarded (recipient_idx 0 = block.coinbase).
///   - `min_profit` is packed into bits 32–255 and enforced against gross
///     balance-domain growth before bribe payment.
///
/// This is the single axis-aware config builder. Production
/// (`degenbot-arbitrage`'s `simulate_path_on_evm`) packs every
/// `execute(bytes, uint256)` call through it, and the declarative harness
/// (`run_path_with_*`) mirrors it — so the on-chain profit check
/// (profit_mode 1/2) runs under production exactly as it runs under tests.
///
/// # Errors
///
/// Returns [`crate::config::ConfigError`] if the resolved `bribe` axis is out
/// of range (`bips > 10_000` or `recipient_idx >= 32`) when packed into the
/// config word; `profit_mode` is always in range (statically resolved from
/// `ProfitCapture`).
pub fn config_for_options(
    opts: EncodeOptions,
    min_profit: U256,
) -> Result<U256, crate::config::ConfigError> {
    let (_, capture, bribe) = resolve_axes(opts);
    // Physical captures use WETH+ETH accounting; ERC6909 captures use claims.
    let profit_mode = match capture {
        crate::grammar_ledger::ProfitCapture::Erc6909 => 2u8,
        _ => 1u8,
    };
    let (bribe_bips, bribe_recipient_idx) = match bribe {
        crate::grammar_ledger::Bribe::None => (0u16, 0u8),
        crate::grammar_ledger::Bribe::Some {
            bips,
            recipient_idx,
        } => (bips, recipient_idx),
    };
    crate::config::pack_config(profit_mode, min_profit, bribe_bips, bribe_recipient_idx)
}

/// Wrap a command-stream `commands` payload in the `execute(bytes, uint256)`
/// ABI call to the `cmd_executor` contract.
///
/// `config` is the packed `execute()` config uint256 (see
/// [`config::pack_config`]).
#[must_use]
pub fn encode_execute_call(
    executor_address: Address,
    commands: &[u8],
    config: U256,
) -> EncodedCall {
    let call = ICommandExecutor::executeCall {
        commands: commands.to_vec().into(),
        config,
    };
    EncodedCall {
        to: executor_address,
        data: call.abi_encode(),
        value: U256::ZERO,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 3-hop entry point (grammar-delegating, kept for API/tests)
// ═══════════════════════════════════════════════════════════════════════════

/// Encode a 3-hop arbitrage path as a `cmd_executor` command stream.
///
/// Delegates to the generic per-shape-class grammar walk
/// ([`crate::grammar_shape`]), which dispatches to per-family hop adapters — the
/// same engine `encode_cmd_stream` uses. Retained as a thin 3-hop convenience
/// entry (public, `#[doc(hidden)]`) for callers and tests.
///
/// Returns `None` for an unknown combination or if any `enc_*` step fails.
#[doc(hidden)]
#[must_use]
#[expect(clippy::too_many_arguments)] // 3-hop entry carries executor/pm/weth + opts (matches bespoke signature)
pub fn encode_cmd_3_hop(
    path_info: &PathInfo,
    optimal_input: u128,
    hop_outputs: &[u128],
    consumed_inputs: &[u128],
    executor_address: Address,
    pool_manager_address: Address,
    weth_address: Address,
    opts: EncodeOptions,
) -> Option<Vec<u8>> {
    let inputs = ComposerInputs {
        executor_address,
        pool_manager_address,
        weth_address,
        optimal_input,
        hop_outputs,
        consumed_inputs,
        opts,
    };
    crate::grammar_shape::derive_shape(path_info, &inputs)
}

// ═══════════════════════════════════════════════════════════════════════════
// Unit tests — CurrencyBridge classifier + emitter
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::encoders::{self, AddressTable, SENTINEL_NATIVE, SENTINEL_SELF, SENTINEL_WETH};
    use alloy::primitives::address;

    #[test]
    fn currency_bridge_both_native_is_none() {
        let b = CurrencyBridge::at_boundary(NATIVE_CURRENCY_ADDRESS, NATIVE_CURRENCY_ADDRESS);
        assert_eq!(b, CurrencyBridge::None);
        assert!(!b.needs_bridge());
    }

    #[test]
    fn currency_bridge_both_weth_is_none() {
        let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let b = CurrencyBridge::at_boundary(weth, weth);
        assert_eq!(b, CurrencyBridge::None);
    }

    #[test]
    fn currency_bridge_native_to_weth_is_wrap() {
        let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let b = CurrencyBridge::at_boundary(NATIVE_CURRENCY_ADDRESS, weth);
        assert_eq!(b, CurrencyBridge::Wrap);
        assert!(b.needs_bridge());
    }

    #[test]
    fn currency_bridge_weth_to_native_is_unwrap() {
        let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let b = CurrencyBridge::at_boundary(weth, NATIVE_CURRENCY_ADDRESS);
        assert_eq!(b, CurrencyBridge::Unwrap);
        assert!(b.needs_bridge());
    }

    #[test]
    fn currency_bridge_native_to_erc20_is_wrap() {
        // native → any non-native (ERC-20) is a wrap (executor holds ETH, needs WETH/ERC20 representation)
        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let b = CurrencyBridge::at_boundary(NATIVE_CURRENCY_ADDRESS, usdc);
        assert_eq!(b, CurrencyBridge::Wrap);
    }

    #[test]
    fn currency_bridge_erc20_to_native_is_unwrap() {
        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let b = CurrencyBridge::at_boundary(usdc, NATIVE_CURRENCY_ADDRESS);
        assert_eq!(b, CurrencyBridge::Unwrap);
    }

    #[test]
    fn emit_currency_bridge_none_emits_nothing() {
        let mut inner = Vec::new();
        let result = emit_currency_bridge(&mut inner, CurrencyBridge::None, 0xFE, 1000);
        assert_eq!(result, Some(()));
        assert!(inner.is_empty(), "None bridge must emit zero bytes");
    }

    #[test]
    fn emit_currency_bridge_wrap_emits_take_plus_deposit() {
        let mut inner = Vec::new();
        let native_idx = 0xFF;
        let amount = 1_000_000_000_000_000_000u128;
        emit_currency_bridge(&mut inner, CurrencyBridge::Wrap, native_idx, amount)
            .expect("Wrap bridge encodes");
        // V4_TAKE_COMPACT = 0x52 (1) + currency_idx (1) + recipient_idx (1) + amount_u96 (12) = 15 bytes
        // WETH_DEPOSIT = 0x12 (1) + amount_u256 (32) = 33 bytes
        assert_eq!(inner.len(), 15 + 33);
        assert_eq!(inner[0], 0x52); // CMD_V4_TAKE_COMPACT
        assert_eq!(inner[1], native_idx);
        assert_eq!(inner[2], SENTINEL_SELF);
        assert_eq!(inner[15], 0x12); // CMD_WETH_DEPOSIT
    }

    #[test]
    fn currency_bridge_indices_wrap_takes_native_settles_weth() {
        // Wrap = native out, WETH in: take native from PM, settle WETH after the swap.
        let (take, settle) = CurrencyBridge::Wrap
            .bridge_indices(SENTINEL_WETH, SENTINEL_NATIVE)
            .expect("Wrap has bridge indices");
        assert_eq!(take, SENTINEL_NATIVE, "Wrap takes native out of the PM");
        assert_eq!(
            settle, SENTINEL_WETH,
            "Wrap settles WETH (the swap consumed WETH)"
        );
    }

    #[test]
    fn currency_bridge_indices_unwrap_takes_weth_settles_native() {
        // Unwrap = WETH out, native in: take WETH from PM, settle native after the swap.
        let (take, settle) = CurrencyBridge::Unwrap
            .bridge_indices(SENTINEL_WETH, SENTINEL_NATIVE)
            .expect("Unwrap has bridge indices");
        assert_eq!(take, SENTINEL_WETH, "Unwrap takes WETH out of the PM");
        assert_eq!(
            settle, SENTINEL_NATIVE,
            "Unwrap settles native (the swap consumed native)"
        );
    }

    #[test]
    fn mixed_path_boundaries_keep_their_scoped_bridge_encodings() {
        // The acceptance matrix (ADR-097): V4 -> non-V4 and non-V4 -> V4
        // mixed paths in both orientations, with native start/end variants.
        // `NATIVE_CURRENCY_ADDRESS` is the V4 wire spelling of the native
        // asset — raw zero stays confined to V4 execution — and the
        // wrap/unwrap encodings stay scoped to their address-table
        // sentinels.
        let weth = Address::repeat_byte(0xC0);
        assert_eq!(NATIVE_CURRENCY_ADDRESS, Address::ZERO);

        // native start variant (the seed side) unwraps WETH -> native; the
        // native end variant (the capture side) wraps native -> WETH.
        assert_eq!(
            CurrencyBridge::at_boundary(weth, NATIVE_CURRENCY_ADDRESS),
            CurrencyBridge::Unwrap
        );
        assert_eq!(
            CurrencyBridge::at_boundary(NATIVE_CURRENCY_ADDRESS, weth),
            CurrencyBridge::Wrap
        );

        // The scoped indices: Wrap takes native and settles WETH, Unwrap
        // takes WETH and settles native — the sentinels are distinct table
        // entries, and WETH stays a distinct currency from native.
        assert_eq!(
            CurrencyBridge::Wrap.bridge_indices(SENTINEL_WETH, SENTINEL_NATIVE),
            Some((SENTINEL_NATIVE, SENTINEL_WETH))
        );
        assert_eq!(
            CurrencyBridge::Unwrap.bridge_indices(SENTINEL_WETH, SENTINEL_NATIVE),
            Some((SENTINEL_WETH, SENTINEL_NATIVE))
        );
    }

    #[test]
    fn currency_bridge_indices_none_carries_no_live_index() {
        // None has no bridge boundary: absent indices are `None`, never a
        // placeholder that collides with address-table index 0.
        assert_eq!(
            CurrencyBridge::None.bridge_indices(SENTINEL_WETH, SENTINEL_NATIVE),
            None
        );
    }

    #[test]
    fn emit_currency_bridge_unwrap_emits_take_plus_withdraw() {
        let mut inner = Vec::new();
        let weth_idx = SENTINEL_WETH;
        let amount = 2_000_000_000_000_000_000u128;
        emit_currency_bridge(&mut inner, CurrencyBridge::Unwrap, weth_idx, amount)
            .expect("Unwrap bridge encodes");
        // V4_TAKE_COMPACT (15) + WETH_WITHDRAW (33) = 48 bytes
        assert_eq!(inner.len(), 15 + 33);
        assert_eq!(inner[0], 0x52); // CMD_V4_TAKE_COMPACT
        assert_eq!(inner[15], 0x13); // CMD_WETH_WITHDRAW
    }

    #[test]
    #[expect(clippy::similar_names)] // canonical a/b/c + c0/c1 V4 currency-index names
    fn three_hop_v2_v4_v3_feeds_clamped_consumed_input_as_v4_swap_in() {
        // Proves the concentrated-liquidity-hop clamp reaches the executor: with the V4 hop
        // over-fed (consumed_inputs[1] < hop_outputs[0]), the encoded V4
        // swap-in amount equals consumed_inputs[1], NOT hop_outputs[0].
        // (Cannot use `v4_simulate_swap` here — the encoder only needs the
        // amounts, which the engine clamp already set.)
        let forward = 2_000_000_000u128;
        let clamped = 1_999_999_999u128; // 1-wei concentrated liquidity clamp margin
        let rust = encode_cmd_3_hop(
            &PathInfo::new(vec![
                HopInfo::V2(V2HopInfo {
                    pool_address: address!("1111111111111111111111111111111111111111"),
                    token0_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    token1_address: address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48"),
                    fee: 30,
                    zfo: true,
                }),
                HopInfo::V4(V4HopInfo {
                    pool_manager_address: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                    pool_id_hex:
                        "0x1111111111111111111111111111111111111111111111111111111111111111"
                            .to_string(),
                    currency0_address: address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48"),
                    currency1_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    fee: 500,
                    tick_spacing: 10,
                    hook_address: address!("0000000000000000000000000000000000000000"),
                    zfo: true,
                }),
                HopInfo::V3(V3HopInfo {
                    pool_address: address!("6666666666666666666666666666666666666666"),
                    token0_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                    token1_address: address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48"),
                    fee: 3000,
                    zfo: true,
                }),
            ]),
            1_000_000_000_000_000_000u128,
            &[forward, 2_001_000_000_000_000_000u128, 2_001_000_000u128],
            // consumed_inputs = [opt_input, clamped V4 swap-in, V3 input]
            &[1_000_000_000_000_000_000u128, clamped, 2_001_000_000u128],
            address!("DeAd0000000000000000000000000000000000Be"),
            address!("000000000004444c5dc75cB358380D2e3dE08A90"),
            address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
            EncodeOptions::default(),
        )
        .expect("V2-V4-V3 encodes");
        // The V4 swap-in (u96 amount) is the 4th byte after the V4_SWAP_COMPACT
        // opcode at the offset emitted inside the v4_unlock. Locate the opcode
        // sequence (CMD_V4_SWAP_COMPACT) and read the following u96 amount.
        // Simpler: re-derive the expected via the same encoder primitives as
        // the goldens and assert equality on the full stream using clamped.
        let mut at = AddressTable::with_sentinels(
            Some(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2")),
            Some(address!("DeAd0000000000000000000000000000000000Be")),
            Some(address!("000000000004444c5dc75cB358380D2e3dE08A90")),
        );
        let pm_idx = at
            .add(address!("000000000004444c5dc75cB358380D2e3dE08A90"))
            .unwrap();
        let forward_a_idx = at
            .add(address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48"))
            .unwrap();
        let forward_b_idx = at
            .add(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"))
            .unwrap();
        let executor_idx = SENTINEL_SELF;
        let zero_idx = SENTINEL_NATIVE;
        let v2a_idx = at
            .add(address!("1111111111111111111111111111111111111111"))
            .unwrap();
        let v3c_idx = at
            .add(address!("6666666666666666666666666666666666666666"))
            .unwrap();
        let c0_b_idx = at
            .add(address!("A0b86991c6218b36c1D19D4a2e9Eb0cE3606eB48"))
            .unwrap();
        let c1_b_idx = at
            .add(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"))
            .unwrap();
        let mut v4_inner = Vec::new();
        v4_inner.extend_from_slice(&encoders::enc_v4_sync(forward_a_idx));
        v4_inner.extend_from_slice(&encoders::enc_v2_swap_calc(v2a_idx, true, pm_idx, 30));
        v4_inner.extend_from_slice(&encoders::enc_v4_settle());
        // V4 swap-in amount = the concentrated liquidity clamp = clamped, NOT forward.
        v4_inner.extend_from_slice(
            &encoders::enc_v4_swap_compact(c0_b_idx, c1_b_idx, 500, 10, zero_idx, true, clamped)
                .unwrap(),
        );
        v4_inner.extend_from_slice(
            // Exact-match: the V4 take carries consumed_inputs[2] (the v3c exit
            // swap-in), NOT the solver's over-predictable out_b (path-73385).
            &encoders::enc_v4_take_compact(forward_b_idx, v3c_idx, 2_001_000_000).unwrap(),
        );
        // The concentrated liquidity clamp caps the V4 swap-in below the settled V2 forward, leaving
        // a residual on the settled currency (forward_a). Sweep it back so the
        // unlock nets to zero (else CurrencyNotSettled at unlock exit).
        v4_inner.extend_from_slice(&encoders::enc_v4_settle_delta(forward_a_idx));
        let mut c_fwd = Vec::new();
        c_fwd.extend_from_slice(
            &encoders::enc_erc20_transfer(SENTINEL_WETH, v2a_idx, 1_000_000_000_000_000_000)
                .unwrap(),
        );
        c_fwd.extend_from_slice(&encoders::enc_v4_unlock(&v4_inner).unwrap());
        let commands = encoders::enc_v3_swap_compact(
            v3c_idx,
            true,
            // exact-match: the v3c exit swap-in = consumed_inputs[2]
            2_001_000_000,
            executor_idx,
            &c_fwd,
        )
        .unwrap();
        let mut expected = encoders::enc_preamble(&at);
        expected.extend_from_slice(&commands);
        assert_eq!(
            rust, expected,
            "V4 swap-in must be the clamped consumed_inputs[1], not hop_outputs[0]"
        );
    }

    /// The V4 exit take in `three_hop_v3_v4_v3` must use `consumed_inputs[2]`
    /// (the byte-exact V4 output, path-73385 twin) — NOT the solver's raw
    /// `hop_outputs[1]`, which can over-predict the V4 output by a few wei and
    /// over-take the pool, stranding a residual delta that the trailing
    /// V4_SETTLE_ALL repays via a failing `USDT.transfer(PM, …)` (0xfe halt).
    #[test]
    #[expect(clippy::similar_names, clippy::too_many_lines)]
    fn three_hop_v3_v4_v3_take_uses_consumed_inputs2_not_hop_outputs1() {
        // Path-73385 numbers: solver predicted V4 output 85097884 (hop_outputs[1])
        // but the pool's byte-exact twin output is 85097881 (consumed_inputs[2]).
        let optimal_input = 44_421_383_036_608_956u128;
        let v4_predicted = 85_097_884u128;
        let v4_actual = 85_097_881u128;
        let path = PathInfo::new(vec![
            HopInfo::V3(V3HopInfo {
                pool_address: address!("E0554a476A092703abdB3Ef35c80e0D76d32939F"),
                token0_address: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                token1_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                fee: 100,
                zfo: false,
            }),
            HopInfo::V4(V4HopInfo {
                pool_manager_address: address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                pool_id_hex: "0x8aa4e11cbdf30eedc92100f4c8a31ff748e201d44712cc8c90d189edaa8e4e47"
                    .to_string(),
                currency0_address: address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                currency1_address: address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
                fee: 10,
                tick_spacing: 1,
                hook_address: address!("0000000000000000000000000000000000000000"),
                zfo: true,
            }),
            HopInfo::V3(V3HopInfo {
                pool_address: address!("c7bBeC68d12a0d1830360F8Ec58fA599bA1b0e9b"),
                token0_address: address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                token1_address: address!("dAC17F958D2ee523a2206206994597C13D831ec7"),
                fee: 100,
                zfo: false,
            }),
        ]);
        let expected_stream = |consumed2: u128| {
            let weth = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
            let executor = address!("DeAd0000000000000000000000000000000000Be");
            let pm = address!("000000000004444c5dc75cB358380D2e3dE08A90");
            let leading_pool = address!("E0554a476A092703abdB3Ef35c80e0D76d32939F");
            let terminal_pool = address!("c7bBeC68d12a0d1830360F8Ec58fA599bA1b0e9b");
            let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
            let usdt = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
            let mut at = AddressTable::with_sentinels(Some(weth), Some(executor), Some(pm));
            let pm_idx = at.add(pm).unwrap();
            let leading_idx = at.add(leading_pool).unwrap();
            let terminal_idx = at.add(terminal_pool).unwrap();
            let forward_lead_idx = at.add(usdc).unwrap();
            let _ = at.add(usdt).unwrap();
            let c0_idx = at.add(usdc).unwrap();
            let c1_idx = at.add(usdt).unwrap();
            let hooks_idx = at.add(Address::ZERO).unwrap();
            let mut v4_inner = Vec::new();
            v4_inner.extend_from_slice(&encoders::enc_v4_settle());
            v4_inner.extend_from_slice(
                &encoders::enc_v4_swap_compact(c0_idx, c1_idx, 10, 1, hooks_idx, true, 85_060_245)
                    .unwrap(),
            );
            v4_inner.extend_from_slice(
                &encoders::enc_v4_take_compact(c1_idx, terminal_idx, consumed2).unwrap(),
            );
            v4_inner.extend_from_slice(&encoders::enc_v4_settle_all());
            let mut leading_callback = Vec::new();
            leading_callback.extend_from_slice(
                &encoders::enc_erc20_transfer(SENTINEL_WETH, leading_idx, optimal_input).unwrap(),
            );
            leading_callback.extend_from_slice(&encoders::enc_v4_unlock(&v4_inner).unwrap());
            let leading_flash = encoders::enc_v3_swap_compact(
                leading_idx,
                false,
                optimal_input,
                pm_idx,
                &leading_callback,
            )
            .unwrap();
            let mut expected = encoders::enc_preamble(&at);
            expected.extend_from_slice(&encoders::enc_v4_sync(forward_lead_idx));
            expected.extend_from_slice(
                &encoders::enc_v3_swap_compact(
                    terminal_idx,
                    false,
                    consumed2,
                    SENTINEL_SELF,
                    &leading_flash,
                )
                .unwrap(),
            );
            expected
        };
        let take_from = |consumed2: u128| {
            encode_cmd_3_hop(
                &path,
                optimal_input,
                &[85_060_245, v4_predicted, 44_421_879_564_949_974],
                // consumed_inputs = [opt, V4 swap-in, exact V4 output]
                &[optimal_input, 85_060_245, consumed2],
                address!("DeAd0000000000000000000000000000000000Be"),
                address!("000000000004444c5dc75cB358380D2e3dE08A90"),
                address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                EncodeOptions::default(),
            )
            .expect("V3-V4-V3 encodes")
        };
        assert_eq!(
            take_from(v4_actual),
            expected_stream(v4_actual),
            "the stream's V4 take must carry consumed_inputs[2]"
        );
        assert_eq!(
            take_from(v4_predicted),
            expected_stream(v4_predicted),
            "the parameterized stream tracks a different consumed_inputs[2]"
        );
        assert_ne!(
            take_from(v4_actual),
            take_from(v4_predicted),
            "the take amount comes from consumed_inputs[2], not fixed bytes"
        );
        assert_ne!(
            expected_stream(v4_actual),
            expected_stream(v4_predicted),
            "the two inputs produce distinguishable streams"
        );
    }

    // ── resolve_axes (ADR-029 D1) ────────────────────────────────

    #[test]
    fn resolve_axes_default_is_custody_no_bribe() {
        let (funding, capture, bribe) = resolve_axes(EncodeOptions::default());
        assert_eq!(funding, crate::grammar_ledger::FundingSource::InPathFlash);
        assert_eq!(capture, crate::grammar_ledger::ProfitCapture::Custody);
        assert_eq!(bribe, crate::grammar_ledger::Bribe::None);
    }

    #[test]
    fn resolve_axes_capture_passes_through() {
        for capture in [
            crate::grammar_ledger::ProfitCapture::Custody,
            crate::grammar_ledger::ProfitCapture::Owner,
            crate::grammar_ledger::ProfitCapture::Native,
            crate::grammar_ledger::ProfitCapture::Erc6909,
        ] {
            let opts = EncodeOptions {
                use_v4_batch: false,
                capture,
                ..Default::default()
            };
            assert_eq!(resolve_axes(opts).1, capture);
        }
    }

    #[test]
    fn resolve_axes_bribe_passes_through() {
        let opts = EncodeOptions {
            bribe: crate::grammar_ledger::Bribe::Some {
                bips: 50,
                recipient_idx: 0,
            },
            ..Default::default()
        };
        assert_eq!(
            resolve_axes(opts).2,
            crate::grammar_ledger::Bribe::Some {
                bips: 50,
                recipient_idx: 0
            }
        );
    }

    #[test]
    fn resolve_axes_funding_passes_through() {
        for funding in [
            crate::grammar_ledger::FundingSource::SelfFund,
            crate::grammar_ledger::FundingSource::PmLedger,
            crate::grammar_ledger::FundingSource::ExternalLender,
            crate::grammar_ledger::FundingSource::Erc6909BurnToSettle,
        ] {
            let opts = EncodeOptions {
                funding,
                ..Default::default()
            };
            assert_eq!(resolve_axes(opts).0, funding);
        }
    }

    // ── config_for_options axis→config mapping ───────────────────

    #[test]
    fn config_for_options_default_is_profit_mode_1() {
        // Default (Custody, no bribe) → profit_mode=1 (WETH+ETH combined profit
        // assert active): the contract reads its own combined balance at start+end
        // and asserts combined_after >= combined_before.
        let cfg = config_for_options(EncodeOptions::default(), U256::ZERO).unwrap();
        assert_eq!(
            cfg & U256::from(255u64),
            U256::from(1u64),
            "default → profit_mode=1"
        );
        assert_eq!(
            (cfg >> 8) & U256::from(65535u64),
            U256::ZERO,
            "no bribe by default"
        );
    }

    #[test]
    fn config_for_options_capture_erc6909_sets_profit_mode_2() {
        let opts = EncodeOptions {
            capture: crate::grammar_ledger::ProfitCapture::Erc6909,
            ..Default::default()
        };
        let cfg = config_for_options(opts, U256::ZERO).unwrap();
        assert_eq!(
            cfg & U256::from(255u64),
            U256::from(2u64),
            "Erc6909 → profit_mode=2"
        );
    }

    #[test]
    fn config_for_options_capture_native_is_profit_mode_1() {
        // Native capture also uses profit_mode=1 (WETH+ETH combined assert;
        // the in-stream WETH_WITHDRAW leaves the profit as ETH, still counted in
        // the combined balance). The profit assert is active for Native capture too.
        let opts = EncodeOptions {
            capture: crate::grammar_ledger::ProfitCapture::Native,
            ..Default::default()
        };
        let cfg = config_for_options(opts, U256::ZERO).unwrap();
        assert_eq!(
            cfg & U256::from(255u64),
            U256::from(1u64),
            "Native → profit_mode=1 (assert active)"
        );
    }

    #[test]
    fn config_for_options_bribe_packs_bips_and_recipient() {
        let opts = EncodeOptions {
            bribe: crate::grammar_ledger::Bribe::Some {
                bips: 500,
                recipient_idx: 3,
            },
            ..Default::default()
        };
        let cfg = config_for_options(opts, U256::ZERO).unwrap();
        // bits 8-23: bribe_bips = 500
        assert_eq!((cfg >> 8) & U256::from(65535u64), U256::from(500u64));
        // bits 24-31: bribe_recipient_idx = 3
        assert_eq!((cfg >> 24) & U256::from(255u64), U256::from(3u64));
    }

    #[test]
    fn config_for_options_packs_min_profit() {
        let min_profit = U256::from(0xBEEFu64);
        let cfg = config_for_options(EncodeOptions::default(), min_profit).unwrap();
        assert_eq!(cfg >> 32, min_profit);
    }

    #[test]
    fn config_for_options_combines_all_axes() {
        // Erc6909 check + 5% bribe to coinbase.
        let opts = EncodeOptions {
            capture: crate::grammar_ledger::ProfitCapture::Erc6909,
            bribe: crate::grammar_ledger::Bribe::Some {
                bips: 500,
                recipient_idx: 0,
            },
            ..Default::default()
        };
        let cfg = config_for_options(opts, U256::from(1_000_000u64)).unwrap();
        assert_eq!(cfg & U256::from(255u64), U256::from(2u64)); // profit_mode=2
        assert_eq!((cfg >> 8) & U256::from(65535u64), U256::from(500u64)); // bips
        assert_eq!((cfg >> 24) & U256::from(255u64), U256::ZERO); // recipient=0 (coinbase)
        assert_eq!(cfg >> 32, U256::from(1_000_000u64));
    }
}
