//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "docs_reference_contract.rs"]
pub mod docs_reference_contract;

#[path = "fault_campaign.rs"]
pub mod fault_campaign;

#[path = "live_pilot.rs"]
pub mod live_pilot;

#[path = "migration_contract.rs"]
pub mod migration_contract;

#[path = "migration_production.rs"]
pub mod migration_production;

#[path = "v3_coordinator_replay.rs"]
pub mod v3_coordinator_replay;

#[path = "v4_event_catch_up.rs"]
pub mod v4_event_catch_up;

#[path = "v4_pinned_read.rs"]
pub mod v4_pinned_read;
