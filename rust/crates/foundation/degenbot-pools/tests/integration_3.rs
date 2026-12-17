//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "solidly_golden_parity.rs"]
pub mod solidly_golden_parity;

#[path = "stable_golden_drift_net.rs"]
pub mod stable_golden_drift_net;

#[path = "tier3_balancer_swap_vs_reference_bytecode.rs"]
pub mod tier3_balancer_swap_vs_reference_bytecode;

#[path = "tier3_curve_swap_vs_reference_bytecode.rs"]
pub mod tier3_curve_swap_vs_reference_bytecode;

#[path = "tier3_pancake_v2_swap_vs_reference_bytecode.rs"]
pub mod tier3_pancake_v2_swap_vs_reference_bytecode;

#[path = "tier3_v2_pair_swap_vs_reference_bytecode.rs"]
pub mod tier3_v2_pair_swap_vs_reference_bytecode;

#[cfg(feature = "capture-fixtures")]
#[path = "v2_degenerate_cl_parity.rs"]
pub mod v2_degenerate_cl_parity;
