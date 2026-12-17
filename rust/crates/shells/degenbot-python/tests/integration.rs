//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[cfg(feature = "auto-initialize")]
#[path = "concurrency_stress.rs"]
pub mod concurrency_stress;

#[path = "gil_release_block_on_contract.rs"]
pub mod gil_release_block_on_contract;

#[path = "gil_state_write_concurrency.rs"]
pub mod gil_state_write_concurrency;

#[path = "logging_parity.rs"]
pub mod logging_parity;

#[cfg(feature = "auto-initialize")]
#[path = "python_integration.rs"]
pub mod python_integration;
