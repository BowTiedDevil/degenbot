//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "strategy_plane.rs"]
pub mod strategy_plane;

#[path = "trace_default.rs"]
pub mod trace_default;

#[path = "trace_explicit.rs"]
pub mod trace_explicit;

#[path = "v2_discovered_fee.rs"]
pub mod v2_discovered_fee;

#[path = "v2_reserves_absent.rs"]
pub mod v2_reserves_absent;

#[path = "v3_anchor_tick_window.rs"]
pub mod v3_anchor_tick_window;

#[path = "v4_half_unobserved.rs"]
pub mod v4_half_unobserved;

#[path = "v4_lane_admission.rs"]
pub mod v4_lane_admission;
