//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "heterogeneous_deployments.rs"]
pub mod heterogeneous_deployments;

#[path = "policy_public_paths.rs"]
pub mod policy_public_paths;

#[path = "production_adapter.rs"]
pub mod production_adapter;

#[path = "release_binding.rs"]
pub mod release_binding;

#[path = "sim_execute_gas_zero.rs"]
pub mod sim_execute_gas_zero;

#[path = "validation_classification.rs"]
pub mod validation_classification;
