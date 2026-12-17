//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "exit_dispositions.rs"]
pub mod exit_dispositions;

#[path = "migrate_pool_sync_arms.rs"]
pub mod migrate_pool_sync_arms;

#[path = "pool_arms.rs"]
pub mod pool_arms;

#[path = "pool_update_semantics.rs"]
pub mod pool_update_semantics;

#[path = "pool_verify_lifecycle.rs"]
pub mod pool_verify_lifecycle;

#[path = "registrations.rs"]
pub mod registrations;

#[path = "restore_drill.rs"]
pub mod restore_drill;

#[path = "rpc_frames.rs"]
pub mod rpc_frames;
