//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "aave_arms.rs"]
pub mod aave_arms;

#[path = "aave_sync_arms.rs"]
pub mod aave_sync_arms;

#[path = "adopt_legacy_arms.rs"]
pub mod adopt_legacy_arms;

#[path = "block_offset_resolution.rs"]
pub mod block_offset_resolution;

#[path = "block_offset_resolution_ws.rs"]
pub mod block_offset_resolution_ws;

#[path = "config_arms.rs"]
pub mod config_arms;

#[path = "database_arms.rs"]
pub mod database_arms;

#[path = "exchange_arms.rs"]
pub mod exchange_arms;
