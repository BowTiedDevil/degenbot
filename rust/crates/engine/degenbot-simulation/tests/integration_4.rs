//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "evm2_v4_hook_finalist_requote.rs"]
pub mod evm2_v4_hook_finalist_requote;

#[path = "evm2_v4_hook_requote_bench.rs"]
pub mod evm2_v4_hook_requote_bench;

#[path = "evm2_v4_hook_slots.rs"]
pub mod evm2_v4_hook_slots;

#[path = "frame_oracle.rs"]
pub mod frame_oracle;

#[path = "frame_replay.rs"]
pub mod frame_replay;

#[cfg(feature = "evm2-jit")]
#[path = "frame_replay_jit.rs"]
pub mod frame_replay_jit;

#[cfg(feature = "test-harness")]
#[path = "harness_artifact_probes.rs"]
pub mod harness_artifact_probes;

#[cfg(feature = "test-harness")]
#[path = "harness_declarative.rs"]
pub mod harness_declarative;
