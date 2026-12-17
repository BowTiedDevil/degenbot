//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "aave_projection_equivalence.rs"]
pub mod aave_projection_equivalence;

#[path = "aave_update_semantics.rs"]
pub mod aave_update_semantics;

#[path = "aave_updater_handle.rs"]
pub mod aave_updater_handle;

#[path = "aave_upgrade_span_replay.rs"]
pub mod aave_upgrade_span_replay;

#[path = "position_current.rs"]
pub mod position_current;

#[path = "position_price_source.rs"]
pub mod position_price_source;

#[path = "session_positions.rs"]
pub mod session_positions;
