//! The WS-delivery completeness tripwire: the verdict that decides the loud
//! stop, the posture + reaction seams that let a test drive the decision
//! in-process, the stderr line the loud stop prints, and the literal abort
//! observed from a subprocess (the abort kills its process, so only an outside
//! observer can assert it).

use super::*;
use alloy::primitives::{Address, Bytes, Log as PrimLog};
use degenbot_decoders::v3_mint_burn_decoder::V3_MINT_TOPIC;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// One on-chain log at `log_index`, carrying `topic0`.
fn log_at(log_index: u64, topic0: alloy::primitives::B256) -> alloy::rpc::types::Log {
    alloy::rpc::types::Log {
        inner: PrimLog::new_unchecked(Address::from([0x11u8; 20]), vec![topic0], Bytes::new()),
        block_hash: None,
        block_number: Some(101),
        block_timestamp: None,
        transaction_hash: None,
        transaction_index: None,
        log_index: Some(log_index),
        removed: false,
    }
}

/// A relevant on-chain log the subscription never delivered is the loud-stop
/// case: the verdict names the index, so the abort boundary is entered with the
/// evidence instead of a silent pass.
#[test]
fn an_undelivered_relevant_log_is_a_drop() {
    let logs = vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)];
    let delivered: HashSet<u64> = [3u64].into_iter().collect();
    let verdict = ws_delivery_verdict(&logs, &delivered);
    assert!(verdict.dropped(), "a missing relevant log is a drop");
    assert_eq!(verdict.missing, vec![7], "the undelivered index is named");
    assert_eq!(verdict.onchain, 2, "both relevant logs are on chain");
    assert_eq!(
        verdict.delivered, 1,
        "the WS-delivered relevant index is counted"
    );
    assert!(verdict.extra.is_empty(), "nothing extra was delivered");
}

/// A fully delivered block does not fire the tripwire.
#[test]
fn a_fully_delivered_block_is_not_a_drop() {
    let logs = vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)];
    let delivered: HashSet<u64> = [3u64, 7].into_iter().collect();
    let verdict = ws_delivery_verdict(&logs, &delivered);
    assert!(!verdict.dropped());
    assert_eq!(verdict.missing, Vec::<u64>::new());
    assert_eq!(verdict.extra, Vec::<u64>::new());
}

/// The node's `topic[0]` OR-filter returns a superset: an on-chain log whose
/// topic the pump does not track is not a missing RELEVANT log, and counting it
/// would invent drop positives.
#[test]
fn an_irrelevant_onchain_log_is_not_a_missing_relevant_log() {
    let logs = vec![
        log_at(3, V3_MINT_TOPIC),
        log_at(4, alloy::primitives::B256::repeat_byte(0xfe)),
    ];
    let delivered: HashSet<u64> = [3u64].into_iter().collect();
    let verdict = ws_delivery_verdict(&logs, &delivered);
    assert!(!verdict.dropped(), "an untracked topic is not a drop");
    assert_eq!(verdict.onchain, 1, "only the relevant log counts");
}

/// A delivered index no on-chain log backs is reported, not swallowed.
#[test]
fn a_delivered_index_with_no_onchain_log_is_reported_as_extra() {
    let logs = vec![log_at(3, V3_MINT_TOPIC)];
    let delivered: HashSet<u64> = [3u64, 9].into_iter().collect();
    let verdict = ws_delivery_verdict(&logs, &delivered);
    assert!(!verdict.dropped());
    assert_eq!(verdict.extra, vec![9], "the unbacked delivery is reported");
}

/// The tripwire's posture is not denied to tests: the same seam production
/// reads through the stance can be taken by a test, so the firing path is
/// reachable rather than bolted shut by the test constructor.
#[test]
fn the_test_constructor_can_take_the_production_posture() {
    let (mut pump, _sink) = pump_for_test(None);
    assert!(
        !pump.ws_completeness_enabled,
        "synthetic tombstone streams start quiet"
    );
    pump.set_ws_completeness_for_test(true);
    assert!(pump.ws_completeness_enabled, "the seam takes the posture");
}

/// A recording reaction (decision A): captures every consultation's evidence
/// and prescribes `RecordAndContinue`, so the production firing path runs to
/// completion inside this process instead of dying in a child.
struct DropRecorder {
    consulted: Mutex<Vec<Consultation>>,
}

impl DropRecorder {
    fn new() -> Self {
        Self {
            consulted: Mutex::new(Vec::new()),
        }
    }
}

/// One consultation's payload, copied out of the borrowed verdict.
#[derive(Debug, PartialEq, Eq)]
struct Consultation {
    block: u64,
    missing: Vec<u64>,
    onchain: usize,
    delivered: usize,
}

impl WsDropReaction for DropRecorder {
    fn on_ws_drop(&self, block: u64, verdict: &WsDeliveryVerdict) -> WsDropAction {
        self.consulted.lock().unwrap().push(Consultation {
            block,
            missing: verdict.missing.clone(),
            onchain: verdict.onchain,
            delivered: verdict.delivered,
        });
        WsDropAction::RecordAndContinue
    }
}

/// The tripwire's DECISION, observed in this process: the production tombstone
/// entry (posture → FSM `Verify` → authoritative `eth_getLogs` → verdict) hands
/// the reaction the block and the drop's evidence, and a reaction prescribing
/// `RecordAndContinue` lets the tombstone run its Finalized row instead of
/// truncating the firing path at the abort.
#[tokio::test]
async fn the_drop_consults_the_loud_stop_with_the_block_and_the_verdict() {
    let (mut pump, sink, asserter, _shutdown) = pump_for_test_sink_and_asserter(None);
    let recorder = Arc::new(DropRecorder::new());
    pump.set_ws_drop_reaction_for_test(Arc::clone(&recorder));
    pump.set_ws_completeness_for_test(true);
    // The authoritative on-chain answer for block 101: two relevant logs. The
    // live WS delivered only index 3, so index 7 is the drop.
    asserter.push_success(&vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)]);
    let mut fsm = crate::bot_core::StageMachine::new(100, 0);
    fsm.record_ws_delivered(101, 3);
    pump.execute_tombstone(
        &mut fsm,
        101,
        crate::bot_core::block_pump::TombstoneScope::Delivery,
        &tracing::Span::none(),
        None,
    )
    .await;

    let consulted = recorder.consulted.lock().unwrap();
    assert_eq!(
        consulted.len(),
        1,
        "the loud stop is consulted exactly once for the drop"
    );
    assert_eq!(
        consulted[0],
        Consultation {
            block: 101,
            missing: vec![7],
            onchain: 2,
            delivered: 1,
        },
        "the consultation carries the block and the drop's own evidence"
    );
    drop(consulted);
    assert_eq!(
        sink.finalized
            .lock()
            .unwrap()
            .first()
            .map(|(block, _)| *block),
        Some(101),
        "a reaction that does not abort lets the tombstone run its Finalized row"
    );
}

/// The posture gate, observed in this process: the identical drop with the
/// tripwire OFF never reaches the reaction, and the tombstone still completes.
#[tokio::test]
async fn the_quiet_posture_never_consults_the_loud_stop() {
    let (mut pump, sink, asserter, _shutdown) = pump_for_test_sink_and_asserter(None);
    let recorder = Arc::new(DropRecorder::new());
    pump.set_ws_drop_reaction_for_test(Arc::clone(&recorder));
    assert!(
        !pump.ws_completeness_enabled,
        "the test constructor starts quiet"
    );
    asserter.push_success(&vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)]);
    let mut fsm = crate::bot_core::StageMachine::new(100, 0);
    fsm.record_ws_delivered(101, 3);
    pump.execute_tombstone(
        &mut fsm,
        101,
        crate::bot_core::block_pump::TombstoneScope::Delivery,
        &tracing::Span::none(),
        None,
    )
    .await;

    assert!(
        recorder.consulted.lock().unwrap().is_empty(),
        "the quiet posture never consults the loud stop"
    );
    assert_eq!(
        sink.finalized
            .lock()
            .unwrap()
            .first()
            .map(|(block, _)| *block),
        Some(101),
        "the quiet posture's tombstone completes"
    );
}

/// The loud stop's own stderr line, spelled once here. The production arm
/// prints exactly this text, so the subprocess proof below asserts the child's
/// stderr CONTAINS it rather than re-spelling fragments of the wording.
#[test]
fn the_loud_stops_stderr_line_names_the_block_and_the_drop() {
    let logs = vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)];
    let delivered: HashSet<u64> = [3u64].into_iter().collect();
    let verdict = ws_delivery_verdict(&logs, &delivered);
    assert_eq!(
        ws_drop_abort_message(101, &verdict),
        "ABORT: live websocket log drop at block 101 (1 of 2 relevant logs missing); \
         eth_getLogs vs WS divergence — see the untraced log for the log_index list."
    );
}

/// The tripwire's FIRING PATH, in the only process that can observe it: the
/// production tombstone entry (`execute_tombstone` → posture → FSM `Verify` →
/// `assert_ws_block_complete`) with the production posture taken, an
/// authoritative `eth_getLogs` carrying a relevant log the live WS never
/// delivered, and the abort's own diagnostic on stderr.
///
/// `#[ignore]` keeps the harness from aborting itself; it is driven as a child
/// process by [`the_tripwires_firing_path_aborts_the_process`].
#[tokio::test]
#[ignore = "aborts its process by design; spawned by the_tripwires_firing_path_aborts_the_process"]
async fn the_production_tombstone_fires_on_an_undelivered_log() {
    let (mut pump, _sink, asserter, _shutdown) = pump_for_test_sink_and_asserter(None);
    pump.set_ws_completeness_for_test(true);
    // The authoritative on-chain answer for block 101: two relevant logs. The
    // live WS delivered only index 3, so index 7 is the drop.
    asserter.push_success(&vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)]);
    let mut fsm = crate::bot_core::StageMachine::new(100, 0);
    fsm.record_ws_delivered(101, 3);
    pump.execute_tombstone(
        &mut fsm,
        101,
        crate::bot_core::block_pump::TombstoneScope::Delivery,
        &tracing::Span::none(),
        None,
    )
    .await;
    panic!("the dropped-log tripwire must abort the process, not return");
}

/// The same production tombstone entry with the posture LEFT OFF: the identical
/// drop must not fire, so the abort observed by
/// [`the_tripwires_firing_path_aborts_the_process`] is the tripwire's decision
/// rather than any panic on the tombstone path. Driven as a child process too
/// (`#[ignore]`), returning cleanly.
#[tokio::test]
#[ignore = "a child-process control; spawned by the_tripwires_firing_path_needs_the_posture"]
async fn the_quiet_posture_ignores_the_same_drop() {
    let (pump, _sink, asserter, _shutdown) = pump_for_test_sink_and_asserter(None);
    assert!(
        !pump.ws_completeness_enabled,
        "the test constructor starts quiet"
    );
    asserter.push_success(&vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)]);
    let mut fsm = crate::bot_core::StageMachine::new(100, 0);
    fsm.record_ws_delivered(101, 3);
    pump.execute_tombstone(
        &mut fsm,
        101,
        crate::bot_core::block_pump::TombstoneScope::Delivery,
        &tracing::Span::none(),
        None,
    )
    .await;
}

/// Run one `#[ignore]`d child test by name in this test binary and return its
/// exit status plus captured stderr.
fn run_child_test(name: &str) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("the running test binary");
    let mut command = std::process::Command::new(exe);
    command.args(["--ignored", "--nocapture", name]);
    suppress_child_core_dump(&mut command);
    let child = command.output().expect("spawn the tripwire child");
    let stderr = String::from_utf8_lossy(&child.stderr).into_owned();
    (child.status, stderr)
}

/// Keep the deliberately aborting child from dumping core.
///
/// The abort is the behaviour under test; the dump is only noise. The host
/// kernel hands the container's dump to whatever `core_pattern` names
/// (`abrt-journal-core` / systemd-coredump), which surfaces as a workstation
/// crash notification on every routine suite run.
#[cfg(unix)]
fn suppress_child_core_dump(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: `pre_exec`'s closure runs in the forked child before `exec`,
    // where only async-signal-safe calls are legal — `setrlimit` and `prctl`
    // both are, and neither allocates.
    unsafe {
        command.pre_exec(|| {
            let no_core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &raw const no_core) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // A `core_pattern` PIPE is not bound by the rlimit, so also make
            // the child non-dumpable: the kernel refuses a dump for it outright
            // and never reaches the pattern hook.
            if libc::prctl(libc::PR_SET_DUMPABLE, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn suppress_child_core_dump(_command: &mut std::process::Command) {}

/// The dropped-log abort is [`std::process::abort`], so its firing path can only
/// be observed from OUTSIDE: run the production tombstone entry in a child
/// process (the posture taken, a relevant log omitted from WS delivery) and
/// assert the child died on `SIGABRT` with the drop named on stderr. A
/// regression anywhere in posture → FSM verdict → `eth_getLogs` → abort turns
/// this test red; a helper-only test cannot see any of that.
#[test]
fn the_tripwires_firing_path_aborts_the_process() {
    let (status, stderr) = run_child_test("the_production_tombstone_fires_on_an_undelivered_log");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(
            status.signal(),
            Some(libc::SIGABRT),
            "the child must die on the abort, not return or panic (stderr: {stderr})"
        );
    }
    #[cfg(not(unix))]
    assert!(
        !status.success(),
        "the child must not return cleanly (stderr: {stderr})"
    );
    // The exact wording is pinned by
    // `the_loud_stops_stderr_line_names_the_block_and_the_drop`; here the child
    // proves the production arm PRINTS it.
    let logs = vec![log_at(3, V3_MINT_TOPIC), log_at(7, V3_MINT_TOPIC)];
    let delivered: HashSet<u64> = [3u64].into_iter().collect();
    let loud_stop = ws_drop_abort_message(101, &ws_delivery_verdict(&logs, &delivered));
    assert!(
        stderr.contains(&loud_stop),
        "the child's stderr carries the loud stop's own line, naming the block, the \
         dropped count and the on-chain total (stderr: {stderr})"
    );
}

/// The posture gate, observed the same way: the control child runs the same
/// tombstone with the tripwire OFF and must exit cleanly, so the abort above is
/// the posture-gated decision rather than any panic on the tombstone path.
#[test]
fn the_tripwires_firing_path_needs_the_posture() {
    let (status, stderr) = run_child_test("the_quiet_posture_ignores_the_same_drop");
    assert_eq!(
        status.code(),
        Some(0),
        "the quiet posture must not fire (stderr: {stderr})"
    );
    assert!(
        !stderr.contains("ABORT: live websocket log drop"),
        "no abort diagnostic is printed with the posture off (stderr: {stderr})"
    );
}
