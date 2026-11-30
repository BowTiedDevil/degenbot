//! Acceptance for the typed continuous-evidence identities (ADR-111 D5/D6):
//! every storage value states a structural fact it can prove — a chain height,
//! a frame's parent height, a nonempty versioned encoding — and renders back into
//! the exact row it came from. Relational coverage, linked-chain reachability,
//! and commit atomicity are not these values' work.

#![expect(clippy::unwrap_used)]

use alloy::primitives::{B256, U256};
use degenbot_core::canonical_head::{ChainAnchor, ChainAnchorError};

use super::{
    BlockFrame, BranchCursor, CanonicalDeltaEncoding, CheckpointMetadata, CheckpointRecord,
    DeltaSequence, EvidenceError,
};

fn hash(value: u64) -> B256 {
    B256::from(U256::from(value).to_be_bytes::<32>())
}

fn rendered(value: B256) -> String {
    alloy::hex::encode_prefixed(value)
}

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(1, number, hash(number), hash(number - 1)).unwrap()
}

#[test]
fn branch_cursor_round_trips_through_its_row() {
    let cursor = BranchCursor::new(7, 1_000, hash(1_000)).unwrap();
    assert_eq!(cursor.market_id(), 7);
    assert_eq!(cursor.height(), 1_000);
    assert_eq!(cursor.hash(), hash(1_000));

    let (market_id, height, stored_hash) = cursor.to_columns();
    assert_eq!((market_id, height), (7, 1_000));
    assert_eq!(stored_hash, rendered(hash(1_000)));
    assert_eq!(
        BranchCursor::from_columns(market_id, height, &stored_hash).unwrap(),
        cursor
    );
}

#[test]
fn branch_cursor_height_is_a_nonnegative_sqlite_integer() {
    assert_eq!(BranchCursor::new(1, 0, hash(1)).unwrap().height(), 0);
    let largest = u64::try_from(i64::MAX).unwrap();
    assert_eq!(
        BranchCursor::new(1, largest, hash(1)).unwrap().height(),
        largest
    );
    assert!(matches!(
        BranchCursor::new(1, largest + 1, hash(1)),
        Err(EvidenceError::UnstorableColumn {
            field: "block height",
            ..
        })
    ));
    assert!(matches!(
        BranchCursor::from_columns(1, -1, &rendered(hash(1))),
        Err(EvidenceError::NegativeColumn {
            field: "block height",
            value: -1
        })
    ));
}

#[test]
fn branch_cursor_rejects_a_hash_that_is_not_one_0x_32_byte_value() {
    for malformed in [
        "0x00",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0xzz00000000000000000000000000000000000000000000000000000000000000",
        "",
    ] {
        assert!(
            matches!(
                BranchCursor::from_columns(1, 1, malformed),
                Err(EvidenceError::Hash { value, .. }) if value == malformed
            ),
            "{malformed:?} parsed as a 32-byte hash"
        );
    }
}

#[test]
fn delta_sequence_is_a_nonnegative_sqlite_integer() {
    assert_eq!(DeltaSequence::new(0).unwrap().get(), 0);
    assert_eq!(DeltaSequence::new(0).unwrap().column(), 0);
    let largest = u64::try_from(i64::MAX).unwrap();
    assert_eq!(DeltaSequence::new(largest).unwrap().column(), i64::MAX);
    assert!(matches!(
        DeltaSequence::new(largest + 1),
        Err(EvidenceError::UnstorableColumn {
            field: "delta sequence",
            ..
        })
    ));
    assert!(matches!(
        DeltaSequence::from_column(-1),
        Err(EvidenceError::NegativeColumn {
            field: "delta sequence",
            value: -1
        })
    ));
    assert_eq!(DeltaSequence::from_column(i64::MAX).unwrap().get(), largest);
}

#[test]
fn frame_derives_its_parent_identity_from_the_terminal_anchor() {
    let frame = BlockFrame::new(3, anchor(101)).unwrap();
    assert_eq!(frame.market_id(), 3);
    assert_eq!(frame.terminal(), anchor(101));
    assert_eq!(frame.parent_height(), 100);
    assert_eq!(frame.parent_hash(), hash(100));

    let (market_id, number, block_hash, parent_number, parent_hash) = frame.to_columns().unwrap();
    assert_eq!((market_id, number), (3, 101));
    assert_eq!(block_hash, rendered(hash(101)));
    assert_eq!(parent_number, 100);
    assert_eq!(parent_hash, rendered(hash(100)));
    assert_eq!(
        BlockFrame::from_columns(
            1,
            market_id,
            number,
            &block_hash,
            parent_number,
            &parent_hash
        )
        .unwrap(),
        frame
    );
}

#[test]
fn frame_refuses_a_terminal_block_with_no_parent_height() {
    let genesis = ChainAnchor::new(1, 0, hash(1), hash(2)).unwrap();
    assert!(matches!(
        BlockFrame::new(1, genesis),
        Err(EvidenceError::ParentHeight { terminal: 0 })
    ));
}

#[test]
fn frame_refuses_a_stored_parent_that_is_not_the_terminal_minus_one() {
    assert!(matches!(
        BlockFrame::from_columns(1, 1, 101, &rendered(hash(101)), 99, &rendered(hash(99))),
        Err(EvidenceError::ParentMismatch {
            terminal: 101,
            parent: 99
        })
    ));
    assert!(matches!(
        BlockFrame::from_columns(1, 1, 0, &rendered(hash(0)), -1, &rendered(hash(1))),
        Err(EvidenceError::NegativeColumn {
            field: "block height",
            ..
        } | EvidenceError::NegativeColumn {
            field: "parent block height",
            ..
        })
    ));
}

#[test]
fn frame_refuses_an_unstorable_height_and_a_malformed_identity_hash() {
    let too_high = u64::MAX;
    assert!(matches!(
        BlockFrame::new(1, anchor(too_high)),
        Err(EvidenceError::UnstorableColumn {
            field: "block height",
            ..
        })
    ));
    assert!(matches!(
        BlockFrame::from_columns(1, 1, 101, "0x11", 100, &rendered(hash(100))),
        Err(EvidenceError::Hash {
            field: "block hash",
            ..
        })
    ));
    assert!(matches!(
        BlockFrame::from_columns(1, 1, 101, &rendered(hash(101)), 100, "0x11"),
        Err(EvidenceError::Hash {
            field: "parent block hash",
            ..
        })
    ));
}

#[test]
fn frame_refuses_a_missing_anchor_member() {
    assert!(matches!(
        BlockFrame::from_columns(1, 1, 101, &rendered(hash(101)), 100, &rendered(B256::ZERO)),
        Err(EvidenceError::Anchor(ChainAnchorError::MissingParentHash))
    ));
    assert!(matches!(
        BlockFrame::from_columns(0, 1, 101, &rendered(hash(101)), 100, &rendered(hash(100))),
        Err(EvidenceError::Anchor(ChainAnchorError::MissingChainId))
    ));
}

#[test]
fn canonical_delta_encoding_requires_a_version_and_an_encoding() {
    let encoding = CanonicalDeltaEncoding::new("aave.canonical-delta/v1", "effect").unwrap();
    assert_eq!(encoding.encoding_version(), "aave.canonical-delta/v1");
    assert_eq!(encoding.delta_encoding(), "effect");
    assert!(matches!(
        CanonicalDeltaEncoding::new("", "effect"),
        Err(EvidenceError::EmptyEncoding {
            field: "encoding_version"
        })
    ));
    assert!(matches!(
        CanonicalDeltaEncoding::new("aave.canonical-delta/v1", ""),
        Err(EvidenceError::EmptyEncoding {
            field: "delta_encoding"
        })
    ));
}

#[test]
fn checkpoint_metadata_names_a_market_scoped_baseline_anchor() {
    let metadata = CheckpointMetadata::new(4, 100, hash(100), "aave.checkpoint/v1").unwrap();
    assert_eq!(metadata.market_id(), 4);
    assert_eq!(metadata.height(), 100);
    assert_eq!(metadata.hash(), hash(100));
    assert_eq!(metadata.encoding_version(), "aave.checkpoint/v1");
    assert_eq!(
        CheckpointMetadata::from_columns(4, 100, &rendered(hash(100)), "aave.checkpoint/v1")
            .unwrap(),
        metadata
    );
    assert!(matches!(
        CheckpointMetadata::new(4, 100, hash(100), ""),
        Err(EvidenceError::EmptyEncoding {
            field: "encoding_version"
        })
    ));
    assert!(matches!(
        CheckpointMetadata::from_columns(4, -1, &rendered(hash(100)), "aave.checkpoint/v1"),
        Err(EvidenceError::NegativeColumn {
            field: "block height",
            ..
        })
    ));
}

#[test]
fn checkpoint_record_round_trips_metadata_and_payload_through_one_row() {
    let metadata = CheckpointMetadata::new(4, 100, hash(100), "aave.checkpoint/v1").unwrap();
    let record = CheckpointRecord::new(metadata.clone(), "payload").unwrap();
    assert_eq!(record.metadata(), &metadata);
    assert_eq!(record.payload(), "payload");

    let (market_id, height, stored_hash, version, payload) = record.to_columns();
    assert_eq!((market_id, height), (4, 100));
    assert_eq!(stored_hash, rendered(hash(100)));
    assert_eq!(
        (version.as_str(), payload.as_str()),
        ("aave.checkpoint/v1", "payload")
    );
    assert_eq!(
        CheckpointRecord::from_columns(market_id, height, &stored_hash, &version, &payload)
            .unwrap(),
        record
    );
    assert!(matches!(
        CheckpointRecord::new(metadata, ""),
        Err(EvidenceError::EmptyEncoding {
            field: "checkpoint_payload"
        })
    ));
}
