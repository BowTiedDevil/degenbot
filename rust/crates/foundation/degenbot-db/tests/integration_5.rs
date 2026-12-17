//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "v24_status_shape_selection.rs"]
pub mod v24_status_shape_selection;

#[path = "v3_marker_contract.rs"]
pub mod v3_marker_contract;

#[path = "v4_pool_naming.rs"]
pub mod v4_pool_naming;

#[path = "verification_passes_v15.rs"]
pub mod verification_passes_v15;

#[path = "wal_snapshot_isolation.rs"]
pub mod wal_snapshot_isolation;

#[path = "word_bitmap_retirement.rs"]
pub mod word_bitmap_retirement;

#[path = "writer_parity.rs"]
pub mod writer_parity;
