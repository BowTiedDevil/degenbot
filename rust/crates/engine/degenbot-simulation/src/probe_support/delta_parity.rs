//! The delta-versus-full-clone parity replay: one scripted chain driven
//! through BOTH snapshot representations at once — the full-clone control
//! ([`ReadHubCache`]) and the parent-linked delta chain ([`DeltaSnapshotCache`])
//! — with every carry report field and every resolved value compared.
//!
//! The replay is the parity harness behind
//! `tests/bal_delta_snapshot.rs` and `bal_delta_snapshot_probe.rs`: the caller
//! supplies the chain (its stub answers the same words and the same raw lists
//! to both representations) and the blocks to advance; this module owns the
//! comparison, so "zero mismatches" means one place checked everything.

use std::collections::BTreeSet;
use std::fmt;

use alloy::primitives::{Address, B256, U256};

use crate::sim::evm2::bal_prefetch::BalSkip;
use crate::sim::evm2::delta_snapshot::{DeltaReport, DeltaSnapshotCache};
use crate::sim::evm2::read_hub::{CarryOutcome, CarryRefusal, CarryReport, ReadHub, ReadHubCache};
use crate::sim::ReadAnchor;
use degenbot_rpc::provider::AlloyProvider;

use super::real_coverage::{Key, RealCoverage};

/// One replayed generation: its anchor, the parent hash the advance is handed,
/// its relevance set, and the identities read there.
#[derive(Debug, Clone)]
pub struct ParityBlock {
    /// The generation's own anchor (number AND hash).
    pub anchor: ReadAnchor,
    /// The parent hash from the block's header — the lineage input.
    pub parent_hash: B256,
    /// The caller's relevance set for this generation.
    pub relevance: Vec<Address>,
    /// The identities resolved and compared at this generation.
    pub reads: Vec<Key>,
}

/// What the replay compared, how deep the delta chain walked, and where the
/// two representations disagreed.
#[derive(Debug, Default)]
pub struct ParityResult {
    /// Generations advanced through both representations.
    pub generations: usize,
    /// Values and report fields compared.
    pub comparisons: usize,
    /// Every disagreement, named by generation and identity.
    pub mismatches: Vec<String>,
    /// The delta side's walk depth per generation, for the depth-bound claim.
    pub delta_depths: Vec<u32>,
}

/// Drive `blocks` through both representations over one chain and compare
/// everything they expose: the carry reports field by field, the snapshot
/// entry counts, and every resolved value.
pub async fn replay(provider: &AlloyProvider, blocks: &[ParityBlock]) -> ParityResult {
    let control = ReadHubCache::new(provider);
    let delta = DeltaSnapshotCache::new(provider);
    let mut result = ParityResult::default();
    for block in blocks {
        let (hub, control_report) = control
            .advance_bal(block.anchor, block.parent_hash, &block.relevance)
            .await;
        let (delta_hub, delta_report) = delta
            .advance_bal(block.anchor, block.parent_hash, &block.relevance)
            .await;
        result.generations = result.generations.saturating_add(1);
        result.delta_depths.push(delta_hub.chain_depth());
        compare_reports(block, &control_report, &delta_report, &mut result);
        result.comparisons = result.comparisons.saturating_add(1);
        if hub.memoized_slots() != delta_hub.snapshot_len() {
            result.mismatches.push(format!(
                "block {}: snapshot entries control {} vs delta {}",
                block.anchor.number(),
                hub.memoized_slots(),
                delta_hub.snapshot_len()
            ));
        }
        let control_values = read_control(&hub, &block.reads).await;
        for (&(address, slot), control_value) in block.reads.iter().zip(&control_values) {
            let delta_value = delta_hub.read_storage(address, slot).await;
            result.comparisons = result.comparisons.saturating_add(1);
            let same = match (control_value, &delta_value) {
                (Ok(left), Ok(right)) => left == right,
                _ => false,
            };
            if !same {
                result.mismatches.push(format!(
                    "block {} {address}/{slot}: control {control_value:?} vs delta {delta_value:?}",
                    block.anchor.number()
                ));
            }
        }
    }
    result
}

/// The control's read shape: register every read, drain one round, await.
async fn read_control(hub: &ReadHub, reads: &[Key]) -> Vec<Result<U256, String>> {
    let futures: Vec<_> = reads
        .iter()
        .map(|&(address, slot)| hub.read_storage(address, slot))
        .collect();
    hub.drain_round().await;
    let mut values = Vec::new();
    for read in futures {
        values.push(read.await.map_err(|error| error.to_string()));
    }
    values
}

/// Compare the two reports field by field — the timing fields are the point
/// of the benchmark, never of parity.
///
/// Every field is compared as the value it is: the outcome through its own
/// [`PartialEq`] (both sides are a [`CarryOutcome`]), never through a rendered
/// string, so a payload difference is a mismatch even when two renderings agree.
fn compare_reports(
    block: &ParityBlock,
    control: &CarryReport,
    delta: &DeltaReport,
    result: &mut ParityResult,
) {
    if control.outcome != delta.outcome {
        note_mismatch(
            result,
            block,
            "outcome",
            &outcome_label(&control.outcome),
            &outcome_label(&delta.outcome),
        );
    }
    if control.writes != delta.writes {
        note_mismatch(result, block, "writes", &control.writes, &delta.writes);
    }
    result.comparisons = result.comparisons.saturating_add(2);
    if control.writes_overwritten != delta.writes_overwritten {
        note_mismatch(
            result,
            block,
            "writes_overwritten",
            &control.writes_overwritten,
            &delta.writes_overwritten,
        );
    }
    result.comparisons = result.comparisons.saturating_add(1);
    if control.writes_skipped != delta.writes_skipped {
        note_mismatch(
            result,
            block,
            "writes_skipped",
            &control.writes_skipped,
            &delta.writes_skipped,
        );
    }
    result.comparisons = result.comparisons.saturating_add(1);
}

/// Record one field's disagreement, named, with both TYPED values rendered for
/// the reader: the comparison that found it already ran on the values
/// themselves, so a rendering can never stand in for a comparison.
fn note_mismatch<T: fmt::Debug>(
    result: &mut ParityResult,
    block: &ParityBlock,
    field: &str,
    control: &T,
    delta: &T,
) {
    result.mismatches.push(format!(
        "block {} {field}: control {control:?} vs delta {delta:?}",
        block.anchor.number()
    ));
}

/// A carry outcome named variant by variant, with every payload parity must
/// agree on.
///
/// The match is exhaustive and names the payloads, so a renamed or added variant
/// is a build failure in the comparison itself rather than a quietly reworded
/// parity verdict.
fn outcome_label(outcome: &CarryOutcome) -> String {
    match outcome {
        CarryOutcome::AlreadyCurrent => "already-current".to_string(),
        CarryOutcome::Carried { carried_values } => format!("carried({carried_values})"),
        CarryOutcome::Cold { lineage, bal } => format!(
            "cold(lineage={}, bal={})",
            lineage.as_ref().map_or("-", CarryRefusal::label),
            bal.as_ref().map_or("-", BalSkip::label),
        ),
    }
}

/// Every identity the capture wrote anywhere in its stretch — the read set a
/// real-fixture replay compares.
#[must_use]
pub fn real_keys(real: &RealCoverage) -> BTreeSet<Key> {
    let mut keys = BTreeSet::new();
    for number in real.first()..=real.last() {
        keys.extend(real.writes_at(number).iter().copied());
    }
    keys
}

/// The real-fixture parity blocks: every captured block at its exact hash,
/// linked by its captured parent hash, reading every captured write identity
/// under the full tracked-address relevance set.
#[must_use]
pub fn real_parity_blocks(real: &RealCoverage, keys: &BTreeSet<Key>) -> Vec<ParityBlock> {
    let relevance: Vec<Address> = keys.iter().map(|(address, _)| *address).collect();
    (real.first()..=real.last())
        .map(|number| ParityBlock {
            anchor: ReadAnchor::identified(
                number,
                real.hash(number).expect("the capture names every block"),
            ),
            parent_hash: real
                .parent_hash(number)
                .expect("the capture links every block"),
            relevance: relevance.clone(),
            reads: keys.iter().copied().collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A control report carrying `outcome` and nothing else.
    fn control(outcome: CarryOutcome) -> CarryReport {
        CarryReport {
            outcome,
            writes: Vec::new(),
            writes_overwritten: 0,
            writes_skipped: 0,
            bal_latency: Duration::ZERO,
            clone_time: Duration::ZERO,
        }
    }

    /// A delta report carrying `outcome` and nothing else.
    fn delta(outcome: CarryOutcome) -> DeltaReport {
        DeltaReport {
            outcome,
            writes: Vec::new(),
            writes_overwritten: 0,
            writes_skipped: 0,
            bal_latency: Duration::ZERO,
            link_time: Duration::ZERO,
            compaction: None,
            held: 0,
            live: 0,
        }
    }

    fn block() -> ParityBlock {
        ParityBlock {
            anchor: ReadAnchor::identified(7, B256::ZERO),
            parent_hash: B256::ZERO,
            relevance: Vec::new(),
            reads: Vec::new(),
        }
    }

    /// A different variant is a mismatch, and the message names both outcomes by
    /// the label of the variant that produced them.
    #[test]
    fn distinct_outcomes_are_a_mismatch_named_by_variant() {
        let mut result = ParityResult::default();
        compare_reports(
            &block(),
            &control(CarryOutcome::AlreadyCurrent),
            &delta(CarryOutcome::Carried { carried_values: 3 }),
            &mut result,
        );
        assert_eq!(
            result.mismatches.len(),
            1,
            "one parity field disagrees: {:?}",
            result.mismatches
        );
        let mismatch = &result.mismatches[0];
        assert!(
            mismatch.contains("already-current"),
            "the message names the control variant: {mismatch}"
        );
        assert!(
            mismatch.contains("carried(3)"),
            "the message names the delta variant and its payload: {mismatch}"
        );
    }

    /// The same variant with a different payload is a mismatch too: the
    /// comparison reads the typed outcome, so a payload difference cannot hide
    /// behind a rendering the two sides share.
    #[test]
    fn one_variant_with_different_payloads_is_a_mismatch() {
        let mut result = ParityResult::default();
        compare_reports(
            &block(),
            &control(CarryOutcome::Carried { carried_values: 1 }),
            &delta(CarryOutcome::Carried { carried_values: 3 }),
            &mut result,
        );
        assert_eq!(result.mismatches.len(), 1);
        let mismatch = &result.mismatches[0];
        assert!(
            mismatch.contains("carried(1)") && mismatch.contains("carried(3)"),
            "the message carries both payloads: {mismatch}"
        );
    }

    /// The write list and both write counters are compared as VALUES: each
    /// difference is a mismatch named by its field, with no rendering standing
    /// in for the comparison.
    #[test]
    fn every_write_field_is_compared_as_a_value() {
        let writes = |value: u64| vec![(Address::repeat_byte(0xaa), U256::from(value))];

        let mut result = ParityResult::default();
        let mut control_report = control(CarryOutcome::AlreadyCurrent);
        control_report.writes = writes(1);
        let mut delta_report = delta(CarryOutcome::AlreadyCurrent);
        delta_report.writes = writes(2);
        compare_reports(&block(), &control_report, &delta_report, &mut result);
        assert_eq!(result.mismatches.len(), 1, "{:?}", result.mismatches);
        assert!(
            result.mismatches[0].contains("writes:"),
            "the mismatch names the writes field: {}",
            result.mismatches[0]
        );

        let mut result = ParityResult::default();
        let mut control_report = control(CarryOutcome::AlreadyCurrent);
        control_report.writes_overwritten = 1;
        let mut delta_report = delta(CarryOutcome::AlreadyCurrent);
        delta_report.writes_overwritten = 0;
        compare_reports(&block(), &control_report, &delta_report, &mut result);
        assert_eq!(result.mismatches.len(), 1, "{:?}", result.mismatches);
        assert!(
            result.mismatches[0].contains("writes_overwritten:"),
            "the mismatch names the overwritten counter: {}",
            result.mismatches[0]
        );

        let mut result = ParityResult::default();
        let mut control_report = control(CarryOutcome::AlreadyCurrent);
        control_report.writes_skipped = 0;
        let mut delta_report = delta(CarryOutcome::AlreadyCurrent);
        delta_report.writes_skipped = 3;
        compare_reports(&block(), &control_report, &delta_report, &mut result);
        assert_eq!(result.mismatches.len(), 1, "{:?}", result.mismatches);
        assert!(
            result.mismatches[0].contains("writes_skipped:"),
            "the mismatch names the skipped counter: {}",
            result.mismatches[0]
        );
    }

    /// Agreeing reports compare clean across every field.
    #[test]
    fn matching_reports_record_no_mismatch() {
        let mut result = ParityResult::default();
        let outcome = CarryOutcome::Cold {
            lineage: Some(CarryRefusal::NoParent),
            bal: Some(BalSkip::NoAnchorHash),
        };
        compare_reports(
            &block(),
            &control(outcome.clone()),
            &delta(outcome),
            &mut result,
        );
        assert!(result.mismatches.is_empty(), "{:?}", result.mismatches);
    }

    /// Every carry variant renders a parity label, payload included: the match is
    /// exhaustive, so a renamed or added variant breaks the build here instead of
    /// silently re-rendering a parity verdict.
    #[test]
    fn every_carry_variant_has_a_parity_label() {
        assert_eq!(
            outcome_label(&CarryOutcome::AlreadyCurrent),
            "already-current"
        );
        assert_eq!(
            outcome_label(&CarryOutcome::Carried { carried_values: 2 }),
            "carried(2)"
        );
        assert_eq!(
            outcome_label(&CarryOutcome::Cold {
                lineage: Some(CarryRefusal::NoParent),
                bal: None,
            }),
            "cold(lineage=no-parent, bal=-)"
        );
        assert_eq!(
            outcome_label(&CarryOutcome::Cold {
                lineage: None,
                bal: Some(BalSkip::Rpc("a transport failure".to_string())),
            }),
            "cold(lineage=-, bal=transport)"
        );
        assert_eq!(
            outcome_label(&CarryOutcome::Cold {
                lineage: None,
                bal: Some(BalSkip::Unsupported("neither method is served".to_string())),
            }),
            "cold(lineage=-, bal=unsupported)",
            "an endpoint without the method is not a failed request"
        );
    }
}
