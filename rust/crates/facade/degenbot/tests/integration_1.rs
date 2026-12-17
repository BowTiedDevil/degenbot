//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "aave_strategy_admission.rs"]
pub mod aave_strategy_admission;

#[path = "chain_binding.rs"]
pub mod chain_binding;

#[path = "order_index_reachability.rs"]
pub mod order_index_reachability;

#[path = "parity_aerodrome_builder.rs"]
pub mod parity_aerodrome_builder;

#[path = "parity_balancer_stable_swap.rs"]
pub mod parity_balancer_stable_swap;

#[path = "parity_curve_swap.rs"]
pub mod parity_curve_swap;

#[path = "parity_erc20.rs"]
pub mod parity_erc20;

#[path = "parity_evm_sim.rs"]
pub mod parity_evm_sim;
