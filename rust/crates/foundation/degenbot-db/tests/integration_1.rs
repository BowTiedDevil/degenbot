//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "aave_parity.rs"]
pub mod aave_parity;

#[path = "acceptance_rehearsal.rs"]
pub mod acceptance_rehearsal;

#[path = "add_species_fixture.rs"]
pub mod add_species_fixture;

#[path = "auto_heal_matrix.rs"]
pub mod auto_heal_matrix;

#[path = "continuous_evidence_v12.rs"]
pub mod continuous_evidence_v12;

#[path = "digest_manifest_shape.rs"]
pub mod digest_manifest_shape;

#[path = "discovery_coverage.rs"]
pub mod discovery_coverage;
