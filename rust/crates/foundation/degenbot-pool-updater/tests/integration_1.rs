//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "coordinator_family_contract.rs"]
pub mod coordinator_family_contract;

#[path = "coordinator_family_parity.rs"]
pub mod coordinator_family_parity;

#[path = "coordinator_run_contract.rs"]
pub mod coordinator_run_contract;

#[path = "coordinator_run_property_matrix.rs"]
pub mod coordinator_run_property_matrix;

#[path = "coordinator_streaming_spool.rs"]
pub mod coordinator_streaming_spool;

#[path = "coordinator_sync.rs"]
pub mod coordinator_sync;

#[path = "coordinator_v4_atomic.rs"]
pub mod coordinator_v4_atomic;

#[path = "discovery_state_persistence.rs"]
pub mod discovery_state_persistence;
