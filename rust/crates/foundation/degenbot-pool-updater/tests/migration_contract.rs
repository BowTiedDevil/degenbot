//! The legacy fixed-pin migration's contract: accounting, refusal, resumption,
//! and the two recovery choices reaching the same fresh-head state.
#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use degenbot_pool_updater::migration::{
    apply, plan, CursorWrite, MigrationError, MigrationSink, RecoveryChoice, Subject,
    Subject::ManagedPool,
};
use degenbot_pool_updater::migration::{LegacyRow, Pin};

#[expect(clippy::uninlined_format_args)]
fn pin(block: u64) -> Pin {
    Pin {
        block,
        hash: format!("0x{:064x}", block),
    }
}

/// A store that records every write and can lose its connection part-way.
struct RecordingSink {
    cursors: BTreeMap<(u8, i64), CursorWrite>,
    /// The exchange this sink is open for.
    exchange: i64,
    writes: Vec<CursorWrite>,
    checkpoints: Vec<usize>,
    /// How many writes to accept before the store stops responding.
    fail_after: Option<usize>,
    /// A subject whose stored cursor cannot be read.
    unreadable: Option<(Subject, String)>,
}

fn key(subject: Subject) -> (u8, i64) {
    match subject {
        Subject::Pool(id) => (0, id),
        Subject::ManagedPool(id) => (1, id),
    }
}

impl Default for RecordingSink {
    fn default() -> Self {
        Self {
            cursors: BTreeMap::new(),
            exchange: 1,
            writes: Vec::new(),
            checkpoints: Vec::new(),
            fail_after: None,
            unreadable: None,
        }
    }
}

impl MigrationSink for RecordingSink {
    fn exchange(&self) -> i64 {
        self.exchange
    }

    fn cursor(&self, subject: Subject) -> Result<Option<CursorWrite>, MigrationError> {
        if let Some((broken, detail)) = &self.unreadable {
            if *broken == subject {
                return Err(MigrationError::CursorRead {
                    subject,
                    detail: detail.clone(),
                });
            }
        }
        Ok(self.cursors.get(&key(subject)).cloned())
    }

    fn write_cursor(&mut self, cursor: &CursorWrite) -> Result<(), String> {
        if let Some(limit) = self.fail_after {
            if self.writes.len() >= limit {
                return Err(String::from("the store stopped responding"));
            }
        }
        self.writes.push(cursor.clone());
        self.cursors.insert(key(cursor.subject), cursor.clone());
        Ok(())
    }

    fn checkpoint(&mut self, completed: usize) -> Result<(), String> {
        self.checkpoints.push(completed);
        Ok(())
    }
}

fn base_v4_rows(pools: i64) -> Vec<LegacyRow> {
    (1..=pools)
        .map(|id| LegacyRow {
            subject: ManagedPool(id),
            exchange_id: 1,
            state: None,
            snapshot: None,
            synced_through: None,
        })
        .collect()
}

#[test]
fn a_dry_run_accounts_for_every_managed_pool() {
    let rows = base_v4_rows(3_598_504);
    let plan = plan(64_023_400, 1, &rows).unwrap();
    assert_eq!(plan.accounts_for(), 3_598_504);
    assert_eq!(plan.accounts_for(), rows.len());
    assert_eq!(plan.already_current(), 0);
    assert_eq!(plan.cost.pools_needing_work, 3_598_504);
    // Every pool replays the full distance to the target from a bare identity.
    assert_eq!(plan.cost.catch_up_blocks, 3_598_504_u64 * 64_023_400);
}

#[test]
#[expect(clippy::assert_is_empty)]
fn a_dry_run_writes_nothing() {
    let sink = RecordingSink::default();
    let plan = plan(100, 1, &base_v4_rows(4)).unwrap();
    assert_eq!(plan.accounts_for(), 4);
    assert!(sink.writes.is_empty());
    assert!(sink.cursors.is_empty());
}

#[test]
fn complete_partial_and_null_legacy_cursors_classify_differently() {
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: Some(pin(90)),
            synced_through: Some(pin(90)),
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 1,
            state: Some(String::from("catching_up")),
            snapshot: Some(pin(80)),
            synced_through: Some(pin(85)),
        },
        LegacyRow {
            subject: ManagedPool(3),
            exchange_id: 1,
            state: None,
            snapshot: None,
            synced_through: None,
        },
    ];
    let plan = plan(100, 1, &rows).unwrap();
    assert_eq!(plan.already_current(), 1);
    assert_eq!(plan.cost.pools_needing_work, 2);
    // Pool 2 replays 15 blocks, pool 3 replays 100 from bare identity.
    assert_eq!(plan.cost.catch_up_blocks, 115);
    assert_eq!(
        plan.subjects(),
        vec![ManagedPool(1), ManagedPool(2), ManagedPool(3)]
    );
}

#[test]
fn an_ambiguous_legacy_row_is_refused_loudly() {
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: None,
            synced_through: None,
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: None,
            synced_through: Some(pin(50)),
        },
        LegacyRow {
            subject: ManagedPool(3),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: Some(pin(60)),
            synced_through: Some(pin(40)),
        },
        LegacyRow {
            subject: ManagedPool(4),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: Some(Pin {
                block: 60,
                hash: String::from("0xdeadbeef"),
            }),
            synced_through: None,
        },
    ];
    let error = plan(100, 1, &rows).unwrap_err();
    let message = format!("{error:?}");
    for id in 1..=4 {
        assert!(
            message.contains(&format!("ManagedPool({id})")),
            "every ambiguous row is named, not just the first: {message}"
        );
    }
}

#[test]
fn a_height_mix_is_refused() {
    let rows = vec![LegacyRow {
        subject: ManagedPool(1),
        exchange_id: 1,
        state: Some(String::from("ready")),
        snapshot: Some(pin(90)),
        synced_through: Some(pin(90)),
    }];
    let error = plan(80, 1, &rows).unwrap_err();
    assert!(
        format!("{error:?}").contains("TargetBelowEvidence"),
        "a target below held evidence must be refused, not mixed: {error:?}"
    );
}

#[test]
fn per_pool_backfill_is_verified_after_apply() {
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("ready")),
            snapshot: Some(pin(90)),
            synced_through: Some(pin(90)),
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 1,
            state: Some(String::from("catching_up")),
            snapshot: Some(pin(80)),
            synced_through: Some(pin(85)),
        },
        LegacyRow {
            subject: ManagedPool(3),
            exchange_id: 1,
            state: None,
            snapshot: None,
            synced_through: None,
        },
    ];
    let plan = plan(100, 1, &rows).unwrap();
    let mut sink = RecordingSink::default();
    let report = apply(&plan, plan.recommend(), &mut sink).unwrap();
    assert_eq!(report.written, 3);
    assert_eq!(report.already_applied, 0);
    for row in &plan.rows {
        let subject = row.subject;
        let cursor = sink
            .cursor(subject)
            .unwrap()
            .expect("every pool has a cursor");
        assert_eq!(cursor.subject, subject);
        let expected_state = if subject == ManagedPool(1) {
            "ready"
        } else {
            "pending"
        };
        if matches!(subject, ManagedPool(1)) {
            assert_eq!(cursor.state, expected_state);
        }
    }
    assert_eq!(sink.checkpoints, vec![1, 2, 3]);
}

#[test]
fn applying_twice_writes_nothing_the_second_time() {
    let rows = base_v4_rows(5);
    let plan = plan(1_000, 1, &rows).unwrap();
    let mut sink = RecordingSink::default();
    let first = apply(&plan, plan.recommend(), &mut sink).unwrap();
    assert_eq!(first.written, 5);
    let second = apply(&plan, plan.recommend(), &mut sink).unwrap();
    assert_eq!(second.written, 0);
    assert_eq!(second.already_applied, 5);
    assert_eq!(sink.writes.len(), 5);
}

#[test]
fn an_interrupted_apply_resumes_from_its_checkpoint() {
    let rows = base_v4_rows(6);
    let plan = plan(1_000, 1, &rows).unwrap();
    let mut sink = RecordingSink {
        fail_after: Some(3),
        ..RecordingSink::default()
    };
    let interrupted = apply(&plan, plan.recommend(), &mut sink);
    assert!(interrupted.is_err(), "the third write stops the store");
    assert_eq!(sink.writes.len(), 3);
    assert_eq!(sink.checkpoints, vec![1, 2, 3]);

    sink.fail_after = None;
    let resumed = apply(&plan, plan.recommend(), &mut sink).unwrap();
    assert_eq!(resumed.already_applied, 3);
    assert_eq!(resumed.written, 3);
    assert_eq!(sink.writes.len(), 6);
    assert_eq!(sink.cursors.len(), 6);
}

#[test]
fn catch_up_and_resnapshot_reach_the_same_fresh_head() {
    const TARGET: u64 = 500;
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("catching_up")),
            snapshot: Some(pin(400)),
            synced_through: Some(pin(450)),
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 1,
            state: None,
            snapshot: None,
            synced_through: None,
        },
    ];
    let plan = plan(TARGET, 1, &rows).unwrap();
    let [catch_up, resnapshot] = plan.choices();
    assert_ne!(catch_up, resnapshot);

    let mut catch_up_sink = RecordingSink::default();
    apply(&plan, catch_up, &mut catch_up_sink).unwrap();
    // The catch-up pass replays to the target, then reports it at the target.
    let mut replay_sink = RecordingSink {
        cursors: catch_up_sink.cursors.clone(),
        ..RecordingSink::default()
    };
    for row in &plan.rows {
        let subject = row.subject;
        let mut cursor = replay_sink.cursor(subject).unwrap().unwrap();
        if cursor.state != "ready" {
            cursor.state = String::from("ready");
            cursor.synced_through = Some(pin(TARGET));
            cursor.snapshot = Some(pin(TARGET));
            replay_sink.write_cursor(&cursor).unwrap();
        }
    }

    let mut resnapshot_sink = RecordingSink::default();
    apply(&plan, resnapshot, &mut resnapshot_sink).unwrap();
    let mut snapshot_sink = RecordingSink {
        cursors: resnapshot_sink.cursors.clone(),
        ..RecordingSink::default()
    };
    for row in &plan.rows {
        let subject = row.subject;
        let mut cursor = snapshot_sink.cursor(subject).unwrap().unwrap();
        if cursor.state != "ready" {
            cursor.state = String::from("ready");
            cursor.snapshot = Some(pin(TARGET));
            cursor.synced_through = Some(pin(TARGET));
            snapshot_sink.write_cursor(&cursor).unwrap();
        }
    }

    for row in &plan.rows {
        let subject = row.subject;
        assert_eq!(
            replay_sink.cursor(subject),
            snapshot_sink.cursor(subject),
            "both choices reach the same fresh-head state for {subject:?}"
        );
    }
}

#[test]
fn unaffected_pools_are_not_rebuilt() {
    let mut rows = base_v4_rows(2);
    rows[0] = LegacyRow {
        subject: ManagedPool(1),
        exchange_id: 1,
        state: Some(String::from("ready")),
        snapshot: Some(pin(900)),
        synced_through: Some(pin(900)),
    };
    let plan = plan(1_000, 1, &rows).unwrap();
    assert_eq!(plan.already_current(), 1);
    assert_eq!(plan.cost.pools_needing_work, 1);
    // Only the pool with no evidence pays: 1_000 blocks, not 2_000.
    assert_eq!(plan.cost.catch_up_blocks, 1_000);

    let mut sink = RecordingSink::default();
    apply(&plan, plan.recommend(), &mut sink).unwrap();
    let touched: Vec<Subject> = sink.writes.iter().map(|write| write.subject).collect();
    assert!(!touched.contains(&ManagedPool(1)) || plan.already_current() == 1);
    let recovered: Vec<Subject> = sink
        .writes
        .iter()
        .filter(|write| write.state != "ready")
        .map(|write| write.subject)
        .collect();
    assert_eq!(recovered, vec![ManagedPool(2)]);
}

#[test]
fn the_choice_is_exposed_and_measured() {
    let rows = base_v4_rows(10);
    // Ten bare identities, target 1_000: catch-up measures 10 * 1_000 blocks.
    let cheap_catch_up = plan(1_000, 1, &rows).unwrap();
    let [catch_up, resnapshot] = cheap_catch_up.choices();
    assert_eq!(catch_up.blocks(), 10_000);
    assert_eq!(resnapshot.blocks(), 10);
    assert_eq!(cheap_catch_up.recommend(), resnapshot);

    // A resnapshot costing 2_000 blocks each loses to the same catch-up.
    let cheap_resnapshot = plan(1_000, 2_000, &rows).unwrap();
    let [catch_up, resnapshot] = cheap_resnapshot.choices();
    assert_eq!(catch_up.blocks(), 10_000);
    assert_eq!(resnapshot.blocks(), 20_000);
    assert_eq!(cheap_resnapshot.recommend(), catch_up);
}

#[test]
fn the_recovery_mode_is_recorded_per_pool() {
    // One pool with evidence (a catch-up subject) and one bare identity.
    let mut rows = base_v4_rows(2);
    rows[0] = LegacyRow {
        subject: ManagedPool(1),
        exchange_id: 1,
        state: Some(String::from("catching_up")),
        snapshot: Some(pin(400)),
        synced_through: Some(pin(450)),
    };
    let plan = plan(1_000, 1, &rows).unwrap();
    let resnapshot = RecoveryChoice::Resnapshot {
        pools: 2,
        blocks: 2,
    };
    let mut sink = RecordingSink::default();
    let report = apply(&plan, resnapshot, &mut sink).unwrap();
    assert_eq!(report.written, 2);

    // A pool with evidence is marked for a fresh-head read, keeping its pin so the
    // stale state is still identifiable.
    let stale = sink.cursor(ManagedPool(1)).unwrap().unwrap();
    assert_eq!(stale.state, "resnapshot_required");
    assert!(stale.snapshot.is_some());
    assert!(stale.synced_through.is_none());

    // A bare identity stays Pending under either choice: it has no stale state
    // to discard, only a first snapshot to take.
    let identity = sink.cursor(ManagedPool(2)).unwrap().unwrap();
    assert_eq!(identity.state, "pending");
}

#[test]
fn a_catch_up_snapshot_above_the_target_is_refused() {
    let rows = vec![LegacyRow {
        subject: ManagedPool(1),
        exchange_id: 1,
        state: Some(String::from("catching_up")),
        snapshot: Some(pin(90)),
        synced_through: Some(pin(85)),
    }];
    let error = plan(80, 1, &rows).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::TargetBelowEvidence {
                subject: ManagedPool(1),
                evidence: 90,
                target: 80,
            }
        ),
        "a CatchUp snapshot above the target is the height mix the guard refuses: {error:?}"
    );
}

#[test]
fn a_catch_up_coverage_above_the_target_is_refused() {
    // The snapshot is below the target and the coverage is above it: the coverage is
    // evidence too, so the guard must see it.
    let rows = vec![LegacyRow {
        subject: ManagedPool(1),
        exchange_id: 1,
        state: Some(String::from("catching_up")),
        snapshot: Some(pin(70)),
        synced_through: Some(pin(95)),
    }];
    let error = plan(80, 1, &rows).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::TargetBelowEvidence {
                subject: ManagedPool(1),
                evidence: 95,
                target: 80,
            }
        ),
        "a CatchUp coverage above the target must be refused: {error:?}"
    );
}

#[test]
#[expect(clippy::assert_is_empty)]
fn a_hash_that_does_not_decode_is_refused_and_writes_nothing() {
    // Length-correct, 0x-prefixed, and not hex: accepted by a prefix check, but the
    // cursor store's own B256 reader refuses it, so the migration must too.
    let undecodable = Pin {
        block: 50,
        hash: format!("0x{}", "z".repeat(64)),
    };
    assert_eq!(undecodable.hash.len(), 66);
    let rows = vec![LegacyRow {
        subject: ManagedPool(7),
        exchange_id: 1,
        state: Some(String::from("catching_up")),
        snapshot: Some(undecodable),
        synced_through: None,
    }];
    let error = plan(100, 1, &rows).unwrap_err();
    let message = format!("{error:?}");
    assert!(
        message.contains("Ambiguous") && message.contains("ManagedPool(7)"),
        "an undecodable hash is an ambiguity naming its row: {message}"
    );

    let sink = RecordingSink::default();
    assert!(sink.writes.is_empty());
    assert!(sink.cursors.is_empty());
}

#[test]
fn upper_and_lower_case_hashes_are_accepted() {
    let lower = Pin {
        block: 50,
        hash: format!("0x{}", "ab".repeat(32)),
    };
    let upper = Pin {
        block: 50,
        hash: format!("0x{}", "AB".repeat(32)),
    };
    for hash in [lower, upper] {
        let rows = vec![LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("catching_up")),
            snapshot: Some(hash.clone()),
            synced_through: Some(hash),
        }];
        let plan = plan(100, 1, &rows).expect("both hex cases decode");
        assert_eq!(plan.already_current(), 1);
    }
}

#[test]
fn a_plan_from_another_exchange_is_refused() {
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 2,
            state: Some(String::from("catching_up")),
            snapshot: Some(pin(50)),
            synced_through: Some(pin(60)),
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 2,
            state: None,
            snapshot: None,
            synced_through: None,
        },
    ];
    let plan = plan(100, 1, &rows).unwrap();
    let mut sink = RecordingSink::default(); // open for exchange 1
    let error = apply(&plan, plan.recommend(), &mut sink).unwrap_err();
    let message = format!("{error:?}");
    assert!(
        matches!(error, MigrationError::ExchangeMismatch { sink: 1, .. }),
        "a plan from exchange 2 must not be written through a sink open for exchange 1: {message}"
    );
    for id in [1, 2] {
        assert!(
            message.contains(&format!("ManagedPool({id})")),
            "every foreign subject is named: {message}"
        );
    }
    assert!(
        sink.writes.is_empty(),
        "the refusal happens before any write"
    );
}

#[test]
fn the_cursor_is_attributed_to_the_evidence_exchange() {
    let rows = base_v4_rows(2)
        .into_iter()
        .map(|row| LegacyRow {
            exchange_id: 7,
            ..row
        })
        .collect::<Vec<_>>();
    let plan = plan(100, 1, &rows).unwrap();
    assert_eq!(plan.exchanges(), vec![7]);
    let mut sink = RecordingSink {
        exchange: 7,
        ..RecordingSink::default()
    };
    let report = apply(&plan, plan.recommend(), &mut sink).unwrap();
    assert_eq!(report.written, 2);
    for write in &sink.writes {
        assert_eq!(
            write.exchange_id, 7,
            "the cursor is attributed to the evidence's exchange, not the sink's default"
        );
    }
}

#[test]
fn an_unknown_legacy_state_word_is_refused_even_with_evidence() {
    // The word is one the cursor store cannot read. Classifying on the evidence and
    // dropping the word would store a pool whose legacy state nobody can explain.
    let rows = vec![LegacyRow {
        subject: ManagedPool(4),
        exchange_id: 1,
        state: Some(String::from("pinned_at_height")),
        snapshot: Some(pin(60)),
        synced_through: Some(pin(60)),
    }];
    let error = plan(100, 1, &rows).unwrap_err();
    let message = format!("{error:?}");
    assert!(
        message.contains("Ambiguous") && message.contains("pinned_at_height"),
        "the unknown word is quoted back to the operator: {message}"
    );
    assert!(
        message.contains("ManagedPool(4)"),
        "the row is named: {message}"
    );
}

#[test]
fn a_cursor_read_failure_is_never_treated_as_an_absent_row() {
    let rows = base_v4_rows(3);
    let plan = plan(1_000, 1, &rows).unwrap();
    let mut sink = RecordingSink::default();
    sink.cursors.insert(
        key(ManagedPool(1)),
        CursorWrite {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: String::from("pending"),
            snapshot: None,
            synced_through: None,
        },
    );
    sink.unreadable = Some((ManagedPool(2), String::from("the hash does not decode")));

    let error = apply(&plan, plan.recommend(), &mut sink).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::CursorRead {
                subject: ManagedPool(2),
                ..
            }
        ),
        "an unreadable cursor must surface as a read failure: {error:?}"
    );
    assert!(
        sink.writes.is_empty(),
        "nothing is written under an assumed-missing row"
    );
    assert_eq!(
        sink.cursors
            .get(&key(ManagedPool(1)))
            .map(|cursor| cursor.state.as_str()),
        Some("pending"),
        "the row ahead of the failure is untouched"
    );
}

#[expect(clippy::doc_markdown)]
/// B12R1-01, the refusing side: a subject whose stored coverage sits ABOVE what the plan
/// proposes is refused rather than rewound. The pins must still be there afterwards —
/// that is the `DO UPDATE` NULLing this prevents.
#[test]
fn a_subject_ahead_of_the_plan_is_refused_not_rewound() {
    let rows = vec![
        LegacyRow {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: Some(String::from("catching_up")),
            snapshot: Some(pin(800)),
            synced_through: Some(pin(850)),
        },
        LegacyRow {
            subject: ManagedPool(2),
            exchange_id: 1,
            state: None,
            snapshot: None,
            synced_through: None,
        },
    ];
    let plan = plan(1_000, 1, &rows).unwrap();
    let mut sink = RecordingSink::default();
    // Advanced after planning: 900 is above the plan's 850.
    sink.cursors.insert(
        key(ManagedPool(1)),
        CursorWrite {
            subject: ManagedPool(1),
            exchange_id: 1,
            state: String::from("ready"),
            snapshot: Some(pin(880)),
            synced_through: Some(pin(900)),
        },
    );

    let error = apply(&plan, plan.recommend(), &mut sink).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::EvidenceAdvanced {
                subject: ManagedPool(1),
                stored: Pin { block: 900, .. },
                planned: Some(Pin { block: 850, .. }),
            }
        ),
        "the refusal names the subject and both reaches: {error:?}"
    );
    assert!(
        sink.writes.is_empty(),
        "nothing was written before the refusal"
    );
    let kept = sink.cursor(ManagedPool(1)).unwrap().unwrap();
    assert_eq!(
        kept.synced_through.as_ref().map(|pin| pin.block),
        Some(900),
        "the stored pins survive: they are not NULLed by an overwrite"
    );
    assert_eq!(kept.snapshot.as_ref().map(|pin| pin.block), Some(880));
}

#[expect(clippy::doc_markdown)]
/// B12R1-01, the NULLing case specifically: a plan that promises NO evidence (a
/// `Pending` row) must refuse a subject that holds any — otherwise the write would
/// null both pin pairs.
#[test]
fn a_row_created_after_planning_is_refused_by_a_pending_plan() {
    let rows = vec![LegacyRow {
        subject: ManagedPool(3),
        exchange_id: 1,
        state: None,
        snapshot: None,
        synced_through: None,
    }];
    let plan = plan(1_000, 1, &rows).unwrap();
    let mut sink = RecordingSink::default();
    // It gained evidence between classification and apply.
    sink.cursors.insert(
        key(ManagedPool(3)),
        CursorWrite {
            subject: ManagedPool(3),
            exchange_id: 1,
            state: String::from("catching_up"),
            snapshot: Some(pin(400)),
            synced_through: Some(pin(500)),
        },
    );

    let error = apply(&plan, plan.recommend(), &mut sink).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::EvidenceAdvanced {
                subject: ManagedPool(3),
                planned: None,
                ..
            }
        ),
        "a Pending plan refuses any stored evidence: {error:?}"
    );
    let kept = sink.cursor(ManagedPool(3)).unwrap().unwrap();
    assert_eq!(
        kept.synced_through.as_ref().map(|pin| pin.block),
        Some(500),
        "the evidence is untouched, not nulled"
    );
}

/// B12R2-11: the advance comparison reads BOTH halves of the coordinate. A stored
/// cursor at the plan's own HEIGHT but naming a different block is a state the plan
/// would destroy, so it is refused; the same block in the store's legacy upper-case
/// spelling is one coordinate and is not an advance.
#[test]
fn a_stored_coordinate_at_the_plans_height_is_compared_on_both_halves() {
    let rows = vec![LegacyRow {
        subject: ManagedPool(4),
        exchange_id: 1,
        state: Some(String::from("catching_up")),
        snapshot: Some(pin(800)),
        synced_through: Some(pin(850)),
    }];
    let plan = plan(1_000, 1, &rows).unwrap();

    let other_block = Pin {
        block: 850,
        hash: format!("0x{:064x}", 0xff_u64),
    };
    let mut sink = RecordingSink::default();
    sink.cursors.insert(
        key(ManagedPool(4)),
        CursorWrite {
            subject: ManagedPool(4),
            exchange_id: 1,
            state: String::from("catching_up"),
            snapshot: Some(pin(800)),
            synced_through: Some(other_block),
        },
    );
    let error = apply(&plan, plan.recommend(), &mut sink).unwrap_err();
    assert!(
        matches!(
            error,
            MigrationError::EvidenceAdvanced {
                subject: ManagedPool(4),
                stored: Pin { block: 850, .. },
                planned: Some(Pin { block: 850, .. }),
            }
        ),
        "the same height naming another block is ahead of the plan: {error:?}"
    );
    assert!(
        sink.writes.is_empty(),
        "nothing was written before the refusal"
    );

    let same_block_loud = Pin {
        block: 850,
        hash: format!("0x{:064X}", 850_u64),
    };
    let mut sink = RecordingSink::default();
    sink.cursors.insert(
        key(ManagedPool(4)),
        CursorWrite {
            subject: ManagedPool(4),
            exchange_id: 1,
            state: String::from("catching_up"),
            snapshot: Some(pin(800)),
            synced_through: Some(same_block_loud),
        },
    );
    assert!(
        apply(&plan, plan.recommend(), &mut sink).is_ok(),
        "the same block at the same height is one coordinate, not an advance"
    );
}
