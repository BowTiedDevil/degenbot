//! The GHO-discount-lookup machinery: the per-tx discount context the reducer's
//! pre-pass builds once, the effective-discount resolution at a log index, and
//! the bad-debt verdict a `DEFICIT_CREATED` event answers.
//!
//! The reducer contract that consumes it (the GHO dispatch families and their
//! refresh triggers) lives on the parent module's docs.

use std::collections::{HashMap, HashSet};

use alloy::primitives::{Address, U256};
use alloy::rpc::types::Log;

use crate::updater::operations_parser::ParseError;

use super::decode::{extract_pool_amount_word0, topic_to_address};
use super::ProcessTxError;

// ── the GHO-discount-lookup machinery ─────────────────────────────────────

/// The per-tx GHO-discount context. Computed once at the top of
/// [`OperationReducer::reduce_transaction`] — its pre-pass:
/// - scans `tx_logs` for `DISCOUNT_PERCENT_UPDATED` events → builds the
///   `updates_by_log_index` map (per-user, sorted by log index).
/// - scans `tx_logs` for `DEFICIT_CREATED` events → builds the `bad_debt_users`
///   set (the bad-debt-liquidation signal).
/// - holds the orchestrator-pre-fetched `discounts` snapshot (the
///   `raw_call` for users-not-in-DB is the driver-shell's concern).
///
/// The `effective_discount(user, log_index, vtoken_rev)` resolves the discount
/// in effect at a given log index (the `get_effective_discount_at_log_index`
/// fn — the most-recent `DISCOUNT_PERCENT_UPDATED` before `log_index`, else the
/// snapshot default). For revisions without discount support (V4+), returns 0.
///
/// # The bad-debt mechanism
///
/// The override keys off a `DEFICIT_CREATED` event for the user in `tx_logs` —
/// the Pool's own record that it wrote the shortfall off. It does NOT consult
/// `user_liquidation_count`: that count says how often the user was liquidated,
/// not whether this liquidation produced a deficit, and the two disagree on a
/// repeat liquidation. A `DEFICIT_CREATED` in the tx means the contract burned
/// the ENTIRE remaining debt.
#[derive(Debug)]
pub struct GhoDiscountContext<'a> {
    /// `(user, log_index, old_discount)` — from `DISCOUNT_PERCENT_UPDATED`
    /// events, per-user, sorted ascending by log index.
    updates_by_log_index: HashMap<Address, Vec<(u64, U256)>>,
    /// The orchestrator-pre-fetched GHO discount snapshot. Keyed by user
    /// address → the discount percent (basis points) in effect at the tx's
    /// start. Users not in the map default to 0 (no discount).
    discounts: &'a HashMap<Address, U256>,
    /// Users with a `DEFICIT_CREATED` event in this tx (the bad-debt set).
    bad_debt_users: HashSet<Address>,
    /// The GHO vToken address (the `is_gho` discriminator). `None` when the
    /// market has no GHO asset.
    gho_vtoken_address: Option<Address>,
}

impl<'a> GhoDiscountContext<'a> {
    /// Construct the context by scanning `tx_logs` once: the
    /// `DISCOUNT_PERCENT_UPDATED` scan plus the `DEFICIT_CREATED` scan the
    /// bad-debt-liquidation verdict reads.
    ///
    /// Each scan is scoped to the contract that emits it for THIS market: the GHO
    /// vToken reports a user's discount and the Pool reports its own deficit. A
    /// receipt carries the whole transaction, so another deployment emitting the
    /// same signature names the same user but is another market's discount or
    /// write-off, never this one's.
    #[must_use]
    /// # Errors
    ///
    /// [`ProcessTxError`] when a `DISCOUNT_PERCENT_UPDATED` log carries no
    /// `logIndex` or its data word is truncated: its effective position is
    /// unknown, never log 0.
    #[expect(clippy::double_must_use)]
    pub fn new(
        tx_logs: &[&Log],
        discounts: &'a HashMap<Address, U256>,
        gho_vtoken_address: Option<Address>,
        pool_address: Address,
    ) -> Result<Self, ProcessTxError> {
        use degenbot_decoders::aave_event_decoder::{
            AAVE_DEFICIT_CREATED_TOPIC, AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC,
        };
        let mut updates_by_log_index: HashMap<Address, Vec<(u64, U256)>> = HashMap::new();
        let mut bad_debt_users: HashSet<Address> = HashSet::new();
        for log in tx_logs {
            let topics = log.topics();
            if topics.is_empty() {
                continue;
            }
            if topics[0] == AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC
                && gho_vtoken_address == Some(log.address())
                && topics.len() >= 2
            {
                // DiscountPercentUpdated(user indexed, oldDiscountPercent).
                // topics[1] = the user; data word 0 = the OLD discount.
                let user = topic_to_address(topics[1]);
                let old_discount = extract_pool_amount_word0(log)?;
                let log_index = log.log_index.ok_or(ParseError::MissingLogIndex {
                    emitter: log.address(),
                })?;
                updates_by_log_index
                    .entry(user)
                    .or_default()
                    .push((log_index, old_discount));
            } else if topics[0] == AAVE_DEFICIT_CREATED_TOPIC
                && log.address() == pool_address
                && topics.len() >= 2
            {
                // DeficitCreated(user indexed, debtAsset indexed, amount).
                // topics[1] = the user whose debt is written off.
                let user = topic_to_address(topics[1]);
                bad_debt_users.insert(user);
            }
        }
        // Sort each user's updates ascending by log index.
        for v in updates_by_log_index.values_mut() {
            v.sort_by_key(|(idx, _)| *idx);
        }
        Ok(Self {
            updates_by_log_index,
            discounts,
            bad_debt_users,
            gho_vtoken_address,
        })
    }

    /// `true` if the GHO discount mechanism is active at `vtoken_rev` (V1/V2/V3).
    /// V4+ deprecated the discount → the effective discount is always 0.
    #[must_use]
    fn discount_supported(vtoken_rev: u32) -> bool {
        crate::gho_processor::gho_discount_strategy(vtoken_rev).supports_discount
    }

    /// Resolve the discount percent in effect at `log_index` for `user` on a
    /// GHO vToken at `vtoken_rev` (the most-recent in-tx update before
    /// `log_index`, else the snapshot default). Returns 0 for V4+ (no discount).
    #[must_use]
    pub fn effective_discount(&self, user: Address, log_index: u64, vtoken_rev: u32) -> U256 {
        if !Self::discount_supported(vtoken_rev) {
            return U256::ZERO;
        }
        let default = self.discounts.get(&user).copied().unwrap_or(U256::ZERO);
        self.get_effective_discount_at_log_index(user, log_index, default)
    }

    /// The most-recent `DISCOUNT_PERCENT_UPDATED` before `log_index`, else the
    /// `default`.
    #[must_use]
    fn get_effective_discount_at_log_index(
        &self,
        user: Address,
        log_index: u64,
        default_discount: U256,
    ) -> U256 {
        let Some(updates) = self.updates_by_log_index.get(&user) else {
            return default_discount;
        };
        let mut effective = default_discount;
        for &(update_log_index, old_discount) in updates {
            if update_log_index < log_index {
                effective = old_discount;
            } else {
                break;
            }
        }
        effective
    }

    /// `true` if `user` has a `DEFICIT_CREATED` event in this tx (the bad-debt
    /// signal).
    #[must_use]
    pub fn is_bad_debt(&self, user: Address) -> bool {
        self.bad_debt_users.contains(&user)
    }

    /// `true` if `token_address` is the GHO vToken.
    #[must_use]
    pub fn is_gho_vtoken(&self, token_address: Address) -> bool {
        self.gho_vtoken_address
            .is_some_and(|addr| addr == token_address)
    }
}

/// The GHO discount context's own pins: what it reads out of the transaction's
/// logs, what it refuses to read from another deployment's, and the bad-debt
/// verdict `DEFICIT_CREATED` answers.
#[cfg(test)]
#[expect(clippy::expect_used, reason = "complete fixture contexts construct")]
mod tests {
    use super::*;

    use alloy::primitives::{Bytes, Log as AlloyLog, B256};

    use crate::updater::transaction_processor::tests::{fixture_pool, make_log, topic_of};

    /// The market's GHO vToken for the discount-context fixtures: the contract
    /// that reports a user's discount.
    fn fixture_gho_vtoken() -> Address {
        Address::from([0xAB; 20])
    }

    /// Build a synthetic `DISCOUNT_PERCENT_UPDATED` log.
    fn make_discount_updated_log(idx: u64, user: Address, old_discount: u64) -> Log {
        use degenbot_decoders::aave_event_decoder::AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC;
        let mut data = vec![0u8; 32];
        let val = U256::from(old_discount);
        val.to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, b)| {
                data[i] = *b;
            });
        let mut user_topic = [0u8; 32];
        user_topic[12..].copy_from_slice(user.as_slice());
        make_log(
            idx,
            fixture_gho_vtoken(),
            vec![AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC, B256::from(user_topic)],
            Bytes::from(data),
        )
    }

    /// Build a synthetic `DEFICIT_CREATED` log for a user.
    fn make_deficit_created_log(idx: u64, user: Address) -> Log {
        let mut user_topic = [0u8; 32];
        user_topic[12..].copy_from_slice(user.as_slice());
        let mut data = vec![0u8; 32];
        U256::from(1_000u64)
            .to_be_bytes::<32>()
            .iter()
            .enumerate()
            .for_each(|(i, b)| {
                data[i] = *b;
            });
        make_log(
            idx,
            fixture_pool(),
            vec![
                degenbot_decoders::aave_event_decoder::AAVE_DEFICIT_CREATED_TOPIC,
                B256::from(user_topic),
            ],
            Bytes::from(data),
        )
    }

    #[test]
    fn gho_discount_context_no_discount_events_returns_default() {
        let discounts = HashMap::new();
        let user = Address::from([0x42; 20]);
        let logs: Vec<&Log> = Vec::new();
        let ctx = GhoDiscountContext::new(&logs, &discounts, None, fixture_pool())
            .expect("empty log scan constructs");
        // V1 (discount supported): default is 0 (no entry in discounts map).
        assert_eq!(ctx.effective_discount(user, 0, 1), U256::ZERO);
        // V4 (no discount support): always 0.
        assert_eq!(ctx.effective_discount(user, 0, 4), U256::ZERO);
        assert!(!ctx.is_bad_debt(user));
        assert!(!ctx.is_gho_vtoken(Address::ZERO));
    }

    #[test]
    fn gho_discount_context_snapshot_discount_used_for_v2() {
        // V2 (discount supported): a user in the `discounts` snapshot → uses it.
        let mut discounts = HashMap::new();
        let user = Address::from([0x42; 20]);
        discounts.insert(user, U256::from(3_000u64)); // 30% discount
        let logs: Vec<&Log> = Vec::new();
        let ctx = GhoDiscountContext::new(
            &logs,
            &discounts,
            Some(fixture_gho_vtoken()),
            fixture_pool(),
        )
        .expect("snapshot context constructs");
        assert_eq!(ctx.effective_discount(user, 50, 2), U256::from(3_000u64));
    }

    #[test]
    fn gho_discount_context_resolves_effective_at_log_index() {
        // Two DISCOUNT_PERCENT_UPDATED events → the effective discount at a given
        // log index is the OLD value of the most-recent update BEFORE it.
        let user = Address::from([0x42; 20]);
        let log1 = make_discount_updated_log(10, user, 1_000); // old was 1000
        let log2 = make_discount_updated_log(30, user, 2_000); // old was 2000
        let log_refs: Vec<&Log> = vec![&log1, &log2];
        let mut discounts = HashMap::new();
        discounts.insert(user, U256::from(5_000u64)); // snapshot default
        let ctx = GhoDiscountContext::new(
            &log_refs,
            &discounts,
            Some(fixture_gho_vtoken()),
            fixture_pool(),
        )
        .expect("update context constructs");
        // Before log1 (idx=10): default (5000).
        assert_eq!(ctx.effective_discount(user, 5, 2), U256::from(5_000u64));
        // After log1 but before log2 (idx 20): the OLD value of log1 = 1000.
        assert_eq!(ctx.effective_discount(user, 20, 2), U256::from(1_000u64));
        // After log2 (idx 40): the OLD value of log2 = 2000.
        assert_eq!(ctx.effective_discount(user, 40, 2), U256::from(2_000u64));
        // V4+ → always 0 regardless of the updates.
        assert_eq!(ctx.effective_discount(user, 40, 4), U256::ZERO);
    }

    #[test]
    fn gho_discount_context_detects_bad_debt_users() {
        let user = Address::from([0x42; 20]);
        let other = Address::from([0x99; 20]);
        let deficit_log = make_deficit_created_log(5, user);
        let other_deficit = make_deficit_created_log(7, other);
        let logs: Vec<&Log> = vec![&deficit_log, &other_deficit];
        let discounts = HashMap::new();
        let ctx = GhoDiscountContext::new(&logs, &discounts, None, fixture_pool())
            .expect("deficit context constructs");
        assert!(
            ctx.is_bad_debt(user),
            "user with DEFICIT_CREATED is bad debt"
        );
        assert!(
            ctx.is_bad_debt(other),
            "other user with DEFICIT_CREATED is bad debt"
        );
        assert!(
            !ctx.is_bad_debt(Address::from([0x11; 20])),
            "user without DEFICIT_CREATED is not bad debt"
        );
    }

    #[test]
    fn gho_discount_context_is_gho_vtoken_match() {
        let gho_vtoken = Address::from([0xAB; 20]);
        let discounts = HashMap::new();
        let logs: Vec<&Log> = Vec::new();
        let ctx = GhoDiscountContext::new(&logs, &discounts, Some(gho_vtoken), fixture_pool())
            .expect("vtoken context constructs");
        assert!(ctx.is_gho_vtoken(gho_vtoken));
        assert!(!ctx.is_gho_vtoken(Address::from([0xCD; 20])));
    }

    use degenbot_decoders::aave_event_decoder::{
        AAVE_DEFICIT_CREATED_TOPIC, AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC,
    };

    /// A reserve's Pool contract for the discount-context fixtures.
    fn pool() -> Address {
        Address::repeat_byte(0x99)
    }

    /// The market's GHO variable-debt token for the discount-context fixtures.
    fn gho_vtoken() -> Address {
        Address::repeat_byte(0x6A)
    }

    /// A contract that is not this market's: another deployment's Pool or GHO
    /// token emits the same signatures.
    fn foreign() -> Address {
        Address::repeat_byte(0x77)
    }

    fn user() -> Address {
        Address::repeat_byte(0xA0)
    }

    fn event_log(
        log_index: u64,
        emitter: Address,
        signature: B256,
        indexed: &[Address],
        words: &[U256],
    ) -> Log {
        let mut topics = vec![signature];
        topics.extend(indexed.iter().map(|address| topic_of(*address)));
        let mut data = Vec::with_capacity(32 * words.len());
        for word in words {
            data.extend_from_slice(&word.to_be_bytes::<32>());
        }
        Log {
            inner: AlloyLog::new_unchecked(emitter, topics, Bytes::from(data)),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(log_index),
            removed: false,
        }
    }

    fn discount_update(log_index: u64, emitter: Address, old_percent: u64) -> Log {
        event_log(
            log_index,
            emitter,
            AAVE_DISCOUNT_PERCENT_UPDATED_TOPIC,
            &[user()],
            &[U256::from(old_percent), U256::from(0)],
        )
    }

    fn deficit_created(log_index: u64, emitter: Address) -> Log {
        event_log(
            log_index,
            emitter,
            AAVE_DEFICIT_CREATED_TOPIC,
            &[user(), Address::repeat_byte(0x01)],
            &[U256::from(1)],
        )
    }

    fn effective_discount(logs: &[Log], snapshot: u64, at_log_index: u64) -> U256 {
        let discounts: HashMap<Address, U256> =
            [(user(), U256::from(snapshot))].into_iter().collect();
        let refs: Vec<&Log> = logs.iter().collect();
        let context = GhoDiscountContext::new(&refs, &discounts, Some(gho_vtoken()), pool())
            .expect("fixture context constructs");
        context.effective_discount(user(), at_log_index, 1)
    }

    fn is_bad_debt(logs: &[Log]) -> bool {
        let discounts: HashMap<Address, U256> = HashMap::new();
        let refs: Vec<&Log> = logs.iter().collect();
        let context = GhoDiscountContext::new(&refs, &discounts, Some(gho_vtoken()), pool())
            .expect("fixture context constructs");
        context.is_bad_debt(user())
    }

    /// A discount update whose log carries no index cannot be placed relative to
    /// the transaction's events; it refuses rather than defaulting to log 0.
    #[test]
    fn a_discount_update_without_a_log_index_is_refused() {
        let mut log = discount_update(10, gho_vtoken(), 200);
        log.log_index = None;
        let discounts: HashMap<Address, U256> = [(user(), U256::from(50u64))].into_iter().collect();
        let refs: Vec<&Log> = vec![&log];
        let error = GhoDiscountContext::new(&refs, &discounts, Some(gho_vtoken()), pool())
            .expect_err("a position-less update refuses");
        assert!(
            matches!(
                error,
                ProcessTxError::Parse(
                    crate::updater::operations_parser::ParseError::MissingLogIndex { .. }
                )
            ),
            "got {error:?}"
        );
    }

    /// Control: the GHO vToken's own `DiscountPercentUpdated` is the market's
    /// discount report, so its old percent is the discount in effect after it.
    #[test]
    fn the_gho_vtoken_discount_update_is_read() {
        let logs = [discount_update(10, gho_vtoken(), 200)];

        assert_eq!(
            effective_discount(&logs, 50, 20),
            U256::from(200),
            "the GHO vToken's report becomes the effective discount"
        );
    }

    /// A receipt carries the whole transaction, so another deployment's GHO token
    /// can emit the same signature. Its report is not this market's discount.
    #[test]
    fn a_foreign_discount_update_is_ignored() {
        let logs = [
            discount_update(10, gho_vtoken(), 200),
            discount_update(15, foreign(), 999),
        ];

        assert_eq!(
            effective_discount(&logs, 50, 20),
            U256::from(200),
            "only the market's own GHO vToken reports its discount"
        );
    }

    /// A foreign report is not a fallback either: with no market report, the
    /// pre-transaction snapshot stands.
    #[test]
    fn a_foreign_discount_update_never_becomes_the_default() {
        let logs = [discount_update(10, foreign(), 999)];

        assert_eq!(
            effective_discount(&logs, 50, 20),
            U256::from(50),
            "the snapshot is the only default"
        );
    }

    /// Control: the Pool's own `DeficitCreated` is the bad-debt signal.
    #[test]
    fn the_pool_deficit_created_marks_bad_debt() {
        let logs = [deficit_created(10, pool())];

        assert!(
            is_bad_debt(&logs),
            "the Pool's report marks the user bad debt"
        );
    }

    /// A foreign contract's `DeficitCreated` names the same user but is another
    /// deployment's write-off, so it never marks this market's user bad debt.
    #[test]
    fn a_foreign_deficit_created_does_not_mark_bad_debt() {
        let logs = [deficit_created(10, foreign())];

        assert!(
            !is_bad_debt(&logs),
            "only this market's Pool reports its own deficit"
        );
    }
}
