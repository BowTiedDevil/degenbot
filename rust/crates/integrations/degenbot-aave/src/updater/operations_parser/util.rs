use crate::operations::TOKEN_AMOUNT_MATCH_TOLERANCE;

use super::{
    aave_event_decoder, address_to_checksum_string, Address, HashMap, HashSet, Log, ParseError,
    ScaledTokenEvent, ScaledTokenEventData, ScaledTokenEventType, U256,
};

pub(super) fn is_minted_to_treasury_log(log: &Log) -> bool {
    log.topics().first() == Some(&aave_event_decoder::AAVE_MINTED_TO_TREASURY_TOPIC)
}

/// Read the `logIndex` of a `Log` as a `u64`, refusing a log that carries
/// none: a missing index has no legal position and must never collide with
/// log 0.
///
/// # Errors
///
/// [`ParseError::MissingLogIndex`] when the log carries no `logIndex`.
pub(crate) fn log_idx_value(log: &Log) -> Result<u64, ParseError> {
    log.log_index.ok_or(ParseError::MissingLogIndex {
        emitter: log.address(),
    })
}

/// Convert an alloy `Address` to the EIP-55 checksummed hex string the
/// `erc20_tokens.address` / `aave_v3_users.address` VARCHAR(42) columns
/// store, matching the config path's `checksum()` (`config_dispatch.rs`).
/// Both write paths must store checksummed hex: the `SQLite` columns use
/// BINARY collation (case-sensitive), so a lowercase lookup against a
/// checksummed-seeded row would miss and create a duplicate.
pub(crate) fn addr_to_hex(addr: Address) -> String {
    address_to_checksum_string(&addr)
}

/// Parse a hex string (with or without `0x` prefix) to an alloy `Address`.
/// Returns `None` on malformed input.
pub(crate) fn parse_address(s: &str) -> Option<Address> {
    // One prefix rule: a second 0x is refused here rather than trimmed into
    // validity by the decoder underneath.
    let trimmed = degenbot_core::hex_utils::strip_hex_prefix(s).ok()?;
    if trimmed.len() != 40 {
        return None;
    }
    Address::parse_checksummed(s, None).ok().or_else(|| {
        // Fall back to case-insensitive parse (the DB-stored address may not
        // be EIP-55 checksum-encoded, so the strict `parse_checksummed` check
        // would fail; `Address::from_str` accepts the lowercase form).
        let bytes = alloy::hex::decode(trimmed).ok()?;
        if bytes.len() != 20 {
            return None;
        }
        let arr: [u8; 20] = bytes.try_into().ok()?;
        Some(Address::from(arr))
    })
}

pub(super) fn assigned_log_idx_for_event(assigned: &mut HashSet<u64>, ev: &ScaledTokenEvent<'_>) {
    assigned.insert(ev.log_index);
}

/// Clone a `ScaledTokenEvent` reference into an owned `ScaledTokenEvent` (the
/// `Operation.scaled_events` vec owns by-value; the source lifetime still
/// ties to the input `&[&Log]` slice — the `log: &'a Log` field is
/// preserved across the clone).
pub(super) fn clone_scaled_event<'a>(ev: &ScaledTokenEvent<'a>) -> ScaledTokenEvent<'a> {
    ScaledTokenEvent {
        log: ev.log,
        decoded: ev.decoded.clone(),
        event_type: ev.event_type,
        token_address: ev.token_address,
        user_address: ev.user_address,
        caller_address: ev.caller_address,
        from_address: ev.from_address,
        target_address: ev.target_address,
        amount: ev.amount,
        balance_increase: ev.balance_increase,
        index: ev.index,
        log_index: ev.log_index,
    }
}

/// Same as `clone_scaled_event`, taking a reference (used to alias-borrow).
pub(super) fn clone_scaled_event_from_ref<'a>(ev: &ScaledTokenEvent<'a>) -> ScaledTokenEvent<'a> {
    clone_scaled_event(ev)
}

/// The amount-match tolerance applied to a `u64`-magnitude comparison.
#[must_use]
pub fn amounts_match_with_tolerance(calculated: U256, expected: U256, tolerance: u64) -> bool {
    if calculated == expected {
        return true;
    }
    let tol = U256::from(tolerance);
    if calculated > expected {
        calculated - expected <= tol
    } else {
        expected - calculated <= tol
    }
}

/// Whether two transfer-report types describe the same balance movement: the
/// index-less ERC20 report of an aToken/vToken transfer and the index-bearing
/// `BalanceTransfer` report of the same movement.
#[must_use]
pub(super) fn are_compatible_transfer_types(
    ev1: ScaledTokenEventType,
    ev2: ScaledTokenEventType,
) -> bool {
    use ScaledTokenEventType::{
        CollateralTransfer, DebtTransfer, Erc20CollateralTransfer, Erc20DebtTransfer,
    };
    let collateral_pair = (CollateralTransfer, Erc20CollateralTransfer);
    let debt_pair = (DebtTransfer, Erc20DebtTransfer);
    (ev1, ev2) == collateral_pair
        || (ev1, ev2) == debt_pair
        || (ev2, ev1) == collateral_pair
        || (ev2, ev1) == debt_pair
}

/// Which semantic event a [`EventDisposition::Companion`] report mirrors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompanionSide {
    Mint,
    Burn,
}

/// The single ownership role of one decoded scaled-token log.
///
/// Aave reports one balance movement as up to two logs — the index-less ERC20
/// `Transfer` (underlying units) and the index-bearing `BalanceTransfer` (scaled
/// units) — and emits a zero-address `Transfer` companion for every semantic
/// `Mint`/`Burn`. [`EventOwnership::classify`] resolves those relations once,
/// before any `Operation` exists, so operation builders consume a decision
/// instead of re-deriving pairing rules at each call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EventDisposition {
    /// A `Mint`: the event itself carries its credit delta.
    SemanticMint,
    /// A `Burn`: the event itself carries its debit delta.
    SemanticBurn,
    /// A movement's index-less ERC20 `Transfer` report (underlying units), with
    /// the scaled `BalanceTransfer` report of the same movement when the token
    /// emitted one. This report is what a standalone
    /// `BalanceTransfer`/`StkAaveTransfer` operation carries.
    StandaloneTransfer { scaled_partner: Option<u64> },
    /// A movement's index-bearing `BalanceTransfer` report (scaled units), with
    /// the ERC20 `Transfer` report of the same movement when one was decoded.
    /// Never a standalone operation: the operation that owns the movement
    /// consumes this report (a liquidation fee transfer, or the scaling partner
    /// of the ERC20 carrier).
    BalanceTransfer { underpinned_by: Option<u64> },
    /// A repeated underlying-unit report of a movement route whose scaled
    /// report is already owned by the named carrier (the report's amount may
    /// differ from the carrier's). Typed benign ignore: only the first carrier
    /// can emit a standalone operation, and a duplicate never emits —
    /// regardless of whether the scaled report has been claimed yet.
    DuplicateCarrier { owner: u64 },
    /// A zero-address report whose delta is already carried by the named
    /// semantic event. Typed benign ignore: the log never becomes an operation
    /// and never becomes a transfer-operation companion.
    Companion { owner: u64, side: CompanionSide },
}

/// One transaction's per-log ownership decisions, keyed by log index.
#[derive(Debug, Default)]
pub(super) struct EventOwnership {
    dispositions: HashMap<u64, EventDisposition>,
}

impl EventOwnership {
    /// Classify every decoded log once. Events are ordered by log index here,
    /// at the owner of the ordering rule, so companion and pairing resolution
    /// is deterministic and stable whatever order the caller hands over:
    ///
    /// - companion assignment is injective: each zero-address report claims a
    ///   distinct semantic `Mint`/`Burn`, so two companions can never name the
    ///   same owner;
    /// - one scaled report pairs with exactly one carrier, and a repeated
    ///   underlying-unit report of an already-carried movement is a typed
    ///   duplicate, never a second carrier.
    ///
    /// Companion lookup scans the whole slice, not just earlier logs: Aave
    /// emits the companion `Transfer` before the `Mint`/`Burn` it reports.
    pub(super) fn classify(events: &[ScaledTokenEvent<'_>]) -> Result<Self, ParseError> {
        let mut ordered: Vec<&ScaledTokenEvent<'_>> = events.iter().collect();
        ordered.sort_by_key(|ev| ev.log_index);
        let mut dispositions: HashMap<u64, EventDisposition> = HashMap::with_capacity(events.len());
        // Semantic events already named as a report's owner — companion
        // assignment is injective, so a second companion needs its own owner.
        let mut claimed_semantic: HashSet<u64> = HashSet::new();
        // Non-companion transfer reports, in log order, awaiting movement pairing.
        let mut reports: Vec<&ScaledTokenEvent<'_>> = Vec::new();
        for ev in ordered.iter().copied() {
            match &ev.decoded {
                ScaledTokenEventData::Mint { .. } => {
                    dispositions.insert(ev.log_index, EventDisposition::SemanticMint);
                }
                ScaledTokenEventData::Burn { .. } => {
                    dispositions.insert(ev.log_index, EventDisposition::SemanticBurn);
                }
                ScaledTokenEventData::BalanceTransfer { .. }
                | ScaledTokenEventData::Transfer { .. } => {
                    let (from, to) = report_endpoints(ev)?;
                    if let Some((owner, side)) =
                        semantic_companion(ev, from, to, &ordered, &mut claimed_semantic)
                    {
                        dispositions
                            .insert(ev.log_index, EventDisposition::Companion { owner, side });
                    } else {
                        reports.push(ev);
                    }
                }
            }
        }
        // Pair each movement's underlying-unit report with its scaled report.
        // A scaled report belongs to exactly one carrier (first in log order),
        // so no movement is owned twice.
        let mut paired: HashSet<u64> = HashSet::new();
        // First carrier that owns a scaled report, keyed by the movement's
        // route identity: a repeated report over the same route is a duplicate
        // of that carrier even when its underlying amount differs, never a
        // second operation.
        let mut carried_movements: HashMap<MovementIdentity, u64> = HashMap::new();
        for report in &reports {
            if !is_underlying_report(report) {
                continue;
            }
            let (from, to) = report_endpoints(report)?;
            let find_partner = |predicate: &dyn Fn(&ScaledTokenEvent<'_>) -> bool| {
                reports.iter().copied().find(|other| {
                    is_scaled_report(other)
                        && !paired.contains(&other.log_index)
                        && other.token_address == report.token_address
                        && other.from_address == Some(from)
                        && other.target_address == Some(to)
                        && are_compatible_transfer_types(report.event_type, other.event_type)
                        && predicate(other)
                })
            };
            // Match the scaled amount converted through its liquidity index to
            // the underlying report's amount first; only fall back to an exact
            // raw equality when no conversion is available (synthetic fixtures
            // whose index is not a ray value).
            let partner = find_partner(&|other| scaled_amount_converts_to(other, report.amount))
                .or_else(|| find_partner(&|other| other.amount == report.amount));
            let Some(partner) = partner else {
                continue;
            };
            paired.insert(partner.log_index);
            dispositions.insert(
                report.log_index,
                EventDisposition::StandaloneTransfer {
                    scaled_partner: Some(partner.log_index),
                },
            );
            dispositions.insert(
                partner.log_index,
                EventDisposition::BalanceTransfer {
                    underpinned_by: Some(report.log_index),
                },
            );
            carried_movements
                .entry(movement_identity(report, from, to))
                .or_insert(report.log_index);
        }
        for report in reports {
            if dispositions.contains_key(&report.log_index) {
                continue;
            }
            let (from, to) = report_endpoints(report)?;
            let disposition = if is_scaled_report(report) {
                EventDisposition::BalanceTransfer {
                    underpinned_by: None,
                }
            } else if let Some(owner) = carried_movements.get(&movement_identity(report, from, to))
            {
                EventDisposition::DuplicateCarrier { owner: *owner }
            } else {
                EventDisposition::StandaloneTransfer {
                    scaled_partner: None,
                }
            };
            dispositions.insert(report.log_index, disposition);
        }
        Ok(Self { dispositions })
    }

    /// The log's disposition; `None` for a log outside the decoded set.
    pub(super) fn disposition(&self, log_index: u64) -> Option<EventDisposition> {
        self.dispositions.get(&log_index).copied()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.dispositions.len()
    }
}

/// Whether the scaled report's amount converts through its liquidity index to
/// the underlying report's amount (within the token-amount rounding tolerance).
fn scaled_amount_converts_to(ev: &ScaledTokenEvent<'_>, underlying_amount: U256) -> bool {
    let Some(index) = ev.index else {
        return false;
    };
    let Ok(converted) = crate::ray_mul_floor(ev.amount, index) else {
        return false;
    };
    amounts_match_with_tolerance(converted, underlying_amount, TOKEN_AMOUNT_MATCH_TOLERANCE)
}

/// The index-less ERC20 `Transfer` report of a balance movement.
fn is_underlying_report(ev: &ScaledTokenEvent<'_>) -> bool {
    matches!(ev.decoded, ScaledTokenEventData::Transfer { .. })
}

/// The index-bearing `BalanceTransfer` report of a balance movement.
fn is_scaled_report(ev: &ScaledTokenEvent<'_>) -> bool {
    matches!(ev.decoded, ScaledTokenEventData::BalanceTransfer { .. })
}

/// A balance movement's route identity: two underlying-unit reports over the
/// same token and endpoints name the same movement route. Amount is not part of
/// the identity — a duplicate report of one movement can differ in its reported
/// underlying amount, and collapsing it to a standalone carrier would emit an
/// unscaled operation beside the real scaled report.
type MovementIdentity = (Address, Address, Address);

/// The endpoints of a transfer report: both sides are decoded fields, never
/// defaulted — a report missing either side is an ill-formed event.
fn report_endpoints(ev: &ScaledTokenEvent<'_>) -> Result<(Address, Address), ParseError> {
    let Some(from) = ev.from_address else {
        return Err(ParseError::IllFormedEvent {
            log_index: ev.log_index,
            event: "ScaledTokenTransfer",
            detail: "transfer report carries no from_address".to_string(),
        });
    };
    let Some(to) = ev.target_address else {
        return Err(ParseError::IllFormedEvent {
            log_index: ev.log_index,
            event: "ScaledTokenTransfer",
            detail: "transfer report carries no target_address".to_string(),
        });
    };
    Ok((from, to))
}

/// The route identity of a transfer report.
fn movement_identity(ev: &ScaledTokenEvent<'_>, from: Address, to: Address) -> MovementIdentity {
    (ev.token_address, from, to)
}

/// The semantic `Mint`/`Burn` whose delta a zero-address report duplicates.
/// Each semantic event owns at most one companion — the claim set makes the
/// assignment injective — and match keys are the movement's token and user,
/// never its amount, so two same-valued movements stay independently owned.
fn semantic_companion(
    ev: &ScaledTokenEvent<'_>,
    from: Address,
    to: Address,
    events: &[&ScaledTokenEvent<'_>],
    claimed: &mut HashSet<u64>,
) -> Option<(u64, CompanionSide)> {
    if to == Address::ZERO {
        let burn = events.iter().copied().find(|other| {
            matches!(other.decoded, ScaledTokenEventData::Burn { .. })
                && !claimed.contains(&other.log_index)
                && other.user_address == from
                && other.token_address == ev.token_address
        })?;
        claimed.insert(burn.log_index);
        return Some((burn.log_index, CompanionSide::Burn));
    }
    if from == Address::ZERO {
        let mint = events.iter().copied().find(|other| {
            matches!(other.decoded, ScaledTokenEventData::Mint { .. })
                && !claimed.contains(&other.log_index)
                && other.user_address == to
                && other.token_address == ev.token_address
        })?;
        claimed.insert(mint.log_index);
        return Some((mint.log_index, CompanionSide::Mint));
    }
    None
}
