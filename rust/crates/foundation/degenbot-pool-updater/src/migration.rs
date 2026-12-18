//! The explicit, dry-runnable migration of legacy fixed-pin rows into the
//! per-pool cursor store.
//!
//! A legacy database pinned every pool of an exchange at one block and kept no
//! per-pool evidence. The coordinator needs per-pool evidence, so the migration
//! classifies each managed pool, backfills what the legacy rows can prove, and
//! leaves the choice of recovery to the operator:
//!
//! - catching an old pool up replays the blocks between its coverage and the
//!   fresh head;
//! - resnapshotting it reads its state again at the fresh head.
//!
//! Both reach the same fresh-head state. [`MigrationPlan::choices`] measures both
//! and [`MigrationPlan::recommend`] returns the cheaper one, so the choice is
//! exposed rather than assumed.
//!
//! Evidence the migration cannot interpret is refused loudly: [`plan`] returns
//! every ambiguous row, never a guess, and nothing is written before the plan is
//! clean. Each row carries the exchange its evidence came from, and [`apply`]
//! refuses a plan whose rows disagree with the sink's exchange, so a cursor can
//! never be attributed to the wrong exchange by accident.

use alloy::primitives::B256;

pub mod adoption;

/// The legacy state words the cursor store accepts. Any other word is refused
/// rather than stored: a word the store cannot read is a fact the operator needs
/// to see, not a detail to drop.
const KNOWN_STATES: [&str; 5] = [
    "pending",
    "snapshotting",
    "catching_up",
    "ready",
    "resnapshot_required",
];

/// What one resnapshot is assumed to cost, in pool-blocks, when the two recovery
/// choices are measured against each other.
///
/// One block of replay per pool, i.e. a resnapshot costs as much as catching a single
/// pool up by one block. The unit is chosen so the two figures are comparable; it is
/// **not calibrated against a live node**, and `--resnapshot-unit` exists so an operator
/// can supply the measurement their own run produces.
pub const RESNAPSHOT_UNIT_BLOCKS: u64 = 1;

/// One half of a legacy cursor: the height and the identity of a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub block: u64,
    pub hash: String,
}

impl Pin {
    /// The block hash this pin names, parsed by the same `B256` reader the cursor
    /// store uses. A pin is only usable as evidence when that hash decodes: a bare
    /// height, or a length-correct string that is not hex, cannot be adopted
    /// (ADR-111 D4).
    fn parse_hash(&self) -> Result<B256, String> {
        self.hash.parse::<B256>().map_err(|_| {
            format!(
                "pin at {} names {hash:?}, which is not a block hash",
                self.block,
                hash = self.hash
            )
        })
    }
}

/// What a legacy row applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subject {
    Pool(i64),
    ManagedPool(i64),
}

/// One legacy row as the database holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyRow {
    pub subject: Subject,
    /// The exchange whose evidence this row is: carried so a cursor is attributed to
    /// the exchange the evidence came from, never to whichever sink is open.
    pub exchange_id: i64,
    /// The legacy cursor state word, absent when the pool has no cursor row.
    pub state: Option<String>,
    pub snapshot: Option<Pin>,
    pub synced_through: Option<Pin>,
}

/// What the migration will do with one pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// Snapshot and coverage name the same block: nothing to replay.
    Current { through: Pin },
    /// A snapshot exists and coverage may or may not: the pool catches up.
    CatchUp { snapshot: Pin, through: Option<Pin> },
    /// No evidence at all: the pool is Pending and needs its first snapshot.
    Pending,
}

/// One classified row, with the exchange its evidence came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedRow {
    pub subject: Subject,
    pub exchange_id: i64,
    pub disposition: Disposition,
}

/// The measured cost of each recovery choice, in pool-blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cost {
    /// Blocks replayed if every pool needing work catches up.
    pub catch_up_blocks: u64,
    /// Pools that need work under either choice.
    pub pools_needing_work: u64,
    /// The stated cost of one resnapshot, in pool-blocks.
    pub resnapshot_unit_blocks: u64,
}

/// A recovery choice with the measurement that justified it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryChoice {
    CatchUp { pools: u64, blocks: u64 },
    Resnapshot { pools: u64, blocks: u64 },
}

impl RecoveryChoice {
    /// The measured cost of this choice.
    #[must_use]
    pub const fn blocks(&self) -> u64 {
        match self {
            Self::CatchUp { blocks, .. } | Self::Resnapshot { blocks, .. } => *blocks,
        }
    }
}

/// The classification of every managed pool, and nothing written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationPlan {
    pub target: u64,
    pub rows: Vec<PlannedRow>,
    pub cost: Cost,
}

impl MigrationPlan {
    /// How many pools the plan accounts for.
    #[must_use]
    pub fn accounts_for(&self) -> usize {
        self.rows.len()
    }

    /// The subjects the plan accounts for, in plan order.
    #[must_use]
    pub fn subjects(&self) -> Vec<Subject> {
        self.rows.iter().map(|row| row.subject).collect()
    }

    /// The exchanges the plan's evidence came from.
    #[must_use]
    pub fn exchanges(&self) -> Vec<i64> {
        let mut exchanges: Vec<i64> = self.rows.iter().map(|row| row.exchange_id).collect();
        exchanges.sort_unstable();
        exchanges.dedup();
        exchanges
    }

    /// The pools that need no work at all.
    #[must_use]
    pub fn already_current(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row.disposition, Disposition::Current { .. }))
            .count()
    }

    /// Both recovery choices, measured.
    #[must_use]
    pub const fn choices(&self) -> [RecoveryChoice; 2] {
        [
            RecoveryChoice::CatchUp {
                pools: self.cost.pools_needing_work,
                blocks: self.cost.catch_up_blocks,
            },
            RecoveryChoice::Resnapshot {
                pools: self.cost.pools_needing_work,
                blocks: self
                    .cost
                    .pools_needing_work
                    .saturating_mul(self.cost.resnapshot_unit_blocks),
            },
        ]
    }

    /// The cheaper measured choice. Equal cost recommends catching up, which
    /// keeps the evidence the database already holds.
    #[must_use]
    pub fn recommend(&self) -> RecoveryChoice {
        let [catch_up, resnapshot] = self.choices();
        if resnapshot.blocks() < catch_up.blocks() {
            resnapshot
        } else {
            catch_up
        }
    }
}

/// Why a plan could not be produced, or a plan could not be applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationError {
    /// Legacy evidence the migration cannot interpret, one entry per row.
    Ambiguous { subjects: Vec<(Subject, String)> },
    /// The target head is below evidence the database already holds, which would
    /// mix heights.
    TargetBelowEvidence {
        subject: Subject,
        evidence: u64,
        target: u64,
    },
    /// The plan holds rows from another exchange than the sink is open for.
    ExchangeMismatch {
        sink: i64,
        subjects: Vec<(Subject, i64)>,
    },
    /// The stored cursor could not be read, so the row's state is unknown. This is
    /// deliberately NOT the same as an absent cursor: writing over an unreadable
    /// row would turn a decode or I/O failure into evidence loss.
    CursorRead { subject: Subject, detail: String },
    /// The stored cursor sits AHEAD of the plan: a writer advanced this subject between
    /// classification and apply, and overwriting would rewind committed evidence.
    /// Refused rather than mixed (the same posture `TargetBelowEvidence` takes).
    EvidenceAdvanced {
        subject: Subject,
        /// The stored coordinate that sits ahead: both halves, because the height
        /// alone cannot say which block the store recorded there.
        stored: Pin,
        /// The coordinate the plan would have written; `None` for a `Pending`
        /// row, which plans no evidence at all.
        planned: Option<Pin>,
    },
    /// The sink refused a write.
    Sink(String),
    /// The exchange carries legacy adoption state that migrate-pool-sync must
    /// refuse (ADR-119 W5).
    LegacyAdoptionState { exchange: i64, reason: String },
}

/// Classify every row without writing anything.
///
/// # Errors
///
/// [`MigrationError::Ambiguous`] when any row's evidence or state word cannot be
/// interpreted, and [`MigrationError::TargetBelowEvidence`] when the target head
/// is below evidence already held. Every offending row is named, not just the
/// first.
pub fn plan(
    target: u64,
    resnapshot_unit_blocks: u64,
    rows: &[LegacyRow],
) -> Result<MigrationPlan, MigrationError> {
    let mut ambiguous = Vec::new();
    let mut dispositions = Vec::with_capacity(rows.len());
    let mut catch_up_blocks = 0_u64;
    let mut needing_work = 0_u64;

    for row in rows {
        // Every evidence-bearing pin must sit at or below the target, whatever the
        // disposition: a snapshot is direct evidence, and a cursor written above the
        // target is the height mix this guard exists to refuse.
        let evidence = [row.snapshot.as_ref(), row.synced_through.as_ref()]
            .into_iter()
            .flatten()
            .map(|pin| pin.block)
            .max();
        if let Some(evidence) = evidence {
            if evidence > target {
                return Err(MigrationError::TargetBelowEvidence {
                    subject: row.subject,
                    evidence,
                    target,
                });
            }
        }

        match classify(row) {
            Ok(disposition) => {
                match &disposition {
                    Disposition::Current { .. } => {}
                    Disposition::CatchUp { snapshot, through } => {
                        needing_work += 1;
                        let from = through.as_ref().map_or(snapshot.block, |pin| pin.block);
                        catch_up_blocks =
                            catch_up_blocks.saturating_add(target.saturating_sub(from));
                    }
                    Disposition::Pending => {
                        needing_work += 1;
                        catch_up_blocks = catch_up_blocks.saturating_add(target);
                    }
                }
                dispositions.push(PlannedRow {
                    subject: row.subject,
                    exchange_id: row.exchange_id,
                    disposition,
                });
            }
            Err(reason) => ambiguous.push((row.subject, reason)),
        }
    }

    if !ambiguous.is_empty() {
        return Err(MigrationError::Ambiguous {
            subjects: ambiguous,
        });
    }

    Ok(MigrationPlan {
        target,
        rows: dispositions,
        cost: Cost {
            catch_up_blocks,
            pools_needing_work: needing_work,
            resnapshot_unit_blocks,
        },
    })
}

fn classify(row: &LegacyRow) -> Result<Disposition, String> {
    // A word the store cannot read is refused even beside evidence: dropping it and
    // classifying on the evidence alone loses a fact the operator may need.
    if let Some(word) = &row.state {
        if !KNOWN_STATES.contains(&word.as_str()) {
            return Err(format!(
                "legacy state word {word:?} is not one the cursor store reads; refusing rather than storing it"
            ));
        }
    }

    match (&row.snapshot, &row.synced_through) {
        (None, None) => {
            // `pending` is exactly this shape: an identity with no evidence yet,
            // which is what the migration itself writes. Any other word here is a
            // state claim the database cannot justify.
            match row.state.as_deref() {
                None | Some("pending") => Ok(Disposition::Pending),
                Some(other) => Err(format!(
                    "cursor state {other:?} with no snapshot and no coverage cannot be interpreted"
                )),
            }
        }
        (Some(snapshot), None) => {
            require_pin(snapshot)?;
            Ok(Disposition::CatchUp {
                snapshot: canonical(snapshot),
                through: None,
            })
        }
        (None, Some(through)) => {
            require_pin(through)?;
            Err(String::from(
                "coverage without a snapshot: the pool has no state to replay from",
            ))
        }
        (Some(snapshot), Some(through)) => {
            require_pin(snapshot)?;
            require_pin(through)?;
            if through.block < snapshot.block {
                return Err(format!(
                    "coverage at {} is below the snapshot at {}: the two describe different states",
                    through.block, snapshot.block
                ));
            }
            let snapshot = canonical(snapshot);
            let through = canonical(through);
            if through == snapshot {
                Ok(Disposition::Current { through })
            } else {
                Ok(Disposition::CatchUp {
                    snapshot,
                    through: Some(through),
                })
            }
        }
    }
}

fn require_pin(pin: &Pin) -> Result<(), String> {
    pin.parse_hash().map(|_| ())
}

/// The same pin with its hash in the canonical lower-case form, so an idempotence
/// check compares text the way the store writes it: an upper-case legacy hash and
/// the lower-case one the store returns name the same block.
fn canonical(pin: &Pin) -> Pin {
    Pin {
        block: pin.block,
        hash: pin.hash.to_ascii_lowercase(),
    }
}

/// Whether `stored` sits ahead of `planned`, compared on BOTH halves of the
/// coordinate: a greater height is ahead, and the same height naming a DIFFERENT block
/// is a state the plan cannot overwrite without discarding which block the store
/// recorded. The hashes compare case-insensitively, so a legacy upper-case hash and
/// the canonical lower-case one name the same block (see [`canonical`]).
fn coordinate_ahead(stored: &Pin, planned: &Pin) -> bool {
    stored.block > planned.block
        || (stored.block == planned.block && !stored.hash.eq_ignore_ascii_case(&planned.hash))
}

/// One cursor write the migration would make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorWrite {
    pub subject: Subject,
    pub exchange_id: i64,
    pub state: String,
    pub snapshot: Option<Pin>,
    pub synced_through: Option<Pin>,
}

/// The store the migration writes through. The database lane owns cursor
/// storage, so the migration is expressed against this port.
pub trait MigrationSink {
    /// The exchange this sink is open for. A plan from any other exchange is
    /// refused rather than written.
    fn exchange(&self) -> i64;
    /// The stored cursor for `subject`, or `Ok(None)` when the store genuinely
    /// holds none. A store that cannot read the row returns `Err`: an unreadable
    /// row and an absent row are different facts.
    #[expect(clippy::missing_errors_doc)]
    fn cursor(&self, subject: Subject) -> Result<Option<CursorWrite>, MigrationError>;
    #[expect(clippy::missing_errors_doc)]
    fn write_cursor(&mut self, cursor: &CursorWrite) -> Result<(), String>;
    #[expect(clippy::missing_errors_doc)]
    fn checkpoint(&mut self, completed: usize) -> Result<(), String>;
}

/// What an apply pass did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyReport {
    pub written: usize,
    /// Rows already in the state the migration wanted: an interrupted run resumes
    /// here instead of rewriting them.
    pub already_applied: usize,
}

/// Apply a plan under one recovery choice, in resumable batches.
///
/// Each pool is written only when the sink does not already hold the target
/// state, so an interrupted run resumes and a repeated run writes nothing.
///
/// # Errors
///
/// [`MigrationError::ExchangeMismatch`] when any row's evidence belongs to another
/// exchange than the sink is open for, [`MigrationError::CursorRead`] when a stored
/// cursor cannot be read, and [`MigrationError::Sink`] when the store refuses a
/// write.
pub fn apply(
    plan: &MigrationPlan,
    choice: RecoveryChoice,
    sink: &mut impl MigrationSink,
) -> Result<ApplyReport, MigrationError> {
    let exchange = sink.exchange();
    let foreign: Vec<(Subject, i64)> = plan
        .rows
        .iter()
        .filter(|row| row.exchange_id != exchange)
        .map(|row| (row.subject, row.exchange_id))
        .collect();
    if !foreign.is_empty() {
        return Err(MigrationError::ExchangeMismatch {
            sink: exchange,
            subjects: foreign,
        });
    }

    let resnapshot = matches!(choice, RecoveryChoice::Resnapshot { .. });
    let mut written = 0;
    let mut already_applied = 0;

    for row in &plan.rows {
        let target = match &row.disposition {
            Disposition::Current { through } => CursorWrite {
                subject: row.subject,
                exchange_id: row.exchange_id,
                state: String::from("ready"),
                snapshot: Some(through.clone()),
                synced_through: Some(through.clone()),
            },
            Disposition::Pending => CursorWrite {
                subject: row.subject,
                exchange_id: row.exchange_id,
                state: String::from("pending"),
                snapshot: None,
                synced_through: None,
            },
            Disposition::CatchUp { snapshot, through } => CursorWrite {
                subject: row.subject,
                exchange_id: row.exchange_id,
                state: if resnapshot {
                    String::from("resnapshot_required")
                } else {
                    String::from("catching_up")
                },
                snapshot: Some(snapshot.clone()),
                synced_through: if resnapshot { None } else { through.clone() },
            },
        };

        let stored = sink.cursor(row.subject)?;
        // A writer holding the projection fence between classification and apply can
        // advance this subject; overwriting would rewind committed evidence. Compare the
        // whole coordinate, never the count: a height alone cannot say which block the
        // store recorded there. "Pending" plans no evidence, so ANY stored evidence
        // is ahead of it.
        if let Some(existing) = &stored {
            let stored_reach = existing
                .synced_through
                .as_ref()
                .or(existing.snapshot.as_ref());
            let planned_reach = match &row.disposition {
                Disposition::Current { through } => Some(through),
                Disposition::CatchUp { snapshot, through } => {
                    Some(through.as_ref().unwrap_or(snapshot))
                }
                Disposition::Pending => None,
            };
            if let Some(stored_reach) = stored_reach {
                let advanced = match planned_reach {
                    Some(planned) => coordinate_ahead(stored_reach, planned),
                    None => true,
                };
                if advanced {
                    return Err(MigrationError::EvidenceAdvanced {
                        subject: row.subject,
                        stored: stored_reach.clone(),
                        planned: planned_reach.cloned(),
                    });
                }
            }
        }
        if stored.as_ref() == Some(&target) {
            already_applied += 1;
            continue;
        }
        sink.write_cursor(&target).map_err(MigrationError::Sink)?;
        written += 1;
        sink.checkpoint(written).map_err(MigrationError::Sink)?;
    }

    Ok(ApplyReport {
        written,
        already_applied,
    })
}
