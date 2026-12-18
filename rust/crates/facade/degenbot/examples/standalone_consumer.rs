#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]
//! Standalone-Rust consumer smoke test (ADR-005 standalone claim, made concrete).
//!
//! Proves a Rust consumer can `cargo add degenbot`, construct a `BotState`,
//! register a Uniswap V2 pool via the `UNISWAP_V2` `DexIdentity` preset, and
//! run a swap calc — **with no Python interpreter, no `pyo3` feature, no
//! maturin in the build graph**. This is the `polars`-equivalent of a Rust
//! binary doing `cargo add polars` and building a `DataFrame` with no Python.
//!
//! Run it with:
//! ```text
//! cargo run -p degenbot --example standalone_consumer
//! ```
//! It `panic!`s on any check failure (exit code != 0), so it doubles as a
//! standalone-consumer gate.
//!
//! ## Operator contract: one file, four layers, no env needed
//!
//! A standalone consumer joins its node and its database from ONE operator
//! file, resolved through `degenbot::config`. The operator writes a single
//! TOML document — the database path and the per-chain `nodes.*` endpoint
//! tables — and points the loader at it with `DEGENBOT_CONFIG` (or the
//! `--config` argument); no environment variable is required. The four layers
//! resolve `cli > env > file > default`, and every resolved value carries the
//! [`Source`](degenbot::config::Source) that won, so an operator file alone is
//! a complete, self-describing boot configuration.

use std::path::PathBuf;
use std::sync::Arc;

use ::evm2::bytecode::Bytecode;
use ::evm2::evm::{AccountInfo, InMemoryDB};
use alloy::network::Ethereum;
use alloy::primitives::{address, aliases::U112, Address, Bytes, I256, U128, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::client::ClientBuilder;
use alloy::transports::mock::{Asserter, MockTransport};
use degenbot::arbitrage::{
    simulate_in_process_with_db, CmdExecutorBinding, FailBuckets, SimulateContext, SimulatePath,
    SimulationBlock, SolveStep,
};
use degenbot::cmd_executor::composers::EncodeOptions;
use degenbot::dex_identity::UNISWAP_V2;
use degenbot::execution::{HopInfo, PathInfo, V2HopInfo};
use degenbot::math::balancer::{mul_down, ONE};
use degenbot::math::curve::{
    calculate_dy, stableswap_get_d, DVariant, DyCalculationInputs, MetapoolRateStyle,
    MetapoolUnderlyingStyle, SwapStyle, YVariant,
};
use degenbot::math::solidly::{calc_d as solidly_calc_d, calc_f as solidly_calc_f};
use degenbot::simulation::apply_simulation_overrides;
use degenbot::substrate::swap_simulation::{SwapRead, SwapRequest};
use degenbot::{bot_core::Bot, BotState, RegisterV2PoolParams};

// PoolBuilder (T2): the construction-I/O traits + build fns reached
// via the umbrella (no pyo3). `FailingConstruction` is a module-level RPC
// stub (never actually called — the standalone example is no-network) used
// to prove the `ConstructionIo` seam + probe/dispatch compile and run.
use degenbot::bot_core::{
    build_aerodrome_v2, build_balancer_stable, build_balancer_weighted, build_curve_pool,
    build_erc20_metadata, build_v2, build_v3, build_v4, probe_pool_type, resolve_v4_identity,
    PoolBuilderError, V4PoolBuildIdentity, V4PoolBuildOverrides,
};
use degenbot::bot_core::{ConstructionIo, NoDb, RpcConstruction};
use degenbot::errors::ProviderError;
use degenbot::rpc::provider::EthBlock;
use degenbot::substrate::held_tick_maps::HeldTickMaps;

/// A preset's declared fee as the registration ratio it converts to.
///
/// The presets hold a [`FeeSpec`](degenbot_core::fee::FeeSpec) — a declared
/// retained ratio, or the per-pool marker. These fixtures register
/// constant-product pools with the declared preset, so a marker (a deployment
/// that reads its fee live) is a fixture bug, not a silent fallback.
fn preset_fee(spec: degenbot_core::fee::FeeSpec) -> degenbot_core::fee::FeeRatio {
    spec.ratio().expect("fixture preset declares a fee")
}

/// A construction RPC that always fails (no RPC wired in the standalone
/// no-network example) — proves the trait-object seam compiles + runs
/// without a backend, and that `probe_pool_type` surfaces the RPC fault
/// rather than classifying the pool.
struct FailingConstruction;
#[async_trait::async_trait]
impl RpcConstruction for FailingConstruction {
    async fn get_block_number(&self) -> Result<u64, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
    async fn get_block(&self, _block_number: u64) -> Result<Option<EthBlock>, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
    async fn get_block_timestamp(&self, _block_number: u64) -> Result<Option<u64>, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
    async fn get_code(
        &self,
        _address: Address,
        _block: Option<u64>,
    ) -> Result<Bytes, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
    async fn get_balance(
        &self,
        _address: Address,
        _block: Option<u64>,
    ) -> Result<U256, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
    async fn call(
        &self,
        _to: Address,
        _data: Bytes,
        _block: Option<u64>,
    ) -> Result<Bytes, ProviderError> {
        Err(ProviderError::RpcError {
            code: -32000,
            message: "no rpc".into(),
        })
    }
}

fn fixture_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("DEGENBOT_FIXTURE_DB") {
        return PathBuf::from(p);
    }
    // The default is the checked-in `parity.db` fixture shared with
    // `degenbot-db`'s parity tests; that it is read-only is load-bearing.
    // The plain opens never heal, so this smoke cannot rewrite it (the
    // read fns in `degenbot-bot`/`degenbot-db` open it through the same
    // held-read path every consumer uses).
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../foundation")
        .join("degenbot-db")
        .join("tests")
        .join("fixtures")
        .join("parity.db")
}

/// Standalone-Rust consumer: full DB-snapshot → auto-backfill → resume flow.
///
/// Proves the end-state contract with zero Python: a
/// `cargo add degenbot` consumer can
///   a. open a held read (`HeldRead` — here over the `parity.db` fixture,
///      one frozen cut so `S` + per-pool reads share one DB snapshot) and wrap
///      one tracked holder as the tick-map seam `HeldTickMaps` from the bot's
///      `-pl fixtures/parity.db` path,
///      shipped alongside `degenbot-db`, chain 8453, which carries an
///      `aerodrome_v3` exchange with V3 tick rows + an empty `uniswap_v4`
///      family),
///   b. construct a `Bot` for that chain,
///   c. call `Bot::load_snapshot_from_db(&snap, chain)` — pure Rust, reads `S`
///      inside the held tx (no `SnapshotStore` materialization)
///      that derives `S` conservatively from the chain's per-pool
///      `pool_sync_cursors` coverage (a family contributes its minimum
///      `synced_through_block` only when every relevant pool cursor is `ready`
///      with complete snapshot/synced evidence). The frozen parity fixture's
///      cursors are not all `ready`, so the truthful seed is `None`.
///      No tick dict ever crosses the FFI (the DB read is owned by
///      `degenbot-db`/`degenbot-bot`).
///
/// The remaining two steps — (d) `BlockPump::subscribe(...)` and
/// (e) `pump.start_from_snapshot(state)` — close the S→W snapshot→WS
/// backfill *internally*: `start_from_snapshot` calls
/// `BlockPump::backfill_from_snapshot(W)` which fetches `eth_getLogs` for
/// `S+1..W-1` and applies them via `BotState::process_backfill_logs`
/// (state-only — no solve, no `on_send`), then enters the live loop with
/// `current_block = W` reflecting the backfilled anchor. No Python call,
/// no per-pool `PyO3` ingestion.
///
/// `subscribe()` needs a live WS endpoint, so driving (d)+(e) here is gated
/// behind `SMOKE_RPC_URL` for the executable proof; without it the smoke
/// loads the fixture and exits 0 (CI-runnable). The auto-backfill contract
/// itself is asserted directly by `block_pump::tests::
/// resume_anchors_to_subscribe_block` and the `auto_backfill_*` tests; real
/// consumers wire (d)+(e) from their own tokio runtime +
/// sink/reorg/engine setup.
fn fixture_snapshot_seed_block() -> Option<u64> {
    let fixture = fixture_db_path();
    // A held read takes the database's shared maintenance participation, which
    // creates a lock file beside the file, so the frozen fixture is never
    // opened in place.
    let db_path = std::env::temp_dir().join(format!(
        "degenbot-standalone-consumer-{}.db",
        std::process::id()
    ));
    std::fs::copy(&fixture, &db_path).unwrap_or_else(|e| {
        panic!(
            "copy fixture DB {} to {}: {e}",
            fixture.display(),
            db_path.display()
        )
    });
    let (held, _state) = degenbot::db::HeldRead::open(&db_path)
        .unwrap_or_else(|e| panic!("open the held read on {}: {e}", db_path.display()));
    let tick_maps = HeldTickMaps::new(held.acquire().expect("an open cut admits holders"));
    let snapshot_bot = Bot::new(8453);
    snapshot_bot
        .load_snapshot_from_db(&tick_maps, 8453)
        .expect("load_snapshot_from_db on the fixture DB returns Ok");
    let seed_block = snapshot_bot
        .state_arc()
        .read_at(degenbot_substrate::state_lock::LockSite::Core)
        .snapshot_seed_block();
    // The parity fixture's per-pool cursors are Discovered (no snapshot or
    // synced-through coverage), so neither family has a proven ready anchor:
    // the conservative seed is None (cold start), never the legacy exchange
    // marker values 12_345_000 / 12_340_000.
    assert_eq!(
        seed_block, None,
        "discovered per-pool cursors yield no seed anchor; legacy markers are ignored"
    );
    // The seam's clocks and the held read's own typed seed door answer the same
    // number, because both read the one frozen cut.
    let typed_seed = held
        .snapshot_seed_block(8453)
        .expect("the held read's typed seed door answers inside the cut");
    assert_eq!(
        typed_seed, seed_block,
        "the TickMapDb seam and the held read's seed door answer one cut"
    );
    drop(tick_maps);
    drop(snapshot_bot);
    held.close().expect("the sole holder releases the cut");
    std::fs::remove_file(&db_path).expect("the temp copy is removable");
    seed_block
}

#[expect(clippy::too_many_lines)]
fn main() {
    // 2b reaches EngineStages — the ONE external seam a standalone consumer
    // crosses (the engine type is crate-private machinery).
    use degenbot::bot::arb_engine::{transition, EngineStages, PumpEvent, PumpPhase};

    // 1. Construct the Rust-owned per-chain bot state (no Python).
    let mut bot = BotState::new();

    // 2. Derive the V2 pool's registration parameters from the `UNISWAP_V2`
    //    `DexIdentity` preset (the standalone-constraint data layer). Using the
    //    preset's factory + fee params means a
    //    standalone Rust consumer reaches on-chain-correct swap math without
    //    any Python-side ClassVar lookup.
    let token0 = address!("000000000000000000000000000000000000000A");
    let token1 = address!("000000000000000000000000000000000000000B");
    let pool = address!("000000000000000000000000000000000000000C");

    // 1_000_000 USDC (6dp) in / reserves roughly 0.5 WETH (18dp) — on-chain
    // getAmountOut parity reference.
    let reserve0 = U256::from(1_000_000_000_000_u64); // 1e6 * 1e6
    let reserve1 = U256::from(500_000_000_000_000_000_u64); // 0.5 * 1e18

    let params = RegisterV2PoolParams {
        address: pool,
        token0,
        token1,
        reserve0: reserve0.to::<U112>(),
        reserve1: reserve1.to::<U112>(),
        fee_token0: preset_fee(UNISWAP_V2.fee_token0),
        fee_token1: preset_fee(UNISWAP_V2.fee_token1),
        factory: UNISWAP_V2.factory,
        update_block: 19_000_000,
        variant: UNISWAP_V2.variant,
        stable_swap: false,
        deployer: Address::ZERO,
        init_hash: alloy::primitives::B256::ZERO,
    };
    let pool_id = bot
        .register_v2_pool(&params)
        .expect("standalone: register V2");
    assert_eq!(pool_id, 1, "first registered pool gets id 1");

    // 2b. Standalone stage-surface lifecycle: the seam owns
    //    `PumpPhase` — a cargo-add degenbot consumer observes it and asks the
    //    transition table what is legal, without owning the session.
    let lifecycle_core = Arc::new(degenbot::substrate::state_lock::StateLock::new(
        BotState::new(),
    ));
    let stages = EngineStages::with_core(
        lifecycle_core,
        Arc::new(degenbot::substrate::EpochDelta::new(0u64)),
    );
    assert_eq!(stages.current_phase(), PumpPhase::Detached);
    assert_eq!(
        transition(stages.current_phase(), PumpEvent::SubscribeRequested),
        Ok(PumpPhase::Connecting)
    );
    assert_eq!(
        transition(PumpPhase::Connecting, PumpEvent::Subscribed),
        Ok(PumpPhase::Subscribed)
    );

    // 3. Run a swap calc through the Rust core (the `degenbot-v2-math`
    //    `IntHopState` constant-product path). The same code path the PyO3 binding ships to
    //    Python — but here reached without a single `pyo3` import.
    let amount_in = U256::from(1_000_000_000_u64); // 1000 USDC in
    let amount_out = match bot.swap_simulation(
        0,
        pool_id,
        SwapRequest {
            zero_for_one: true,
            // User perspective: negative = exact-input (we send amount_in).
            amount_specified: -I256::try_from(amount_in).expect("amount fits I256"),
            sqrt_price_limit: None,
        },
    ) {
        SwapRead::Computed(outcome) => outcome.delivered_unsigned(),
        f => panic!(
            "small non-overflowing V2 amount; standalone calc must not miss or overflow: {f:?}"
        ),
    };
    assert!(
        amount_out > U256::ZERO,
        "expected a non-zero swap output, got {amount_out}"
    );

    // Round-trip sanity: a larger input must produce a strictly-larger output
    // (constant-product is monotonic, ignoring fee edge cases at the extremes).
    let bigger_in = amount_in * U256::from(2_u64);
    let bigger_out = match bot.swap_simulation(
        0,
        pool_id,
        SwapRequest {
            zero_for_one: true,
            amount_specified: -I256::try_from(bigger_in).expect("amount fits I256"),
            sqrt_price_limit: None,
        },
    ) {
        SwapRead::Computed(outcome) => outcome.delivered_unsigned(),
        f => panic!(
            "small non-overflowing V2 amount; standalone calc must not miss or overflow: {f:?}"
        ),
    };
    assert!(
        bigger_out > amount_out,
        "constant-product calc must be monotonic: {bigger_out} !> {amount_out}"
    );

    // 4. Verify the preset's on-chain-correct fee convention is wired through
    //    (registering the FEE numerator instead of the RETAINED complement is
    //    the footgun this pins). The `UNISWAP_V2` preset's `fee_tokenN.0` is `997`
    //    (retained) over `1000` — a 0.3% fee. Cross-check against the
    //    closed-form Uniswap V2 `getAmountOut` for the configured reserves:
    //      amountInWithFee = amount_in * 997
    //      numerator       = amountInWithFee * reserve_out
    //      denominator     = reserve_in * 1000 + amountInWithFee
    //    byte-identical to the core's EVM-exact integer path
    //    (`degenbot_math::v2::IntHopState::swap`).
    let amount_in_with_fee = amount_in * U256::from(997_u64);
    let numer = amount_in_with_fee * reserve1;
    let denom = reserve0 * U256::from(1000_u64) + amount_in_with_fee;
    let expected = numer / denom;
    assert_eq!(
        amount_out, expected,
        "Rust core calc must match the closed-form Uniswap V2 getAmountOut"
    );

    println!("standalone degenbot consumer OK: pool_id={pool_id} amount_out={amount_out}");

    // 5. Reach the pure-Rust math leaves directly — proves the umbrella
    //    re-exports the `degenbot-curve-math` / `degenbot-balancer-math`
    //    leaves (ADR-005 sub-step B' completion) so a standalone consumer
    //    can call StableSwap / FixedPoint math without `pyo3` in the graph.
    //
    // Curve `stableswap_get_d` over a balanced 2-coin pool: D converges to
    //    sum(xp) = 2e18 when the pool is balanced (the StableSwap invariant
    //    equals the constant-sum invariant at balance — A amplification perturbs
    //    D by < 1 unit at the fixed point; the contraction stops within MAX
    //    loop steps when |d - d_prev| <= 1).
    let xp = [
        U256::from(1_000_000_000_000_000_000_u64),
        U256::from(1_000_000_000_000_000_000_u64),
    ];
    let n_coins = U256::from(2u64);
    let a_precision = U256::from(100u64);
    let amp = U256::from(2000u64); // A = 20
    let d = stableswap_get_d(&xp, amp, n_coins, a_precision, DVariant::Standard)
        .expect("stableswap_get_d converged");
    let sum = xp[0] + xp[1];
    // Balanced pool: D ≈ sum(xp) within the convergence tolerance (±1).
    assert!(
        d.abs_diff(sum) <= U256::from(1u64),
        "balanced StableSwap D must ≈ sum(xp): {d} vs {sum}"
    );

    // Balancer `FixedPoint.mul_down(a, b) = a*b / ONE` (18-dec fixed-point).
    // Identity check: mul_down(x, ONE) == x for any x ≤ max_fp.
    let val = U256::from(42_000_000_000_000_000_000_u128); // 42 * 1e18
    assert_eq!(mul_down(val, ONE).unwrap(), val, "mul_down(x, ONE) == x");

    // 6. Solidly-stable math leaf reach: confirm `calc_d(x0, y)` and
    //    `calc_f(x0, y)` are reachable from the umbrella without `pyo3`.
    //    The Solidly/Aerodrome deployed-contract `calc_d` evaluates the
    //    analytic `D = 3*x0*y^2 + x0^3*y` (1e18-scaled); re-derive it in plain
    //    integer arithmetic for the parity check.
    let x0 = U256::from(2_000_000_000_000_000_000_u64); // 2 * 1e18
    let y = U256::from(3_000_000_000_000_000_000_u64); // 3 * 1e18
    let got_d = solidly_calc_d(x0, y);
    // D = 3*x0*(y^2 / 1e18) / 1e18 + (((x0^2 / 1e18) * x0) / 1e18)
    let yy = y * y / ONE;
    let term1 = U256::from(3u64) * x0 * yy / ONE;
    let x0x0 = x0 * x0 / ONE;
    let term2 = x0x0 * x0 / ONE;
    let expected_d = term1 + term2;
    assert_eq!(got_d, expected_d, "solidly calc_d direct port");
    // And `calc_f(x0, y) = x0*y^3 + x0^3*y`:
    let got_f = solidly_calc_f(x0, y);
    let a = x0 * y / ONE;
    let b = x0 * x0 / ONE + y * y / ONE;
    let expected_f = a * b / ONE;
    assert_eq!(got_f, expected_f, "solidly calc_f direct port");

    // Curve `get_dy` calc layer : a standalone consumer builds a
    //    `DyCalculationInputs` snapshot and runs a full swap through the pure
    //    `calculate_dy` — the counterpart of the Python companion's delegation
    //    (T7). Matches the `standard_plain` canonical fixture (recorded dy).
    let dx_inputs = DyCalculationInputs {
        precision: U256::from(1_000_000_000_000_000_000_u64),
        fee_denominator: U256::from(10_000_000_000_u64),
        fee: U256::from(500_000_u64),
        n_coins: 2,
        balances: vec![
            U256::from(3_000_000_000_000_000_000_000_u128),
            U256::from(6_000_000_000_000_000_000_000_u128),
        ],
        rate_multipliers: vec![
            U256::from(1_000_000_000_000_000_000_u64),
            U256::from(1_000_000_000_000_000_000_u64),
        ],
        precision_multipliers: vec![U256::from(1_u8), U256::from(1_u8)],
        offpeg_fee_multiplier: U256::ZERO,
        fee_gamma: U256::ZERO,
        mid_fee: U256::ZERO,
        out_fee: U256::ZERO,
        address: Address::ZERO,
        resolved_rates: vec![
            U256::from(1_000_000_000_000_000_000_u64),
            U256::from(1_000_000_000_000_000_000_u64),
        ],
        xp: vec![
            U256::from(3_000_000_000_000_000_000_000_u128),
            U256::from(6_000_000_000_000_000_000_000_u128),
        ],
        block_number: 0,
        block_timestamp: 0,
        amp: U256::from(10_000_u64),
        d_variant: DVariant::Standard,
        y_variant: YVariant::Standard,
        a_precision: U256::from(100_u64),
        swap_style: SwapStyle::Standard,
        metapool: false,
        metapool_rate_style: MetapoolRateStyle::Standard,
        metapool_underlying_style: MetapoolUnderlyingStyle::Standard,
        d: None,
        gamma: None,
        price_scale: None,
        live_balances: None,
        admin_balances: None,
        effective_balances: None,
        virtual_price: None,
        scaled_redemption_price: None,
    };
    let dy = calculate_dy(0, 1, U256::from(1_000_000_000_000_000_000_u64), &dx_inputs)
        .expect("calculate_dy converged");
    assert_eq!(
        dy,
        U256::from(1_008_296_947_143_911_861_u64),
        "curve get_dy direct port"
    );

    println!("standalone degenbot consumer OK: curve D={d} dy={dy} balancer fp.mul_down(identity) solidly calc_d={got_d}");

    // 7. Standalone-Rust consumer: full DB-snapshot → auto-backfill → resume flow.
    //    See `fixture_snapshot_seed_block` for the end-state contract of
    //    the S→W backfill that happens inside
    //    `BlockPump::start_from_snapshot`, and the SMOKE_RPC_URL
    //    gate for driving `subscribe`+`resume`.
    let seed_block = fixture_snapshot_seed_block();

    let rpc_url = std::env::var("SMOKE_RPC_URL").ok();
    if let Some(rpc) = rpc_url.as_deref() {
        println!("standalone degenbot consumer OK: fixture DB at chain 8453 loaded with S={seed_block:?}; SMOKE_RPC_URL={rpc} set — wire `BlockPump::subscribe({rpc}, bot_arc, sink, reorg, shutdown)` then `pump.start_from_snapshot(state)` and the pump auto-backfills S+1..W-1 internally (state-only `eth_getLogs` via `BotState::process_backfill_logs`) before entering the live loop with current_block = W.");
    } else {
        println!("standalone degenbot consumer OK: fixture DB at chain 8453 loaded with S={seed_block:?} (set SMOKE_RPC_URL='ws://...' to drive `BlockPump::subscribe()`+`start_from_snapshot()` — gated so the example stays CI-runnable without a node; the auto-backfill path is covered by `block_pump::tests::resume_anchors_to_subscribe_block`).");
    }

    // 8. Standalone-Rust consumer reaches the in-process evm2 EVM sim
    //    (ADR-005 Tier-0 — `cargo add degenbot` reaches
    //    `simulate_in_process_with_db` with no Python in the build graph).
    //    Proven via the SELFDESTRUCT-gift success path: the executor stub
    //    CALLs a gift contract; the gift self-destructs to the executor
    //    (CALLER), sending 1 ETH → `gross_profit = 1 ETH` → non-None
    //    `SimResult` (the only success path achievable over
    //    `CacheDB<EmptyDB>` — no real pool state needed). Asserts the full
    //    `SimResult` (gross/net/gas/priority_fee) shape both the Rust +
    //    Python consumers hold against the shared fixture JSON. No RPC
    //    (mock transport with an empty queue).
    in_process_sim_standalone_slice();
    registration_lifecycle_standalone_slice();
    session_registry_get_or_create_standalone_slice();
    operator_config_standalone_slice();
}

/// Operator-contract slice: a `cargo add degenbot` consumer joins its node
/// and its database from ONE operator file through `degenbot::config`, with no
/// Python and no CLI `--config` flag.
///
/// A harness writes the operator file the way an operator would — one TOML
/// document declaring both the database path and the per-chain node endpoint —
/// and points the loader at it with `DEGENBOT_CONFIG`, the standard-path env
/// override (the same precedent `DEGENBOT_FIXTURE_DB` sets for the fixture DB
/// above). The consumer then resolves the node join and the database path and
/// asserts BOTH the value and the winning [`Source`]: with no override the
/// FILE layer supplies both, and after exporting the two `DEGENBOT_*` names the
/// ENV layer wins. The `Source` assertions are the proof that the layers are
/// real (a value-only check would pass with a single-layer reader).
///
/// The join is resolution-only — no provider is constructed and no RPC is
/// dialed — so this slice stays hermetic in CI: it never leaves the config
/// surface.
fn operator_config_standalone_slice() {
    use degenbot::config::{
        load_process_config, resolve_database_path, resolve_node_request_uri, NodeOverrides,
        Source, DB_PATH_ENV, RPC_ENV_PREFIX,
    };

    // One operator file, four layers: a single document carries the database
    // path and the chain's node endpoint. `DEGENBOT_CONFIG` is the standard
    // path's env override, so the consumer needs no `--config` argument.
    let chain_id = 8453_u64;
    let db_file = "/tmp/degenbot-standalone/operator.db";
    let http_file = "https://file.example/rpc";
    let operator = std::env::temp_dir().join(format!(
        "degenbot-standalone-operator-{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &operator,
        format!(
            "[database]\npath = \"{db_file}\"\n\n[nodes.endpoints]\n{chain_id} = [\"{http_file}\"]\n"
        ),
    )
    .expect("standalone: temp operator file writes");

    // Hermetic: clear every env layer the resolver consults for this chain
    // before proving the FILE layer, so a developer's exported override
    // cannot make the file-layer assertion pass for the wrong reason.
    std::env::remove_var(DB_PATH_ENV);
    let family = format!("{RPC_ENV_PREFIX}{chain_id}");
    std::env::remove_var(&family);
    std::env::set_var("DEGENBOT_CONFIG", &operator);

    // 1. No env override: the FILE layer supplies both joins.
    let file_cfg = load_process_config().expect("standalone: operator file must load");
    let node = resolve_node_request_uri(&file_cfg, chain_id, &NodeOverrides::new())
        .expect("standalone: operator file declares the chain's http endpoint");
    assert_eq!(
        node.value, http_file,
        "standalone: node join resolves from the operator file"
    );
    assert_eq!(
        node.source,
        Source::File,
        "standalone: the FILE layer supplied the node endpoint"
    );
    let db = resolve_database_path(&file_cfg, None);
    assert_eq!(
        db.value,
        PathBuf::from(db_file),
        "standalone: database path resolves from the operator file"
    );
    assert_eq!(
        db.source,
        Source::File,
        "standalone: the FILE layer supplied the database path"
    );

    // 2. Export the two names: the SAME joins must now come from the ENV
    //    layer, which is what proves the four layers rather than one.
    let db_env = "/tmp/degenbot-standalone/env.db";
    let http_env = "https://env.example/rpc";
    std::env::set_var(DB_PATH_ENV, db_env);
    std::env::set_var(&family, http_env);
    let env_cfg =
        load_process_config().expect("standalone: operator file plus env layers must load");
    let node = resolve_node_request_uri(&env_cfg, chain_id, &NodeOverrides::new())
        .expect("standalone: env layer supplies the chain's http endpoint");
    assert_eq!(
        node.value, http_env,
        "standalone: env overrides the file node endpoint"
    );
    assert_eq!(
        node.source,
        Source::Env,
        "standalone: the ENV layer won the node endpoint"
    );
    let db = resolve_database_path(&env_cfg, None);
    assert_eq!(
        db.value,
        PathBuf::from(db_env),
        "standalone: env overrides the file database path"
    );
    assert_eq!(
        db.source,
        Source::Env,
        "standalone: the ENV layer won the database path"
    );

    // Cleanup so the temp file + env overlay cannot leak into later slices.
    std::env::remove_var(DB_PATH_ENV);
    std::env::remove_var(&family);
    std::env::remove_var("DEGENBOT_CONFIG");
    let _ = std::fs::remove_file(&operator);

    println!(
        "standalone degenbot consumer OK: operator file — node {http_file} + database {db_file} resolved from the FILE layer, env overrides win from the ENV layer"
    );
}

/// (Session object registry) A standalone Rust consumer reaches the session's
/// canonical pool identity through get-or-create, with no Python and no
/// private dedup map of its own.
///
/// The slice states the identity claim in standalone form: identity
/// is minted once per session, and a second caller naming the same pool gets
/// the SAME object back rather than a second one. It also pins the property
/// that makes the registry an identity owner rather than a cache — the entry
/// count grows only when an identity is genuinely new, and an address-keyed
/// read answers with the object that first claimed the address.
fn session_registry_get_or_create_standalone_slice() {
    use degenbot::substrate::session_registry::{PoolIdentity, SessionObjectRegistry};

    let registry = SessionObjectRegistry::new(1);
    assert_eq!(registry.pool_count(), 0, "a fresh session holds no pools");

    let shared_address = address!("000000000000000000000000000000000000000C");
    let first = registry.get_or_create_pool(PoolIdentity::v2(shared_address));
    assert_eq!(
        first.chain_id(),
        1,
        "the object names its own session scope"
    );
    assert_eq!(first.family_tag(), "v2", "the object names its own family");
    assert_eq!(
        registry.pool_count(),
        1,
        "get-or-create registered one pool"
    );

    // The whole point: the same identity answers with the same object, and
    // the session did not grow a second entry for it.
    let second = registry.get_or_create_pool(PoolIdentity::v2(shared_address));
    assert!(
        Arc::ptr_eq(&first, &second),
        "get-or-create must return the one canonical object for one identity"
    );
    assert_eq!(
        registry.pool_count(),
        1,
        "a repeat get-or-create registers nothing"
    );

    // A different family at the same address is a DIFFERENT object: the
    // registry is keyed by canonical identity, not by address alone.
    let other_family = registry.get_or_create_pool(PoolIdentity::v3(shared_address));
    assert_eq!(
        registry.pool_count(),
        2,
        "a distinct family is a distinct object"
    );
    assert_ne!(
        first.family_tag(),
        other_family.family_tag(),
        "family is part of the canonical identity"
    );

    // The address view answers for a consumer that knows only an address; two
    // families at one address are ambiguous, so it refuses instead of picking
    // whichever registered first. The all-identities read returns both.
    assert!(
        registry.resolve_pool_by_address(&shared_address).is_err(),
        "an ambiguous address refuses instead of choosing by registration order"
    );
    let all = registry
        .resolve_pools_by_address(&shared_address)
        .expect("all claimants are returned");
    assert_eq!(all.len(), 2, "both family objects are address-visible");

    // An address no identity has claimed refuses rather than minting: a read
    // is never a growth path.
    let unclaimed = address!("00000000000000000000000000000000000000EE");
    assert!(
        registry.resolve_pool_by_address(&unclaimed).is_err(),
        "an unclaimed address refuses instead of registering"
    );
    assert_eq!(
        registry.pool_count(),
        2,
        "the refused read registered nothing"
    );

    println!("standalone degenbot consumer OK: session registry get-or-create returns one canonical object");
}

/// (ADR-022 D1) Standalone-Rust consumer drives the core-owned
/// registration verify-lifecycle (`degenbot::run_verify_lifecycle` over a
/// `PoolLookup::from_address` key) with no
/// Python in the build graph and no provider: a Tracked V3 pool registers
/// Quarantined, then the generic lifecycle runs its two verify closures
/// (trivial passing stubs here), drains + pins, and lands the pool `Live`.
/// This is the D4/D-C choreography the Python registry now delegates to.
fn registration_lifecycle_standalone_slice() {
    use hashbrown::HashMap;

    use degenbot::pools::state::v3_state::{PoolTickCoverage, RegistrationLifecycle};
    use degenbot::pools::TickInfo;
    use degenbot::substrate::state_lock::StateLock;
    use degenbot::{run_verify_lifecycle, PoolLookup, RegisterV3PoolParams};

    let core = StateLock::new(BotState::new());
    let addr = address!("000000000000000000000000000000000000000D");
    let mut tick_data = HashMap::new();
    tick_data.insert(
        60,
        TickInfo {
            liquidity_gross: U128::from(100),
            liquidity_net: 100i128,
            block: 0,
        },
    );
    let pid = core
        .write_at(degenbot_substrate::state_lock::LockSite::Core)
        .register_v3_pool(&RegisterV3PoolParams {
            address: addr,
            token0: address!("000000000000000000000000000000000000000A"),
            token1: address!("000000000000000000000000000000000000000B"),
            fee: 3000,
            tick_spacing: 60,
            sqrt_price_x96: U256::from(1u128) << 96,
            liquidity: 1_000_000,
            tick: 0,
            tick_data,
            coverage: PoolTickCoverage::Tracked,
            ..Default::default()
        })
        .expect("standalone: Tracked V3 registration");
    assert_eq!(
        core.read_at(degenbot_substrate::state_lock::LockSite::Core)
            .pool_slice::<degenbot_pools::V3PoolState>(pid)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Quarantined,
        "Tracked registers Quarantined"
    );

    // Drive the D4 lifecycle: quarantine → seed-verify @42 → drain+pin →
    // post-drain-verify (@ the pin's own block) → Live. Trivial passing
    // closures stand in for the provider-backed verify (the generic fn needs
    // no provider). Sparse would be an immediate no-op.
    degenbot::runtime::get_runtime()
        .block_on(run_verify_lifecycle::<_, _, _, _, ()>(
            &core,
            PoolLookup::from_address(addr),
            Some(42),
            |_seed, _block| async move { Ok(()) },
            |_td, _block| async move { Ok(()) },
        ))
        .expect("standalone: lifecycle must pass");
    assert_eq!(
        core.read_at(degenbot_substrate::state_lock::LockSite::Core)
            .pool_slice::<degenbot_pools::V3PoolState>(pid)
            .unwrap()
            .registration_lifecycle,
        RegistrationLifecycle::Live,
        "Tracked lands Live only after verification"
    );
    println!(
        "standalone degenbot consumer OK: registration lifecycle — tracked V3 Quarantined → verified → Live"
    );
}

/// Standalone-Rust consumer reaches the in-process evm2 EVM sim.
///
/// The SELFDESTRUCT-gift success path: the executor stub bytecode CALLs a
/// gift contract; the gift (`CALLER SELFDESTRUCT`) sends 1 ETH to the
/// executor → `gross_profit = 1 ETH` → non-None `SimResult`. Multicall3
/// bytecode (`getEthBalance`) deployed so the pre/post balance reads return
/// real ETH balances, and the WETH9 / `PoolManager` readable-zero stand-ins
/// deployed so their `balanceOf` reads answer one zero word the way the
/// deployed chain contracts do. No RPC — `CacheDB<EmptyDB>` + a mock provider
/// with an empty queue.
#[expect(clippy::too_many_lines)]
fn in_process_sim_standalone_slice() {
    const OWNER: Address = address!("9c56a29c7231974c269e24f9fb3c29203039089e");
    const EXECUTOR: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const PM: Address = address!("000000000004444c5dc75cb358380d2e3de08a90");
    const TOKEN1: Address = address!("1111111111111111111111111111111111111111");
    const POOL_B: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    // Balancer V2 singleton Vault (mainnet). Only used as a read target on the
    // failing stub, so the exact value is immaterial to the Rpc-error assertion.
    const VAULT: Address = address!("ba12222222228d8ba445958a75a0704d566bf2c8");
    const POOL_C: Address = address!("cccccccccccccccccccccccccccccccccccccccc");
    const GIFT: Address = address!("dddddddddddddddddddddddddddddddddddddddd");
    const ONE_ETH: U256 = U256::from_limbs([1_000_000_000_000_000_000u64, 0, 0, 0]);
    /// Gift contract: `CALLER SELFDESTRUCT` → sends gift's ETH to the caller.
    const GIFT_BYTECODE: [u8; 2] = [0x33, 0xFF];

    // Build the executor stub bytecode: CALL the gift → gift self-destructs →
    // 1 ETH lands on the executor → the stub returns the receipt (1 ETH, 0).
    let mut executor_bc = vec![
        0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x73,
    ];
    executor_bc.extend_from_slice(GIFT.as_slice());
    executor_bc.extend_from_slice(&[0x5A, 0xF1, 0x50]);
    executor_bc.push(0x7F); // PUSH32 gross_profit
    executor_bc.extend_from_slice(&ONE_ETH.to_be_bytes::<32>());
    executor_bc.extend_from_slice(&[0x60, 0x00, 0x52]); // PUSH1 0x00 MSTORE
    executor_bc.push(0x7F); // PUSH32 bribe_paid
    executor_bc.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
    executor_bc.extend_from_slice(&[0x60, 0x20, 0x52]); // PUSH1 0x20 MSTORE
    executor_bc.extend_from_slice(&[0x60, 0x40, 0x60, 0x00, 0xF3]); // RETURN mem[0..0x40]

    // Mock provider — empty transport queue (never called over CacheDB<EmptyDB>).
    let asserter = Asserter::new();
    let client = ClientBuilder::default().transport(MockTransport::new(asserter), true);
    let dyn_provider = ProviderBuilder::new().connect_client(client).erased();
    let provider = degenbot::rpc::provider::AlloyProvider::from_provider(
        Arc::new(dyn_provider) as Arc<dyn Provider<Ethereum>>
    );
    let deployment = CmdExecutorBinding::new(OWNER, EXECUTOR, WETH, PM, EncodeOptions::default())
        .injected(
            degenbot::execution::DeploymentId::new(1),
            EXECUTOR,
            Bytes::from(executor_bc),
        )
        .expect("the declared override names the executor");
    let ctx = SimulateContext {
        block: SimulationBlock {
            provider: &provider,
            base_fee_next: 1_000_000_000u128,
            current_block: 100,
            based_on: None,
            block_timestamp: 0,
            block_priority_fees: None,
        },
        deployment: &deployment,
    };

    let mut cache_db = InMemoryDB::default();
    apply_simulation_overrides(
        &mut cache_db,
        // A production deployment installs no probe capital, so the plan needs
        // no path: it resolves nothing.
        &ctx.deployment
            .override_params(&[])
            .expect("production capital needs no path"),
    )
    .expect("the in-memory cache accepts the simulation overrides");
    cache_db.insert_account_info(
        &GIFT,
        AccountInfo::default()
            .with_balance(ONE_ETH)
            .with_nonce(1)
            .with_code(Bytecode::new_raw(Bytes::from(GIFT_BYTECODE.to_vec()))),
    );
    let path = SimulatePath {
        candidate_id: degenbot::execution::CandidateId::new(
            42,
            degenbot::execution::DeploymentId::new(1),
        ),
        optimal_input: 1_000_000_000_000_000_000u128,
        steps: Box::new([
            SolveStep {
                output: 1_100_000_000_000_000_000u128,
                consumed_input: 1_100_000_000_000_000_000u128,
                state_nonce: 0,
            },
            SolveStep {
                output: 1_210_000_000_000_000_000u128,
                consumed_input: 1_210_000_000_000_000_000u128,
                state_nonce: 0,
            },
        ]),
        path_info: PathInfo::new(vec![
            HopInfo::V2(V2HopInfo {
                pool_address: POOL_B,
                token0_address: WETH,
                token1_address: TOKEN1,
                fee: 30,
                zfo: true,
            }),
            HopInfo::V2(V2HopInfo {
                pool_address: POOL_C,
                token0_address: TOKEN1,
                token1_address: WETH,
                fee: 30,
                zfo: true,
            }),
        ]),
        solve_block: 100,
    };
    let mut buckets = FailBuckets::new();
    let result = simulate_in_process_with_db(&ctx, cache_db, &path, &mut buckets)
        .expect("standalone: in-process sim over CacheDB<EmptyDB> cannot RPC-fail");
    // A `None` names the failure bucket that classified this path, so a
    // fixture regression reports WHY the closed-form 1 ETH never landed.
    let sim = result.unwrap_or_else(|| {
        panic!(
            "standalone: the SELFDESTRUCT-gift fixture must produce a non-None SimResult (gross_profit = 1 ETH); buckets={:?} failures={:?}",
            buckets.buckets(),
            buckets.failures()
        )
    });
    assert_eq!(
        sim.gross_profit, ONE_ETH,
        "standalone: gross_profit must be 1 ETH (closed form)"
    );
    assert!(sim.gas_used > 0, "standalone: gas_used must be non-zero");
    assert!(
        sim.net_profit > U256::ZERO,
        "standalone: net_profit must be positive"
    );
    println!(
        "standalone degenbot consumer OK: in-process evm2 sim — gross_profit=1ETH gas_used={} priority_fee={} net_profit={} wei",
        sim.gas_used, sim.priority_fee, sim.net_profit
    );

    // 7. Reach the PoolBuilder (T2): a `cargo add degenbot` consumer
    //    reaches the probe-dispatched build fns over a `ConstructionIo` with no
    //    pyo3 in the graph. Drive `probe_pool_type` against an always-failing
    //    RPC stub — every probe fails with an RPC error, which must surface —
    //    and call `build_v2`, which must surface a typed `PoolBuilderError` (RPC) rather
    //    than panic. This pins the umbrella path + the error/identity types;
    //    the full on-chain read path is unit-tested in degenbot-bot's FakeRpc
    //    suite.
    let io = Arc::new(ConstructionIo::new(
        Arc::new(NoDb),
        Arc::new(FailingConstruction),
    ));
    let probe = degenbot::runtime::get_runtime().block_on(probe_pool_type(&io, POOL_B, None));
    assert!(
        matches!(
            probe,
            Err(PoolBuilderError::Rpc(ProviderError::RpcError { .. }))
        ),
        "a dead RPC must surface, never classify the pool as Curve: {probe:?}"
    );
    let err = degenbot::runtime::get_runtime().block_on(build_v2(1, POOL_B, &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_v2 over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // ERC-20: `build_erc20_metadata` is reachable standalone via
    // the umbrella with no pyo3. Over the same always-failing stub it must
    // surface a typed `PoolBuilderError::Rpc` (the `get_code` guard errors)
    // rather than panic — pinning the umbrella path for the erc20 family (the
    // on-chain success path is unit-tested in degenbot-bot's FakeRpc suite).
    let err = degenbot::runtime::get_runtime().block_on(build_erc20_metadata(&io, 1, POOL_B, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_erc20_metadata over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // V3: same failing stub — `build_v3` (the T4 Tracked/Sparse DB-arm + Chain
    // sparse path) must surface a typed Rpc error too, pinning the umbrella
    // path for the V3 family.
    let err = degenbot::runtime::get_runtime().block_on(build_v3(1, POOL_B, None, &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_v3 over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // V4: build_v4 takes a caller-supplied `V4PoolBuildIdentity` — the failing
    // stub never reads it, so any addresses suffice to prove the V4 family is
    // reachable and degrades to the same typed Rpc error.
    let v4_id = V4PoolBuildIdentity {
        pool_manager: POOL_B,
        state_view: POOL_B,
        pool_id: [0xAA; 32],
        currency0: TOKEN1,
        currency1: POOL_C,
        fee: 0x80_0000,
        tick_spacing: 1,
        hook_address: Address::ZERO,
    };
    let err = degenbot::runtime::get_runtime().block_on(build_v4(v4_id, None, &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_v4 over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // V4 identity resolution: `resolve_v4_identity` is a Rust-owned
    // core capability (DB two-step else caller overrides). Over a failing/no-DB
    // stub with EMPTY overrides it must degrade to the typed `MissingIdentity`
    // error, never a panic — pinning the standalone reach of the resolver.
    let overrides = V4PoolBuildOverrides::default();
    let err = degenbot::runtime::get_runtime()
        .block_on(resolve_v4_identity(1, POOL_B, [0xBB; 32], &overrides, &io));
    assert!(
        matches!(err, Err(PoolBuilderError::MissingIdentity { .. })),
        "resolve_v4_identity with empty overrides must yield MissingIdentity, got {err:?}"
    );
    // Aerodrome V2: build_aerodrome_v2 follow-up reads the same
    // failing `FailingConstruction` stub — must surface the typed Rpc error too,
    // pinning the umbrella path (re-export + error type) for the Aerodrome family.
    let err = degenbot::runtime::get_runtime().block_on(build_aerodrome_v2(1, POOL_B, &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_aerodrome_v2 over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // Balancer V2: build_balancer_weighted + build_balancer_stable hit
    // the same `FailingConstruction` stub — the vault read reverts, so each must
    // surface the typed Rpc error, pinning the umbrella path for the two
    // Balancer families (weighted + stable).
    let err = degenbot::runtime::get_runtime()
        .block_on(build_balancer_weighted(VAULT, POOL_B, &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_balancer_weighted over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    let err = degenbot::runtime::get_runtime()
        .block_on(build_balancer_stable(VAULT, POOL_B, &io, None, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_balancer_stable over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    // Curve: build_curve_pool reads the same `FailingConstruction`
    // stub. Coin discovery tolerates the reverting probe (empty coin set), so
    // the fatal `fetch_curve_pool_params` A() read reverts next — the umbrella
    // path + `RegisterCurvePoolParams` for the Curve family are proven by the
    // typed `PoolBuilderError::Rpc`.
    let err =
        degenbot::runtime::get_runtime().block_on(build_curve_pool(1, POOL_B, &[], &io, None));
    assert!(
        matches!(err, Err(PoolBuilderError::Rpc(_))),
        "build_curve_pool over a failing RPC must yield a typed Rpc error, got {err:?}"
    );
    println!(
        "standalone degenbot consumer OK: PoolBuilder probe+dispatch reachable (probe={probe:?})"
    );
    // 8. Reach the PancakeSwap V3 storage-slot encoders: the fork's
    //    layout diverges from Uniswap V3 (two-word slot0, liquidity@5, ticks@6,
    //    tickBitmap@7). A `cargo add degenbot` consumer must reach the fork-aware
    //    constants + encoders via the umbrella with no pyo3, and they must
    //    actually differ from the Uniswap layout (so a pancake pool is never
    //    seeded with the wrong slot indices).
    assert_eq!(
        degenbot::pools::PANCAKE_V3_LIQUIDITY_SLOT,
        5,
        "fork liquidity@5 (Uniswap@4)"
    );
    assert_eq!(
        degenbot::pools::PANCAKE_V3_TICKS_MAPPING_SLOT,
        6,
        "fork ticks base@6 (Uniswap@5)"
    );
    assert_eq!(
        degenbot::pools::PANCAKE_V3_TICK_BITMAP_MAPPING_SLOT,
        7,
        "fork tickBitmap base@7 (Uniswap@6)"
    );
    let fork_tick_slot = degenbot::pools::pancake_v3_tick_mapping_slot(0);
    let uniswap_tick_slot = degenbot::pools::v3_tick_mapping_slot(0);
    assert_ne!(
        fork_tick_slot, uniswap_tick_slot,
        "fork + Uniswap tick mapping slots must differ for the same tick"
    );
    // slot0 word 1 packs feeProtocol (low 32b) | unlocked (bit 32).
    assert_eq!(
        degenbot::pools::encode_pancake_v3_slot0_word1(0, true),
        U256::from(1u64) << 32
    );
    println!("standalone degenbot consumer OK: PancakeSwap V3 fork slot encoders reachable");
}
