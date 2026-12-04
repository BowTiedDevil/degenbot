//! The stopping policy's data and THE RULE's types (ADR-111 D1/D2/D4).
//!
//! The selector tests are the witness for the journal-free half of the rule: a
//! request above the watermark is capped, and no span the selector can mint ends
//! above it. The loop-level witness is
//! `continuous::tests::stopping::the_journal_free_loop_refuses_to_advance_above_the_watermark`.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use alloy::primitives::B256;
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_db::sync::BranchCursor;

use super::*;

const WATERMARK: u64 = 120;

fn watermark() -> FinalizedWatermark {
    FinalizedWatermark::observed(WATERMARK)
}

#[test]
fn an_update_resolves_now_against_the_head_the_run_observed_at_its_start() {
    let head = 200;
    assert_eq!(
        StoppingPolicy::update_now().stop_at(head),
        Some(ResolvedStop::at(head)),
        "'now' is the head the run observed at its start"
    );
    assert_eq!(
        StoppingPolicy::update_at(150).stop_at(head),
        Some(ResolvedStop::at(150)),
        "--to-block names another resolved target and nothing more"
    );
    assert_eq!(
        StoppingPolicy::sync().stop_at(head),
        None,
        "sync names no stop: the observed head bounds each pass, never the run"
    );
    assert!(StoppingPolicy::update_now().is_bounded());
    assert!(!StoppingPolicy::sync().is_bounded());

    assert_eq!(TargetSpec::Now.resolve(7), ResolvedStop::at(7));
    assert_eq!(TargetSpec::At(3).resolve(7), ResolvedStop::at(3));
    assert_eq!(ResolvedStop::at(3).block(), 3);
}

#[test]
fn a_journal_free_target_caps_a_request_above_the_watermark() {
    let capped = JournalFreeTarget::resolve(WATERMARK + 40, watermark());
    assert_eq!(
        capped.stop(),
        WATERMARK,
        "the journal-free phase may not walk past the watermark"
    );
    assert_eq!(capped.watermark(), watermark());
    assert!(
        capped.defers(WATERMARK + 40),
        "the follow phase owes the rest"
    );
    assert!(!capped.defers(WATERMARK - 1));

    let below = JournalFreeTarget::resolve(WATERMARK - 10, watermark());
    assert_eq!(below.stop(), WATERMARK - 10);
    assert!(!below.defers(WATERMARK - 10));
}

#[test]
fn no_journal_free_chunk_ends_above_the_watermark() {
    assert_eq!(
        JournalFreeChunk::new(WATERMARK, WATERMARK + 1, watermark()),
        None,
        "a span above the watermark has no journal-free name"
    );
    assert_eq!(
        JournalFreeChunk::new(WATERMARK + 1, WATERMARK + 1, watermark()),
        None
    );
    assert_eq!(
        JournalFreeChunk::new(10, 9, watermark()),
        None,
        "a span cannot end below its start"
    );
    let inside = JournalFreeChunk::new(WATERMARK - 3, WATERMARK, watermark()).unwrap();
    assert_eq!(
        (inside.start(), inside.end(), inside.blocks()),
        (WATERMARK - 3, WATERMARK, 4)
    );

    let target = JournalFreeTarget::resolve(u64::MAX, watermark());
    let mut start = WATERMARK - 5;
    let mut ends = Vec::new();
    while let Some(chunk) = journal_free_chunk(start, 2, target) {
        assert!(
            chunk.end() <= watermark().ceiling(),
            "a journal-free chunk ended above the watermark: {chunk:?}"
        );
        ends.push(chunk.end());
        start = chunk.end() + 1;
    }
    assert_eq!(
        ends,
        vec![WATERMARK - 4, WATERMARK - 2, WATERMARK],
        "the walk lands exactly on the watermark and stops there"
    );
    assert_eq!(
        journal_free_chunk(WATERMARK + 1, 2, target),
        None,
        "a start above the watermark admits no advance at all"
    );
}

#[test]
fn the_journal_free_selection_keeps_the_requested_width_below_the_watermark() {
    let target = JournalFreeTarget::resolve(WATERMARK, watermark());
    let chunk = journal_free_chunk(WATERMARK - 10, 4, target).unwrap();
    assert_eq!(
        (chunk.start(), chunk.end(), chunk.blocks()),
        (WATERMARK - 10, WATERMARK - 7, 4),
        "a width that fits below the stop is taken whole"
    );
    let last = journal_free_chunk(WATERMARK - 1, 4, target).unwrap();
    assert_eq!(
        (last.start(), last.end()),
        (WATERMARK - 1, WATERMARK),
        "a width that would pass the stop is cut at it"
    );
}

#[test]
fn a_follow_candidate_is_exactly_the_block_above_the_branch() {
    let hash = B256::repeat_byte(0x11);
    let branch = BranchCursor::new(1, WATERMARK + 6, hash).unwrap();
    let next = ChainAnchor::new(1, WATERMARK + 7, B256::repeat_byte(0x22), hash).unwrap();
    assert_eq!(
        FollowCandidate::next_after(branch, next).unwrap().anchor(),
        next
    );

    let skipped = ChainAnchor::new(1, WATERMARK + 8, B256::repeat_byte(0x33), hash).unwrap();
    let refusal = FollowCandidate::next_after(branch, skipped)
        .expect_err("a pass cannot skip the block whose evidence it owes");
    assert!(
        matches!(
            refusal,
            RunError::UnsequencedFollow {
                branch: 126,
                candidate: 128
            }
        ),
        "{refusal}"
    );
}
