# Inspector-captured simulation diagnostics

How a simulated run becomes attributable evidence: which contract failed, at what
call depth, with what revert data and what label — and what each hop's pool
actually emitted. The capture is one `Inspector` inside the EVM; every consumer
(Rust strategy, FFI record, Python renderer) reads the same engine-neutral
structs, so "the simulation says hop 2 underperformed" is a claim backed by the
run's own logs rather than a second RPC round trip. On the production path the
same evidence is assembled from the executed transaction's state layer instead
of the inspector hooks (evm2's frame dispatch is inspector XOR JIT runner) — see
*Two capture mechanisms*.

## Where the seam lives

| Layer | Home | Shape |
| --- | --- | --- |
| The inspector | `rust/crates/engine/degenbot-simulation/src/sim/evm2/inspectors.rs` | `Evm2SimInspector`, the composite `Inspector<BaseEvmTypes>` impl |
| Capture vocabulary | `.../src/sim/capture/` | `FrameCall`/`CallFrame`/`CallTrace`/`FrameOutcome`, `FrameStack`, `CaptureDrain`, `CapturedSwap`/`SwapFamily`, `CollectedSlots` |
| Per-block handle | `.../src/sim/evm2/handle.rs` | `Evm2BlockSimHandle` bakes the inspector into the shared EVM at build |
| Sequence capture | `.../src/sim/evm2/session.rs` | `Evm2SequenceCapture` (trace, swaps, reverted swaps, log count, access list) |
| Strategy record | `rust/crates/engine/degenbot-arbitrage/src/simulator.rs` | `SimResult.captured_swaps`; `SimFailure.{reverting_frame, captured_swaps, reverted_swaps, log_hook_firings, call_trace}` (the last three absent when no inspector ran); `RevertingFrame` |
| Retained state read | `rust/crates/engine/degenbot-bot/src/arb_engine/diagnostic.rs` | `DiagnosticPoolState`, `DiagnosticHop`, `DiagnosticPathState`, `FieldDiff`, `compute_field_diffs`, `diagnostic_path_state` |
| Classifier | `rust/crates/engine/degenbot-arbitrage/src/pool_divergence.rs` | `is_solver_calc_failure`, `diverging_pool_keys` |
| FFI records | `rust/crates/shells/degenbot-python/src/simulation/render.rs` | plain `dict` records (no pyclass, no dataclass) |
| Driver renderers | `src/degenbot/runner/_render.py` | the `[sim-fail]` / `[sim-diag]` log lines |

## The composite inspector

One struct, one frame stack, one slot set, one hook counter:

```rust
pub struct Evm2SimInspector {
    frames: FrameStack,
    slots: CollectedSlots,
    log_count: usize,
}
```

The capture vocabulary lives in `sim::capture` and carries no engine types, so
it is the contract and the inspector is hook bindings over it. `FrameStack`
owns the whole nesting protocol — the open brackets, the closed frames, both
swap sinks — and the `Inspector<BaseEvmTypes>` impl translates evm2 hooks into
its verbs:

| evm2 hook | Fires | Drives |
| --- | --- | --- |
| `step` | every opcode | on `SLOAD`/`SSTORE`, records the stack-top slot for the running frame's destination into `CollectedSlots` |
| `log` | at LOG emission | decodes the log into a `CapturedSwap` and `FrameStack::stage`s it — into the innermost open bracket, or straight into the committed sink when no frame is open — and counts the firing |
| `call` / `create` | at frame entry | `FrameStack::open(FrameCall)` (caller, target, calldata selector, full calldata, gas limit) opens a bracket |
| `call_end` / `create_end` | at frame exit, LIFO | `FrameStack::close(outcome)` closes the innermost open bracket: a `Success` merges its staged swaps into the parent (or into the committed sink at the root), a non-success moves them to the reverted sink, and the closed frame joins the trace. An end hook with no bracket to close is `Err(UnmatchedBracket)` — reported, not swallowed |

Draining is one typed move, not a set of per-buffer getters: `inspector_mut()`
on the EVM downcasts to `Evm2SimInspector` and `drain() -> CaptureDrain` takes
the closed frames, both swap sinks, the frames still open and the log-hook count
in ONE move, so the trace and the swaps can never describe different runs.
`take_access_list()` stays separate because the slot collector is a different
accumulation — the EIP-2930 list. `log_count()` reports every `log` hook firing
(non-swap logs and reverted-frame logs included) — the "did the hook fire at
all" diagnostic. Inside a journaled sequence the inspector rides the EVM by the
slot (`transact_with_inspector`) and `settle_capture` performs the same single
drain, so the capture comes back as `Evm2SequenceCapture` and nothing needs a
second borrow of the local EVM.

## The captured vocabulary

```rust
pub enum FrameOutcome {
    Success { gas_used: u64, output: Bytes },
    Revert { gas_used: u64, data: Bytes },   // classify_revert input
    Halt { gas_used: u64, reason: String },
}

pub struct FrameCall {      // what the entry hook recorded
    pub caller: Address,
    pub target: Address,
    pub selector: [u8; 4],     // first 4 calldata bytes, zero-padded
    pub gas_limit: u64,
    pub data: Bytes,           // full calldata
}                              // ...and no outcome: only closing a bracket supplies it

pub struct CallFrame {
    pub depth: usize,          // 1 = top-level execute()
    pub caller: Address,
    pub target: Address,
    pub selector: [u8; 4],
    pub gas_limit: u64,
    pub data: Bytes,
    pub outcome: FrameOutcome, // never absent: an open frame is not in a trace
}

pub struct CallTrace { pub frames: Vec<CallFrame> }

pub struct CaptureDrain {
    pub trace: CallTrace,              // the CLOSED frames, in call order
    pub committed: Vec<CapturedSwap>,  // success frames + logs outside any frame
    pub reverted: Vec<CapturedSwap>,   // non-success frames' swaps (diagnostic)
    pub open_frames: Vec<FrameCall>,   // still open at run end: reported, not rendered
    pub log_full_count: usize,         // every log hook firing
}

pub struct CapturedSwap {
    pub emitter: Address,      // the emitting pool / PoolManager
    pub family: SwapFamily,    // V2 | V3 | V4
    pub amount0: I256,         // signed: positive = token received
    pub amount1: I256,
    pub sqrt_price_x96: U256,  // V3/V4; zero for V2
    pub liquidity: U256,       // V3/V4; zero for V2
    pub tick: i32,             // V3/V4; zero for V2
}
```

`CallTrace` answers the attribution questions directly: `failing_frame()` (the
deepest non-`Success` frame, covering `Revert` and `Halt`), `deepest_revert()`
(`Revert` only), `reverting_frame_label()` (that frame plus its
`classify_revert` label), and `render_debug()` (indented chronological listing
of the whole call sequence — the debug aid for a deep multi-hop failure).

A frame reaches a `CallTrace` only by closing its bracket, so every frame in
a trace carries the outcome its own bracket closed with and a trace never holds
an unpaired frame. What was still open when the run ended is
`CaptureDrain::open_frames` — reported, so an unbalanced hook pair stays
visible, and deliberately not rendered as a frame that has no outcome. An end
hook with no bracket to close is `Err(UnmatchedBracket)` out of
`FrameStack::close`, the other half of the same asymmetry.

`CapturedSwap` stores decoded fields, never a raw `Log`. V4 emits from the
PoolManager while the V4 decoder carries only `pool_id`, so `from_log` takes the
emitter from the log's own address rather than from any decoded field.

## Two capture mechanisms

evm2's frame dispatch is inspector XOR interpreter-runner, so the production
inspector and the JIT runner cannot both ride a frame. `Evm2CaptureMode` makes
the choice explicit per journaled sequence:

- **`Seam` (production).** The step runs as a plain transaction with the JIT
  runner engaged, and the capture is assembled post-hoc from the state layer:
  slots from the executed transaction's `account_changes()` (every slot loaded
  or written), swaps from the result's journal-scoped committed logs. The
  journal already drops reverted-frame logs, which is the same set the
  `FrameStack` bracket scoping reproduces incrementally. `CallTrace` and the
  reverted-swap diagnostic have no state-layer source and come back empty.
- **`Inspector` (diagnostic).** The composite inspector rides the step via
  `transact_with_inspector` on the interpreted path, giving the full call trace
  and the reverted-frame swaps behind the divergence diagnostic.

`rust/tools/engine-lab/src/bin/capture_seam_probe/main.rs` is the equivalence gate
between them: the seam's slot and swap sets must equal the inspector's, with the JIT
backend reporting compiled execution.

## Revert and halt attribution

`SimFailure` carries the failing frame, not just the top-level bubble:

```rust
pub struct RevertingFrame {
    pub depth: usize,
    pub target: Address,
    pub selector: [u8; 4],
    pub revert_data: Bytes,     // empty for a Halt
    pub label: String,          // classify_revert(revert_data)
    pub outcome_kind: &'static str, // "revert" | "halt"
    pub gas_used: u64,
}
```

`FailBuckets::record_revert` stores it beside the bucket label, the captured
swaps seen before the failure, the solver's `optimal_input` and its
`hop_outputs`. `classify_revert` (`degenbot-decoders::revert`) is unchanged —
it is simply fed the failing frame's own data instead of the top-level bubble.
A `Halt` (out-of-gas, invalid opcode, call-too-deep) carries no revert data, so
it lands in the `empty` bucket with `outcome_kind = "halt"`; `outcome_kind` plus
`gas_used` (against the frame's `gas_limit`) is what separates an OOG-truncated
march from a clean `require` failure.

When no trace was captured (the `Seam` mode above), the strategy synthesizes the
frame from the failing call's own envelope — top-level target, depth 1, the
envelope's selector — which is honest for the common executor-level
`REVERT`/`INVALID` and is explicitly not inner-pool attribution. Inner-frame
attribution requires the `Inspector` capture mode.

## Swap capture replaces the on-chain recompute

The pools' own `swap()` calls emit `Swap` logs during `execute()`; the log hook
decodes them with `degenbot-decoders` (`decode_v2_swap_log`,
`decode_v3_swap_log`, `decode_v4_swap_log`), so "did the solver's
`hop_outputs[i]` match reality" is a comparison between a captured amount and a
solver-reported number — no Multicall3 re-fetch, no `getAmountOut` recompute, no
tick-map fetch, no storage-layout coupling.

Two properties make the captured amount the hop output:

- **V2 keys on `Swap`, not `Sync`.** V2 pairs emit both `Sync` (reserves) and
  `Swap` (in/out amounts). Capturing `Sync` leaves amounts underivable from a
  single event; capturing `Swap` and mapping `amount0 = amount0_out -
  amount0_in` gives the V3 signed convention (positive = received by the
  swapper).
- **Reverted frames are scoped out.** `log` fires at LOG emission, before the
  enclosing frame's revert resolves, so a swap emitted in a reverting sub-call
  would over-capture against the on-chain receipt. `FrameStack::stage` only
  ever puts a decoded swap inside a bracket (or the committed sink at the root),
  and `FrameStack::close` settles that bracket by its own outcome: a `Success`
  merges the staged swaps into the parent frame, a non-success moves them to the
  reverted sink. So `CaptureDrain::committed` holds committed frames only, and
  `CaptureDrain::reverted` is the divergence diagnostic that distinguishes "the
  hop never committed" from "the bracket misclassified a commit".

Both rules are the ones the capture was built to satisfy, and the recorded
evidence is what motivated them: the reverted-frame over-capture surfaced at
block 25615015 tx[0] (8 reverted-frame logs against 22 receipt commits), and the
V2/V3 byte-exact capture held at block 25612576. The `swap_capture_correctness`
mainnet probe binary that produced those numbers retired with the revm lab
cluster; the recorded numbers remain the reference, and the offline
`tier3_*_pool_swap_vs_reference_bytecode` suites in `degenbot-simulation/tests/`
gate the same claim against the reference pool bytecode without needing RPC.

## Consumers

- **`SimResult.captured_swaps`** — the success path's per-hop actual amounts.
- **`SimFailure`** — `reverting_frame`, `captured_swaps` (the swaps seen before
  the failure, which is *why* a partial fill blew a price limit),
  `reverted_swaps`, `log_hook_firings`, and `call_trace` (a compact per-frame
  `depth,target,selector,outcome_kind,gas_used` summary for the no-profit
  case).
- **The classifier** — `is_solver_calc_failure` answers the dispatch question:
  `SolverCalc` means the failure carries captured swaps whose swapper-received
  output amount differs from the solver's `hop_outputs[i]` (a count mismatch is
  deliberately *not* `SolverCalc`). The output side is family-aware
  (`CapturedSwap::output_amount`): V2/V4 amounts are the swapper's delta, so the
  output is the positive side; V3's `Swap` amounts are the POOL's delta, so the
  output is the negative side and the positive side is the input. `diverging_pool_keys` names the mismatching hops so the
  feedback path can penalize those pools. The other verdicts in the log
  taxonomy (`Encoding`, `Drift`, `Unknown`) are render-side labels, not
  dispatch policy.
- **The FFI** — `degenbot-python/src/simulation/render.rs` builds plain dicts: `reverting_frame`
  (depth/target/selector/revert_data/label/outcome_kind/gas_used),
  `captured_swaps` and `reverted_swaps` rows
  (family/emitter/amount0/amount1/sqrt_price_x96/liquidity/tick), `hop_outputs`
  and `optimal_input` as the expected half. No business logic crosses the
  boundary.
- **The driver** — `src/degenbot/runner/_render.py` renders `[sim-fail]` /
  `[sim-diag]` from those dicts; `simulate_in_process_revert_probe` and
  `simulate_in_process_success_probe` expose the in-process path over
  `CacheDB<EmptyDB>` so Python can drive a fixture with no RPC at all.

## The `diagnostic.rs` boundary

The file's on-chain-recompute half — `fetch_onchain`, the
`recompute_v2/v3/v4_amount_out` family, the Multicall3 batching, the hand-rolled
ABI hex parsers, `HopRecompute` and `DiagnosticHop::recompute` — is gone;
capture replaced it. What remains is the engine-state-read half, which answers a
different question: `DiagnosticPoolState`/`DiagnosticHop`/`DiagnosticPathState`
plus the pure typed diff utilities `FieldDiff` and `compute_field_diffs`, served
by `diagnostic_path_state` with no RPC.

## Proof

- **Tier 1 (reachability)** —
  `rust/crates/facade/degenbot/tests/reachability.rs` asserts that every core
  crate the PyO3 binding delegates into is re-exported by the umbrella crate.
  That is what makes `simulate_in_process_with_db` and the captured structs
  resolvable from a standalone `cargo add degenbot` consumer.
- **Tier 2 (dual-driver behavioral parity)** — the shared fixture
  `tests/standalone_parity/fixtures/inspector_cafebabe_revert.json` (a
  `0xcafebabe` `REVERT` stub executor over a 2-hop V2 path against
  `CacheDB<EmptyDB>`) is asserted byte-exact by both halves:
  `rust/crates/facade/degenbot/tests/parity_inspector.rs` (Rust consumer) and
  `tests/standalone_parity/test_inspector_dual_driver.py` (Python consumer via
  the PyO3 probe). The oracle is a recorded constant — the evm2 run is the
  truth — so a dropped field, a changed address format or a re-rendered revert
  payload makes the two consumers disagree with the fixture.
- **Capture equivalence** — the `capture_seam_probe` development instrument,
  `rust/tools/engine-lab/src/bin/capture_seam_probe/main.rs` (see above; it is a tool
  binary now, not a simulation example).
- **Offline pool truth** — the `tier3_*` reference-bytecode suites in
  `degenbot-simulation/tests/` run the canonical pool contracts on evm2 and
  prove the Rust swap math byte-exact against them, so the amounts the capture
  reports are checked against the same engine that produced them.

## Superseded revm-era API

The capture landed with revm first; the shapes below no longer exist and are
listed so a reader arriving from older notes can map them onto the evm2 stack.

| Retired | Current reality |
| --- | --- |
| `SimInspector`, a nested tuple `(AccessListCollector, (CallTraceInspector, SwapEventCaptureInspector))` type parameter on `BlockEvm` — the nesting was forced by revm's 2-tuple blanket `Inspector` impl | `Evm2SimInspector`, one struct implementing `Inspector<BaseEvmTypes>` over one shared `FrameStack` and slot set |
| revm `Inspector::log_full` for LOG opcodes (`log` fired only on the frame-init value-transfer path) | evm2's single `log` hook fires at LOG emission |
| revm `frame_start`/`frame_end` driving the swap frame stack | evm2 `call`/`create` and `call_end`/`create_end` drive it |
| `Rc<RefCell<…>>` inspector handles drained through `AccessListHandle`/`CallTraceHandle`/`SwapEventCaptureHandle` | typed retrieval: `inspector_mut()` + `NonStaticAny` downcast + `drain() -> CaptureDrain`, beside `take_access_list()` |
| `sim::evm::simulator::BlockSimHandle` and its `sim::evm` module | `sim::evm2::handle::Evm2BlockSimHandle` |
| `WrapDatabaseAsync<AlloyDB>` as the production cold-miss adapter | `BlockingAsyncDb` over `AlloyAsyncDb` |
| `format_sim_diag_line` in the Python oracle scripts | `simulation/render.rs` dict records + `_render.py` |
