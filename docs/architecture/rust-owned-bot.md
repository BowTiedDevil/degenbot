# The Rust-owned settlement-arbitrage bot

The design reference for the settlement-arbitrage bot as a **Rust-owned engine with a Python cockpit**. This page is the design-history record the ADR log cites by section; the settled decisions it anticipates now live in ADRs (§18), and where this page and an accepted ADR disagree the ADR wins.

Use it for vocabulary — engine, cockpit, driver, layer, encode axis, injection stance — not as the current behavior spec.

## §1 The claim

Rust is the engine; Python is the cockpit. Pool state, swap math, event decoding, solvers, the pump loop, swap encoding, and submission encoding live in pyo3-free Rust crates. Python drives them: it builds sessions, registers pools, reads results, and owns operator-facing policy. The same engine is consumed two ways — a pure-Rust bot built from `cargo add degenbot`, and a Python driver over the thin PyO3 shell — and neither is a second implementation of the other.

The test this framing has to pass is the AGENTS.md one: a project must be able to build a complete MEV bot in Rust alone. A capability that only exists in Python is, by this document's measure, not in the engine yet.

## §3 The three layers

Polars-inspired, and the *stateful* specialization of the generic "pure core / thin wrapper / Python convenience" convention (ADR-005):

| Layer | What it may do | What it may not do |
|---|---|---|
| **pure core** (Rust) | typed state, pure arithmetic, I/O through injected capability | no FFI types, no GIL, no Python-visible error types |
| **thin wrapper** (PyO3 handles) | own the sharing mechanism: a handle over the shared state lock, converting at the seam | no domain logic; no second state copy |
| **Python convenience** | ergonomics, policy, path composition predicates, reporting | no math, no encoding, no decoding, no pool-state truth |

The wrapper is the sharing mechanism, not a copy: one `Arc<RwLock<Core>>` per chain session, handles on both sides of the FFI pointing at the same allocation. Python does not own a parallel state model, and a Python object that needs core state reads it through the handle.

## §6 The engine's streams

### §6.1 The block stream — `block_tx.send` (Python reads this)

The bot's block clock comes from a forwarded `newHeads` stream, NOT from the result batch. `ResultBatch::solve_block` lags by the debounce delay and only advances on a send, so using it as a clock means the bot sleeps through quiet blocks.

`BlockNotification` is the dedicated channel message and travels parallel to `result_tx`: a block number plus the block metadata a driver needs to advance its clock (timestamp, base fee, gas used, gas limit). The engine forwards it as soon as the subscription delivers a head; it is never inferred from a solve result.

Consequence for a driver: read the block clock from the block stream, read solve outcomes from the result stream, and never derive one from the other. A pure-Rust driver receives both because they are public stream ends, not Python-only plumbing.

## §10 Encoding

### §10.1 The encode axis

Encoding is a core capability: the primitive opcode builders and the path composers are canonical Rust (ADR-005), with the `cmd_executor` contract's Vyper source as the one source of truth for the wire format. The per-path-type composers assemble primitives into a complete command-stream payload; the Python side selects a path and an encode option set and never assembles bytes.

The encode axis is per path and is where policy decisions that used to be operator switches now live. The clearest case: ERC6909 profit capture is not a switch — it is `EncodeOptions::capture = ProfitCapture::Erc6909`, chosen per path. There is no process-wide "capture profit" mode, because a batch that captures for one path and settles for another is a property of the path, not of the process.

### §10.2 Sign conventions

Sign is where an encoder silently becomes wrong, so it is stated once here and in every builder's doc:

| Family | Wire convention |
|---|---|
| V3 | `amountSpecified` is a positive `uint96` for an exact-input hop; the contract negates it internally |
| V4 | the compact `uint96` amount accepted by the encoder is **positive** (exact-input); the contract negates it to a negative `amountSpecified` internally |
| V4 batch | the same positive-compact rule per hop; the batch frame decides settle vs. settle-skip, not the sign |

A negative amount crossing the encoder is therefore an error, not a direction: direction is carried by the pool key's zero-for-one flag.

### §10.3 Native ETH and WETH

`NATIVE_CURRENCY_ADDRESS` (`address(0)`) is V4's native-ETH currency, and WETH and native ETH are distinct PoolManager delta currencies. A path that crosses the WETH↔native boundary therefore needs an explicit bridge inside the flash-loan frame: `WETH_DEPOSIT` (wrap) or `WETH_WITHDRAW` (unwrap) between the hops that change representation. Nothing in the swap opcodes converts between them, and a hop that assumes the conversion happens implicitly settles the wrong currency — the failure mode is a revert at settlement, one gas-burning round trip later.

## §11 Execution and submission

### §11.4 The injection stance

The executor contract is pre-deployment and is operated through **state-override code injection**: the simulation overlay is seeded with the executor bytecode at the executor's address, so a simulated call runs exactly the bytecode `contracts/` bakes rather than whatever a chain happens to hold. That makes "the current executor" a property of the repository, not of a deployed address — a distinction that matters whenever a decision is recorded against "the deployed contract".

The stance is a typed configuration key, `simulation.inject_executor_code` (`DEGENBOT_INJECT_EXECUTOR_CODE`), whose declared default is `false`:

- `true` means simulate against injected bytecode, which is the dry-run/dev posture — injection mode also holds live submission off for safety;
- the bare OS name `INJECT_EXECUTOR_CODE` is **retired** and refused with a pointed error naming the typed key, because an export the schema no longer reads would be a silent no-op on a bot whose operator believed it had switched the stance.

The typed default postdates ADR-034's "defaults to `1`" reading, which described the pre-typed-key flag; the current truth is the schema row and the retirement refusal, both of which move together.

## §13 Topology

### §13.1 The capability map

Four layers, each able to use the ones beneath it (`foundation` ⊂ `engine` ⊂ `integrations`; `shells` and the `facade` compose):

| Layer | Crates | Role |
|---|---|---|
| foundation | `degenbot-core`, `-config`, `-db`, `-rpc`, `-substrate`, `-pools`, `-math`, `-decoders`, `-execution`, `-executor`, `-pathfinding`, `-pool-updater`, `-primitives`, `-abi`, `-eventhub`, `-ingestion`, `-order-index`, `-runs`, `-uniswap` | typed state, arithmetic, I/O capabilities, encoding |
| engine | `degenbot-bot`, `-arbitrage`, `-simulation`, `-workers`, `-strategy`, `-submission`, `-batch-executor` | the pump, the solve/dispatch pipeline, the fleet, simulation |
| integrations | `degenbot-aave`, `-fork`, `-price` | protocol and environment integrations |
| shells | `degenbot-python`, `-cli-core`, `-cli` | the PyO3 driver and the one console |
| facade | `degenbot` | the `cargo add` umbrella; one alias per capability crate |

The authoritative capability → home → door-item → consumer map is {doc}`../capabilities`, pinned by `tests/architecture_gates.rs`; this table is the shape, not the census.

### §13.2 The two-Bot description (retired)

This page originally described **two** state roots per chain: a library session (`PyBot` over its own `Arc<RwLock<Bot>>`) and a second `Bot` created by the arbitrage engine, registered independently. The duplication was load-bearing for correctness at the time — registration panicked on a duplicate address, so the backrun example had to register the same pools twice — and the price was the stale-encoding symptom §17 records.

The description is **retired**. ADR-006 D1+D4 replaced it: the engine adopts the Bot's shared `Arc<RwLock<BotState>>`, and the Python `Bot` owns the engine (the user drives the Bot, never `bot._py_bot`). One chain session has one state root. A reader arriving here from an ADR citation should read §13.2 as history: two-Bot topologies are a defect, and the shared-core invariant is what replaced them.

## §17 The stale-state root cause, and its closure

The symptom: encoding used amounts from the block the path was composed in, while the pump went on mutating a different state root. A long-running solve could therefore encode a swap against reserves the engine no longer held — the documented "encoding uses amounts from the same block (before dispatch); long-term fix is Rust-owned encoding" caveat.

The root cause was structural: two `BotState` roots, with the encoder reading one and the pump mutating the other. The fix was not a lock change or a reorder — it was the removal of the second root. With one shared `Arc<RwLock<BotState>>`, the values the encoder reads and the values the pump writes are the same values, and pointer identity is the proof: the engine and a peer `Bot` hold the same allocation, so a write through either side is visible to the other.

The residual that survives is honest and bounded: a path is composed against a state snapshot, and a block that lands mid-cycle changes the world before the swap executes. That is staleness, not a split state root, and it is what simulation and the pre-commit checks are for. The lock-ordering rule from ADR-003 still applies — engine paths may nest core guards inside the engine mutex, core-only paths never re-enter the engine — and it is what keeps the single root from deadlocking.

## §18 What the ADRs own now

| Topic | Owning decision |
|---|---|
| FFI topology: shared lock, handle split, session ownership | ADR-003, ADR-005 |
| One Bot per chain; engine adopts the shared core | ADR-006 (D1, D2, D4) — supersedes §13.2 and closes §17 |
| One public Rust driver (`EngineDriver`), the stage seam, the result stream | ADR-050 |
| Capability layers, crate homes, door items | ADR-084, `docs/capabilities.md` |
| In-process revm as the sole simulation executor | ADR-019 |
| ERC6909 capture as an encode axis, injection stance | ADR-034 |
| The one console over the same composition root | ADR-051, `docs/rust-cli.md` |

## Owner

- **Maintainer:** the `degenbot-bot` owner (the engine's state, streams, and driver), with `degenbot-executor` owning §10's encode conventions.
- **Truth of the design decisions:** the ADR log (table in §18). This page is a design-history reference; it records the vocabulary and the reasoning, and the ADR supersedes it wherever they differ.
- **Truth of the code map:** {doc}`../capabilities` and the facade's alias list.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
