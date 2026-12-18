use super::util::{clone_scaled_event, EventDisposition, EventOwnership};
use super::{
    aave_event_decoder, log_idx_value, Address, HashMap, HashSet, Log, Operation, OperationType,
    ParseError, ScaledTokenEvent, ScaledTokenEventType, TransactionOperationsParser, U256,
};
use degenbot_core::canonical_head::CallRef;
use degenbot_rpc::tx_evidence::JoinedTransaction;
use std::collections::BTreeMap;

// ── the collateral scan's diagnosis ───────────────────────────────────────

/// How many rejected in-call log indices a refusal names before it summarises
/// the rest as a count: the payload is one log line, not a candidate dump.
const REFUSAL_EXEMPLAR_LIMIT: usize = 8;

// ── the call-backed collateral scope ──────────────────────────────────────

/// Which call of a transaction's execution tree emitted each of its receipt logs.
///
/// Only a trace states this. The receipt records an ordered log list in which two
/// liquidations of one user against one collateral asset look identical, so the
/// call that emitted a log — not a transaction-wide log window — is what says
/// which liquidation a collateral leg belongs to. Every entry here comes from a
/// join that validated the ordered log count, emitter, topics, and data of every
/// receipt position first (ADR-105 D2), so a call path is evidence, never a guess.
#[derive(Debug, Default)]
pub(super) struct CallOwnership {
    by_log_index: BTreeMap<u64, CallRef>,
}

impl CallOwnership {
    /// The calls a trace-backed join states, one per receipt log.
    pub(super) fn of(joined: &JoinedTransaction) -> Self {
        let mut by_log_index = BTreeMap::new();
        for joined_log in joined.logs() {
            by_log_index.insert(joined_log.log_ref().index(), joined_log.call().clone());
        }
        Self { by_log_index }
    }

    /// The call that emitted `log_index`, when the trace attributes it.
    pub(super) fn emitting(&self, log_index: u64) -> Option<&CallRef> {
        self.by_log_index.get(&log_index)
    }

    /// A call census stated directly: the same fact a join states, for a test
    /// that builds its own execution tree.
    #[cfg(test)]
    pub(super) fn stating(pairs: impl IntoIterator<Item = (u64, CallRef)>) -> Self {
        Self {
            by_log_index: pairs.into_iter().collect(),
        }
    }

    /// Add another census's entries, for a fixture that states one entry per
    /// frame.
    #[cfg(test)]
    pub(super) fn stating_more(mut self, other: Self) -> Self {
        self.by_log_index.extend(other.by_log_index);
        self
    }
}

/// One liquidation's own slice of a transaction: the logs emitted inside the call
/// frame that emitted its `LiquidationCall` event, before that event.
///
/// Aave emits a `liquidationCall`'s legs (the seized-collateral `Burn` or
/// interest-exceeds `Mint`, the movement and protocol-fee `BalanceTransfer`
/// reports, the debt `Burn`) inside the pool call frame that closes them with
/// the `LiquidationCall` event, so a leg's emitting call is that frame or one of
/// its descendants. Two liquidations of the same user against the same collateral
/// asset therefore have disjoint frames, and only the frame says which leg is
/// whose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LiquidationCallScope {
    call: CallRef,
    anchor: u64,
}

impl LiquidationCallScope {
    /// The scope closed by the `LiquidationCall` event at `anchor`.
    pub(super) fn closing_at(anchor: u64, calls: &CallOwnership) -> Option<Self> {
        Some(Self {
            call: calls.emitting(anchor)?.clone(),
            anchor,
        })
    }

    /// `true` when `log_index` was emitted inside this call's execution subtree,
    /// before the `LiquidationCall` event that closes it.
    pub(super) fn owns(&self, log_index: u64, calls: &CallOwnership) -> bool {
        if log_index >= self.anchor {
            return false;
        }
        calls.emitting(log_index).is_some_and(|call| {
            call.tx() == self.call.tx() && call.call_path().starts_with(self.call.call_path())
        })
    }

    /// The call path this scope names, for a refusal that must state the call it
    /// looked in.
    pub(super) fn call_path(&self) -> &[u64] {
        self.call.call_path()
    }

    /// The `LiquidationCall` log that closes this scope.
    pub(super) fn anchor(&self) -> u64 {
        self.anchor
    }
}

/// The slot a liquidation's collateral events fill: the user's debit, or the
/// scaled report of a movement to the liquidator / treasury.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollateralSlot {
    Debit,
    Transfer,
}

/// Why the collateral scan skipped one scaled candidate, in the scan's own
/// filter order. A candidate is counted under the first reason that refuses it,
/// so one refusal's tallies sum to the events the scan walked.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollateralSkip {
    /// An earlier operation claimed a log emitted inside this call.
    AlreadyClaimed = 0,
    /// Emitted outside the call frame that closed this liquidation.
    OutsideCall = 1,
    /// Not this liquidation's collateral aToken.
    WrongToken = 2,
    /// The log's ownership role is neither a collateral debit nor a scaled
    /// movement report (a companion report, an index-less mirror, another role).
    WrongDisposition = 3,
    /// The event kind does not fill the disposition's slot.
    WrongKind = 4,
    /// Another user's event.
    WrongUser = 5,
    /// A `CollateralMint` that is not the interest-exceeds debit: that slot
    /// needs `amount < balance_increase`.
    NotNetDebit = 6,
}

impl CollateralSkip {
    /// Every reason, in discriminant order — the order a refusal renders.
    const ALL: [Self; 7] = [
        Self::AlreadyClaimed,
        Self::OutsideCall,
        Self::WrongToken,
        Self::WrongDisposition,
        Self::WrongKind,
        Self::WrongUser,
        Self::NotNetDebit,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::AlreadyClaimed => "already claimed",
            Self::OutsideCall => "outside call",
            Self::WrongToken => "wrong token",
            Self::WrongDisposition => "wrong disposition",
            Self::WrongKind => "wrong kind",
            Self::WrongUser => "wrong user",
            Self::NotNetDebit => "not a net debit",
        }
    }

    const fn slot(self) -> usize {
        self as usize
    }
}

/// One liquidation's collateral scan: the events it collected, and the reason it
/// skipped every other scaled candidate. On success the tally is a few integer
/// increments; on refusal it is the whole diagnostic payload.
#[derive(Debug, Default)]
pub(super) struct CollateralScanTally {
    matched: usize,
    skipped: [usize; CollateralSkip::ALL.len()],
    rejected_in_call: Vec<u64>,
}

impl CollateralScanTally {
    fn record(&mut self, reason: CollateralSkip, log_index: u64) {
        self.skipped[reason.slot()] += 1;
        if reason != CollateralSkip::OutsideCall {
            self.rejected_in_call.push(log_index);
        }
    }

    /// Every scaled event the scan walked: matched or skipped exactly once.
    fn scanned(&self) -> usize {
        self.matched + self.skipped.iter().sum::<usize>()
    }

    fn in_call(&self) -> usize {
        self.scanned() - self.skipped[CollateralSkip::OutsideCall.slot()]
    }

    /// The refusal payload. Its consumer writes it into one `AAVE-PARSE-FAIL`
    /// log line, so the candidates appear as counts plus at most
    /// [`REFUSAL_EXEMPLAR_LIMIT`] rejected in-call log indices.
    pub(super) fn refusal(&self, user: Address, scope: &LiquidationCallScope) -> String {
        let anchor = scope.anchor();
        let call = scope.call_path();
        let skipped = CollateralSkip::ALL
            .iter()
            .map(|reason| format!("{}: {}", reason.label(), self.skipped[reason.slot()]))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Expected at least 1 collateral event (burn or transfer) for liquidation. \
             User: {user}, anchor: LiquidationCall log {anchor}, call: {call:?}, \
             scaled events: {}, in-call: {}, matched: {}, skipped: {{{skipped}}}, \
             rejected in-call logs: {}",
            self.scanned(),
            self.in_call(),
            self.matched,
            self.exemplars(),
        )
    }

    fn exemplars(&self) -> String {
        if self.rejected_in_call.is_empty() {
            return "none".to_string();
        }
        let shown = self
            .rejected_in_call
            .iter()
            .take(REFUSAL_EXEMPLAR_LIMIT)
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let hidden = self
            .rejected_in_call
            .len()
            .saturating_sub(REFUSAL_EXEMPLAR_LIMIT);
        if hidden == 0 {
            shown
        } else {
            format!("{shown} (+{hidden} more)")
        }
    }
}

/// The collateral events one liquidation owns, with the tally that explains
/// every candidate it did not collect.
pub(super) struct CollateralScan<'b, 'a> {
    pub(super) burn: Option<&'b ScaledTokenEvent<'a>>,
    pub(super) transfers: Vec<&'b ScaledTokenEvent<'a>>,
    pub(super) tally: CollateralScanTally,
}

impl CollateralScan<'_, '_> {
    /// `true` when the liquidation owns no collateral event at all.
    pub(super) fn is_empty(&self) -> bool {
        self.burn.is_none() && self.transfers.is_empty()
    }
}

/// Extract the `LiquidationCall` `debtToCover` word (data word 0), refusing a
/// payload too short to carry it.
///
/// # Errors
///
/// [`ParseError::IllFormedEvent`] when the data payload is shorter than one word.
pub(super) fn liquidation_debt_to_cover(liquidation_event: &Log) -> Result<U256, ParseError> {
    let data = liquidation_event.data().data.as_ref();
    if data.len() < 32 {
        return Err(ParseError::IllFormedEvent {
            log_index: log_idx_value(liquidation_event)?,
            event: "LiquidationCall",
            detail: format!(
                "data carries {} bytes, need at least 32 for debtToCover",
                data.len()
            ),
        });
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&data[0..32]);
    Ok(U256::from_be_bytes::<32>(buf))
}

impl<'a> TransactionOperationsParser<'a, '_> {
    // ── the liquidation engine ────────────────────────────────────────────

    // ── the liquidation engine fns ──────────────────────────────────

    /// Pre-analyze liquidations to detect multi-liquidation scenarios. Returns
    /// a mapping of `(user, debt_v_token_address)` → `liquidation_count`. This
    /// allows
    /// proper disambiguation when the same user is liquidated multiple times
    /// with the same debt asset in one transaction.
    ///
    /// The user (`topics[3]`) + `debt_asset` (`topics[2]`) are read per
    /// `LiquidationCall` event; `debt_asset` resolves → vToken per-event.
    fn analyze_liquidation_scenarios(
        &mut self,
        all_events: &[&Log],
    ) -> Result<HashMap<(Address, Address), usize>, ParseError> {
        let mut counts: HashMap<(Address, Address), usize> = HashMap::new();
        for ev in all_events {
            let topics = ev.topics();
            if topics.first() != Some(&aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC)
                || ev.address() != self.pool_address
            {
                continue;
            }
            if topics.len() < 4 {
                continue;
            }
            let user = Address::from_word(topics[3]);
            let debt_asset = Address::from_word(topics[2]);
            let v_token_address = self.get_v_token_for_asset(debt_asset)?.ok_or_else(|| {
                ParseError::Substrate(format!(
                    "no vToken for debt_asset {debt_asset} in market {}",
                    self.market_id
                ))
            })?;
            *counts.entry((user, v_token_address)).or_insert(0) += 1;
        }
        Ok(counts)
    }

    /// Count total liquidations per user (not per user+asset pair). Returns
    /// `user` → `total_liquidations`.
    ///
    /// When a user has exactly 1 liquidation, ALL debt burns for that user
    /// belong to that single liquidation. This handles bad-debt liquidations
    /// where the protocol burns multiple debt positions via `_burnBadDebt()`.
    /// When a user has multiple liquidations, use asset-specific matching to
    /// disambiguate which burns belong to which liquidation.
    pub(super) fn analyze_user_liquidation_count(
        all_events: &[&Log],
        pool: Address,
    ) -> HashMap<Address, usize> {
        let mut counts: HashMap<Address, usize> = HashMap::new();
        for ev in all_events {
            let topics = ev.topics();
            if topics.first() != Some(&aave_event_decoder::AAVE_LIQUIDATION_CALL_TOPIC)
                || ev.address() != pool
            {
                continue;
            }
            if topics.len() < 4 {
                continue;
            }
            let user = Address::from_word(topics[3]);
            *counts.entry(user).or_insert(0) += 1;
        }
        counts
    }

    /// The `SINGLE/COMBINED_BURN/SEPARATE_BURNS` pattern-detection debt-movement
    /// collector.
    ///
    /// A movement is a `Burn`, or the interest-exceeds `Mint` whose net effect
    /// is a burn ([`ScaledTokenEvent::is_debt_movement`]): one report per
    /// liquidation leg, whichever shape that leg's `_burnScaled` emitted.
    ///
    /// Collection strategy (call-frame bound):
    /// - A movement belongs to the `LiquidationCall` whose call frame (and
    ///   descendants) emitted it, before that event closed the frame. The scope
    ///   is the trace evidence that binds a burn to its liquidation; log order and
    ///   the caller's iteration order never decide ownership.
    /// - Single liquidation per user: collect ALL debt burns emitted in that
    ///   frame (no asset filter) → handles bad-debt liquidations where
    ///   `_burnBadDebt()` burns all debt positions. The interest-exceeds Mint is
    ///   collected only for this liquidation's own debt vToken, because a borrow
    ///   elsewhere in the transaction is not a movement.
    /// - Multiple liquidations per user: classify the group's shape over its
    ///   asset-filtered movements and bind each leg's report through its own call
    ///   scope:
    ///   - **`SEPARATE_BURNS`** (`liquidation_count_for_asset == movement_count`):
    ///     the scope owns exactly one movement; that movement is this leg's report.
    ///   - **`COMBINED_BURN`** (`liquidation_count_for_asset > movement_count`):
    ///     any movement emitted in this scope belongs to this leg's operation;
    ///     legs whose frames emitted none own no movement.
    ///
    /// # The ray-scale `index` lane
    ///
    /// A movement's `index` (a ray-scale u256 liquidity-index value) is
    /// deliberately NOT stored in `assigned_indices` — every membership query
    /// is against the small-int logIndex, and a u64 set can't hold ray
    /// values. The index's own contract is enforced here instead: a movement that
    /// states no `index`, or a zero one, is a
    /// [`ParseError::IllFormedEvent`] refusal, in every build. The parse is the
    /// only check on the field, so the refusal belongs at the event's own
    /// position rather than at the position mismatch a zero would produce
    /// downstream.
    ///
    /// # Errors
    ///
    /// [`ParseError::IllFormedEvent`] for a movement whose `index` is absent or
    /// zero, for a movement count above its liquidation count (the
    /// `SEPARATE_BURNS`/`COMBINED_BURN` classification has no answer), and for
    /// a `SEPARATE_BURNS` target an earlier operation already claimed. A
    /// refused movement is never entered in `assigned_indices`.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "one call-frame collector states the shape, scope and claim inputs"
    )]
    pub(super) fn collect_debt_movements<'b>(
        user: Address,
        debt_v_token_address: Option<Address>,
        scaled_events: &'b [ScaledTokenEvent<'a>],
        assigned_indices: &mut HashSet<u64>,
        liquidation_analysis: &HashMap<(Address, Address), usize>,
        user_liquidation_count: usize,
        scope: &LiquidationCallScope,
        calls: &CallOwnership,
    ) -> Result<Vec<&'b ScaledTokenEvent<'a>>, ParseError>
    where
        'a: 'b,
    {
        let mut movements: Vec<&ScaledTokenEvent<'a>> = Vec::new();
        if user_liquidation_count == 1 {
            // Single liquidation per user: collect ALL debt movements emitted in
            // this call frame (no asset filter on the burns). The interest-exceeds
            // Mint IS the liquidation group's own report, so it is filtered to
            // this liquidation's debt vToken — a borrow elsewhere in the
            // transaction is not a movement.
            let mut candidates: Vec<&ScaledTokenEvent<'a>> = scaled_events
                .iter()
                .filter(|ev| {
                    let is_burn = matches!(
                        ev.event_type,
                        ScaledTokenEventType::DebtBurn | ScaledTokenEventType::GhoDebtBurn
                    );
                    !assigned_indices.contains(&ev.log_index)
                        && ev.user_address == user
                        && (is_burn
                            || (ev.is_debt_movement()
                                && Some(ev.token_address) == debt_v_token_address))
                        && scope.owns(ev.log_index, calls)
                })
                .collect();
            candidates.sort_by_key(|e| e.log_index);
            for ev in candidates {
                require_debt_movement_index(ev)?;
                movements.push(ev);
                assigned_indices.insert(ev.log_index);
            }
        } else {
            #[expect(clippy::expect_used)] // required on the multi-liquidation path (documented)
            let debt_v =
                debt_v_token_address.expect("multi-liquidation requires debt_v_token_address");
            let liquidation_count_for_asset = liquidation_analysis
                .get(&(user, debt_v))
                .copied()
                .unwrap_or(1);
            let is_multi_liquidation = liquidation_count_for_asset > 1;
            // Every movement of this (user, debt_asset) group states the group's
            // shape, so the count is read before the claim filter and without
            // depending on which call's scope is being collected.
            let mut group_movements: Vec<&ScaledTokenEvent<'a>> = scaled_events
                .iter()
                .filter(|ev| {
                    ev.user_address == user && ev.token_address == debt_v && ev.is_debt_movement()
                })
                .collect();
            group_movements.sort_by_key(|e| e.log_index);
            let scoped_movements: Vec<&ScaledTokenEvent<'a>> = group_movements
                .iter()
                .copied()
                .filter(|ev| scope.owns(ev.log_index, calls))
                .collect();
            if is_multi_liquidation && !group_movements.is_empty() {
                let movement_count = group_movements.len();
                let pattern = crate::updater::operations::LiquidationPattern::classify(
                    liquidation_count_for_asset,
                    movement_count,
                )
                .ok_or_else(|| {
                    unplaceable_movement_set(
                        group_movements[0],
                        movement_count,
                        liquidation_count_for_asset,
                    )
                })?;
                match pattern {
                    crate::updater::operations::LiquidationPattern::SeparateBurns => {
                        match scoped_movements.as_slice() {
                            [] => {}
                            [own] => {
                                if assigned_indices.contains(&own.log_index) {
                                    return Err(already_claimed_movement(own, scope.anchor()));
                                }
                                require_debt_movement_index(own)?;
                                movements.push(own);
                                assigned_indices.insert(own.log_index);
                            }
                            [first, ..] => {
                                return Err(ambiguous_scoped_movement(
                                    first,
                                    scoped_movements.len(),
                                    scope.anchor(),
                                ));
                            }
                        }
                    }
                    crate::updater::operations::LiquidationPattern::CombinedBurn
                    | crate::updater::operations::LiquidationPattern::Single => {
                        for ev in scoped_movements {
                            if assigned_indices.contains(&ev.log_index) {
                                continue;
                            }
                            require_debt_movement_index(ev)?;
                            movements.push(ev);
                            assigned_indices.insert(ev.log_index);
                        }
                    }
                }
            } else {
                for ev in scoped_movements {
                    if assigned_indices.contains(&ev.log_index) {
                        continue;
                    }
                    require_debt_movement_index(ev)?;
                    movements.push(ev);
                    assigned_indices.insert(ev.log_index);
                }
            }
        }
        Ok(movements)
    }

    /// Collect the collateral events this liquidation owns: the semantic
    /// collateral `Burn` (the user's debit) and the `BalanceTransfer` reports for
    /// this liquidation's collateral asset (the movement to the liquidator, or
    /// the protocol-fee move to the treasury).
    ///
    /// Ownership is two filters, and both are required. [`LiquidationCallScope`]
    /// bounds the scan to the call frame that emitted this liquidation's
    /// `LiquidationCall`, so two liquidations of the same user against the same
    /// collateral asset never see each other's legs. [`EventOwnership`] then
    /// excludes the zero-address
    /// companion reports (their delta belongs to the semantic event) and the
    /// index-less ERC20 reports (a liquidation movement is carried by the
    /// `Burn`/`Mint` and by the scaled `BalanceTransfer`). Nothing is written
    /// into the claim set: a report excluded here is excluded by its
    /// disposition, so this collector only *skips* logs an earlier operation
    /// already claimed.
    ///
    /// The debit slot is the `CollateralBurn` **or** the interest-exceeds
    /// `CollateralMint` (`value < balance_increase`): a liquidation whose
    /// seized collateral is smaller than the interest accrued since the
    /// position's last action is emitted as that net-burn `Mint`, never as a
    /// `Burn`.
    ///
    /// Returns the [`CollateralScan`]: the debit, the scaled transfer reports,
    /// and the tally that explains every candidate this liquidation did not
    /// collect. The tally rides the same walk, so a refusal can name the reason
    /// each in-window candidate was skipped without a second filter.
    pub(super) fn collect_collateral_events<'b>(
        user: Address,
        collateral_a_token_address: Address,
        scaled_events: &'b [ScaledTokenEvent<'a>],
        ownership: &EventOwnership,
        scope: &LiquidationCallScope,
        calls: &CallOwnership,
        assigned_indices: &HashSet<u64>,
    ) -> CollateralScan<'b, 'a>
    where
        'a: 'b,
    {
        let mut scan = CollateralScan {
            burn: None,
            transfers: Vec::new(),
            tally: CollateralScanTally::default(),
        };
        for ev in scaled_events {
            match Self::collateral_slot(
                ev,
                user,
                collateral_a_token_address,
                ownership,
                scope.owns(ev.log_index, calls),
                assigned_indices,
            ) {
                Ok(CollateralSlot::Debit) => {
                    scan.burn = Some(ev);
                    scan.tally.matched += 1;
                }
                Ok(CollateralSlot::Transfer) => {
                    scan.transfers.push(ev);
                    scan.tally.matched += 1;
                }
                Err(reason) => scan.tally.record(reason, ev.log_index),
            }
        }
        scan
    }

    /// The collateral slot one scaled event fills for this liquidation, or the
    /// one reason the scan skips it. The checks run in filter order — the call
    /// first, so `already claimed` only ever means claimed *inside* this call —
    /// and each candidate is refused, and counted, once.
    fn collateral_slot(
        ev: &ScaledTokenEvent<'_>,
        user: Address,
        collateral_a_token_address: Address,
        ownership: &EventOwnership,
        in_call: bool,
        assigned_indices: &HashSet<u64>,
    ) -> Result<CollateralSlot, CollateralSkip> {
        // The call is coarsest: a log emitted outside it is another liquidation's
        // leg whether or not it is already claimed, and saying "already claimed"
        // here would read as a starvation inside THIS call.
        if !in_call {
            return Err(CollateralSkip::OutsideCall);
        }
        if assigned_indices.contains(&ev.log_index) {
            return Err(CollateralSkip::AlreadyClaimed);
        }
        // Match collateral events only if they belong to this liquidation's
        // collateral asset (prevents incorrect matching when a user is
        // liquidated multiple times with different collateral assets).
        if ev.token_address != collateral_a_token_address {
            return Err(CollateralSkip::WrongToken);
        }
        match ownership
            .disposition(ev.log_index)
            .ok_or(CollateralSkip::WrongDisposition)?
        {
            EventDisposition::SemanticBurn => {
                if ev.event_type != ScaledTokenEventType::CollateralBurn {
                    return Err(CollateralSkip::WrongKind);
                }
                if ev.user_address != user {
                    return Err(CollateralSkip::WrongUser);
                }
                Ok(CollateralSlot::Debit)
            }
            EventDisposition::SemanticMint => {
                if ev.event_type != ScaledTokenEventType::CollateralMint {
                    return Err(CollateralSkip::WrongKind);
                }
                if ev.user_address != user {
                    return Err(CollateralSkip::WrongUser);
                }
                if ev.amount >= ev.balance_increase.unwrap_or_default() {
                    return Err(CollateralSkip::NotNetDebit);
                }
                Ok(CollateralSlot::Debit)
            }
            // The scaled report of a collateral movement is the only transfer
            // report a liquidation applies: the index-less ERC20 report of the
            // same movement is its mirror, and a companion report belongs to its
            // semantic event.
            EventDisposition::BalanceTransfer { .. } => {
                if ev.event_type != ScaledTokenEventType::CollateralTransfer {
                    return Err(CollateralSkip::WrongKind);
                }
                if ev.user_address != user {
                    return Err(CollateralSkip::WrongUser);
                }
                Ok(CollateralSlot::Transfer)
            }
            EventDisposition::StandaloneTransfer { .. }
            | EventDisposition::DuplicateCarrier { .. }
            | EventDisposition::Companion { .. } => Err(CollateralSkip::WrongDisposition),
        }
    }

    /// Build an `Operation { operation_type: Liquidation, ... }` (or
    /// `GhoLiquidation` if the debt asset is GHO). Coordinates:
    /// - `analyze_liquidation_scenarios` + `analyze_user_liquidation_count` (the
    ///   pre-analysis dicts over `all_events`).
    /// - `collect_debt_movements` (the `SINGLE/COMBINED_BURN/SEPARATE_BURNS` detection).
    /// - `collect_collateral_events` (the `collateral_burn` vs `collateral_transfers` split).
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Substrate`] if either the aToken or vToken sibling
    /// lookup fails.
    ///
    /// Returns [`ParseError::NoMatch`] when the liquidation owns no collateral
    /// event; its payload names the `LiquidationCall` anchor, the liquidation
    /// window, and the collateral scan's skip tally, so the refusal states its
    /// own cause.
    ///
    /// Returns [`ParseError::IllFormedEvent`] when
    /// [`Self::collect_debt_movements`] refuses one of the transaction's debt burns.
    #[expect(clippy::too_many_lines, clippy::too_many_arguments)] // 5-nested-branch fn — intrinsic; one arg per parse coordinate
    pub(super) fn create_liquidation_operation(
        &mut self,
        operation_id: u32,
        liquidation_event: &'a Log,
        scaled_events: &[ScaledTokenEvent<'a>],
        ownership: &EventOwnership,
        all_events: &[&'a Log],
        calls: Option<&CallOwnership>,
        assigned_indices: &mut HashSet<u64>,
    ) -> Result<Operation<'a>, ParseError> {
        let topics = liquidation_event.topics();
        let collateral_asset = Address::from_word(topics[1]);
        let debt_asset = Address::from_word(topics[2]);
        let user = Address::from_word(topics[3]);
        // Extract debtToCover from LiquidationCall event data (word 0). A
        // truncated payload has no debt word: refuse instead of defaulting to
        // a zero debt reduction.
        let debt_to_cover = liquidation_debt_to_cover(liquidation_event)?;
        let is_gho = self.gho_token_address == Some(debt_asset);
        let collateral_a_token_address =
            self.get_a_token_for_asset(collateral_asset)?
                .ok_or_else(|| {
                    ParseError::Substrate(format!(
                        "no aToken for collateral_asset {collateral_asset} in market {}",
                        self.market_id
                    ))
                })?;
        let debt_v_token_address = self.get_v_token_for_asset(debt_asset)?.ok_or_else(|| {
            ParseError::Substrate(format!(
                "no vToken for debt_asset {debt_asset} in market {}",
                self.market_id
            ))
        })?;
        // Pre-analyze liquidations to detect multi-liquidation scenarios.
        let liquidation_analysis = self.analyze_liquidation_scenarios(all_events)?;
        let user_liquidation_analysis =
            Self::analyze_user_liquidation_count(all_events, self.pool_address);
        let user_liquidation_count = user_liquidation_analysis.get(&user).copied().unwrap_or(1);
        // The call frame that emitted this liquidation's `LiquidationCall`
        // binds both its debt movements and its collateral legs. The receipt
        // cannot name that frame, so a parse without call evidence is refused
        // here rather than attributed by a log window (ADR-105 D2, D5).
        let this_log_index = log_idx_value(liquidation_event)?;
        let Some(calls) = calls else {
            return Err(ParseError::MissingCallEvidence {
                log_index: this_log_index,
            });
        };
        let scope = LiquidationCallScope::closing_at(this_log_index, calls).ok_or(
            ParseError::MissingCallEvidence {
                log_index: this_log_index,
            },
        )?;
        // Collect the group's debt movements (SINGLE/COMBINED_BURN/SEPARATE_BURNS
        // detection), bound to this liquidation's call frame.
        let debt_movements = Self::collect_debt_movements(
            user,
            Some(debt_v_token_address),
            scaled_events,
            assigned_indices,
            &liquidation_analysis,
            user_liquidation_count,
            &scope,
            calls,
        )?;
        let scan = Self::collect_collateral_events(
            user,
            collateral_a_token_address,
            scaled_events,
            ownership,
            &scope,
            calls,
            assigned_indices,
        );
        // A liquidation requires at least one collateral event.
        if scan.is_empty() {
            return Err(ParseError::NoMatch(scan.tally.refusal(user, &scope)));
        }
        let CollateralScan {
            burn: collateral_burn,
            transfers: collateral_transfers,
            ..
        } = scan;
        // Assemble scaled_token_events + balance_transfer_events. The debt
        // movements may be empty (a flash-loan liquidation, or a leg whose whole
        // repay was consumed by interest); a collateral burn may be absent when
        // the seized collateral is an interest-exceeds Mint or a transfer.
        let mut scaled_token_events: Vec<ScaledTokenEvent<'a>> = Vec::new();
        let mut balance_transfer_events: Vec<&'a Log> = Vec::new();
        if let Some(burn) = collateral_burn {
            scaled_token_events.push(clone_scaled_event(burn));
        }
        for movement in &debt_movements {
            scaled_token_events.push(clone_scaled_event(movement));
        }
        if !collateral_transfers.is_empty() {
            // Add all collateral transfers to scaled_token_events. Both
            // ERC20 Transfers (index=0) and BalanceTransfer events (index>0)
            // are collateral events that should be validated together.
            for transfer in &collateral_transfers {
                scaled_token_events.push(clone_scaled_event(transfer));
                // Track BalanceTransfer events separately so ERC20 Transfers
                // can use them for proper scaling during processing.
                let idx = transfer.index.unwrap_or(U256::ZERO);
                if !idx.is_zero() {
                    balance_transfer_events.push(transfer.log);
                }
            }
        }
        let op_type = if is_gho {
            OperationType::GhoLiquidation
        } else {
            OperationType::Liquidation
        };
        Ok(Operation {
            operation_id,
            operation_type: op_type,
            pool_revision: self.pool_revision,
            pool_event: Some(liquidation_event),
            scaled_events: scaled_token_events,
            transfer_events: Vec::new(),
            balance_transfer_events,
            minted_to_treasury_amount: None,
            debt_to_cover: Some(debt_to_cover),
            validation_errors: Vec::new(),
        })
    }
}

/// The event kind a debt-movement refusal names.
fn debt_movement_kind(ev: &ScaledTokenEvent<'_>) -> &'static str {
    match ev.event_type {
        ScaledTokenEventType::GhoDebtBurn => "GhoDebtBurn",
        ScaledTokenEventType::GhoDebtMint => "GhoDebtMint",
        ScaledTokenEventType::DebtMint => "DebtMint",
        _ => "DebtBurn",
    }
}

/// More debt movements than liquidation legs for one user and one debt asset:
/// the `SEPARATE_BURNS`/`COMBINED_BURN` classification has no answer, and the
/// movements past the leg count would be attributed to no liquidation.
fn unplaceable_movement_set(
    movement: &ScaledTokenEvent<'_>,
    movements: usize,
    liquidations: usize,
) -> ParseError {
    ParseError::IllFormedEvent {
        log_index: movement.log_index,
        event: debt_movement_kind(movement),
        detail: format!(
            "{movements} debt movements for {liquidations} liquidations of one user and one debt \
             asset: the SEPARATE_BURNS/COMBINED_BURN classification has no answer, and the \
             movements past the liquidation count would be collected for no liquidation"
        ),
    }
}

/// A `SEPARATE_BURNS` movement an earlier operation already claimed: the
/// movement/liquidation pairing would attribute one log to two operations.
fn already_claimed_movement(movement: &ScaledTokenEvent<'_>, anchor: u64) -> ParseError {
    ParseError::IllFormedEvent {
        log_index: movement.log_index,
        event: debt_movement_kind(movement),
        detail: format!(
            "the SEPARATE_BURNS movement in the call closed by LiquidationCall log {anchor} is \
             already claimed: the movement/liquidation pairing would attribute one log to two \
             operations"
        ),
    }
}

/// More than one asset-filtered movement sits in a `SEPARATE_BURNS` call frame,
/// so the frame cannot name the one report the classification requires.
fn ambiguous_scoped_movement(
    movement: &ScaledTokenEvent<'_>,
    movements: usize,
    anchor: u64,
) -> ParseError {
    ParseError::IllFormedEvent {
        log_index: movement.log_index,
        event: debt_movement_kind(movement),
        detail: format!(
            "{movements} debt movements sit in the call closed by LiquidationCall log {anchor}: \
             SEPARATE_BURNS requires one movement per liquidation frame"
        ),
    }
}

/// A debt movement states the ray-scale index it was emitted at; the protocol
/// never emits one without it, and zero is no index. The field feeds the
/// position math downstream, where a zero would surface as a position mismatch
/// long after this event, so the refusal is here, in every build.
fn require_debt_movement_index(ev: &ScaledTokenEvent<'_>) -> Result<(), ParseError> {
    match ev.index {
        Some(index) if !index.is_zero() => Ok(()),
        stated => Err(ParseError::IllFormedEvent {
            log_index: ev.log_index,
            event: debt_movement_kind(ev),
            detail: format!(
                "index is {}, and a debt movement always states the ray-scale index it was emitted at",
                stated.map_or_else(|| "absent".to_string(), |index| index.to_string())
            ),
        }),
    }
}
