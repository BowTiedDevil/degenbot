//! `SessionConsumer` — the `PyO3` seam over the core session consumer
//! (`degenbot_batch_executor::session`, ADR-093 D5/D6).
//!
//! The consume loop lives in the core: the block clock, the batch-work
//! derivation, the ordered lane enqueue, the loud-abort rule, the stall feed,
//! and the session close. This seam keeps only what a caller's frame owns —
//! argument extraction, the calling convention of an awaitable method, and the
//! exception mapping — so the cockpit drives the SAME loop the pure-Rust driver
//! drives (AGENTS.md: a driver shell translates, it does not co-implement).
//!
//! Two construction doors, one consumer type:
//!
//! - [`PySessionConsumer::scripted`] feeds a caller-supplied event sequence
//!   through the loop with no live pump. That is how the shared event-sequence
//!   oracle (`tests/standalone_parity/fixtures/session_consumption.json`)
//!   replays the SAME script the pure-Rust half replays.
//! - [`PySessionConsumer::new`] + [`PySessionConsumer::attach`] move the
//!   engine's ONE event hand-off into the consumer, so production cannot start
//!   without the attached-consumer proof the claim carries.
//!
//! The session moves (`resume`, `run`) are awaitables: the loop awaits a stream
//! and a driver close, both GIL-free for their whole body.

use std::sync::Arc;

use crate::bot::engine::PyArbEngine;
use crate::prelude::*;
use crate::rpc::async_provider::PyAsyncAlloyProvider;
use crate::simulation::batch::PyBatchExecutor;
use crate::simulation::dispatch::payload_row_from_dict;
use crate::submission::sim_pipeline::LEAF_FAILURE_PREFIX;
use degenbot_batch_executor::session::{
    simulated_path, AttachFailure, ConsumerErrorKind, ConsumerPolicy, ConsumerReport,
    FeeHistoryPolicy, SessionClock, SessionConsumer, SessionProgress,
};
use degenbot_bot::arb_engine::{
    BlockNotification, Heartbeat, ResultBatch, SessionEvent, SimulatedPathResult,
};
use degenbot_pools::solve::SolvePathResult;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::types::{PyAny, PyDict, PyList, PyTuple};
use pyo3::PyTypeInfo;

pyo3::create_exception!(
    _ffi,
    SessionConsumerError,
    PyRuntimeError,
    "A session consume-loop abort: a pipeline leaf failure, or a lifecycle\n\
     refusal. A leaf failure's message is the leaf's own detail under the shared\n\
     loud-abort prefix; a refusal (no attached session, a spent claim, the driver\n\
     refusing the move, or a second attach) is prefix-free and carries the\n\
     refusal's own text, because no leaf ran. `kind` is the core\n\
     `ConsumerErrorKind` classification (`None` for an adapter-local slot\n\
     refusal); `batch_index` is the batch whose pass failed and `report` the\n\
     counts the loop reached before it stopped (the typed consumer report)."
);

/// The consume loop's abort kinds on the Python surface — the core's
/// [`ConsumerErrorKind`] verbatim, so the shell re-classifies nothing.
///
// `hash` rides with `eq`: a kind crosses as a VALUE (`==`/`in`), never as a
// class-attribute singleton — the seam builds a fresh instance per error, so
// identity comparison silently answers "not this kind".
#[pyclass(
    name = "ConsumerErrorKind",
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "degenbot._ffi.simulation"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PyConsumerErrorKind {
    /// No session was ever attached: the consumer was never handed a hand-off.
    NoSession,
    /// The claim was already used: a spent claim starts nothing.
    ClaimSpent,
    /// The session's driver refused the move; the detail is the driver's text.
    DriverRefusedTheMove,
    /// A pipeline leaf ran and failed; the detail is the leaf's text.
    LeafFailure,
    /// A session was already attached: a second attach refuses replacement.
    AlreadyAttached,
}

impl From<ConsumerErrorKind> for PyConsumerErrorKind {
    fn from(kind: ConsumerErrorKind) -> Self {
        match kind {
            ConsumerErrorKind::NoSession => Self::NoSession,
            ConsumerErrorKind::ClaimSpent => Self::ClaimSpent,
            ConsumerErrorKind::DriverRefusedTheMove => Self::DriverRefusedTheMove,
            ConsumerErrorKind::LeafFailure => Self::LeafFailure,
            ConsumerErrorKind::AlreadyAttached => Self::AlreadyAttached,
        }
    }
}

/// The consume loop's counts, in the shape a caller reads.
#[derive(Clone, Copy, Debug, Default)]
struct ReportView {
    batches: u64,
    blocks: u64,
    stale_batches: u64,
    end_of_stream: u64,
    end: Option<&'static str>,
}

impl ReportView {
    /// Read one core report into the seam's view.
    fn of(report: &ConsumerReport) -> Self {
        Self {
            batches: report.batches,
            blocks: report.blocks,
            stale_batches: report.stale_batches,
            end_of_stream: report.end_of_stream,
            end: report
                .end
                .map(degenbot_batch_executor::session::ConsumerEnd::name),
        }
    }

    /// The view as the Python report dict.
    ///
    /// Owned (`Py<PyDict>`) rather than borrowed: the report crosses the
    /// awaitable's `Send` boundary, which a GIL-tied `Bound` cannot.
    fn to_py_dict(self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("batches", self.batches)?;
        dict.set_item("blocks", self.blocks)?;
        dict.set_item("stale_batches", self.stale_batches)?;
        dict.set_item("end_of_stream", self.end_of_stream)?;
        dict.set_item("end", self.end)?;
        Ok(dict.unbind())
    }
}

/// The consume loop's typed abort as the Python exception surface — the ONE
/// builder every refusal and failure raises.
///
/// The core's [`ConsumerErrorKind`] classifies the message and the shell never
/// re-classifies: a leaf failure maps under the shared loud-abort prefix with
/// the leaf's detail after it, while a refusal maps prefix-free, carrying the
/// refusal's own text — no leaf ran. `kind` carries the core's classification
/// (`None` only for an adapter-local slot refusal, which the core never
/// stamps), and `batch_index`/`report` ride as attributes on every shape, so a
/// caller reads typed facts instead of parsing the text.
fn abort_error(
    py: Python<'_>,
    kind: Option<ConsumerErrorKind>,
    detail: &str,
    batch_index: u64,
    report: ReportView,
) -> PyErr {
    let message = match kind {
        Some(ConsumerErrorKind::LeafFailure) => format!("{LEAF_FAILURE_PREFIX}{detail}"),
        Some(
            ConsumerErrorKind::NoSession
            | ConsumerErrorKind::ClaimSpent
            | ConsumerErrorKind::AlreadyAttached
            | ConsumerErrorKind::DriverRefusedTheMove,
        )
        | None => detail.to_owned(),
    };
    let Ok(instance) = SessionConsumerError::type_object(py).call1((message.clone(),)) else {
        // Building the typed instance is the whole point of the call; if the
        // type is not callable the plain error still carries the contract.
        return PyRuntimeError::new_err(message);
    };
    let kind_arg: Bound<'_, PyAny> = match kind {
        Some(kind) => match Bound::new(py, PyConsumerErrorKind::from(kind)) {
            Ok(member) => member.into_any(),
            Err(err) => return err,
        },
        None => py.None().into_bound(py),
    };
    if let Err(err) = instance.setattr("kind", kind_arg) {
        return err;
    }
    if let Err(err) = instance.setattr("batch_index", batch_index) {
        return err;
    }
    match report.to_py_dict(py) {
        Ok(report) => {
            if let Err(err) = instance.setattr("report", report) {
                return err;
            }
        }
        Err(err) => return err,
    }
    PyErr::from_value(instance)
}

/// Where the consumer reads its ordered events from.
///
/// The origin rides every slot move: `resume` takes the consumer out for its
/// await and restores it WITH the origin, so a scripted consumer refused
/// `resume` still consumes its script for the follow-on `run`.
enum EventOrigin {
    /// The `#[new]` door's placeholder: no stream has moved in yet.
    ///
    /// It guards the ATTACH transition only. An unattached `resume` / `run`
    /// stays the core's refusal (its own `unattached` constructor), so the
    /// shipped no-session message and its mapping path are unchanged.
    Pending,
    /// Production: the engine's one hand-off, moved in by `attach`.
    Attached,
    /// The oracle: a caller-supplied script, queued before the loop starts.
    Scripted(tokio::sync::mpsc::UnboundedReceiver<SessionEvent>),
}

/// A lifecycle move a caller asks the slot to make.
#[derive(Clone, Copy, Debug)]
enum SlotMove {
    /// The engine's hand-off moves in (`Pending -> Attached`).
    Attach,
    /// The claim's one use (`Fresh -> Running -> Fresh`).
    Resume,
    /// The consume loop (`Fresh -> Spent`, restored on a delegated refusal).
    Run,
}

impl SlotMove {
    /// The move's name, as a slot refusal spells it.
    fn name(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Resume => "resume",
            Self::Run => "run",
        }
    }

    /// Why the slot refuses this move, or `Ok` when it admits it.
    ///
    /// One reason per illegal pair, so no refusal borrows another's text.
    fn admit(self, slot: &ConsumerSlot) -> Result<(), &'static str> {
        match self {
            Self::Attach => match slot {
                ConsumerSlot::Fresh(_, EventOrigin::Scripted(_)) => {
                    Err("a scripted consumer cannot attach an engine hand-off")
                }
                // The second-attach rule is the CORE's shared legality rule
                // (`attach_admissible`): the slot guards only its own
                // lifecycle states here.
                ConsumerSlot::Fresh(_, _) => Ok(()),
                ConsumerSlot::Running(_) => Err("a move is already in flight"),
                ConsumerSlot::Spent => Err("a spent consumer cannot attach"),
            },
            Self::Resume => match slot {
                ConsumerSlot::Fresh(_, _) => Ok(()),
                ConsumerSlot::Running(_) => Err("a move is already in flight"),
                ConsumerSlot::Spent => Err("a spent consumer cannot resume"),
            },
            Self::Run => match slot {
                ConsumerSlot::Fresh(_, _) => Ok(()),
                ConsumerSlot::Running(_) => Err("a move is already in flight"),
                ConsumerSlot::Spent => Err("a spent consumer cannot run"),
            },
        }
    }
}

/// The consumer's lifecycle: the consumer and its event origin, one in-flight
/// move at a time, and nothing after the loop ran.
///
/// A refused move leaves the slot fresh, and the claim/attachment facts stay
/// core-owned: a delegated refusal (`resume` / `run` with no session, a spent
/// claim, a driver refusal) restores [`Self::Fresh`] with the origin it took, so
/// the caller may dispatch the follow-on move the core's own contract admits.
enum ConsumerSlot {
    /// The consumer may move; nothing is in flight.
    Fresh(SessionConsumer, EventOrigin),
    /// An awaitable holds the consumer. The origin stays behind, so the restore
    /// is origin-preserving and a concurrent move is refused instead of aliasing
    /// the loop.
    Running(EventOrigin),
    /// The consume loop ran: nothing moves again.
    Spent,
}

impl ConsumerSlot {
    /// The state a refusal message names.
    fn state(&self) -> &'static str {
        match self {
            Self::Fresh(_, EventOrigin::Pending) => "pending (no engine hand-off attached)",
            Self::Fresh(_, EventOrigin::Attached) => "attached",
            Self::Fresh(_, EventOrigin::Scripted(_)) => "scripted",
            Self::Running(_) => "running",
            Self::Spent => "spent",
        }
    }

    /// The refusal message for a move this slot cannot make: one message per
    /// illegal transition, naming the move and the state it found.
    ///
    /// Shell-local by construction: the core never models a slot transition,
    /// so the raise site stamps `kind=None` and the message never traverses the
    /// loud-abort mapping that prefixes a leaf failure. The message is built
    /// here and the typed error at the raise site, so the slot lock is never
    /// held across a GIL acquisition.
    fn refuse(&self, moved: SlotMove, why: &str) -> String {
        format!(
            "the session consumer slot refuses {}: it is {}; {why}",
            moved.name(),
            self.state()
        )
    }

    /// Take the consumer out for `resume`, leaving its origin behind in
    /// [`Self::Running`].
    ///
    /// A refused take leaves the slot untouched; the refusal is the message,
    /// typed into the shared exception at the caller's raise site.
    fn take_for_resume(&mut self) -> Result<SessionConsumer, String> {
        if let Err(why) = SlotMove::Resume.admit(self) {
            return Err(self.refuse(SlotMove::Resume, why));
        }
        let Self::Fresh(consumer, origin) = std::mem::replace(self, Self::Spent) else {
            unreachable!("the admission check just proved the slot fresh");
        };
        *self = Self::Running(origin);
        Ok(consumer)
    }

    /// Put `resume`'s consumer back, with the origin it left behind. An
    /// invariant breach preserves the slot's existing state and returns the
    /// refusal instead of silently leaving it spent with a misleading cause.
    ///
    /// # Errors
    ///
    /// The mismatch message when the slot was not `Running`.
    fn restore(&mut self, consumer: SessionConsumer) -> Result<(), String> {
        let held = std::mem::replace(self, Self::Spent);
        match held {
            Self::Running(origin) => {
                *self = Self::Fresh(consumer, origin);
                Ok(())
            }
            other => {
                let message = format!(
                    "the session consumer slot cannot restore a resume: it is {}, not running",
                    other.state()
                );
                *self = other;
                Err(message)
            }
        }
    }

    /// Take the consumer AND its origin for the terminal `run`.
    ///
    /// The loop reads the origin's receiver itself, so the origin cannot stay
    /// behind; the slot goes [`Self::Spent`] at dispatch (a concurrent or later
    /// move is refused as spent) and a delegated refusal restores the pair.
    fn take_for_run(&mut self) -> Result<(SessionConsumer, EventOrigin), String> {
        if let Err(why) = SlotMove::Run.admit(self) {
            return Err(self.refuse(SlotMove::Run, why));
        }
        let Self::Fresh(consumer, origin) = std::mem::replace(self, Self::Spent) else {
            unreachable!("the admission check just proved the slot fresh");
        };
        Ok((consumer, origin))
    }
}

/// The session consume loop (the core's `SessionConsumer`) plus its one
/// stream-activity heartbeat and progress view.
#[pyclass(name = "SessionConsumer", module = "degenbot._ffi.simulation")]
pub struct PySessionConsumer {
    slot: Arc<parking_lot::Mutex<ConsumerSlot>>,
    heartbeat: Heartbeat,
    progress: SessionProgress,
}

impl PySessionConsumer {
    /// Build the core consumer over one session executor and clock.
    fn build(
        executor: &PyBatchExecutor,
        origin: EventOrigin,
        allow_quiet_end: bool,
        fee_history: Option<FeeHistoryPolicy>,
    ) -> Self {
        let heartbeat = Heartbeat::new();
        let progress = SessionProgress::new();
        let policy = ConsumerPolicy {
            allow_quiet_end,
            heartbeat: Some(heartbeat.clone()),
            progress: progress.clone(),
        };
        let mut clock = SessionClock::new(executor.dispatcher_arc())
            .with_suppression(executor.suppression_arc());
        if let Some(fee_history) = fee_history {
            clock = clock.with_fee_history(fee_history);
        }
        let consumer = SessionConsumer::new(executor.executor_arc(), clock, policy);
        Self {
            slot: Arc::new(parking_lot::Mutex::new(ConsumerSlot::Fresh(
                consumer, origin,
            ))),
            heartbeat,
            progress,
        }
    }

    /// The advisory fee-history sample the session records per accepted header.
    fn fee_history(
        provider: Option<&PyAsyncAlloyProvider>,
        block_count: u64,
    ) -> PyResult<Option<FeeHistoryPolicy>> {
        match provider {
            Some(provider) => Ok(Some(FeeHistoryPolicy {
                provider: provider.provider_arc(),
                block_count,
                percentiles: Self::core_percentiles()?,
            })),
            None => Ok(None),
        }
    }

    /// The advisory sample's reward percentiles: the foundation pair, read at
    /// build time so no cached or mirrored pair can redirect the sample. A
    /// percentile outside the wire's u32 domain refuses instead of becoming
    /// `u32::MAX`.
    fn core_percentiles() -> PyResult<Vec<f64>> {
        degenbot_core::fee_percentiles::PRIORITY_FEE_PERCENTILES
            .iter()
            .map(|percentile| {
                u32::try_from(*percentile).map(f64::from).map_err(|_| {
                    PyValueError::new_err(format!(
                        "priority fee percentile {percentile} exceeds the u32 domain"
                    ))
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "test assertions fail loudly")]
mod tests {
    use super::*;

    /// The fee policy's pair is the foundation pair at build time - a
    /// hardcoded or cached pair at this seam would silently redirect every
    /// `eth_feeHistory` sample away from the declared pair. The expectation
    /// is literal so it cannot drift with the expression under test.
    #[test]
    fn the_fee_policy_reads_the_core_percentile_pair() {
        assert_eq!(
            PySessionConsumer::core_percentiles().expect("the declared pair converts"),
            vec![10.0, 50.0]
        );
        assert_eq!(
            degenbot_core::fee_percentiles::PRIORITY_FEE_PERCENTILES,
            [10, 50]
        );
    }

    use crate::prelude::not_lists;

    /// One engine six-tuple row, with `hop_outputs` and `state_nonces` spelled
    /// by the caller so a test can hand an inner slot a non-sequence shape.
    fn solve_row<'py>(
        py: Python<'py>,
        hop_outputs: &Bound<'py, PyAny>,
        state_nonces: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let consumed = PyList::new(py, [1u128])?;
        PyTuple::new(
            py,
            [
                7u64.into_pyobject(py)?.into_any(),
                1u128.into_pyobject(py)?.into_any(),
                2u128.into_pyobject(py)?.into_any(),
                hop_outputs.clone(),
                consumed.into_any(),
                state_nonces.clone(),
            ],
        )
        .map(Bound::into_any)
    }

    /// The batch's row containers are LISTS: a dict, a string and empty bytes
    /// all iterate to nothing, so an arbitrary iterable read malformed input as
    /// a batch that measured no rows. An absent key, an explicit null, and a
    /// real empty list all state "no rows"; a non-list states nothing.
    #[test]
    fn the_scripted_batch_row_containers_refuse_non_list_shapes() {
        Python::attach(|py| {
            let batch = PyDict::new(py);
            for not_a_list in not_lists(py) {
                batch.set_item("fresh", &not_a_list).expect("set");
                let err = rows_from_py(&batch, "fresh").expect_err("refused");
                assert!(err.to_string().contains("must be a list"), "{err}");

                batch.set_item("expired", &not_a_list).expect("set");
                let err = id_list(&batch, "expired").expect_err("refused");
                assert!(err.to_string().contains("must be a list"), "{err}");
            }
            batch.del_item("fresh").expect("drop");
            batch.del_item("expired").expect("drop");
            let absent_rows = rows_from_py(&batch, "fresh").expect("absent");
            assert!(
                absent_rows.is_empty(),
                "an absent container is no rows: {absent_rows:?}"
            );
            let absent_ids = id_list(&batch, "expired").expect("absent");
            assert!(
                absent_ids.is_empty(),
                "an absent container is no ids: {absent_ids:?}"
            );
            batch.set_item("fresh", py.None()).expect("null");
            let null_rows = rows_from_py(&batch, "fresh").expect("null");
            assert!(
                null_rows.is_empty(),
                "a null container is no rows: {null_rows:?}"
            );
            batch.set_item("fresh", PyList::empty(py)).expect("empty");
            let empty_rows = rows_from_py(&batch, "fresh").expect("empty");
            assert!(
                empty_rows.is_empty(),
                "an empty container is no rows: {empty_rows:?}"
            );
        });
    }

    /// A scripted batch must state timestamp, `gas_used`, and `gas_limit`: an absent
    /// field is an ingress error, not a measured zero.
    #[test]
    fn a_scripted_batch_refuses_absent_gas_and_timestamp_fields() {
        Python::attach(|py| {
            for missing in ["timestamp", "gas_used", "gas_limit"] {
                let batch = PyDict::new(py);
                batch.set_item("kind", "batch").expect("kind");
                batch.set_item("solve_block", 1u64).expect("block");
                for field in ["timestamp", "gas_used", "gas_limit"] {
                    if field != missing {
                        batch.set_item(field, 0u64).expect("field");
                    }
                }
                let err = session_event_from_py(batch.as_any())
                    .expect_err("an absent required batch field refuses");
                assert!(err.to_string().contains(missing), "{err}");
            }
        });
    }

    /// A scripted payload without a declared `hop_count` is an ingress refusal,
    /// never a zero-hop path rebuilt from absence.
    #[test]
    fn a_scripted_payload_refuses_an_absent_hop_count() {
        Python::attach(|py| {
            let row = PyDict::new(py);
            let err =
                simulated_path_result_from_dict(&row).expect_err("an absent hop_count refuses");
            assert!(err.to_string().contains("hop_count"), "{err}");
        });
    }

    /// A row's per-hop lists are SEQUENCES of amounts: the engine renders them
    /// as lists and a script that spells them as tuples means the same ordered
    /// amounts, but a dict, a string and empty bytes iterate to nothing — a hop
    /// list the sim never produced — so those are refused.
    #[test]
    fn the_scripted_row_amount_lists_refuse_non_sequence_shapes() {
        Python::attach(|py| {
            let batch = PyDict::new(py);
            let amounts = PyList::new(py, [1u128]).expect("list");
            let nonces = PyList::new(py, [0u64]).expect("list");
            let row = solve_row(py, &amounts, &nonces).expect("row");
            let rows = PyList::new(py, [&row]).expect("list");
            batch.set_item("fresh", &rows).expect("set");
            let parsed = rows_from_py(&batch, "fresh").expect("a list of rows parses");
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].1.hop_outputs.len(), 1);

            // A tuple spells the same ordered amounts.
            let tuple = PyTuple::new(py, [1u128]).expect("tuple");
            let tuple_nonces = PyTuple::new(py, [0u64]).expect("tuple");
            let row = solve_row(py, &tuple, &tuple_nonces).expect("row");
            let rows = PyList::new(py, [&row]).expect("list");
            batch.set_item("fresh", &rows).expect("set");
            assert_eq!(rows_from_py(&batch, "fresh").expect("tuples").len(), 1);

            for not_a_sequence in not_lists(py) {
                let row = solve_row(py, &not_a_sequence, &nonces).expect("row");
                let rows = PyList::new(py, [&row]).expect("list");
                batch.set_item("fresh", &rows).expect("set");
                let err = rows_from_py(&batch, "fresh").expect_err("refused");
                assert!(err.to_string().contains("list or tuple"), "{err}");

                let row = solve_row(py, &amounts, &not_a_sequence).expect("row");
                let rows = PyList::new(py, [&row]).expect("list");
                batch.set_item("fresh", &rows).expect("set");
                let err = rows_from_py(&batch, "fresh").expect_err("refused");
                assert!(err.to_string().contains("list or tuple"), "{err}");
            }
        });
    }
}

#[pymethods]
impl PySessionConsumer {
    /// Build the session consumer over a session executor, unattached.
    ///
    /// Production builds this shape and then moves the engine's hand-off into
    /// it with :meth:`attach`; the slot starts `Pending` (no stream has moved
    /// in), and a second attach is the core's own refusal (the core's shared
    /// admission rule) rather than a silent replacement.
    /// `allow_quiet_end` is the session's end
    /// policy:
    /// `False` for a supervised session, where a natural stream end means the
    /// pump died outside its own teardown and the end verdict says so. A
    /// `fee_history_provider` opts the session into the advisory per-header
    /// `eth_feeHistory` sample (the core's declared percentile pair).
    #[new]
    #[pyo3(signature = (
        executor,
        *,
        allow_quiet_end = false,
        fee_history_provider = None,
        fee_history_blocks = 1,
    ))]
    fn new(
        executor: &PyBatchExecutor,
        allow_quiet_end: bool,
        fee_history_provider: Option<&PyAsyncAlloyProvider>,
        fee_history_blocks: u64,
    ) -> PyResult<Self> {
        Ok(Self::build(
            executor,
            EventOrigin::Pending,
            allow_quiet_end,
            Self::fee_history(fee_history_provider, fee_history_blocks)?,
        ))
    }

    /// Build the consumer over a scripted event sequence (the shared oracle).
    ///
    /// Each event is the engine stream's own Python shape: a block dict
    /// (`kind="block"` + the notification fields) or a result-batch dict
    /// (`kind="batch"` + `fresh`/`updated` six-tuples and `payloads`), so the
    /// script a test replays is the surface the engine handed Python. The
    /// public type of `events` is
    /// `list[_ScriptedBlockEvent | _ScriptedBatchEvent]` — the stub-only
    /// `TypedDict` pair the generator emits from its declaration table, since a
    /// dict seam has no pyclass to introspect: the type states the keys this
    /// seam reads, and no documented key is narrower or wider than the type.
    ///
    /// # Errors
    ///
    /// `ValueError`: an event is not the engine's stream shape.
    #[staticmethod]
    #[pyo3(signature = (executor, events, *, allow_quiet_end = true))]
    fn scripted(
        executor: &PyBatchExecutor,
        events: &Bound<'_, PyList>,
        allow_quiet_end: bool,
    ) -> PyResult<Self> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for event in events.iter() {
            tx.send(session_event_from_py(&event)?)
                .map_err(|_| PyRuntimeError::new_err("the scripted session channel closed"))?;
        }
        drop(tx);
        Ok(Self::build(
            executor,
            EventOrigin::Scripted(rx),
            allow_quiet_end,
            None,
        ))
    }

    /// Move the engine's ONE event hand-off (and its driver) into this
    /// consumer.
    ///
    /// The hand-off travels with the claim that proves a consumer holds it, so
    /// the consumer's :meth:`resume` is the only way production starts. One
    /// session has one consumer: the slot guards its own lifecycle states (a
    /// scripted consumer, one with a move in flight, a spent one) and the
    /// CORE's shared admission rule refuses a second attach. The core's
    /// transactional attach orders that admission BEFORE the engine's hand-off
    /// is taken, so a refused attach destroys nothing: the other engine's
    /// stream stays claimable.
    ///
    /// # Errors
    ///
    /// `SessionConsumerError` (a `RuntimeError`) for every refused attach: the
    /// slot's own refusal (`kind` is `None`), the core's second-attach refusal
    /// (`kind` is the core's `AlreadyAttached`, stamped at the core's own
    /// constructor), or the engine's hand-off already claimed (`kind` is
    /// `None`).
    fn attach(&self, py: Python<'_>, engine: &PyArbEngine) -> PyResult<()> {
        let mut slot = self.slot.lock();
        if let Err(why) = SlotMove::Attach.admit(&slot) {
            return Err(abort_error(
                py,
                None,
                &slot.refuse(SlotMove::Attach, why),
                0,
                ReportView::default(),
            ));
        }
        let ConsumerSlot::Fresh(consumer, origin) = &mut *slot else {
            unreachable!("the admission check just proved the slot fresh");
        };
        // The core's transactional attach orders admission before the hand-off
        // acquisition: `take_handoff` runs only when attachment can proceed,
        // so it cannot run for an already-attached consumer and a refused
        // attach takes nothing. Each failure stage keeps its own
        // classification — the core's `AlreadyAttached` stamp (the shell
        // re-classifies nothing) or the absent hand-off's own unclassified
        // refusal — and installation after acquisition cannot be refused.
        match consumer.attach_with(engine.driver_arc(), || engine.take_handoff().ok_or(())) {
            Ok(()) => {}
            Err(AttachFailure::Refused { error, .. }) => {
                return Err(abort_error(
                    py,
                    Some(error.kind),
                    &error.detail,
                    error.batch_index,
                    ReportView::of(&error.report),
                ));
            }
            Err(AttachFailure::Acquisition { .. }) => {
                return Err(abort_error(
                    py,
                    None,
                    "the engine's event stream is already claimed; one consumer hand-off \
                     per session",
                    0,
                    ReportView::default(),
                ));
            }
        }
        *origin = EventOrigin::Attached;
        Ok(())
    }

    /// Start production: the claim's one use is the driver's `run`.
    ///
    /// The core closes the session on a refusal too, so a consumer that could
    /// not start never leaves a session running with nobody consuming it. The
    /// refusal itself is the core's (the claim is core-owned); the slot restores
    /// the consumer with its event origin, so a scripted consumer refused here
    /// still consumes its script when the caller turns to :meth:`run`.
    ///
    /// # Errors
    ///
    /// `SessionConsumerError` (a `RuntimeError`) for every refused move: the
    /// slot's own (`kind` is `None` — a move in flight, or the consumer already
    /// ran) or the core's (`kind` carries `NoSession`, `ClaimSpent`, or
    /// `DriverRefusedTheMove`). A refusal is prefix-free: its message is the
    /// refusal's own text.
    fn resume<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let slot = Arc::clone(&self.slot);
        crate::ambient_runtime::future_into_py(py, async move {
            // The slot guard is never held across a GIL acquisition: the local
            // refusal's message leaves the take, and the typed error is built
            // after the guard drops.
            let taken = {
                let mut guard = slot.lock();
                guard.take_for_resume()
            };
            let mut consumer = match taken {
                Ok(consumer) => consumer,
                Err(message) => {
                    return Err(Python::attach(|py| {
                        abort_error(py, None, &message, 0, ReportView::default())
                    }))
                }
            };
            let outcome = consumer.resume().await;
            if let Err(message) = slot.lock().restore(consumer) {
                return Err(Python::attach(|py| {
                    abort_error(py, None, &message, 0, ReportView::default())
                }));
            }
            match outcome {
                Ok(()) => Ok(()),
                Err(failure) => Err(Python::attach(|py| {
                    abort_error(
                        py,
                        Some(failure.error.kind),
                        &failure.error.detail,
                        failure.error.batch_index,
                        ReportView::of(&failure.error.report),
                    )
                })),
            }
        })
    }

    /// Consume the session's ordered stream and report; close runs on every
    /// path (the core owns it).
    ///
    /// The product is the loop's counts plus the typed end verdict
    /// (`quiet-end` / `pump-stopped`). The executor's record stream is quiesced
    /// by the loop's own exit, so a concurrent drain ends by itself.
    ///
    /// An unattached consumer's `run` is the core's refusal, not the slot's: the
    /// core's `unattached("run")` text (no attached session to run) survives
    /// verbatim, and the refused move restores the slot fresh with its origin.
    ///
    /// # Errors
    ///
    /// `SessionConsumerError` (a `RuntimeError`) for every refused move and
    /// abort: the slot's own refusal (`kind` is `None` — a move in flight, or
    /// the consumer already ran), the core's refusal (`kind` carries
    /// `NoSession`), or the ordered lane's stored leaf failure (`kind` carries
    /// `LeafFailure`). A leaf failure's message is the leaf's own text under
    /// the shared loud-abort prefix, re-raised in this caller's frame before
    /// any further batch reached the lane; a refusal's message is the refusal's
    /// own text, prefix-free.
    fn run<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let slot = Arc::clone(&self.slot);
        crate::ambient_runtime::future_into_py(py, async move {
            // The slot guard is never held across a GIL acquisition (see
            // `resume`).
            let taken = {
                let mut guard = slot.lock();
                guard.take_for_run()
            };
            let (mut consumer, mut origin) = match taken {
                Ok(pair) => pair,
                Err(message) => {
                    return Err(Python::attach(|py| {
                        abort_error(py, None, &message, 0, ReportView::default())
                    }))
                }
            };
            let outcome = match &mut origin {
                EventOrigin::Scripted(rx) => consumer
                    .consume(rx)
                    .await
                    .map(|report| ReportView::of(&report)),
                EventOrigin::Attached | EventOrigin::Pending => consumer
                    .run()
                    .await
                    .map(|report| ReportView::of(&report.consumer))
                    .map_err(|failure| failure.error),
            };
            match outcome {
                Ok(view) => Python::attach(|py| view.to_py_dict(py)),
                Err(error) => {
                    // The refused move leaves the slot fresh: the claim and
                    // attachment facts are core-owned, so the caller may dispatch
                    // the move the core's contract admits.
                    *slot.lock() = ConsumerSlot::Fresh(consumer, origin);
                    Err(Python::attach(|py| {
                        abort_error(
                            py,
                            Some(error.kind),
                            &error.detail,
                            error.batch_index,
                            ReportView::of(&error.report),
                        )
                    }))
                }
            }
        })
    }

    /// The stream-activity beats this consumer fed (one per RECEIVED event).
    #[getter]
    fn beats(&self) -> u64 {
        self.heartbeat.seq()
    }

    /// The consume loop's lock-free progress view: `(batches, blocks,
    /// current_block)`.
    #[getter]
    fn progress(&self) -> (u64, u64, u64) {
        (
            self.progress.batches(),
            self.progress.blocks(),
            self.progress.current_block(),
        )
    }
}

/// Translate one scripted Python event into the session's own event value.
///
/// The shapes are the engine stream's: a block dict, or a result-batch dict
/// whose `fresh`/`updated` rows are the engine's six-tuples and whose
/// `payloads` map is the result-channel payload dict.
fn session_event_from_py(event: &Bound<'_, PyAny>) -> PyResult<SessionEvent> {
    let dict = event
        .cast::<PyDict>()
        .map_err(|_| PyValueError::new_err("scripted session events must be dicts"))?;
    let kind: String = dict
        .get_item("kind")?
        .ok_or_else(|| PyValueError::new_err("scripted session event missing 'kind'"))?
        .extract()?;
    match kind.as_str() {
        "block" => Ok(SessionEvent::Block(BlockNotification {
            number: field_u64(dict, "number")?,
            timestamp: field_u64(dict, "timestamp")?,
            base_fee_per_gas: optional_u64(dict, "base_fee_per_gas")?,
            gas_used: field_u64(dict, "gas_used")?,
            gas_limit: field_u64(dict, "gas_limit")?,
        })),
        "batch" => {
            let solve_block = field_u64(dict, "solve_block")?;
            let solve_anchor = solve_anchor_from_py(dict, solve_block)?;
            let mut batch = ResultBatch {
                solve_block,
                solve_anchor,
                timestamp: field_u64(dict, "timestamp")?,
                base_fee_per_gas: optional_u64(dict, "base_fee_per_gas")?,
                gas_used: field_u64(dict, "gas_used")?,
                gas_limit: field_u64(dict, "gas_limit")?,
                fresh: rows_from_py(dict, "fresh")?,
                updated: rows_from_py(dict, "updated")?,
                expired: id_list(dict, "expired")?,
                removed: id_list(dict, "removed")?,
                payloads: hashbrown::HashMap::default(),
                // A scripted (Python-built) batch carries no exporter context:
                // its downstream spans are deliberate roots, never a guess at
                // an ancestor this seam cannot see. The solve anchor, when the
                // script names one, rides along so the spans and the simulation
                // reads name the same exact block.
                lineage: match solve_anchor {
                    Some(anchor) => degenbot_bot::telemetry::BlockLineage::unattached(solve_block)
                        .with_anchor(anchor),
                    None => degenbot_bot::telemetry::BlockLineage::unattached(solve_block),
                },
            };
            if let Some(payloads) = dict.get_item("payloads")? {
                if !payloads.is_none() {
                    let payloads = payloads
                        .cast::<PyDict>()
                        .map_err(|_| PyValueError::new_err("payloads must be a dict"))?;
                    for (path_id, value) in payloads.iter() {
                        let path_id: u64 = path_id.extract()?;
                        let row = value
                            .cast::<PyDict>()
                            .map_err(|_| PyValueError::new_err("payload entries must be dicts"))?;
                        let payload = simulated_path_result_from_dict(row)?;
                        if payload.path_id != path_id {
                            return Err(PyValueError::new_err(format!(
                                "payload dict path_id {} disagrees with its key {path_id}",
                                payload.path_id
                            )));
                        }
                        batch.payloads.insert(payload.path_id, payload);
                    }
                }
            }
            Ok(SessionEvent::Batch(Box::new(batch)))
        }
        other => Err(PyValueError::new_err(format!(
            "unknown scripted session event kind {other:?} (expected block|batch)"
        ))),
    }
}

/// The engine's six-tuple solve rows: `(path_id, optimal_input, profit,
/// hop_outputs, consumed_inputs, state_nonces)`.
///
/// The row container is a list and each per-hop list is a list or a tuple. An
/// absent key and an explicit null state "no rows"; any other shape is refused
/// rather than iterated, because an iterable that yields nothing is malformed
/// input, not a batch that measured no rows.
fn rows_from_py(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<(u64, SolvePathResult)>> {
    let Some(rows) = dict.get_item(key)? else {
        return Ok(Vec::new());
    };
    if rows.is_none() {
        return Ok(Vec::new());
    }
    let rows = rows.cast::<PyList>().map_err(|_| {
        PyValueError::new_err(format!(
            "{key} must be a list of six-tuples (a dict, a string, and bytes iterate to nothing)"
        ))
    })?;
    rows.iter()
        .map(|row| {
            let tuple = row
                .cast::<PyTuple>()
                .map_err(|_| PyValueError::new_err(format!("{key} rows must be tuples")))?;
            if tuple.len() != 6 {
                return Err(PyValueError::new_err(format!(
                    "{key} rows must be (path_id, optimal_input, profit, hop_outputs, \
                     consumed_inputs, state_nonces)"
                )));
            }
            let listed = |index: usize, field: &str| -> PyResult<Vec<alloy::primitives::U256>> {
                row_sequence(&tuple.get_item(index)?, key, field)?
                    .into_iter()
                    .map(|value| Ok(alloy::primitives::U256::from(value.extract::<u128>()?)))
                    .collect()
            };
            Ok((
                tuple.get_item(0)?.extract::<u64>()?,
                SolvePathResult {
                    optimal_input: alloy::primitives::U256::from(
                        tuple.get_item(1)?.extract::<u128>()?,
                    ),
                    profit: alloy::primitives::U256::from(tuple.get_item(2)?.extract::<u128>()?),
                    hop_outputs: listed(3, "hop_outputs")?,
                    consumed_inputs: listed(4, "consumed_inputs")?,
                    state_nonces: row_sequence(&tuple.get_item(5)?, key, "state_nonces")?
                        .into_iter()
                        .map(|value| value.extract::<u64>())
                        .collect::<PyResult<Vec<u64>>>()?,
                    ..Default::default()
                },
            ))
        })
        .collect()
}

/// A path-id list field (`expired` / `removed`): a list, or the stated
/// "no ids" answers (an absent key, an explicit null).
fn id_list(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<u64>> {
    let Some(ids) = dict.get_item(key)? else {
        return Ok(Vec::new());
    };
    if ids.is_none() {
        return Ok(Vec::new());
    }
    let ids = ids.cast::<PyList>().map_err(|_| {
        PyValueError::new_err(format!(
            "{key} must be a list of path ids (a dict, a string, and bytes iterate to nothing)"
        ))
    })?;
    ids.iter().map(|id| id.extract::<u64>()).collect()
}

/// The Python sequence behind one row's per-hop list, one value per hop.
///
/// The engine renders `hop_outputs`, `consumed_inputs`, and `state_nonces` as
/// lists, and a script that spells them as tuples means the same ordered
/// amounts. A dict, a string, and bytes are not that sequence: they iterate to
/// nothing, so accepting an arbitrary iterable would read malformed input as a
/// hop list the sim never produced.
fn row_sequence<'py>(
    value: &Bound<'py, PyAny>,
    key: &str,
    field: &str,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    if let Ok(list) = value.cast::<PyList>() {
        return Ok(list.iter().collect());
    }
    if let Ok(tuple) = value.cast::<PyTuple>() {
        return Ok(tuple.iter().collect());
    }
    Err(PyValueError::new_err(format!(
        "{key} row {field} must be a list or tuple of amounts (a dict, a string, and bytes \
         iterate to nothing)"
    )))
}

/// A required `u64` event field.
fn field_u64(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<u64> {
    dict.get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("scripted session event missing '{key}'")))?
        .extract()
}

/// The scripted batch's optional exact solve anchor, projected from
/// primitives.
///
/// The stream's Python shape carries the block stamp; a script that also knows
/// the block's identity names it as `chain_id`, `solve_block_hash`, and
/// `solve_block_parent_hash` (a hex string or 32 bytes). All three or none: a
/// partial triple is an ingress error, never a zero-filled anchor (ADR-105 D1),
/// and the anchor's height IS the batch's `solve_block`, so the two can never
/// name different blocks.
fn solve_anchor_from_py(
    dict: &Bound<'_, PyDict>,
    solve_block: u64,
) -> PyResult<Option<degenbot_core::canonical_head::ChainAnchor>> {
    let chain_id = optional_u64(dict, "chain_id")?;
    let hash = optional_hash(dict, "solve_block_hash")?;
    let parent_hash = optional_hash(dict, "solve_block_parent_hash")?;
    match (chain_id, hash, parent_hash) {
        (None, None, None) => Ok(None),
        (Some(chain_id), Some(hash), Some(parent_hash)) => {
            degenbot_core::canonical_head::ChainAnchor::new(
                chain_id,
                solve_block,
                hash,
                parent_hash,
            )
            .map(Some)
            .map_err(|error| {
                PyValueError::new_err(format!(
                    "scripted session event's solve anchor for block {solve_block}: {error}"
                ))
            })
        }
        _ => Err(PyValueError::new_err(
            "a scripted session batch names its solve anchor with chain_id, solve_block_hash, \
             and solve_block_parent_hash together",
        )),
    }
}

/// An optional hash event field: a hex string or exactly 32 bytes.
fn optional_hash(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<alloy::primitives::B256>> {
    let Some(value) = dict.get_item(key)?.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    if let Ok(text) = value.extract::<String>() {
        return text
            .parse::<alloy::primitives::B256>()
            .map(Some)
            .map_err(|error| {
                PyValueError::new_err(format!("scripted session event '{key}': {error}"))
            });
    }
    let bytes: Vec<u8> = value.extract()?;
    alloy::primitives::B256::try_from(bytes.as_slice())
        .map(Some)
        .map_err(|_| {
            PyValueError::new_err(format!(
                "scripted session event '{key}' must be a 32-byte hash"
            ))
        })
}

/// An optional `u64` event field (`None`/absent = `None`).
fn optional_u64(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<u64>> {
    dict.get_item(key)?
        .filter(|value| !value.is_none())
        .map(|value| value.extract::<u64>())
        .transpose()
}

/// The result-channel payload dict back into the engine's inline-sim payload.
///
/// A scripted batch arrives in the engine's own payload-dict shape: the seam's
/// ONE dict parser (`payload_row_from_dict`) reads it, and the core's own
/// inverse projection restores the engine value the consumer's `payload_row`
/// extraction consumes. A scripted payload therefore reaches the executor
/// exactly as a live one does, and the field list has one home instead of a
/// copy on each side of the boundary.
fn simulated_path_result_from_dict(row: &Bound<'_, PyDict>) -> PyResult<SimulatedPathResult> {
    let raw_hop_count = field_u64(row, "hop_count")?;
    let hop_count = usize::try_from(raw_hop_count).map_err(|_| {
        PyValueError::new_err(format!(
            "scripted payload hop_count {raw_hop_count} exceeds the usize domain"
        ))
    })?;
    let payload = payload_row_from_dict(row)?;
    Ok(simulated_path(&payload, hop_count))
}
