//! The evm2 composite inspector — the access-list collector, call trace, and
//! swap-event capture in ONE evm2 `Inspector`. evm2's typed-retrieval surface
//! (`inspector_mut` + `NonStaticAny` downcast) removes the `Rc<RefCell>` handle
//! pattern: the inspector stays in the EVM across runs and the caller drains
//! through a downcast.
//!
//! Every captured type and the whole frame-nesting protocol is the SHARED
//! engine-neutral shape from `sim::capture` — this module is hook bindings only:
//!
//! - swap capture + call trace — ONE [`FrameStack`]: the `call`/`create` hooks
//!   open a bracket, the `log` hook stages a decoded swap in the innermost open
//!   one, and `call_end`/`create_end` closes it with the frame's `InstrStop`
//!   (`is_success` is the three-variant set). Only closed frames reach the
//!   trace, and a frame's swaps follow its outcome into one sink.
//! - access list — `CollectedSlots`, driven by the `step` hook on
//!   `SLOAD`/`SSTORE` (the slot is the stack top).

use alloy::primitives::B256;
use alloy::rpc::types::eth::AccessList;

use ::evm2::interpreter::{op, Interpreter, Message, MessageResult};
use ::evm2::{BaseEvmTypes, Inspector};

use crate::sim::capture::CollectedSlots;
use crate::sim::capture::{
    CaptureDrain, CapturedSwap, FrameCall, FrameOutcome, FrameStack, HaltReason, UnmatchedBracket,
};

/// The evm2 composite inspector (see the module doc). `Default` — set into
/// the EVM once at build; drained after runs via [`Self::drain`].
#[derive(Debug, Default)]
pub struct Evm2SimInspector {
    frames: FrameStack,
    slots: CollectedSlots,
    log_count: usize,
    /// End hooks that arrived with no matching open bracket; counted rather
    /// than silently losing a frame from the trace.
    unmatched_brackets: usize,
}

impl Evm2SimInspector {
    /// Take everything one run captured — the closed frames, both swap sinks,
    /// the log-hook count, and whatever was still open — in ONE move, so the trace
    /// and the swaps can never describe different runs.
    pub fn drain(&mut self) -> CaptureDrain {
        let mut drained = self.frames.drain();
        drained.log_full_count = Some(std::mem::take(&mut self.log_count));
        drained
    }

    /// Every `log` hook invocation count (diagnostic — includes non-swap logs and
    /// reverted-frame logs).
    #[must_use]
    pub fn log_count(&self) -> usize {
        self.log_count
    }

    /// End hooks that found no matching frame bracket to close.
    #[must_use]
    pub fn unmatched_brackets(&self) -> usize {
        self.unmatched_brackets
    }

    /// Close the innermost frame bracket, counting (and logging) an unmatched
    /// end hook instead of silently discarding it.
    fn close_frame(&mut self, outcome: FrameOutcome) {
        if let Err(UnmatchedBracket) = self.frames.close(outcome) {
            self.unmatched_brackets += 1;
            tracing::warn!("evm2 inspector: unmatched frame end hook (no open bracket)");
        }
    }

    /// Drain the collected slot set into an EIP-2930 access list + reset
    /// (see `AccessListHandle::take_access_list`).
    pub fn take_access_list(&mut self) -> AccessList {
        self.slots.take_access_list()
    }
}

/// The first 4 bytes of the calldata, zero-padded if shorter (`0x00000000`
/// for value transfers with no calldata). The field contract is
/// [`FrameCall::selector`].
fn selector_of(input: &[u8]) -> [u8; 4] {
    let mut s = [0u8; 4];
    let n = input.len().min(4);
    s[..n].copy_from_slice(&input[..n]);
    s
}

/// Map an evm2 message result to the shared `FrameOutcome`: `is_success` →
/// Success, `Revert` → Revert, anything else → Halt; the gas figure is the
/// after-refund `used`.
fn outcome_of(result: &MessageResult<BaseEvmTypes>) -> FrameOutcome {
    let gas_used = result.gas.used();
    if result.stop.is_success() {
        FrameOutcome::Success {
            gas_used,
            output: result.output.clone(),
        }
    } else if result.stop == ::evm2::interpreter::InstrStop::Revert {
        FrameOutcome::Revert {
            gas_used,
            data: result.output.clone(),
        }
    } else {
        FrameOutcome::Halt {
            gas_used,
            reason: HaltReason::new(result.stop),
        }
    }
}

impl Inspector<BaseEvmTypes> for Evm2SimInspector {
    /// Record the slot on every `SLOAD`/`SSTORE` (the slot is the stack top,
    /// the address the running frame's destination).
    fn step(&mut self, interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
        let opcode = interp.opcode();
        if opcode == op::SLOAD || opcode == op::SSTORE {
            let address = interp.message().destination;
            if let Some(&slot) = interp.stack().last() {
                self.slots.record(address, B256::from(slot));
            }
        }
    }

    /// Fires at LOG emission (evm2's single unified hook). A decoded swap is
    /// staged in the innermost open frame.
    fn log(&mut self, log: &alloy::primitives::Log, _host: &mut ::evm2::Evm<'_, BaseEvmTypes>) {
        self.log_count += 1;
        if let Some(swap) = CapturedSwap::from_log(log) {
            self.frames.stage(swap);
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &mut Message<BaseEvmTypes>,
    ) -> Option<MessageResult<BaseEvmTypes>> {
        self.frames.open(FrameCall {
            caller: message.caller,
            target: message.destination,
            selector: selector_of(message.input.as_bytes(interp.memory())),
            gas_limit: message.gas_limit,
            data: message.input.to_bytes(interp.memory()),
        });
        None
    }

    fn call_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        _message: &Message<BaseEvmTypes>,
        result: &mut MessageResult<BaseEvmTypes>,
    ) {
        self.close_frame(outcome_of(result));
    }

    fn create(
        &mut self,
        _interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &mut Message<BaseEvmTypes>,
    ) -> Option<MessageResult<BaseEvmTypes>> {
        self.frames.open(FrameCall {
            caller: message.caller,
            // A create message carries the contract address evm2 derived when it
            // built the message, so the frame names the account its initcode runs
            // in rather than a stand-in. A create has no calldata: the initcode
            // rides `message.input`, and `0x00000000` is the documented
            // no-selector spelling.
            target: message.destination,
            selector: [0u8; 4],
            gas_limit: message.gas_limit,
            data: alloy::primitives::Bytes::new(),
        });
        None
    }

    fn create_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        _message: &Message<BaseEvmTypes>,
        result: &mut MessageResult<BaseEvmTypes>,
    ) {
        self.close_frame(outcome_of(result));
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::Bytes;

    use super::{Evm2SimInspector, FrameOutcome};

    /// An unmatched end hook is counted (and logged), never silently dropped.
    #[test]
    fn an_unmatched_frame_end_is_counted_not_discarded() {
        let mut inspector = Evm2SimInspector::default();
        inspector.close_frame(FrameOutcome::Success {
            gas_used: 0,
            output: Bytes::new(),
        });
        assert_eq!(inspector.unmatched_brackets(), 1);
    }
}
