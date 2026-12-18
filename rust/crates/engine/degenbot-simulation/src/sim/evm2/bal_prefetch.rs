//! BAL-accelerated anchored read prefetch: one anchor's EIP-7928 block access
//! list turned into [`ReadHub`](super::read_hub::ReadHub) assistance.
//!
//! A block access list records every storage slot the block touched. Two facts
//! make it useful to a hub anchored at that block: each written slot's LAST
//! change is the anchor's post-block value (the exact answer
//! `eth_getStorageAt` would give), and each read-only slot is a slot the fan-out
//! is likely to ask for — an identity worth joining the hub's next batch. This
//! module turns a list into those two sets; the hub's `seed_bal` /
//! `prefetch_bal` apply them through the ordinary memo and batch/drain paths.
//!
//! # One list, two official representations
//!
//! A node may serve the list as the RLP bytes of `debug_getRawBlockAccessList`
//! or as the official JSON array of `eth_getBlockAccessList`. [`fetch_bal_seed`]
//! is the ONE acquisition path both BAL consumers share — the read hub's
//! best-effort prefetch and the canonical head's parent-linked prepare — so
//! neither can be left on one representation. The provider prefers the raw
//! representation and falls back to the JSON one only when the node does not
//! serve the raw method; whichever answers, the SAME fold turns it into the same
//! [`BalSeed`], so the two codecs ([`decode_bal_seed`], [`decode_bal_seed_json`],
//! and the provider-decoded [`decode_bal_seed_from_bal`]) are interchangeable
//! at every seam below them.
//!
//! # The contract is best-effort, all-or-nothing, storage-only
//!
//! Assistance never fails a read. A missing anchor hash (the request is
//! exact-hash anchored, never a mutable tag), a refused or failed request, or a
//! malformed list is a [`BalSkip`] with NOTHING seeded: the input decodes
//! wholesale before any hub mutation, so a malformed list cannot half-seed the
//! memo. Account entries are ignored — balance/nonce/code changes do not form
//! an [`AccountRead`](degenbot_rpc::provider::AccountRead) — so accounts stay
//! wholly on the dynamic path. Seeded values belong to the hub's anchor alone
//! and die with it; they are never reused at another number or hash.
//!
//! # The plan bounds the blast radius
//!
//! A full-block list can carry thousands of slots the fan-out will never read.
//! [`BalPlan`] caps and/or address-filters the seeding so assistance turns into
//! work only where it can pay: capped or filtered entries are simply omitted
//! (counted, never hidden), and every omitted slot follows the ordinary dynamic
//! read path with unchanged semantics.

use alloy::primitives::{Address, B256, U256};
use alloy_eip7928::bal::{Bal, DecodedBal};
use alloy_eip7928::{compute_block_access_list_hash, AccountChanges, BlockAccessListHashMismatch};
use degenbot_core::errors::ProviderError;
use degenbot_rpc::provider::{AlloyProvider, BlockAccessListResponse};
use serde::Deserialize as _;

/// Why a BAL assist stage seeded nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BalSkip {
    /// The anchor carries no block hash, so the exact-hash request cannot be made.
    #[error("the anchor carries no block hash, so the exact-hash BAL request cannot be made")]
    NoAnchorHash,
    /// This endpoint serves NEITHER official representation: both methods are
    /// absent, so no request of either shape can answer. The absence is the
    /// node's disposition about the METHOD, which is a different observation
    /// from a request of a served method that failed.
    #[error("the endpoint serves neither block access list method: {0}")]
    Unsupported(String),
    /// The block access list request failed: a transport/classified provider
    /// error, or a `null` answer (no list at that hash) — every failure of the
    /// representation actually chosen, reported as-is and never retried through
    /// the other one.
    #[error("the block access list request failed: {0}")]
    Rpc(String),
    /// The answer did not decode as one complete EIP-7928 list: malformed RLP
    /// from the raw representation, malformed or ill-typed JSON from the
    /// official one. Nothing is seeded from either.
    #[error("the block access list did not decode: {0}")]
    Decode(String),
    /// The decoded list's canonical hash disagrees with the header's EIP-7928
    /// `blockAccessListHash` (raw bytes checked by `DecodedBal::ensure_hash`,
    /// JSON checked by `compute_block_access_list_hash`): the body is not the
    /// list the header commits to, so nothing is seeded.
    #[error("the block access list hash does not match the header: {0}")]
    HashMismatch(String),
}

impl BalSkip {
    /// The closed-vocabulary label this skip reports — one label per VARIANT, so
    /// a diagnostic row names the cause a caller's collapsed `bal-unreadable`
    /// label hides.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::NoAnchorHash => "no-anchor-hash",
            Self::Unsupported(_) => "unsupported",
            Self::Rpc(_) => "transport",
            Self::Decode(_) => "decode",
            Self::HashMismatch(_) => "hash-mismatch",
        }
    }
}

/// The answer did not decode as one complete EIP-7928 block access list.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed block access list: {0}")]
pub struct BalDecodeError(String);

/// The bounded, optionally address-filtered seeding plan: what a full-block BAL
/// is allowed to turn into hub work. The defaults admit everything (a
/// prototype's posture); a caller that cares about batch size passes caps
/// and/or the addresses its fan-out actually touches.
#[derive(Debug, Clone, Default)]
pub struct BalPlan {
    /// When set, only these addresses' entries are seeded or queued; every
    /// other account's entries are counted as filtered.
    pub addresses: Option<Vec<Address>>,
    /// Cap on final write values seeded into the anchor memo.
    pub max_write_seeds: Option<usize>,
    /// Cap on read-only slot identities queued into the batch path.
    pub max_read_prefetches: Option<usize>,
}

impl BalPlan {
    fn admits(&self, address: Address) -> bool {
        self.addresses
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&address))
    }
    fn accepts_write(&self, seeded: usize) -> bool {
        self.max_write_seeds.is_none_or(|cap| seeded < cap)
    }
    fn accepts_read(&self, queued: usize) -> bool {
        self.max_read_prefetches.is_none_or(|cap| queued < cap)
    }
}

/// One decoded, planned block access list: the values and identities worth
/// seeding, and what the plan dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BalSeed {
    /// Final post-block write values `(address, slot, value)`: the LAST change
    /// of each written slot, which is exactly the anchor's post-block word.
    pub writes: Vec<(Address, U256, U256)>,
    /// Read-only slot identities `(address, slot)`: values unknown, worth one
    /// batch member each through the hub's own queue.
    pub reads: Vec<(Address, U256)>,
    /// Entries dropped by the plan's address filter.
    pub filtered_entries: usize,
    /// Entries dropped by the plan's caps.
    pub capped_entries: usize,
}

/// What one seeding applied to a hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BalSeedReport {
    /// Final write values that became anchor-memo entries (settling any queued
    /// waiter with the very value its round would have fetched).
    pub writes_seeded: usize,
    /// Write identities left untouched because an in-flight round owns them
    /// (that round settles them with the same anchor value).
    pub writes_ignored_in_flight: usize,
    /// Write identities already in the anchor memo.
    pub writes_already_known: usize,
    /// Read-only identities queued into the next round's storage batch.
    pub reads_queued: usize,
    /// Read-only identities already memoized, queued, or in flight.
    pub reads_skipped_known: usize,
}

/// What one BAL assist stage did, or why it stepped aside.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BalPrefetchReport {
    /// Why the stage seeded nothing; `None` when it ran to completion (a plan
    /// may still have filtered or capped everything).
    pub skip: Option<BalSkip>,
    /// What reached the hub.
    pub seeded: BalSeedReport,
    /// Entries dropped by the plan's address filter.
    pub filtered_entries: usize,
    /// Entries dropped by the plan's caps.
    pub capped_entries: usize,
}

/// Acquire ONE exact block's block access list and decode it into a [`BalSeed`]
/// under `plan` — the ONE acquisition path both production BAL consumers share.
///
/// The transport negotiation belongs to the provider
/// ([`AlloyProvider::get_block_access_list`]): the raw RLP representation is
/// asked first and the official JSON one only when the node does not serve the
/// raw method, a classification that is sticky for the provider's session.
/// Whichever representation answers, the decode is the same fold over the same
/// account-change model, so a raw list and the JSON list of one block are
/// indistinguishable below this function.
///
/// When `expected_block_access_list_hash` is `Some`, the decoded list is
/// bound to the header that named its block: raw bytes are checked with
/// `DecodedBal::ensure_hash` (the exact served RLP) and the decoded JSON model
/// with `compute_block_access_list_hash` (its canonical RLP). A `None` skips
/// the binding — the header carried no EIP-7928 field.
///
/// # Errors
///
/// [`BalSkip::Unsupported`] when the node's own refusal says it does not serve
/// the method (the negotiation already fell through the raw representation, so
/// the JSON one's absence means NEITHER method is served), [`BalSkip::Rpc`] when
/// the acquisition of the representation actually chosen failed — a transport
/// or classified provider error, or a `null` answer, none of which is EVER
/// retried through the other representation — [`BalSkip::Decode`] when the
/// answer is not one complete list, in either representation (including a JSON
/// body the provider boundary refused as malformed), and
/// [`BalSkip::HashMismatch`] when the list's canonical hash disagrees with the
/// header's `blockAccessListHash`.
pub async fn fetch_bal_seed(
    provider: &AlloyProvider,
    block_hash: B256,
    expected_block_access_list_hash: Option<B256>,
    plan: &BalPlan,
) -> Result<BalSeed, BalSkip> {
    let response = provider
        .get_block_access_list(block_hash)
        .await
        .map_err(|error| {
            if degenbot_rpc::provider::is_unsupported_method(&error) {
                BalSkip::Unsupported(error.to_string())
            } else if matches!(&error, ProviderError::DecodingError { .. }) {
                BalSkip::Decode(error.to_string())
            } else {
                BalSkip::Rpc(error.to_string())
            }
        })?;
    match response {
        BlockAccessListResponse::Raw(raw) => {
            let decoded =
                decode_raw_bal(&raw).map_err(|error| BalSkip::Decode(error.to_string()))?;
            if let Some(expected) = expected_block_access_list_hash {
                decoded
                    .ensure_hash(expected)
                    .map_err(|mismatch| BalSkip::HashMismatch(mismatch.to_string()))?;
            }
            Ok(seed_from_accounts(decoded.as_bal(), plan))
        }
        BlockAccessListResponse::Json(bal) => {
            if let Some(expected) = expected_block_access_list_hash {
                verify_bal_hash(&bal, expected)?;
            }
            Ok(seed_from_accounts(bal.as_slice(), plan))
        }
    }
}

/// Decode one RAW list into the canonical [`DecodedBal`] (whole input, trailing
/// bytes rejected), so the acquisition can bind its exact served hash before
/// folding.
fn decode_raw_bal(raw: &[u8]) -> Result<DecodedBal, BalDecodeError> {
    DecodedBal::from_rlp_bytes_as::<Bal>(alloy::primitives::Bytes::copy_from_slice(raw))
        .map_err(|error| BalDecodeError(error.to_string()))
}

/// Bind a decoded JSON list to the header's EIP-7928 `blockAccessListHash` via
/// its canonical RLP hash.
fn verify_bal_hash(bal: &Bal, expected: B256) -> Result<(), BalSkip> {
    let computed = compute_block_access_list_hash(bal.as_slice());
    if computed == expected {
        Ok(())
    } else {
        Err(BalSkip::HashMismatch(
            BlockAccessListHashMismatch::new(computed, expected).to_string(),
        ))
    }
}

/// Decode one RAW block access list (the `debug_getRawBlockAccessList`
/// representation) and fold it into a [`BalSeed`] under `plan` — the
/// decode-first, mutate-never seam. The whole input must decode (canonical
/// [`DecodedBal`], trailing bytes rejected) before any entry is planned, so
/// malformed bytes yield [`BalDecodeError`] and an empty seed.
///
/// # Errors
///
/// [`BalDecodeError`] when `raw` is not exactly one EIP-7928 list.
pub fn decode_bal_seed(raw: &[u8], plan: &BalPlan) -> Result<BalSeed, BalDecodeError> {
    let decoded = decode_raw_bal(raw)?;
    Ok(seed_from_accounts(decoded.as_bal(), plan))
}

/// Fold an already-decoded EIP-7928 [`Bal`] (the provider-boundary JSON answer)
/// into a [`BalSeed`] under `plan` — the same fold as the raw representation.
#[must_use]
pub fn decode_bal_seed_from_bal(bal: &Bal, plan: &BalPlan) -> BalSeed {
    seed_from_accounts(bal.as_slice(), plan)
}

/// Decode one OFFICIAL JSON block access list (the `eth_getBlockAccessList`
/// representation) and fold it into a [`BalSeed`] under `plan` — the same fold,
/// and therefore the same seed, as [`decode_bal_seed`]'s raw representation.
///
/// The official account shape carries all SIX fields (`address`,
/// `storageChanges`, `storageReads`, `balanceChanges`, `nonceChanges`,
/// `codeChanges`), and a missing field, a wrong type, or an unparseable quantity
/// is a [`BalDecodeError`] with an empty seed — the same closed behavior
/// malformed RLP gets. The three non-storage change lists are decoded (their
/// presence must never fail the list) and then ignored: balance/nonce/code
/// changes form no storage identity, so those accounts stay wholly on the
/// dynamic path.
///
/// # Errors
///
/// [`BalDecodeError`] when `json` is not one official block access list.
pub fn decode_bal_seed_json(
    json: &serde_json::Value,
    plan: &BalPlan,
) -> Result<BalSeed, BalDecodeError> {
    let bal = Bal::deserialize(json).map_err(|error| BalDecodeError(error.to_string()))?;
    Ok(seed_from_accounts(&bal, plan))
}

/// Fold one decoded list into a [`BalSeed`] under `plan` — the ONE fold both
/// representations share, so the raw bytes and the official JSON of one block
/// yield identical seeds (the same final writes, zeros included, and the same
/// read-only identities, in list order).
fn seed_from_accounts(accounts: &[AccountChanges], plan: &BalPlan) -> BalSeed {
    let mut seed = BalSeed::default();
    for account in accounts {
        let entries = account.storage_post_states().count() + account.storage_reads().len();
        if !plan.admits(account.address) {
            seed.filtered_entries += entries;
            continue;
        }
        for (slot, value) in account.storage_post_states() {
            if !plan.accepts_write(seed.writes.len()) {
                seed.capped_entries += 1;
                continue;
            }
            seed.writes.push((account.address, slot, value));
        }
        for &slot in account.storage_reads() {
            if !plan.accepts_read(seed.reads.len()) {
                seed.capped_entries += 1;
                continue;
            }
            seed.reads.push((account.address, slot));
        }
    }
    seed
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::RootProvider;
    use alloy::rpc::client::ClientBuilder;
    use alloy::rpc::json_rpc::ErrorPayload;
    use alloy::transports::mock::{Asserter, MockTransport};
    use std::borrow::Cow;
    use std::sync::Arc;

    /// One exact anchor hash; nothing is scripted at it, so the answer is
    /// whatever the fixture's failure mode is.
    const HASH: B256 = B256::repeat_byte(0xab);

    fn provider_with(asserter: Asserter) -> AlloyProvider {
        let client = ClientBuilder::default().transport(MockTransport::new(asserter), true);
        let root = RootProvider::new(client);
        AlloyProvider::from_provider(Arc::new(root))
    }

    /// The transport arm names what the code OBSERVED: the request of the
    /// representation actually chosen failed to reach the node. That is not the
    /// same fact as an endpoint which has neither method.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn a_transport_failure_is_labelled_transport_not_rpc() {
        // An empty mock queue answers every request with a transport error.
        let skip = fetch_bal_seed(
            &provider_with(Asserter::new()),
            HASH,
            None,
            &BalPlan::default(),
        )
        .await
        .expect_err("a node answering nothing cannot serve a list");
        assert_eq!(skip.label(), "transport", "{skip:?}");
        assert_ne!(
            skip.label(),
            "unsupported",
            "a request that failed is not a method that is absent: {skip:?}"
        );
    }

    /// An endpoint serving NEITHER official representation answers a different
    /// question — "this node has no EIP-7928 method" — so its row may not read as
    /// a transport failure of any request.
    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test assertions fail loudly")]
    async fn an_endpoint_serving_neither_method_is_labelled_unsupported() {
        let asserter = Asserter::new();
        for _ in 0..2 {
            asserter.push_failure(ErrorPayload {
                code: -32_601,
                message: Cow::Borrowed("the method does not exist"),
                data: None,
            });
        }
        let skip = fetch_bal_seed(&provider_with(asserter), HASH, None, &BalPlan::default())
            .await
            .expect_err("neither representation is served");
        assert_eq!(skip.label(), "unsupported", "{skip:?}");
        assert_ne!(
            skip.label(),
            "transport",
            "an absent method is not a failed request: {skip:?}"
        );
    }
}
