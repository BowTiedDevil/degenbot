//! Consolidated integration-test target.
//!
//! Cargo links one test executable per top-level `tests/*.rs` file.
//! Wrapping the files as modules lets one binary link all of a group
//! while each test keeps its original file stem as the module prefix.

#[cfg(feature = "probe-support")]
#[path = "bal_wall_ceiling.rs"]
pub mod bal_wall_ceiling;

#[path = "block_hash_ancestry.rs"]
pub mod block_hash_ancestry;

#[cfg(feature = "probe-support")]
#[path = "bot_state_storage_view.rs"]
pub mod bot_state_storage_view;

#[path = "evm2_batch_quote_bench.rs"]
pub mod evm2_batch_quote_bench;

#[path = "evm2_gas_decomposition.rs"]
pub mod evm2_gas_decomposition;

#[path = "evm2_phantom_parity.rs"]
pub mod evm2_phantom_parity;

#[path = "evm2_v4_black_box_parity.rs"]
pub mod evm2_v4_black_box_parity;

#[path = "evm2_v4_dynamic_fee_census.rs"]
pub mod evm2_v4_dynamic_fee_census;
