//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "decide_gate.rs"]
pub mod decide_gate;

#[path = "family_capabilities.rs"]
pub mod family_capabilities;

#[path = "frame_liveness.rs"]
pub mod frame_liveness;

#[path = "frame_pipeline.rs"]
pub mod frame_pipeline;

#[path = "quarantine_journal_roundtrip.rs"]
pub mod quarantine_journal_roundtrip;

#[path = "reexports.rs"]
pub mod reexports;

#[path = "sequence_deficit_probe.rs"]
pub mod sequence_deficit_probe;

#[path = "strategy_kit.rs"]
pub mod strategy_kit;
