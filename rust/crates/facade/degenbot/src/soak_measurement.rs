//! The concurrent soak's measurement vocabulary.
//!
//! Two acceptance clauses live in these types instead of in prose. A frame pass
//! drives only on the head a VALID observation named, so a failed observation
//! skips and classifies the pass instead of substituting a zero head; and a
//! latency sample exists only for a driven pass, so the reported sample count is
//! the valid driven-pass count.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::Duration;

/// The head one frame pass drives against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PassHead {
    /// A valid observation named this chain head; it is never zero.
    Observed(NonZeroU64),
    /// No usable head was available, so the pass was skipped for this reason.
    Skipped(String),
}

impl PassHead {
    /// Classify the chain head one observation named.
    ///
    /// Zero is not a head: the pass is skipped and classified rather than
    /// driven at head zero.
    #[must_use]
    pub(crate) fn observed(chain_head: i64) -> Self {
        u64::try_from(chain_head)
            .ok()
            .and_then(NonZeroU64::new)
            .map_or_else(
                || {
                    Self::Skipped(format!(
                        "the observation named no usable head ({chain_head})"
                    ))
                },
                Self::Observed,
            )
    }

    /// Skip the pass because the observation itself failed.
    #[must_use]
    pub(crate) fn skipped(reason: String) -> Self {
        Self::Skipped(reason)
    }
}

/// One lane's frame-pass record: exactly one latency sample per pass a valid
/// observation drove, and a classified count for every pass it could not.
#[derive(Debug, Default, Clone)]
pub(crate) struct FrameLedger {
    samples_ms: Vec<f64>,
    skipped: BTreeMap<String, usize>,
}

impl FrameLedger {
    /// Record a driven pass. The only path that adds a latency sample.
    pub(crate) fn record_driven(&mut self, elapsed: Duration) {
        self.samples_ms.push(elapsed.as_secs_f64() * 1000.0);
    }

    /// Record a skipped pass. Adds no latency sample.
    pub(crate) fn record_skipped(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// The valid driven-pass latency samples.
    #[must_use]
    pub(crate) fn samples(&self) -> &[f64] {
        &self.samples_ms
    }

    /// The valid driven-pass count: exactly the sample count.
    #[must_use]
    pub(crate) fn driven(&self) -> usize {
        self.samples_ms.len()
    }

    /// The passes skipped because no valid observation could drive them.
    #[must_use]
    pub(crate) fn skipped(&self) -> &BTreeMap<String, usize> {
        &self.skipped
    }

    /// The number of skipped passes.
    #[must_use]
    pub(crate) fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }
}

/// The stage records a trace emitted, and how many carried a zero head.
///
/// A zero head can only name a substituted failed observation, so the soak's
/// verdict requires a nonzero record count with zero zero-heads.
#[must_use]
/// Parse a JSONL trace through one decoder so every verdict helper shares the
/// same line rules.
pub(crate) fn parse_trace_events(trace: &str) -> Vec<serde_json::Value> {
    trace
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect()
}

pub(crate) fn stage_heads_from_events(events: &[serde_json::Value]) -> (usize, usize) {
    let mut records = 0;
    let mut zero = 0;
    for event in events {
        if event["kind"] != "stages" {
            continue;
        }
        records += 1;
        if event["head"].as_i64().unwrap_or(0) == 0 {
            zero += 1;
        }
    }
    (records, zero)
}

#[cfg(test)]
pub(crate) fn stage_heads(trace: &str) -> (usize, usize) {
    stage_heads_from_events(&parse_trace_events(trace))
}

#[cfg(test)]
mod tests {
    use super::{stage_heads, FrameLedger, PassHead};
    use std::time::Duration;

    #[test]
    fn a_failed_observation_skips_the_pass_and_never_becomes_a_zero_head() {
        let failed = PassHead::skipped(String::from("the chain observation could not be acquired"));
        assert!(matches!(
            failed,
            PassHead::Skipped(ref reason)
                if reason == "the chain observation could not be acquired"
        ));
        assert!(!matches!(PassHead::observed(0), PassHead::Observed(_)));
        assert!(!matches!(PassHead::observed(-1), PassHead::Observed(_)));
        assert!(matches!(
            PassHead::observed(18_351_073),
            PassHead::Observed(head) if head.get() == 18_351_073
        ));
    }

    #[test]
    fn the_latency_sample_count_equals_the_valid_driven_pass_count() {
        let mut ledger = FrameLedger::default();
        for _ in 0..3 {
            ledger.record_driven(Duration::from_millis(4));
        }
        ledger.record_skipped("the chain observation could not be acquired");
        ledger.record_skipped("the chain observation could not be acquired");

        assert_eq!(ledger.driven(), 3);
        assert_eq!(ledger.samples().len(), ledger.driven());
        assert_eq!(ledger.skipped_total(), 2);
        assert_eq!(
            ledger
                .skipped()
                .get("the chain observation could not be acquired"),
            Some(&2)
        );
    }

    #[test]
    fn a_stage_record_with_a_zero_head_is_detected() {
        let trace = concat!(
            r#"{"kind":"stages","head":18351073}"#,
            "\n",
            r#"{"kind":"stages","head":0}"#,
            "\n",
            r#"{"kind":"stages"}"#,
            "\n",
            r#"{"kind":"frame","hash":"0x01"}"#,
            "\n",
            "not json",
            "\n",
        );
        assert_eq!(stage_heads(trace), (3, 2));
        assert_eq!(stage_heads(""), (0, 0));
        assert_eq!(stage_heads(r#"{"kind":"stages","head":18351073}"#), (1, 0));
    }
}
