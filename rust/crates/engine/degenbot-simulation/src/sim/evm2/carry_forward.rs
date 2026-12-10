//! `carry_forward` — the ONE owner of the parent-linked carry-forward
//! transition: idempotence, the exact lineage classification, the carry, the
//! final-write policy, and the outcome.
//!
//! Two snapshot owners consume it: the full-clone control
//! ([`ReadHubCache`](super::read_hub::ReadHubCache), whose child copies the
//! parent's settled map) and the delta chain
//! ([`DeltaSnapshotCache`](super::delta_snapshot::DeltaSnapshotCache), whose
//! child links the parent's sealed node). They differ in the REPRESENTATION the
//! carry moves and in nothing else, so each supplies only
//! [`CarryStorage::build`] — seal the parent's settled chain into the child's
//! base and seed the child's final writes over it — while every decision lives
//! here.
//!
//! # The transition
//!
//! 1. IDEMPOTENCE: a child anchor that is already installed answers the
//!    installed handle with [`CarryOutcome::AlreadyCurrent`] and repeats no BAL
//!    work. The rule is one function ([`installed_at`]), asked twice by each
//!    owner: before the fetch, so a repeat costs no request, and under the
//!    installation hold, so a transition that installed the child while the list
//!    was in flight is still answered as the child it installed.
//! 2. LINEAGE: [`classify_link`] compares the installed anchor against the
//!    child's own header parent hash. Only a parent exactly one block below the
//!    child WITH a hash is verifiable; anything else refuses by name.
//! 3. THE CARRY: the parent chain is carried only when the lineage matched AND
//!    the child's list decoded. A refused lineage, an unreadable list, or both
//!    yield a COLD child that serves no parent values.
//! 4. THE WRITE POLICY: every final write of the decoded list is applied under
//!    [`apply_final_writes`] — an update of a key the snapshot answers, or a seed
//!    of an unknown key whose address is relevant. A cold child follows the same
//!    rule.
//! 5. THE OUTCOME: [`CarryOutcome::Carried`] or [`CarryOutcome::Cold`], with the
//!    applied writes and their counters beside it (see [`CarryRecord`]).
//!
//! # The write-coverage trust boundary
//!
//! A syntactically valid BAL from the trusted node is assumed COMPLETE for
//! writes. A write the list omits is undetectable here — the carried parent
//! value for that slot would outlive the block that changed it — so this is a
//! TRUST boundary, not a fallback path. Read omissions are safe: a slot no
//! source mentions stays dynamic and misses nothing.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256, U256};

use super::bal_prefetch::BalSkip;
use crate::sim::storage_memo::ReadAnchor;

/// One storage identity a final write names: one word of one account.
type Slot = (Address, U256);

/// Why a carry-forward refused to link the child to the installed parent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CarryRefusal {
    /// Nothing is installed, so there is no settled chain to carry.
    #[error("no parent anchor is installed, so there is no settled chain to carry")]
    NoParent,
    /// The installed parent is not exactly one block below the child: a gap, a
    /// backwards step, or a child at the parent's own height.
    #[error("the installed parent anchor is not exactly one block below the child")]
    NotConsecutive,
    /// The installed parent is number-only: its hash cannot be compared against
    /// the child's parent hash, so the link is unverifiable, never assumed.
    #[error(
        "the installed parent anchor is number-only, so the child's parent hash cannot be verified against it"
    )]
    ParentHashUnknown,
    /// The installed parent's hash is not the child's parent hash — a wrong
    /// hash, or a same-height reorg whose abandoned block the child still names.
    #[error("the installed parent anchor's hash is not the child's parent hash")]
    ParentHashMismatch,
}

impl CarryRefusal {
    /// The closed-vocabulary label this refusal reports.
    ///
    /// One label per VARIANT, so a diagnostic row can name the cause a caller's
    /// collapsed `lineage-refused` label deliberately hides: the label is the
    /// dispatch contract (a closed set a scrape and a metric share), while this
    /// vocabulary is the explanation of why the chain did not carry.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::NoParent => "no-parent",
            Self::NotConsecutive => "not-consecutive",
            Self::ParentHashUnknown => "parent-hash-unknown",
            Self::ParentHashMismatch => "parent-hash-mismatch",
        }
    }
}

/// What one parent-linked carry-forward advance did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarryOutcome {
    /// The child anchor was already installed: the same frame handed back, and
    /// no BAL work repeated.
    AlreadyCurrent,
    /// The settled parent chain was carried into the child snapshot and the
    /// child's final writes applied over it.
    Carried {
        /// Settled parent storage words carried into the child snapshot.
        carried_values: usize,
    },
    /// The child snapshot holds no parent values: the lineage refused, the BAL
    /// stage stepped aside, or both. The child's final writes may still be
    /// applied under the same relevance rule (they are the child's own
    /// post-block words); every other read follows the ordinary dynamic path.
    Cold {
        /// Why the chain was not carried; `None` when the lineage matched and
        /// the BAL stage is what stepped aside.
        lineage: Option<CarryRefusal>,
        /// Why the child's final writes were not read; `None` when the child's
        /// BAL decoded.
        bal: Option<BalSkip>,
    },
}

/// Classify the child→installed-parent link: carried only when the parent is
/// exactly one block below the child and its hash is the child's parent hash.
/// A number-only parent's hash is unknown, so the link is unverifiable rather
/// than matched.
#[must_use]
pub(crate) fn classify_link(
    parent: Option<&ReadAnchor>,
    child: ReadAnchor,
    child_parent_hash: B256,
) -> Option<CarryRefusal> {
    let Some(parent) = parent else {
        return Some(CarryRefusal::NoParent);
    };
    if parent.number().checked_add(1) != Some(child.number()) {
        return Some(CarryRefusal::NotConsecutive);
    }
    match parent.hash() {
        None => Some(CarryRefusal::ParentHashUnknown),
        Some(hash) if hash != child_parent_hash => Some(CarryRefusal::ParentHashMismatch),
        Some(_) => None,
    }
}

/// The handle installed at exactly `anchor`, cloned and nothing else — the
/// idempotence rule both owners ask before a fetch and again under the
/// installation hold.
#[must_use]
pub(crate) fn installed_at<F>(
    installed: Option<&(ReadAnchor, Arc<F>)>,
    anchor: ReadAnchor,
) -> Option<Arc<F>> {
    installed
        .filter(|(installed_anchor, _)| *installed_anchor == anchor)
        .map(|(_, frame)| Arc::clone(frame))
}

/// The identities one advance's unknown-slot writes may SEED, as MEMBERSHIP.
///
/// The write policy asks one question per BAL write — "is this write's address
/// relevant?" — and answers it with a hash probe, never a scan: a live head's
/// list carries on the order of 1.4 k writes and the session's set is bounded by
/// the whole path registry, so a linear `contains` would spend 10⁶–10⁷ address
/// comparisons on the apply path.
///
/// Two construction forms, ONE behaviour (pinned by
/// `the_set_and_slice_relevance_inputs_produce_an_identical_report`):
///
/// - [`Self::from_slice`] converts a caller's address list once, before any
///   write is examined — a per-fan-out derivation
///   ([`path_relevance_addresses`](crate::sim::prefetch::path_relevance_addresses)),
///   and the synchronous `advance_bal` callers;
/// - [`Self::from_set`] hands over a membership the caller already materialized
///   — the session's apply-time relevance, derived once per registry revision
///   (see [`HeadRelevanceSource`](super::bal_heads::HeadRelevanceSource)).
///
/// Relevance only ever gates SEEDING an unknown key: a write to a key the
/// snapshot still serves overwrites whatever the set says, and a skipped
/// write's read takes the ordinary dynamic path at the reader's own anchor. A
/// WIDER set therefore costs memory, never a value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelevanceSet {
    addresses: HashSet<Address>,
}

impl RelevanceSet {
    /// The membership `addresses` names — duplicates collapse, order is
    /// irrelevant (nothing downstream reads a sequence).
    #[must_use]
    pub fn from_slice(addresses: &[Address]) -> Self {
        Self {
            addresses: addresses.iter().copied().collect(),
        }
    }

    /// A membership the caller already materialized.
    #[must_use]
    pub fn from_set(addresses: HashSet<Address>) -> Self {
        Self { addresses }
    }

    /// Whether `address`'s unknown slots may seed.
    #[must_use]
    pub fn contains(&self, address: &Address) -> bool {
        self.addresses.contains(address)
    }

    /// How many identities the set names.
    #[must_use]
    pub fn len(&self) -> usize {
        self.addresses.len()
    }

    /// Whether the set names nothing — a session with no registered path and no
    /// settled identity (§4.5 of the design), which seeds nothing of its own.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty()
    }
}

impl FromIterator<Address> for RelevanceSet {
    fn from_iter<I: IntoIterator<Item = Address>>(addresses: I) -> Self {
        Self {
            addresses: addresses.into_iter().collect(),
        }
    }
}

/// What the write policy does with one final write of a decoded list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteDisposition {
    /// The snapshot answers the key: the write REPLACES it, whatever relevance
    /// says. A stale carried value outliving the block that changed it is the
    /// one outcome the carry must never produce, so relevance may add entries
    /// but never veto an update.
    Overwrite,
    /// The key is unknown and its address is relevant: the write seeds it.
    Seed,
    /// The key is unknown and its address is outside the relevance set: the
    /// write stays out of the snapshot — counted, never hidden — so a later read
    /// takes the ordinary dynamic path and unrelated mainnet state never
    /// accumulates.
    Skip,
}

impl WriteDisposition {
    /// The disposition these facts name — the policy's only write rule.
    #[must_use]
    pub(crate) const fn for_write(served: bool, relevant: bool) -> Self {
        match (served, relevant) {
            (true, _) => Self::Overwrite,
            (false, true) => Self::Seed,
            (false, false) => Self::Skip,
        }
    }
}

/// What one snapshot has for a write's identity — the policy's only
/// storage-specific input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WriteFacts {
    /// The snapshot ANSWERS the identity at its own anchor.
    pub served: bool,
    /// The snapshot still HOLDS the identity physically: `served` plus whatever
    /// a retention policy has expired (equal to `served` where nothing expires).
    pub held: bool,
}

/// The storage side of one final-write application: the two questions the write
/// policy asks of a snapshot.
///
/// One owner, one question per write: the policy decides WHETHER a write
/// applies ([`WriteDisposition`]) and the target decides what applying it costs
/// in its own representation (a memo insert, a delta value plus its recency
/// record).
pub(crate) trait WriteTarget {
    /// What this snapshot has for `key`.
    fn facts(&mut self, key: Slot) -> WriteFacts;

    /// Apply one final write under the disposition the policy decided.
    fn apply(&mut self, key: Slot, value: U256, disposition: WriteDisposition, facts: WriteFacts);
}

/// What one application of a child's final writes did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AppliedWrites {
    /// The identities applied, in list order.
    pub applied: Vec<(Address, U256)>,
    /// How many applied writes replaced a value the snapshot answered.
    pub overwritten: usize,
    /// Unknown-slot writes left unknown: address outside the relevance set.
    pub skipped: usize,
}

/// Apply one decoded list's final writes to `target` under the policy, in list
/// order: a write to a served key overwrites it, an unknown key seeds only when
/// its address is relevant, and anything else is left unknown and counted.
///
/// The order is the LIST's own: a write is never reordered by the relevance
/// set, so the applied record reads as the block's own change list.
pub(crate) fn apply_final_writes<T: WriteTarget>(
    final_writes: &[(Address, U256, U256)],
    relevance: &RelevanceSet,
    target: &mut T,
) -> AppliedWrites {
    let mut applied = AppliedWrites::default();
    for &(address, slot, value) in final_writes {
        let key = (address, slot);
        let facts = target.facts(key);
        let disposition = WriteDisposition::for_write(facts.served, relevance.contains(&address));
        if disposition == WriteDisposition::Skip {
            applied.skipped = applied.skipped.saturating_add(1);
            continue;
        }
        if disposition == WriteDisposition::Overwrite {
            applied.overwritten = applied.overwritten.saturating_add(1);
        }
        target.apply(key, value, disposition, facts);
        applied.applied.push(key);
    }
    applied
}

/// The child BAL a transition applies, as the policy sees it: the decoded final
/// writes in list order, the skip that made the list unreadable (which makes the
/// child cold), and the fetch and decode's own wall time.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PreparedList<'a> {
    /// The decoded final writes `(address, slot, value)`, in list order.
    pub final_writes: &'a [(Address, U256, U256)],
    /// Why the list could not be read; `None` when it decoded.
    pub bal: Option<&'a BalSkip>,
    /// Wall time of the fetch and the full decode.
    pub latency: Duration,
}

/// What building a child frame produced.
pub(crate) struct Built<F, D> {
    /// The child frame, ready to serve at the child's anchor.
    pub frame: F,
    /// Settled parent storage words the build carried; `0` on a cold child.
    pub carried_values: usize,
    /// Wall time of the carry (clone or seal), any separately reported sub-cost
    /// excluded.
    pub carry_time: Duration,
    /// The child's final writes applied under the policy.
    pub applied: AppliedWrites,
    /// Detail this representation reports beside the shared record.
    pub detail: D,
}

/// The storage-specific half of one transition — everything a consumer supplies.
pub(crate) trait CarryStorage {
    /// The snapshot handle a child generation serves.
    type Frame;

    /// Detail a build reports beside the shared record: a compaction fold for a
    /// chained representation, nothing for a full clone.
    type Detail: Default;

    /// Build the child frame at `anchor`: the child BAL's final writes applied
    /// under the shared write policy over `parent`'s settled chain when the
    /// carry linked, or over nothing on a cold child.
    fn build(
        &self,
        anchor: ReadAnchor,
        parent: Option<&Self::Frame>,
        final_writes: &[(Address, U256, U256)],
        relevance: &RelevanceSet,
    ) -> Built<Self::Frame, Self::Detail>;
}

/// One parent-linked advance's storage-independent record: the transition that
/// happened, what its writes did, where the time went, and the representation's
/// own detail.
pub(crate) struct CarryRecord<D> {
    /// The transition that happened.
    pub outcome: CarryOutcome,
    /// The child's final writes applied to the snapshot.
    pub applied: AppliedWrites,
    /// Wall time of the child BAL's fetch and full decode.
    pub bal_latency: Duration,
    /// Wall time of the carry.
    pub carry_time: Duration,
    /// The representation's own detail (a compaction fold, or nothing).
    pub detail: D,
}

impl<D: Default> CarryRecord<D> {
    /// The no-op record of a same-anchor repeat: no BAL work, no carry, no
    /// writes.
    fn already_current(bal_latency: Duration) -> Self {
        Self {
            outcome: CarryOutcome::AlreadyCurrent,
            applied: AppliedWrites::default(),
            bal_latency,
            carry_time: Duration::ZERO,
            detail: D::default(),
        }
    }
}

/// Perform one parent-linked carry-forward advance on `installed`: classify the
/// link, carry the settled parent chain when the lineage matched and the list
/// decoded, apply the child's final writes under the policy, and install the
/// child as the current anchor.
///
/// The caller holds the installation lock across this call, so the lineage check
/// and the anchor move are one transition: the build reads the SAME installed
/// parent the check validated, a reorg or a concurrent transition while the BAL
/// was in flight re-classifies against what is actually installed, and the
/// reported lineage can never disagree with the frame the values came from.
pub(crate) fn advance<S: CarryStorage>(
    storage: &S,
    installed: &mut Option<(ReadAnchor, Arc<S::Frame>)>,
    child: ReadAnchor,
    child_parent_hash: B256,
    relevance: &RelevanceSet,
    prepared: PreparedList<'_>,
) -> (Arc<S::Frame>, CarryRecord<S::Detail>) {
    let bal_latency = prepared.latency;

    // Idempotence precedes the transition, under the same hold: a same-anchor
    // call repeats no BAL work and hands back the installed frame.
    if let Some(frame) = installed_at(installed.as_ref(), child) {
        return (frame, CarryRecord::already_current(bal_latency));
    }

    let lineage = classify_link(
        installed.as_ref().map(|(anchor, _)| anchor),
        child,
        child_parent_hash,
    );
    let bal = prepared.bal.cloned();
    let linked = lineage.is_none() && bal.is_none();

    let parent = if linked {
        installed.as_ref().map(|(_, frame)| Arc::clone(frame))
    } else {
        None
    };
    let built = storage.build(child, parent.as_deref(), prepared.final_writes, relevance);

    let outcome = if linked {
        CarryOutcome::Carried {
            carried_values: built.carried_values,
        }
    } else {
        CarryOutcome::Cold { lineage, bal }
    };
    let frame = Arc::new(built.frame);
    *installed = Some((child, Arc::clone(&frame)));
    (
        frame,
        CarryRecord {
            outcome,
            applied: built.applied,
            bal_latency,
            carry_time: built.carry_time,
            detail: built.detail,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;

    const HEIGHT: u64 = 100;

    fn anchor(number: u64, tag: u8) -> ReadAnchor {
        ReadAnchor::identified(number, B256::new([tag; 32]))
    }

    fn address(tag: u8) -> Address {
        Address::new([tag; 20])
    }

    fn slot(index: u64) -> U256 {
        U256::from(index)
    }

    /// A snapshot frame: the words one generation serves.
    struct Frame {
        words: HashMap<Slot, U256>,
    }

    /// A frame's words as the write policy's target.
    struct FrameWrites<'a> {
        words: &'a mut HashMap<Slot, U256>,
    }

    impl WriteTarget for FrameWrites<'_> {
        fn facts(&mut self, key: Slot) -> WriteFacts {
            let held = self.words.contains_key(&key);
            WriteFacts { served: held, held }
        }

        fn apply(
            &mut self,
            key: Slot,
            value: U256,
            _disposition: WriteDisposition,
            _facts: WriteFacts,
        ) {
            self.words.insert(key, value);
        }
    }

    /// A storage that records what the transition asked of it.
    #[derive(Default)]
    struct Recorder {
        builds: Cell<usize>,
        carried_from: Cell<Option<usize>>,
    }

    impl CarryStorage for Recorder {
        type Frame = Frame;
        type Detail = ();

        fn build(
            &self,
            _anchor: ReadAnchor,
            parent: Option<&Frame>,
            final_writes: &[(Address, U256, U256)],
            relevance: &RelevanceSet,
        ) -> Built<Frame, ()> {
            self.builds.set(self.builds.get().saturating_add(1));
            self.carried_from
                .set(parent.map(|parent| parent.words.len()));
            let mut words = parent.map_or_else(HashMap::new, |parent| parent.words.clone());
            let carried_values = words.len();
            let applied = apply_final_writes(
                final_writes,
                relevance,
                &mut FrameWrites { words: &mut words },
            );
            Built {
                frame: Frame { words },
                carried_values,
                carry_time: Duration::ZERO,
                applied,
                detail: (),
            }
        }
    }

    fn prepared<'a>(
        final_writes: &'a [(Address, U256, U256)],
        bal: Option<&'a BalSkip>,
    ) -> PreparedList<'a> {
        PreparedList {
            final_writes,
            bal,
            latency: Duration::ZERO,
        }
    }

    /// One installed parent holding one settled word.
    fn installed_parent() -> (ReadAnchor, Arc<Frame>) {
        (
            anchor(HEIGHT, 0xa1),
            Arc::new(Frame {
                words: HashMap::from([((address(0x22), slot(3)), U256::from(7))]),
            }),
        )
    }

    /// One relevant write to a key nothing holds.
    fn relevant_write() -> [(Address, U256, U256); 1] {
        [(address(0x11), slot(1), U256::from(9))]
    }

    fn relevance() -> RelevanceSet {
        RelevanceSet::from_slice(&[address(0x11)])
    }

    /// The lineage rule: only a hashed parent exactly one block below the child
    /// is verifiable, and every other shape refuses by name.
    #[test]
    fn the_lineage_is_classified_only_for_a_hashed_parent_one_block_below() {
        let child = anchor(HEIGHT + 1, 0xb1);
        let parent_hash = B256::new([0xa1; 32]);

        assert_eq!(
            classify_link(None, child, parent_hash),
            Some(CarryRefusal::NoParent),
            "nothing installed is no parent"
        );
        assert_eq!(
            classify_link(Some(&anchor(HEIGHT, 0xa1)), child, parent_hash),
            None,
            "the hashed parent one block below with the child's parent hash links"
        );
        assert_eq!(
            classify_link(Some(&anchor(HEIGHT + 1, 0xa1)), child, parent_hash),
            Some(CarryRefusal::NotConsecutive),
            "a parent at the child's own height is not a link"
        );
        assert_eq!(
            classify_link(Some(&ReadAnchor::unresolved(HEIGHT)), child, parent_hash),
            Some(CarryRefusal::ParentHashUnknown),
            "a number-only parent cannot be verified"
        );
        assert_eq!(
            classify_link(Some(&anchor(HEIGHT, 0xcc)), child, parent_hash),
            Some(CarryRefusal::ParentHashMismatch),
            "a parent whose hash the child does not name is not a link"
        );
    }

    /// The write rule, in full: a served key overwrites whatever relevance says,
    /// an unknown key seeds only when its address is relevant, and everything
    /// else is skipped.
    #[test]
    fn the_write_policy_overwrites_every_served_key_and_seeds_only_relevant_new_ones() {
        assert_eq!(
            WriteDisposition::for_write(true, true),
            WriteDisposition::Overwrite
        );
        assert_eq!(
            WriteDisposition::for_write(true, false),
            WriteDisposition::Overwrite,
            "relevance may add entries but never veto an update"
        );
        assert_eq!(
            WriteDisposition::for_write(false, true),
            WriteDisposition::Seed
        );
        assert_eq!(
            WriteDisposition::for_write(false, false),
            WriteDisposition::Skip
        );
    }

    /// The applier walks the list in its own order, applies the served and the
    /// relevant-new writes, leaves the irrelevant unknown write out, and counts
    /// each one exactly once.
    #[test]
    fn the_applier_keeps_list_order_and_counts_every_write_once() {
        let writes = [
            (address(0x11), slot(1), U256::from(11)),
            (address(0x22), slot(3), U256::from(33)),
            (address(0x11), slot(2), U256::from(22)),
            (address(0x22), slot(4), U256::from(44)),
        ];
        let mut words: HashMap<Slot, U256> = HashMap::from([
            ((address(0x11), slot(1)), U256::from(1)),
            ((address(0x22), slot(3)), U256::from(3)),
        ]);

        let applied = apply_final_writes(
            &writes,
            &relevance(),
            &mut FrameWrites { words: &mut words },
        );

        assert_eq!(
            applied.applied,
            vec![
                (address(0x11), slot(1)),
                (address(0x22), slot(3)),
                (address(0x11), slot(2)),
            ],
            "the list's own order survives, with the skipped write left out"
        );
        assert_eq!(applied.overwritten, 2, "both served keys overwrote");
        assert_eq!(
            applied.skipped, 1,
            "the irrelevant unknown write was counted"
        );
        assert_eq!(words.len(), 3, "the skipped write joined nothing");
        assert_eq!(
            words.get(&(address(0x11), slot(1))),
            Some(&U256::from(11)),
            "a served key takes the block's final word"
        );
    }

    /// Only a matched lineage AND a decoded list carry: a skipped list, a refused
    /// lineage, and nothing installed all build a child over no parent, and the
    /// outcome names which of the two refused.
    #[test]
    fn only_a_matched_lineage_with_a_decoded_list_carries() {
        let writes = relevant_write();
        let skip = BalSkip::NoAnchorHash;
        let parent_hash = B256::new([0xa1; 32]);

        for (parent, handed, bal, carries) in [
            (true, parent_hash, None, true),
            (true, parent_hash, Some(&skip), false),
            (true, B256::new([0xcc; 32]), None, false),
            (false, parent_hash, None, false),
        ] {
            let storage = Recorder::default();
            let mut installed = if parent {
                Some(installed_parent())
            } else {
                None
            };
            let (frame, record) = advance(
                &storage,
                &mut installed,
                anchor(HEIGHT + 1, 0xb1),
                handed,
                &relevance(),
                prepared(&writes, bal),
            );

            assert_eq!(storage.builds.get(), 1, "one build per transition");
            assert_eq!(
                storage.carried_from.get(),
                if carries { Some(1) } else { None },
                "the build sees the parent exactly when the carry linked"
            );
            assert_eq!(
                matches!(record.outcome, CarryOutcome::Carried { carried_values: 1 }),
                carries,
                "the outcome is {record_outcome:?}",
                record_outcome = record.outcome
            );
            assert_eq!(
                frame.words.len(),
                if carries { 2 } else { 1 },
                "a carried child serves the parent's word plus its own write"
            );
            assert_eq!(
                record.applied.applied,
                vec![(address(0x11), slot(1))],
                "a cold child seeds the same relevant write"
            );
        }
    }

    /// A cold child names the BAL skip beside the lineage it also lacks.
    #[test]
    fn a_cold_child_reports_both_reasons_it_carried_nothing() {
        let storage = Recorder::default();
        let skip = BalSkip::NoAnchorHash;
        let mut installed = None;
        let (_, record) = advance(
            &storage,
            &mut installed,
            ReadAnchor::unresolved(HEIGHT + 1),
            B256::new([0xa1; 32]),
            &relevance(),
            prepared(&[], Some(&skip)),
        );

        assert_eq!(
            record.outcome,
            CarryOutcome::Cold {
                lineage: Some(CarryRefusal::NoParent),
                bal: Some(skip),
            },
            "both refusals are reported, never collapsed into one"
        );
    }

    /// A child anchor that is already installed answers the installed frame and
    /// builds nothing: the idempotence rule is the transition's, not a caller's.
    #[test]
    fn an_installed_child_is_answered_without_a_second_build() {
        let storage = Recorder::default();
        let mut installed = Some(installed_parent());
        let child = anchor(HEIGHT + 1, 0xb1);
        let writes = relevant_write();

        let (first, first_record) = advance(
            &storage,
            &mut installed,
            child,
            B256::new([0xa1; 32]),
            &relevance(),
            prepared(&writes, None),
        );
        let (repeat, repeat_record) = advance(
            &storage,
            &mut installed,
            child,
            B256::new([0xa1; 32]),
            &relevance(),
            prepared(&writes, None),
        );

        assert_eq!(
            first_record.outcome,
            CarryOutcome::Carried { carried_values: 1 },
            "the first advance carries"
        );
        assert_eq!(
            repeat_record.outcome,
            CarryOutcome::AlreadyCurrent,
            "the repeat is the same child"
        );
        assert_eq!(
            storage.builds.get(),
            1,
            "the repeat builds nothing and applies no writes again"
        );
        assert_eq!(
            repeat_record.applied,
            AppliedWrites::default(),
            "the repeat reports no writes"
        );
        assert!(
            Arc::ptr_eq(&first, &repeat),
            "the repeat hands back the installed frame"
        );
    }
}
