//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[path = "pool_naming_family.rs"]
pub mod pool_naming_family;

#[path = "pool_sync_cursor.rs"]
pub mod pool_sync_cursor;

#[path = "pool_sync_migration_store.rs"]
pub mod pool_sync_migration_store;

#[path = "schema_v10.rs"]
pub mod schema_v10;

#[path = "sync_fences.rs"]
pub mod sync_fences;

#[path = "sync_registry.rs"]
pub mod sync_registry;

#[path = "updater_status.rs"]
pub mod updater_status;
