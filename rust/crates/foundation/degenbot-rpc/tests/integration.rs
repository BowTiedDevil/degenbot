//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#![expect(clippy::duplicate_mod)]
#[path = "backrun_feed.rs"]
pub mod backrun_feed;

#[path = "chain_binding.rs"]
pub mod chain_binding;

#[path = "chain_evidence_live.rs"]
pub mod chain_evidence_live;

#[path = "endpoint_parity.rs"]
pub mod endpoint_parity;

#[path = "ipc_vocabulary_parity.rs"]
pub mod ipc_vocabulary_parity;

#[path = "tx_evidence_fixture.rs"]
pub mod tx_evidence_fixture;

#[path = "txpool_feed.rs"]
pub mod txpool_feed;

#[path = "v3_iia_fixture_reproduction.rs"]
pub mod v3_iia_fixture_reproduction;
