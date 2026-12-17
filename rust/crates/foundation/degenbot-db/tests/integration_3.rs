//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "legacy_adoption_v25.rs"]
pub mod legacy_adoption_v25;

#[path = "liquidity_update_block.rs"]
pub mod liquidity_update_block;

#[path = "liquidity_updater_parity.rs"]
pub mod liquidity_updater_parity;

#[path = "open_bootstraps_database.rs"]
pub mod open_bootstraps_database;

#[path = "parity.rs"]
pub mod parity;

#[path = "pathfinding_parity.rs"]
pub mod pathfinding_parity;

#[path = "pool_kind_round_trip.rs"]
pub mod pool_kind_round_trip;
