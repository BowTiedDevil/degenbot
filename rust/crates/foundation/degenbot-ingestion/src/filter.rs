//! Backfill `eth_getLogs` filter construction (the gap-backfill transport).

use alloy::rpc::types::Filter;

use crate::topics::RELEVANT_TOPICS;
use degenbot_core::errors::ProviderResult;
use degenbot_rpc::provider::LogFilter;

/// The one construction of the server-side relevant-topic backfill filter.
/// Both the production fetch path (`WsIngestor::fetch_logs`) and the Alloy
/// `Filter` view delegate here, so topic list, block range, and address policy
/// have one home.
///
/// # Errors
///
/// Returns a provider error if the block range is invalid or a topic is
/// malformed.
pub fn backfill_log_filter(from_block: u64, to_block: u64) -> ProviderResult<LogFilter> {
    let topic0: Vec<String> = RELEVANT_TOPICS
        .iter()
        .map(|topic| format!("{topic:#x}"))
        .collect();
    LogFilter::new(from_block, to_block, None, Some(vec![topic0]))
}

/// Build an Alloy `Filter` for backfill via `eth_getLogs`.
///
/// Uses topic filtering server-side to reduce response size. No address
/// filter — all topic-filtered logs are passed through to the engine.
#[must_use]
pub fn build_backfill_filter(from_block: u64, to_block: u64) -> Filter {
    backfill_log_filter(from_block, to_block).map_or_else(
        |_| Filter::new().from_block(from_block).to_block(to_block),
        |filter| filter.to_alloy_filter(),
    )
}
