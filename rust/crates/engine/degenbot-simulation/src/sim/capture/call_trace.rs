//! An evm2 `Inspector` capturing the structural call trace — every `call`/
//! `call_end`/`create`/`create_end` frame as a tree of [`CallFrame`] — for
//! post-run failure attribution + diagnostic rendering.
//!
//! # The revert-attribution seam
//!
//! `call_end` receives the [`CallOutcome`] of the **deepest reverting frame**
//! (a child contract that reverts), not just the top-level bubble. The
//! reverting frame's `target` + the revert data are visible at the reverting
//! frame's `call_end`. [`CallTrace::reverting_frame_label`] walks the trace
//! for the deepest `Revert` frame + runs [`classify_revert`] on its data —
//! the *attribution* the settlement-arbitrage bot's `fail_index` (0–6 top-level call
//! index) replaces with `(reverting_frame_depth, reverting_frame_target,
//! reverting_frame_selector, revert_label)`.
//!
//! `call_end` fires LIFO (innermost call before its parent), so frame nesting is
//! one stack: a hook opens a bracket, and its matching end closes the innermost
//! open one ([`FrameStack`]). Only closed frames reach a [`CallTrace`], so every
//! frame in a trace carries the outcome its own bracket closed with.
//!
//! [`classify_revert`]: degenbot_decoders::revert::classify_revert

use std::fmt;

use alloy::primitives::{Address, Bytes};
use serde::{Serialize, Serializer};

use super::swap_event::CapturedSwap;

/// The stop code a frame halted with — the engine's own value (out of gas,
/// invalid opcode, call-too-deep, …) rather than its rendering, so two halts
/// with different causes stay different values.
///
/// A capture serializes it as the one text its readers already parse, and a
/// diagnostic line renders the same text, so the typed payload changes what the
/// code can compare without changing what a capture says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HaltReason(::evm2::interpreter::InstrStop);

impl HaltReason {
    /// The halt a frame or a driven transaction ended with.
    #[must_use]
    pub const fn new(stop: ::evm2::interpreter::InstrStop) -> Self {
        Self(stop)
    }

    /// The engine's stop code.
    #[must_use]
    pub const fn stop(self) -> ::evm2::interpreter::InstrStop {
        self.0
    }
}

impl fmt::Display for HaltReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

impl Serialize for HaltReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The outcome of a single call frame, captured at `call_end`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameOutcome {
    /// `STOP`/`RETURN`/`SELFDESTRUCT`.
    Success { gas_used: u64, output: Bytes },
    /// `REVERT` — the frame reverted; `data` is the revert reason (the
    /// thing [`classify_revert`] consumes).
    Revert { gas_used: u64, data: Bytes },
    /// Any other halt (OOG, invalid opcode, call-too-deep, …): the engine's own
    /// stop code, which distinguishes an OOG-truncated march from a genuine
    /// invalid-opcode halt at low gas.
    Halt { gas_used: u64, reason: HaltReason },
}

/// A `call`/`create` frame's identity as its hook recorded it — everything a
/// [`CallFrame`] carries except the outcome, which only closing its bracket can
/// supply.
///
/// The calldata selector is the first 4 bytes of the call input (zero-padded if
/// shorter); `0x00000000` for value transfers with no calldata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameCall {
    /// The caller (the EOA or contract invoking this frame).
    pub caller: Address,
    /// The frame's target (the account whose storage/code runs).
    pub target: Address,
    /// The first 4 bytes of the calldata (the Solidity selector). For a
    /// `SharedBuffer` `CallInput` this is zero-padded (the interpreter passes
    /// optimized calldata through a shared memory buffer) — use
    /// [`CallFrame::data`] for the full input.
    pub selector: [u8; 4],
    /// The gas limit of the call.
    pub gas_limit: u64,
    /// The full calldata of the call (extracted from both `Bytes` and
    /// `SharedBuffer` `CallInput` forms), so a failing frame's exact input is
    /// attributable.
    pub data: Bytes,
}

impl FrameCall {
    /// Close this call at `depth` with `outcome` — the frame a [`CallTrace`]
    /// holds.
    #[must_use]
    pub fn close(self, depth: usize, outcome: FrameOutcome) -> CallFrame {
        CallFrame {
            depth,
            caller: self.caller,
            target: self.target,
            selector: self.selector,
            gas_limit: self.gas_limit,
            data: self.data,
            outcome,
        }
    }
}

/// A closed `call`/`create` frame — caller, target, calldata selector, gas, and
/// the [`FrameOutcome`] its bracket closed with.
///
/// A frame reaches a [`CallTrace`] only by closing (see [`FrameStack`]), so
/// `outcome` is never absent here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CallFrame {
    /// Call depth (1 = top-level `execute()`, 2 = first sub-call, …).
    pub depth: usize,
    /// The caller (the EOA or contract invoking this frame).
    pub caller: Address,
    /// The frame's target (the account whose storage/code runs).
    pub target: Address,
    /// The first 4 bytes of the calldata (the Solidity selector).
    pub selector: [u8; 4],
    /// The gas limit of the call.
    pub gas_limit: u64,
    /// The full calldata of the call (see [`FrameCall::data`]).
    #[serde(default)]
    pub data: Bytes,
    /// The outcome this frame's bracket closed with.
    pub outcome: FrameOutcome,
}

/// The captured call frames in call order — the order their `call`/`create`
/// hooks opened, regardless of when each bracket closed — so a parent precedes
/// its children and each frame's `depth` indents it in the nested tree.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CallTrace {
    /// Every closed frame; [`CallTrace`] owns the ordering contract.
    pub frames: Vec<CallFrame>,
}

impl CallTrace {
    /// The deepest non-`Success` frame in the trace (Revert OR Halt) — the
    /// frame that caused the top-level failure. Covers both the `Revert`
    /// case (`call_end` with revert data) and the `Halt` case (e.g. `0xfe`
    /// INVALID, OOG) — a `Halt` has no revert data, so `reverting_frame_label`
    /// (`Revert`-only) returns `None` for it; this method returns the halting
    /// frame so the strategy can attribute it (a Halt's bucket names its
    /// stop reason, never the `"empty"` bucket a data-less revert lands in).
    #[must_use]
    pub fn failing_frame(&self) -> Option<&CallFrame> {
        self.frames
            .iter()
            .filter(|f| !matches!(f.outcome, FrameOutcome::Success { .. }))
            .max_by_key(|f| f.depth)
    }

    /// The deepest `Revert` frame in the trace — the frame that caused the
    /// top-level revert (or `None` if no frame reverted). This is the
    /// *attribution* seam: the reverting target + selector + revert data.
    #[must_use]
    pub fn deepest_revert(&self) -> Option<&CallFrame> {
        self.frames
            .iter()
            .filter(|f| matches!(f.outcome, FrameOutcome::Revert { .. }))
            .max_by_key(|f| f.depth)
    }

    /// Render the whole trace as an indented, chronological listing of
    /// [`CallTrace::frames`] — one line per frame, indented by call depth,
    /// showing target + selector + outcome + gas — e.g. `execute() → v3c.swap
    /// → callback → v3a.swap → callback → V4_UNLOCK → unlockCallback → swap →
    /// … Halt`. `#[must_use]` debug aid for the `V4 dynamic swap Halt`
    /// attribution.
    #[must_use]
    pub fn render_debug(&self) -> String {
        use FrameOutcome as FO;
        let mut out = String::new();
        for f in &self.frames {
            let kind = match &f.outcome {
                FO::Revert { .. } => "revert",
                FO::Success { .. } => "ok",
                FO::Halt { .. } => "halt",
            };
            let gas = match &f.outcome {
                FO::Revert { gas_used, .. }
                | FO::Halt { gas_used, .. }
                | FO::Success { gas_used, .. } => *gas_used,
            };
            for _ in 0..f.depth.saturating_sub(1) {
                out.push_str("  ");
            }
            let reason = match &f.outcome {
                FO::Halt { reason, .. } => format!(" reason={reason}"),
                _ => String::new(),
            };
            let data = if matches!(kind, "revert" | "halt") {
                format!(" data=0x{}", alloy::primitives::hex::encode(&f.data))
            } else {
                String::new()
            };
            let _ = std::fmt::Write::write_fmt(
                &mut out,
                format_args!(
                    "d{} {}:0x{}:{} gl{} g{}{}{}\n",
                    f.depth,
                    f.target,
                    alloy::primitives::hex::encode(f.selector),
                    kind,
                    f.gas_limit,
                    gas,
                    reason,
                    data
                ),
            );
        }
        out
    }

    /// The deepest `Revert` frame + its `classify_revert` label (the
    /// bytes→label taxonomy from `degenbot_decoders::revert`, fed by the
    /// reverting *frame*'s data — NOT the top-level bubble). Returns `None`
    /// if no frame reverted.
    ///
    #[must_use]
    pub fn reverting_frame_label(&self) -> Option<(&CallFrame, String)> {
        self.deepest_revert().and_then(|f| match &f.outcome {
            FrameOutcome::Revert { data, .. } => {
                Some((f, degenbot_decoders::revert::classify_revert(data)))
            }
            FrameOutcome::Success { .. } | FrameOutcome::Halt { .. } => None,
        })
    }
}

/// One open frame: the call its hook recorded, and the swaps the logs inside it
/// staged until its bracket closes.
#[derive(Debug)]
pub struct FrameBracket {
    /// The frame's identity — its [`CallFrame`] once this bracket closes.
    pub call: FrameCall,
    depth: usize,
    slot: usize,
    tentative: Vec<CapturedSwap>,
}

/// What closing one bracket concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    /// The frame the bracket closed — now part of the trace.
    pub frame: CallFrame,
    /// How many swaps it had staged, which followed its outcome to a sink.
    pub staged_swaps: usize,
}

/// A frame end with no open frame to close: the interpreter fired a
/// `call_end`/`create_end` whose `call`/`create` this stack never saw. Reported
/// rather than swallowed, so a bracket asymmetry stays visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a frame end arrived with no open frame to close")]
pub struct UnmatchedBracket;

/// Everything one drain took off the frame stack, and what it left behind.
#[derive(Clone, Debug, Default)]
pub struct CaptureDrain {
    /// The closed frames; an open frame stays in `open_frames`, never here.
    pub trace: CallTrace,
    /// Swaps from frames that closed with a success, plus every swap whose log
    /// fired outside any frame.
    pub committed: Vec<CapturedSwap>,
    /// Swaps emitted inside a frame that closed with a non-success outcome —
    /// kept for the divergence diagnostic, never in `committed`.
    pub reverted: Vec<CapturedSwap>,
    /// Frames still open when the run ended (reported, not rendered).
    pub open_frames: Vec<FrameCall>,
    /// Every `log` hook invocation the run fired (non-swap and reverted-frame
    /// logs included) — the inspector's count, carried here so one drain is the
    /// run's whole capture. `None` when the draining layer does not own the
    /// hook count (a bare `FrameStack` drain), never a benign zero.
    pub log_full_count: Option<usize>,
}

/// The frame nesting protocol, in one place: a stack of open brackets, each
/// carrying the swaps staged inside it, and the two swap sinks their outcomes
/// resolve into.
///
/// A `call`/`create` hook opens a bracket, `call_end`/`create_end` closes the
/// innermost one, a decoded swap is staged into the innermost open frame (or
/// straight into the committed sink when none is open), and only closed frames
/// reach the trace. The depth a closed frame reports is its position in this
/// stack, so no counter can drift from the frames it describes.
#[derive(Debug, Default)]
pub struct FrameStack {
    brackets: Vec<FrameBracket>,
    /// One slot per opened frame, reserved at open and resolved at close; an
    /// open frame leaves `None` and is dropped on drain.
    closed: Vec<Option<CallFrame>>,
    committed: Vec<CapturedSwap>,
    reverted: Vec<CapturedSwap>,
}

impl FrameStack {
    /// Open a frame bracket.
    pub fn open(&mut self, call: FrameCall) {
        let depth = self.brackets.len() + 1;
        let slot = self.closed.len();
        self.closed.push(None);
        self.brackets.push(FrameBracket {
            call,
            depth,
            slot,
            tentative: Vec::new(),
        });
    }

    /// Stage one decoded swap in the innermost open frame, or in the committed
    /// sink when no frame is open.
    pub fn stage(&mut self, swap: CapturedSwap) {
        match self.brackets.last_mut() {
            Some(bracket) => bracket.tentative.push(swap),
            None => self.committed.push(swap),
        }
    }

    /// Close the innermost open frame with `outcome`: a success merges its staged
    /// swaps into the parent frame (or into the committed sink at the root), a
    /// non-success moves them to the reverted sink, and the closed frame fills
    /// its reserved trace slot.
    ///
    /// # Errors
    ///
    /// [`UnmatchedBracket`] when no frame is open — the end hook has no bracket
    /// to close, and the stack says so instead of dropping it.
    pub fn close(&mut self, outcome: FrameOutcome) -> Result<Closed, UnmatchedBracket> {
        let Some(FrameBracket {
            call,
            depth,
            slot,
            tentative,
        }) = self.brackets.pop()
        else {
            return Err(UnmatchedBracket);
        };
        let staged_swaps = tentative.len();
        let frame = call.close(depth, outcome);
        if matches!(frame.outcome, FrameOutcome::Success { .. }) {
            match self.brackets.last_mut() {
                Some(parent) => parent.tentative.extend(tentative),
                None => self.committed.extend(tentative),
            }
        } else {
            self.reverted.extend(tentative);
        }
        self.closed[slot] = Some(frame.clone());
        Ok(Closed {
            frame,
            staged_swaps,
        })
    }

    /// Take everything this stack accumulated and report what was still open.
    /// Both swap sinks and the trace drain together, so a caller can never take
    /// one and leave the other describing a different run. The log-hook count is
    /// its driver's (see [`Evm2SimInspector::drain`](crate::sim::evm2::inspectors::Evm2SimInspector::drain)),
    /// so it arrives here as 0.
    pub fn drain(&mut self) -> CaptureDrain {
        let brackets = std::mem::take(&mut self.brackets);
        CaptureDrain {
            trace: CallTrace {
                frames: std::mem::take(&mut self.closed)
                    .into_iter()
                    .flatten()
                    .collect(),
            },
            committed: std::mem::take(&mut self.committed),
            reverted: std::mem::take(&mut self.reverted),
            open_frames: brackets.into_iter().map(|bracket| bracket.call).collect(),
            log_full_count: None,
        }
    }

    /// How many frames are still open — a run whose hooks are unbalanced.
    #[must_use]
    pub fn open_frames(&self) -> usize {
        self.brackets.len()
    }

    /// How many swaps are staged inside the innermost open frame.
    #[must_use]
    pub fn staged(&self) -> usize {
        self.brackets
            .last()
            .map_or(0, |bracket| bracket.tentative.len())
    }
}

// Test assertions fail loudly by panicking, matching the crate convention.
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[cfg(test)]
mod tests {
    use super::*;
    use degenbot_decoders::v2_swap_decoder::V2_SWAP_TOPIC;

    fn success() -> FrameOutcome {
        FrameOutcome::Success {
            gas_used: 0,
            output: Bytes::new(),
        }
    }

    fn revert(data: &[u8]) -> FrameOutcome {
        FrameOutcome::Revert {
            gas_used: 0,
            data: Bytes::copy_from_slice(data),
        }
    }

    fn success_frame() -> CallFrame {
        FrameCall {
            caller: Address::ZERO,
            target: Address::ZERO,
            selector: [0u8; 4],
            gas_limit: 0,
            data: Bytes::new(),
        }
        .close(1, success())
    }

    fn revert_frame(data: &[u8]) -> CallFrame {
        FrameCall {
            caller: Address::ZERO,
            target: Address::repeat_byte(0x20),
            selector: [0u8; 4],
            gas_limit: 0,
            data: Bytes::new(),
        }
        .close(2, revert(data))
    }

    /// A call the stack can open, tagged only by its target.
    fn call(target: u8) -> FrameCall {
        FrameCall {
            caller: Address::ZERO,
            target: Address::repeat_byte(target),
            selector: [0u8; 4],
            gas_limit: 0,
            data: Bytes::new(),
        }
    }

    /// Stages a V2 `Swap`-shaped log emitted by `pool` — a distinct decode
    /// event per emitter, which is all the staging assertions need.
    fn stage_swap(stack: &mut FrameStack, pool: Address) {
        let log = alloy::primitives::Log::new_unchecked(
            pool,
            vec![
                V2_SWAP_TOPIC,
                Address::repeat_byte(0x11).into_word(),
                Address::repeat_byte(0x22).into_word(),
            ],
            Bytes::from(vec![0u8; 128]),
        );
        let swap = CapturedSwap::from_log(&log);
        assert!(swap.is_some(), "a V2 swap log decodes");
        if let Some(swap) = swap {
            stack.stage(swap);
        }
    }

    fn emitter(swap: &CapturedSwap) -> Address {
        swap.emitter
    }

    #[test]
    fn empty_trace_has_no_revert() {
        let trace = CallTrace::default();
        assert!(trace.deepest_revert().is_none());
        assert!(trace.reverting_frame_label().is_none());
    }

    #[test]
    fn render_debug_indents_by_depth_in_call_order() {
        let trace = CallTrace {
            frames: vec![
                FrameCall {
                    caller: Address::ZERO,
                    target: Address::repeat_byte(0xaa),
                    selector: [0x12, 0x34, 0x56, 0x78],
                    gas_limit: 0,
                    data: Bytes::new(),
                }
                .close(
                    1,
                    FrameOutcome::Success {
                        gas_used: 1000,
                        output: Bytes::new(),
                    },
                ),
                FrameCall {
                    caller: Address::repeat_byte(0xaa),
                    target: Address::repeat_byte(0xbb),
                    selector: [0xde, 0xad, 0xbe, 0xef],
                    gas_limit: 0,
                    data: Bytes::new(),
                }
                .close(
                    2,
                    FrameOutcome::Revert {
                        gas_used: 500,
                        data: Bytes::new(),
                    },
                ),
            ],
        };
        let rendered = trace.render_debug();
        assert!(rendered.contains(":0x12345678:ok gl0 g1000"), "{rendered}");
        assert!(
            rendered.contains("  d2 ") && rendered.contains(":0xdeadbeef:revert gl0 g500"),
            "{rendered}"
        );
        assert!(rendered.ends_with('\n'), "{rendered}");
    }

    /// A reverting child bubbles into its parent, so both frames close
    /// non-Success; attribution still names the deepest frame that reverted,
    /// not the outermost frame carrying the bubble.
    #[test]
    fn failing_frame_reports_the_deepest_reverting_child_when_the_parent_bubbles_the_revert() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        stack.open(call(0xa2));
        assert!(stack.close(revert(&[0x02])).is_ok(), "the child reverts");
        assert!(
            stack.close(revert(&[0x01])).is_ok(),
            "the parent bubbles the revert"
        );
        let trace = stack.drain().trace;
        for (name, frame) in [
            ("failing_frame", trace.failing_frame()),
            ("deepest_revert", trace.deepest_revert()),
        ] {
            let frame = frame.unwrap_or_else(|| panic!("{name} finds the reverting frame"));
            assert_eq!(frame.depth, 2, "{name} picks the deepest reverting child");
            assert_eq!(
                frame.target,
                Address::repeat_byte(0xa2),
                "{name} names the child target"
            );
        }
    }

    /// The reported frame is the reverting child even when its parent closed
    /// with Success, so attribution never blames the enclosing frame.
    #[test]
    fn failing_frame_reports_the_reverting_child_under_a_successful_parent() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        stack.open(call(0xa2));
        assert!(stack.close(revert(&[0x02])).is_ok(), "the child reverts");
        assert!(stack.close(success()).is_ok(), "the parent succeeds");
        let trace = stack.drain().trace;
        let failing = trace.failing_frame().expect("a failing frame");
        assert_eq!(failing.depth, 2);
        assert_eq!(failing.target, Address::repeat_byte(0xa2));
        let reverting = trace.deepest_revert().expect("a reverting frame");
        assert_eq!(reverting.depth, 2);
        assert_eq!(reverting.target, Address::repeat_byte(0xa2));
    }

    /// `render_debug` walks the trace in its documented call order, so a
    /// parent line precedes the indented child lines it encloses.
    #[test]
    fn render_debug_lists_nested_frames_parent_before_child() {
        let mut stack = FrameStack::default();
        stack.open(call(0xaa));
        stack.open(call(0xbb));
        assert!(stack.close(revert(&[0xbb])).is_ok(), "the child reverts");
        assert!(stack.close(success()).is_ok(), "the parent succeeds");
        let rendered = stack.drain().trace.render_debug();
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 2, "{rendered}");
        assert!(lines[0].starts_with("d1 "), "parent first: {rendered}");
        assert!(lines[0].contains(":ok "), "parent outcome: {rendered}");
        assert!(
            lines[1].starts_with("  d2 "),
            "child indented second: {rendered}"
        );
        assert!(lines[1].contains(":revert "), "child outcome: {rendered}");
    }

    #[test]
    fn deepest_revert_picks_deepest_among_ordered_frames() {
        let shallower = FrameCall {
            caller: Address::ZERO,
            target: Address::repeat_byte(0x20),
            selector: [0u8; 4],
            gas_limit: 0,
            data: Bytes::new(),
        }
        .close(1, revert(&[0xa1]));
        let trace = CallTrace {
            frames: vec![revert_frame(&[0xb2]), success_frame(), shallower],
        };
        let label = trace.reverting_frame_label();
        assert!(label.is_some());
        let (frame, _label) = label.unwrap();
        assert_eq!(
            frame.depth, 2,
            "the deeper revert wins over the later shallow one"
        );
        assert_eq!(frame.outcome, revert(&[0xb2]));
    }

    /// A frame end pairs with the INNERMOST open frame: closing a nested bracket
    /// leaves the parent open, so the trace's depths are the stack's positions.
    #[test]
    fn call_end_pairs_the_innermost_open_frame() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        stack.open(call(0xa2));
        assert_eq!(
            stack
                .close(success())
                .map(|closed| (closed.frame.target, closed.frame.depth)),
            Ok((Address::repeat_byte(0xa2), 2)),
            "the inner bracket closes"
        );
        assert_eq!(stack.open_frames(), 1, "the parent is still open");
        assert_eq!(
            stack
                .close(revert(&[0x01]))
                .map(|closed| (closed.frame.target, closed.frame.depth)),
            Ok((Address::repeat_byte(0xa1), 1)),
            "the parent closes"
        );
        assert_eq!(stack.drain().trace.frames.len(), 2);
    }

    /// A committed child's staged swaps merge into its parent frame, so the
    /// parent's outcome is what decides their fate.
    #[test]
    fn nested_commit_merges_into_the_parent_frame() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        stage_swap(&mut stack, Address::repeat_byte(0xb1));
        stack.open(call(0xa2));
        stage_swap(&mut stack, Address::repeat_byte(0xb2));
        assert_eq!(
            stack.close(success()).map(|closed| closed.staged_swaps),
            Ok(1),
            "the child commits"
        );
        assert_eq!(stack.staged(), 2, "both swaps now belong to the parent");
        assert!(stack.close(success()).is_ok(), "the parent commits");
        let drained = stack.drain();
        assert!(drained.reverted.is_empty(), "nothing reverted");
        assert_eq!(drained.committed.len(), 2);
    }

    /// A reverting child's swaps leave the committed sink and report in the
    /// reverted one — the V4-unlock diagnostic shape.
    #[test]
    fn reverted_frame_swaps_are_excluded_from_committed_and_report_in_reverted() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        stack.open(call(0xa2));
        stage_swap(&mut stack, Address::repeat_byte(0xc1));
        assert!(stack.close(revert(&[0x01])).is_ok(), "the child reverts");
        assert!(stack.close(success()).is_ok(), "the root commits");
        let drained = stack.drain();
        assert!(drained.committed.is_empty(), "no committed swap");
        assert_eq!(drained.reverted.len(), 1);
        assert_eq!(emitter(&drained.reverted[0]), Address::repeat_byte(0xc1));
    }

    /// A swap decoded outside every frame goes straight to the committed sink.
    #[test]
    fn a_swap_outside_any_frame_is_committed() {
        let mut stack = FrameStack::default();
        stage_swap(&mut stack, Address::repeat_byte(0xd1));
        assert_eq!(stack.drain().committed.len(), 1);
    }

    /// A frame end with no open bracket is a REPORTED refusal, not a swallowed
    /// one.
    #[test]
    fn an_unmatched_call_end_is_reported_not_dropped() {
        let mut stack = FrameStack::default();
        assert_eq!(stack.close(success()), Err(UnmatchedBracket));
        stack.open(call(0xa1));
        assert!(stack.close(success()).is_ok(), "the opened bracket closes");
        assert_eq!(stack.close(success()), Err(UnmatchedBracket));
    }

    /// A frame left open when the run ends is reported by the ONE drain, and is
    /// never rendered as a closed frame.
    #[test]
    fn drain_with_an_open_frame_reports_it() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        assert!(stack.close(success()).is_ok(), "the root closes");
        stack.open(call(0xa2));
        stage_swap(&mut stack, Address::repeat_byte(0xe1));
        let drained = stack.drain();
        assert_eq!(drained.trace.frames.len(), 1, "only the closed frame");
        assert_eq!(drained.open_frames.len(), 1);
        assert_eq!(drained.open_frames[0].target, Address::repeat_byte(0xa2));
        assert!(
            drained.committed.is_empty(),
            "an open frame's swaps are not committed either"
        );
        assert_eq!(stack.open_frames(), 0, "the drain is the reset");
    }

    /// An open frame can never be rendered as a halt: only closed frames reach a
    /// trace, so `render_debug` has no unpaired arm left to fall into.
    #[test]
    fn an_open_frame_is_never_rendered_as_a_halt() {
        let mut stack = FrameStack::default();
        stack.open(call(0xa1));
        assert_eq!(stack.drain().trace.render_debug(), "");
    }
}
