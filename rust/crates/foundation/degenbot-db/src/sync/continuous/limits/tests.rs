//! Acceptance for the typed evidence policy (ADR-111 D6): the prototype
//! defaults, the refusal of a zero bound, and the inclusive boundaries both caps
//! are judged against.

#![expect(clippy::unwrap_used)]

use super::{
    EvidenceLimitRefusal, EvidenceLimits, DEFAULT_MAX_EVIDENCE_BYTES,
    DEFAULT_MAX_UNFINALIZED_BLOCKS,
};

#[test]
fn the_prototype_defaults_are_256_unfinalized_blocks_and_256_mib() {
    assert_eq!(DEFAULT_MAX_UNFINALIZED_BLOCKS, 256);
    assert_eq!(DEFAULT_MAX_EVIDENCE_BYTES, 256 * 1024 * 1024);
    assert_eq!(
        EvidenceLimits::default(),
        EvidenceLimits::new(256, 256 * 1024 * 1024).unwrap(),
        "the default policy is the one an unconfigured run states"
    );
    assert_eq!(
        EvidenceLimits::DEFAULT.max_unfinalized_blocks(),
        DEFAULT_MAX_UNFINALIZED_BLOCKS
    );
    assert_eq!(
        EvidenceLimits::DEFAULT.max_evidence_bytes(),
        DEFAULT_MAX_EVIDENCE_BYTES
    );
}

#[test]
fn a_zero_bound_states_no_policy_and_is_refused() {
    assert_eq!(
        EvidenceLimits::new(0, 1),
        Err(EvidenceLimitRefusal::UnfinalizedBlocks)
    );
    assert_eq!(
        EvidenceLimits::new(1, 0),
        Err(EvidenceLimitRefusal::EvidenceBytes)
    );
    assert_eq!(
        EvidenceLimits::new(0, 0),
        Err(EvidenceLimitRefusal::UnfinalizedBlocks),
        "the block bound is named first"
    );
    assert_eq!(
        EvidenceLimits::new(1, 1).unwrap(),
        EvidenceLimits::new(1, 1).unwrap()
    );
}

#[test]
fn the_block_bound_admits_its_exact_limit_and_pauses_the_next_height() {
    let limits = EvidenceLimits::new(2, 1).unwrap();
    let finalized = 1_000;
    assert!(limits.admits_block(finalized, finalized));
    assert!(limits.admits_block(finalized + 1, finalized));
    assert!(
        limits.admits_block(finalized + 2, finalized),
        "the boundary itself is admitted"
    );
    assert!(
        !limits.admits_block(finalized + 3, finalized),
        "one block past the boundary pauses"
    );
    assert!(
        limits.admits_block(finalized - 1, finalized),
        "a terminal at or below the watermark carries no unfinalized block"
    );
}

#[test]
fn the_byte_bound_admits_its_exact_limit_and_pauses_the_next_byte() {
    let limits = EvidenceLimits::new(1, 4_096).unwrap();
    assert!(limits.admits_evidence_bytes(0));
    assert!(
        limits.admits_evidence_bytes(4_096),
        "the boundary is admitted"
    );
    assert!(!limits.admits_evidence_bytes(4_097));
}
