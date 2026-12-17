//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "v3_crossing_solver_vs_sim_parity.rs"]
pub mod v3_crossing_solver_vs_sim_parity;

#[path = "v4_crossing_solver_vs_sim_parity.rs"]
pub mod v4_crossing_solver_vs_sim_parity;

#[path = "v4_leading_current_tick_segment.rs"]
pub mod v4_leading_current_tick_segment;

#[path = "v4_stale_state_confirmation.rs"]
pub mod v4_stale_state_confirmation;

#[path = "v4_word_boundary_solver_divergence.rs"]
pub mod v4_word_boundary_solver_divergence;
