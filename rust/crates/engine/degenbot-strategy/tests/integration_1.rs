//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "aave_admission.rs"]
pub mod aave_admission;

#[path = "admission_tick_word_pin.rs"]
pub mod admission_tick_word_pin;

#[path = "admit_probe.rs"]
pub mod admit_probe;

#[path = "anchored_dfs.rs"]
pub mod anchored_dfs;

#[path = "backrun_lane_e2e.rs"]
pub mod backrun_lane_e2e;

#[path = "candidate_projection.rs"]
pub mod candidate_projection;

#[path = "cmd_executor_adapter.rs"]
pub mod cmd_executor_adapter;

#[path = "cmd_executor_cutover.rs"]
pub mod cmd_executor_cutover;
