//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "pool_handle_balance_vector.rs"]
pub mod pool_handle_balance_vector;

#[path = "pool_handle_v2.rs"]
pub mod pool_handle_v2;

#[path = "pool_handle_v3.rs"]
pub mod pool_handle_v3;

#[path = "pool_handle_v4.rs"]
pub mod pool_handle_v4;

#[path = "reorg_pool_state_trait.rs"]
pub mod reorg_pool_state_trait;

#[path = "size_fidelity.rs"]
pub mod size_fidelity;

#[path = "slot_layout.rs"]
pub mod slot_layout;
