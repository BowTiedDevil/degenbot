//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "discovery_parity.rs"]
pub mod discovery_parity;

#[path = "discovery_read_parity.rs"]
pub mod discovery_read_parity;

#[path = "exchange_configuration_v24.rs"]
pub mod exchange_configuration_v24;

#[path = "exchange_status.rs"]
pub mod exchange_status;

#[path = "family_detail_exists.rs"]
pub mod family_detail_exists;

#[path = "fresh_open_race.rs"]
pub mod fresh_open_race;

#[path = "identity_evidence_v13.rs"]
pub mod identity_evidence_v13;
