//! An absent or zero execute() gas override never becomes the gas limit.
//!
//! The schema promises that a zero override falls back at the site
//! (simulation.sim_execute_gas). A zero gas limit OOGs every simulated call, so
//! the whole candidate lane would read as "nothing profitable" — a money-facing
//! silence produced by a configuration sentinel. This pins the fallback
//! end-to-end: the config boundary, the simulator site, and the deployment the
//! built-in executor actually hands to the sim.
//!
//! Its own test binary because it governs the process-global config snapshot.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use alloy::primitives::address;

use degenbot_arbitrage::cmd_executor::CmdExecutorBinding;
use degenbot_arbitrage::simulator::{
    execute_gas_limit, execute_gas_limit_from, INITIAL_EXECUTE_GAS,
};
use degenbot_execution::DeploymentId;
use degenbot_executor::composers::EncodeOptions;

const OWNER: alloy::primitives::Address = address!("00000000000000000000000000000000000000a1");
const EXECUTOR: alloy::primitives::Address = address!("00000000000000000000000000000000000000b1");
const WETH: alloy::primitives::Address = address!("00000000000000000000000000000000000000c1");
const POOL_MANAGER: alloy::primitives::Address =
    address!("00000000000000000000000000000000000000d1");

#[test]
fn a_zero_execute_gas_override_never_becomes_the_gas_limit() {
    let mut boot = degenbot_config::BotConfig::default();
    boot.simulation.sim_execute_gas = Some(0);
    let _ = degenbot_config::holder::install(Arc::new(boot));

    assert!(
        INITIAL_EXECUTE_GAS > 0,
        "the documented fallback is a real gas limit"
    );
    assert_eq!(
        execute_gas_limit(),
        INITIAL_EXECUTE_GAS,
        "a zero override falls back at the site instead of capping every sim at zero gas"
    );

    let binding = CmdExecutorBinding::new(
        OWNER,
        EXECUTOR,
        WETH,
        POOL_MANAGER,
        EncodeOptions::default(),
    );
    let deployment = binding.deployment(DeploymentId::new(1));
    assert_eq!(
        deployment.gas_limit(),
        INITIAL_EXECUTE_GAS,
        "the deployment the executor builds carries the fallback, not the sentinel"
    );
}

/// A declared non-zero override still wins: the fallback is for absence and for
/// the zero sentinel, never a blanket ignore of the operator's key.
#[test]
fn a_declared_execute_gas_override_still_wins() {
    let mut cfg = degenbot_config::BotConfig::default();
    assert_eq!(
        execute_gas_limit_from(&cfg),
        INITIAL_EXECUTE_GAS,
        "unset takes the documented default"
    );
    cfg.simulation.sim_execute_gas = Some(500_000);
    assert_eq!(
        execute_gas_limit_from(&cfg),
        500_000,
        "an operator's non-zero override prices the sim"
    );
}
