//! The engine's capture vocabulary: the decoded, engine-neutral shapes the
//! composite inspector produces — [`CapturedSwap`], the
//! [`FrameStack`] nesting protocol that yields a [`CallTrace`], and the
//! access-list slot collector.

pub mod access_list_slots;
pub mod call_trace;
pub mod swap_event;

pub use access_list_slots::CollectedSlots;
pub use call_trace::{
    CallFrame, CallTrace, CaptureDrain, Closed, FrameBracket, FrameCall, FrameOutcome, FrameStack,
    HaltReason, UnmatchedBracket,
};
pub use swap_event::{CapturedSwap, PostSwapScalars, PostSwapState, SwapFamily};
