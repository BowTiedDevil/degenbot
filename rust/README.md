# Rust workspace architecture map

This map is the contributor's short guide to the Rust workspace. The
[workspace manifest](Cargo.toml), crate manifests, and
[architecture-gate tests](crates/facade/degenbot/tests/architecture_gates.rs) are
authoritative when this document and the code disagree. The workspace currently
contains **33 crates under the five role directories, five non-publishable
development tool packages, and two non-publishable examples** — 40 members in
all. The evm2 family resolves from crates.io rather than workspace membership.

For the product-level rule, read [AGENTS.md](../AGENTS.md): **Rust is the engine;
Python is a driver shell, not a co-implementation.** The original split is
recorded in [ADR-005](../docs/adr/ADR-005-polars-inspired-three-layer-architecture.md),
and the console topology in
[ADR-051](../docs/adr/ADR-051-rust-owned-console.md).

## First-class consumers and entry points

There are two equally first-class consumers of one Rust core:

1. A **pure-Rust MEV bot** depends on the publishable `degenbot` umbrella. It
   does not need Python or PyO3 in its dependency graph.
2. A **Python-driven MEV bot** calls the same core through the thin,
   non-publishable `degenbot_rs` PyO3 extension.

The Rust-owned console is a shared no-Python shell used directly by Rust
operators and as the argv passthrough for Python.

| Surface | Package and path | Owns | Publication and build entry |
| --- | --- | --- | --- |
| Pure-Rust product facade | `degenbot` — `crates/facade/degenbot/` | Stable umbrella API: re-exports the PyO3-free product crates. It contains no PyO3 dependency. | Publishable and a workspace `default-member`; `cargo build --manifest-path rust/Cargo.toml` builds it. |
| Python driver shell | `degenbot_rs` — `crates/shells/degenbot-python/` | PyO3 classes, conversions, module registration, GIL-safe calls, and selection of the Python-facing domain surface. It translates calls; it does not own MEV business logic. | `publish = false`; select it explicitly with `-p degenbot_rs`. Wheels are built by maturin/`uv`; use `extension-module` for the extension link. |
| No-Python console shell | `degenbot-cli` — `crates/shells/degenbot-cli/` | The single clap argv tree, `degenbot` binary, rendering/progress, signal policy, and console sinks. | Publishable and a workspace `default-member`; built by the default Cargo command. |
| Console semantics | `degenbot-cli-core` — `crates/shells/degenbot-cli-core/` | Typed `Command` values, command execution, reports, prompts, cancellation, and command error-to-exit mapping. It is shared by the Rust binary and Python passthrough. | Publishable; it is a library, not the binary entry point. |
| External Rust consumer example | `degenbot-settlement-bot-example` — `examples/settlement_bot/` | A complete settlement-arbitrage driver. Its MEV/domain capabilities enter through the `degenbot` umbrella; it directly names `degenbot-eventhub` for operator event types as the current reachability exception. Format codecs, async runtime, and tracing remain driver-local. | `publish = false`; excluded from `default-members`, so select it explicitly. |

Two smoke programs protect the consumer boundaries:

- `crates/facade/degenbot/examples/standalone_consumer.rs` is the Tier-0 proof that
  the public umbrella can construct state, register a pool, and calculate a
  swap without Python. Run it through `just test-standalone`.
- `examples/settlement_bot/` is the executable external-consumer example. Its
  compile failure is the signal that a product capability is missing from the
  umbrella; adding a direct internal dependency to bypass a missing umbrella
  capability defeats the check. The existing direct `degenbot-eventhub` edge is
  an explicit reachability exception, not a pattern for new domain dependencies.

## Crate ownership map

The groups below describe responsibility, not a promise of a perfectly uniform
dependency depth. All arrows in the dependency graph point from a consumer to
the crate that provides the capability.

### Product facade and shells

The outward API lives in `crates/facade/`; user-facing adaptations live in
`crates/shells/`.

| Crate | Home for |
| --- | --- |
| `degenbot` | The public Rust product surface. A new capability required by an external bot belongs in an underlying core and must be re-exported here. |
| `degenbot_rs` | Python/PyO3 adaptation only. Python-facing conveniences may live here when they are presentation, extraction, or conversion rather than product behavior. |
| `degenbot-cli` | Argv spelling, interaction, rendering, progress, SIGINT handling, and sink installation. It must not re-encode domain behavior. |
| `degenbot-cli-core` | What every console command means and returns. It is deliberately independent of clap and indicatif. |

### Engine crates

`crates/engine/` owns the MEV lifecycle: state, strategy, simulate,
compose, and submit. These crates are stateful or coordinate multiple
foundation capabilities.

| Crate | Capability ownership |
| --- | --- |
| `degenbot-bot` | Rust-owned `BotState`, unified Uniswap engine behavior, and bot composition. |
| `degenbot-strategy` | Strategy vocabulary, host, and concrete executable strategy compositions. |
| `degenbot-arbitrage` | Settlement-arbitrage searcher policy: pre/post balance checks, profit and priority-fee policy, and dispatch categorization. |
| `degenbot-simulation` | The generic in-process evm2 executor and simulation dispatch. It does not own searcher-specific policy. |
| `degenbot-submission` | Nonce-leased dispatch, EIP-1559 signing, raw and relay broadcast, receipt monitoring, and the submission ledger. |
| `degenbot-workers` | Worker-role state machine, budget authority, priority dispatch, and cordon posture. |

Strategy and engine ownership is intentionally separate. See
[ADR-019](../docs/adr/ADR-019-in-process-revm-sole-simulation-executor-strategy-engine-separation.md):
the simulation executor stays generic, while searcher policy belongs to the
strategy layer.

### Integration crates

`crates/integrations/` adapts the engine and foundation to external services,
on-chain systems, and operator infrastructure.

| Crate | Capability ownership |
| --- | --- |
| `degenbot-aave` | Aave V3 updater, position analysis, and Aave fixed-point math integration. |
| `degenbot-price` | On-chain Chainlink and Aave-oracle price readers. |
| `degenbot-fork` | Anvil fork lifecycle and development RPC support. |

### Foundation crates

`crates/foundation/` provides reusable values, codecs, state substrates, and
protocol or storage services. It is the normal home for a capability that is
meaningful without a complete bot runtime.

| Crate | Capability ownership |
| --- | --- |
| `degenbot-config` | Typed configuration, provenance-aware loading, and shared driver-domain resolvers. |
| `degenbot-core` | Foundational errors, address/hex/runtime utilities, observability vocabulary, and other low-level shared types. |
| `degenbot-abi` | ABI types, encode/decode, and function-signature parsing. |
| `degenbot-decoders` | Uniswap V2/V3/V4 event-log decoding. |
| `degenbot-math` | Canonical AMM invariant math for V2, concentrated liquidity, Curve, Balancer, and Solidly families. |
| `degenbot-pools` | Value-only pool identity/state, stateless swap simulation, and the family-blind multi-hop solve tree (`solve/` — the golden-section kernel, the integer-verification Möbius order, and the profit-envelope gate). |
| `degenbot-uniswap` | Uniswap protocol identity presets and V2 swap calldata encoding. |
| `degenbot-rpc` | Ethereum provider, contract interfaces, and subscription core. |
| `degenbot-db` | Rust-owned SQLite schema, migrations, file operations, and persistence substrate. |
| `degenbot-pathfinding` | Zero-dependency arbitrage graph and path enumeration. |
| `degenbot-order-index` | Net-profit order indexing under variable gas price. |
| `degenbot-execution` | The user-owned execution-adapter seam, its value/protocol types, and the neutral opportunity descriptors (`PathInfo` / `HopInfo`); it ships no default strategy. The built-in `degenbot-executor` depends on it, never the reverse (ADR-098 D1). |
| `degenbot-executor` | Cmd-executor domain layout and storage math; the built-in command grammar consumes the seam's hop descriptors. |
| `degenbot-eventhub` | Transport-pure event vocabulary and overflow policy for in-process fan-out. |
| `degenbot-ingestion` | WebSocket block/log intake, filtering, backfill, and watchdog policy (moved from integrations — ADR-084 D4: the stack depends on it). |
| `degenbot-runs` | Per-session run artifacts (stdout log and trace JSONL) (moved from integrations — ADR-084 D4). |
| `degenbot-pool-updater` | Typed pool-event fetching and transactional chunk application (moved from integrations — ADR-084 D4). |

### Non-publishable examples

| Package and path | Purpose |
| --- | --- |
| `degenbot-execution-sample` — `examples/degenbot-execution-sample/` | A standalone user-defined `ExecutionAdapter` for a foreign executor contract. It demonstrates the execution seam and is not a product dependency. |
| `degenbot-settlement-bot-example` — `examples/settlement_bot/` | The complete external-consumer bot described above. |

### Non-publishable development tools

`tools/` holds the development instruments. A tool package is a workspace
member (its manifest resolves and its dependencies lock with everything else)
but is deliberately **not** a `default-member`, and no product crate may depend
on one: every dependency edge points from a tool to a product crate. Its
bounded feature lanes keep an instrument from *enabling* a capability family it
does not measure — a lane is a **tool-owned forward**, not a promise that the
resolved tree shrinks: the product crates a lane reaches still carry their own
dependencies, so the fixture SQL-ledger lane inherits the facade's Linux
explicit opt-in `evm2-jit` feature and the vendored JIT family with it. See
[tools/README.md](tools/README.md) for the current catalog of
every instrument: its command, feature lane, inputs, write behavior, and gate status.

| Package and path | Purpose |
| --- | --- |
| `degenbot-stubgen` — `tools/stubgen/` | The ADR-066 stub generator behind `just gen-stubs`. A generator, not a laboratory. |
| `degenbot-fixture-tools` — `tools/fixture-tools/` | Record / check / regenerate workflows for the committed fixtures, plus the test-input generators. Lane: `sql-ledger` for the four binaries that replay their SQL goldens; the four programs that read no statement ledger — `record_updater_cassette` (updater cassettes), `record_py_oracle_corpus` (the offline oracle-answer corpus), `capture_path_fixture` (path-fixture recapture), and `concentrated_liquidity_capture_gen` (the CL capture generator) — need no lane and are default-features targets. |
| `degenbot-executor-fixture-tools` — `tools/executor-fixture-tools/` | The offline three-hop production-calldata oracle (`encode_three_hop`) in its own minimal package: five direct edges (`alloy`, `degenbot-execution`, `degenbot-executor`, `serde`, `serde_json`), no lane, no features. |
| `degenbot-solver-lab` — `tools/solver-lab/` | Solver and order-index replay, measurement, and stress instruments. Lanes: `capture-fixtures`, `cache-lab`, `telemetry` (the cache lab's second build shape: `capture-fixtures,cache-lab,telemetry`), `hotpath`, `envelope`. Binaries: the two capture replays (`concentrated_liquidity_solve_replay`, `mixed_solve_replay`, both `capture-fixtures`), the entry forwarding-parity/readout harness (`entry_ab_readout`, `capture-fixtures`: post-unification both arms share ONE solve body, so its byte-equality gate is the forwarding contract, durably pinned by the pools memo tests; `hotpath` is an optional second build shape for its functions-timing run), the cache lab (`concentrated_liquidity_cache_lab`, `capture-fixtures,cache-lab`), the rayon scale probe (`rayon_scale_probe`, `capture-fixtures`: it builds its own `rayon` pools and reports wall / sum-CPU / efficiency per thread count — timing only, never a gate), `synth_corpus_gen` (no lane: it builds in the `default` lane), the StateView feasibility probe (`stateview_feasibility_probe`, no lane: it builds in the `default` lane and its synthetic in-memory M1–M6 budget matrices read no capture and no database), and the order-index strategy microbench (`bench_strategies`, `envelope`: synthetic points in source, its timing report never asserted and its hard-coded 1M/10M matrix never executed by a routine lane). |
| `degenbot-engine-lab` — `tools/engine-lab/` | Bot, simulation, arbitrage, JIT, fan-out, and BAL instruments. Lanes: `evm2-jit`, `prometheus`. |

A tool program declares the features it needs on its own `[[bin]]`
`required-features`, so a default `cargo check` of the package skips a heavy
instrument visibly in the manifest instead of failing on a `cfg`'d-out module. A
program that needs no feature declares none and is built by the `default` lane —
`record_updater_cassette`, `record_py_oracle_corpus`, `capture_path_fixture`,
`concentrated_liquidity_capture_gen`, and `degenbot-executor-fixture-tools`'s
`encode_three_hop` are that case, and so is
`degenbot-solver-lab`'s `synth_corpus_gen`; since Cargo has no per-target dependency selection their crates are
plain edges, so those three packages' default trees are the product graph each reads (the
named product edges for fixture-tools, the production executor's graph for
executor-fixture-tools, the pools graph for solver-lab) rather than the package alone.
`just check-dev-tools <lane>` checks one lane per invocation; it is a grouping
of separately named checks, never `--all-features`.

All other current workspace members are publishable. Internal path
dependencies carry a version requirement in `[workspace.dependencies]`, in
lockstep with `[workspace.package].version`, so a publish dry run can resolve
the internal graph. `just publish-dry-run` is the publication oracle.

## Dependency direction and placement rules

The normal direction is:

```text
external Rust driver                 Python driver
         |                                |
         v                                v
      degenbot                     degenbot_rs (PyO3)
         |                                |
         +-----------> integration/domain crates
                              |
                              v
                     foundation/substrate crates

degenbot-cli (argv/render) -> degenbot-cli-core (semantics) -> domain crates
Python argv passthrough ----^                         |
                                                   v
                                      the same Rust domain crates
```

Enforced consequences:

- Core crates are PyO3-free under their default features. `degenbot_rs` is the
  only member allowed to depend on PyO3; it may enable a core's `pyo3` feature
  solely to obtain boundary conversions.
- A foundation or domain crate never depends on `degenbot`, `degenbot_rs`,
  `degenbot-cli`, or `degenbot-cli-core`. Dependencies point down to reusable
  capabilities, never back up to a shell or facade.
- `degenbot` is an outward-facing facade, not the home for implementation. Put
  behavior in the owning core, then re-export it.
- `degenbot-cli-core` owns command semantics and must remain free of clap and
  indicatif. `degenbot-cli` owns argv and presentation and may reach command
  behavior through `degenbot-cli-core`, not by reimplementing it or bypassing
  the semantics crate to call a domain engine.
- Generic simulation/execution mechanisms stay separate from searcher policy.
  Do not move strategy-specific profit rules, funding assumptions, or operator
  policy into the simulation substrate.
- Workspace dependency declarations are centralized in the root manifest.
  Keep package metadata and lint policy inherited from the workspace; keep
  implementation-specific dependencies in the owning crate unless there is a
  deliberate shared policy.

### External dependency duplication audit

The locked workspace audit was captured on 2026-09-24 with Cargo 1.98.1. Reproduce
it from the repository root with:

```bash
cargo tree --manifest-path rust/Cargo.toml --workspace --duplicates --locked
```

`--workspace` renders every workspace member as a root, and Cargo lists a package
again when host/proc-macro and target feature contexts differ. Those repeated
paths are not internal duplication: locked Cargo metadata contains exactly 33
unique workspace package identities, with one `degenbot` path/version/source
identity per member. The report names 39 external families. Seventeen are
same-version multi-path/feature-context entries (including the Alloy
1.7.3 components, `indexmap` 2.14.2, `serde` 1.0.229, and `winnow` 1.0.4); 22
have real version splits:

- `base64` 0.22/0.23; `digest`, `block-buffer`, `const-oid`, `cpufeatures`, and
  `crypto-common`; `sha1`/`sha2` 0.10/0.11; and `getrandom` 0.2/0.3/0.4.
- `rand` 0.8/0.9/0.10 plus the corresponding `rand_chacha` and `rand_core`
  generations, and `syn` 2/3 with `darling` 0.23/0.24.
- `hashbrown` 0.14/0.16/0.17, `itertools` 0.13/0.14,
  `num-bigint` 0.4/0.5, and the WebSocket stack
  `tokio-tungstenite`/`tungstenite` 0.29/0.30 plus `webpki-roots` 0.26/1.0.

The direct-overlap decisions are intentional:

- Workspace crates select `hashbrown` 0.17, which is already shared by Alloy,
  Arkworks, `indexmap` 2.14, and `lru`; Dashmap, governor, and the SQLite VFS
  retain their upstream 0.14/0.16 requirements. Selecting 0.16 would not remove
  Dashmap's split and would move the workspace off its existing shared choice.
- `degenbot-rpc`, `degenbot-bot`, and `degenbot_rs` use the `rand` 0.10 API.
  Alloy/Arkworks and test/crypto stacks require 0.8/0.9, while upstream
  `tungstenite` 0.30 and QUIC also require 0.10. A direct downgrade would change
  source-facing traits without collapsing the resolved family.
- `degenbot-pools`' solve tree (`solve/mobius_shifted_piece.rs`) exposes
  `num-bigint` 0.5 `BigInt` coefficients in a public struct. Arkworks retains
  0.4; downgrading the solver would change that public type identity and requires
  separate numerical-behavior validation, so it is not a graph-only cleanup.
- `sha2` 0.11 is a development-only artifact check; Alloy retains 0.10. The
  direct WebSocket 0.30 choice coexists with Alloy's
  upstream 0.29 requirement; this audit demonstrated no measured feature,
  build-time, or binary-size benefit from changing it.

The remaining families are semver/API splits reached through Alloy, Arkworks,
reqwest/serde_with, proc-macro stacks, or WebSocket roots, not duplicate
internal crates or accidental second workspace declarations. The audit made no
manifest or lockfile change. `rust/Cargo.lock` had SHA-256
`35e6ae51d963a035a31e10bf4835ff0f100242b611b98540d881c745fb995031`;
locked metadata resolved 645 package records, 504 with a declared `rust-version`
and none above the workspace's then-current Rust 1.97 MSRV. Packages without a
declared `rust_version` required the exact
`cargo +1.97.0 check --manifest-path rust/Cargo.toml --workspace --all-targets --locked`
CI gate at that capture. The current MSRV lane follows `rust/Cargo.toml`.
A future unification must first demonstrate a graph/feature improvement
and measure clean build time and binary size on the declared lanes.

### Where should a new capability go?

Use this order:

1. **Stateless value, codec, math, or reusable service:** put it in the existing
   foundation/domain owner (`degenbot-math`, `degenbot-abi`,
   `degenbot-decoders`, `degenbot-rpc`, `degenbot-db`, and so on). Create a
   focused crate only when the capability has a coherent public API and clear
   dependency direction.
2. **Stateful MEV lifecycle or cross-crate workflow:** put it in the engine
   crate that owns the lifecycle. Put adapters to external services in
   `integrations/`; keep lower-level mechanisms in foundation crates.
3. **Product capability needed by a Rust consumer:** implement it in a core
   crate and re-export it from `degenbot`. Prove reachability with the umbrella
   smoke or the external-consumer example.
4. **Python extraction, conversion, or wrapper ergonomics:** put only the thin
   adaptation in `degenbot_rs`; keep the behavior in Rust core code.
5. **Console meaning versus console UX:** put semantics/results in
   `degenbot-cli-core`; put argv, prompts, progress, and rendering in
   `degenbot-cli`.
6. **Searcher-specific policy:** keep it in the strategy layer or the owning
   strategy package, not in the generic simulation or execution substrate.

When adding a workspace member, update the root member list, its publication
intent, and the relevant architecture-gate census in the same change.

## Feature ownership

A feature is defined by the crate that owns the implementation. Consumers may
select or forward it, but must not duplicate its gate list.

- Core boundary conversions are opt-in `pyo3` features on the few crates that
  need them (`degenbot-core`, `degenbot-price`, and `degenbot-submission`).
  `degenbot_rs` enables them at the binding boundary.
- Test-only constructors are feature-gated on their owning crate, notably
  `degenbot-rpc/test-utils` and `degenbot-fork/test-utils`.
- Performance and telemetry switches belong to their implementation crates:
  `degenbot-bot` owns hotpath, allocator-control, OpenTelemetry, and Prometheus
  features; `degenbot-pools` owns the solve tree's hotpath/telemetry features;
  `degenbot-runs` owns its tracing feature; `degenbot-order-index` owns its
  envelope feature.
- `degenbot/otel` is a narrow passthrough to `degenbot-bot/otel`, so the
  feature is reachable from the external product facade. Its `evm2-jit` feature
  is the explicit opt-in forward to `degenbot-simulation/evm2-jit`; default
  workspace builds stay LLVM-free and interpreter-only.
- `degenbot_rs` owns Python domain selection, `extension-module`, PyO3
  auto-initialization, and the opt-in mimalloc passthrough. Its
  `extension-module` feature forwards to `pyo3/extension-module`.
- Development-tool lanes are per-package forwards, never one combined feature
  set: `degenbot-fixture-tools` owns `sql-ledger`;
  `degenbot-solver-lab` owns `capture-fixtures`, `cache-lab`, `hotpath`
  (solver-phase function profiling), and `envelope` (the order index the strategy
  microbench measures, beside the optional `alloy-primitives` edge its points are
  typed in); `degenbot-engine-lab` owns
  `evm2-jit` and `prometheus` (the bot's `/metrics` exporter — the exporter lane
  is not the pool profiling lane). A lane enables only its own package's
  forward; it does not remove the product graph that forward's crates already
  reach, so no lane's `cargo tree` is evidence of transitive absence
  (see `tools/README.md`, "Feature isolation").
- Feature-matrix validation is lane-based. Never use `--all-features` as the
  default or release gate: it enables test-only and mutually exclusive variants.

Tokio's full runtime metrics use its unstable API. The repository deliberately
has no global rustflag, so hotpath lanes set
`RUSTFLAGS=--cfg tokio_unstable` explicitly. Direct hotpath Cargo or maturin
commands must do the same.

## Fixture and oracle ownership

Fixtures live with the contract they exercise, while genuinely cross-consumer
oracles have one shared source of truth.

- **Crate-local behavior:** put a fixture under that crate's
  `tests/fixtures/`. Examples include solver captures under
  `degenbot-pools`, strategy frame captures under `degenbot-strategy`, and
  observability snapshots under `degenbot-bot`.
- **Rust/Python or umbrella parity:** put a shared oracle under
  `tests/standalone_parity/fixtures/` or `tests/fixtures/`, then have both
  consumers load the same file. Do not copy and hand-tune divergent expected
  outputs.
- **Database schema:** `degenbot-db/tests/fixtures/` owns schema and migration
  fixtures because `degenbot-db` owns the schema. Other offline consumers may
  reference the committed read-only database instead of duplicating it.
- **Real-EVM Tier-3 oracles:** `tier3-oracle/` owns Solidity/Vyper harness
  sources and committed artifacts. `degenbot-simulation` owns the reusable
  evm2/oracle driver; its tests consume the committed artifacts. Regenerate or
  verify them through the recipes in [ADR-020](../docs/adr/ADR-020-tier3-onchain-accuracy-oracle.md)
  and the [`justfile`](../justfile). The default Rust suite runs against
  committed bytecode and does not require solc, forge, or vyper.
- Runtime hot paths must not read test fixtures. Keep ordinary fixture
  readers, generators, and heavyweight dependencies under tests/examples or an
  explicit dev-only feature. `degenbot-simulation`'s harness is an
  investigation/oracle surface that loads committed
  `tier3-oracle/artifacts/`, not a production execution path, so it sits behind
  the non-default `test-harness` feature: the shipped crate root is the engine,
  the fixture driver, and the capture generator. The crate's harness-driven test
  targets declare `required-features = ["test-harness"]`, and the test and lint
  lanes enable `degenbot-simulation/test-harness` explicitly, so the lab stays
  executed rather than silently skipped.

## Build, feature, and verification matrix

The repository root pins Rust 1.100.1 for local development and releases; the
workspace MSRV is Rust 1.100. The devcontainer runs the distro's Rust, un-pinned and currently at
the MSRV floor (ADR-116). `just toolchain` prints the policy. Local builds
use `[profile.dev]` (`opt-level = 1`, build scripts/proc macros at `0` via
`[profile.dev.build-override]`, debug info off for the shape CI compiles too, no
LTO/stripping; `--profile dev-debug` adds line tables for backtraces). Release
builds use thin LTO and stripping, with the ADR-088
codegen shape: every workspace member compiles at 16 codegen units, and the
shipped `degenbot_rs` cdylib is pinned to 1 for the final link, which
reconverges the rest. The shape is gate-enforced by `just check-profile-policy`
and recorded in [ADR-088](../docs/adr/ADR-088-release-profile-default-16.md).

Unqualified Cargo commands use only `degenbot` and `degenbot-cli`, the two
pure-Rust defaults. Use an explicit package selector for the PyO3 shell and
samples, and `--workspace` when a command must cover every member.

| Purpose | Command |
| --- | --- |
| Inspect the authoritative graph | `cargo metadata --manifest-path rust/Cargo.toml --format-version 1 --no-deps --locked` |
| Inspect duplicate versions in the locked workspace graph | `cargo tree --manifest-path rust/Cargo.toml --workspace --duplicates --locked` |
| Build the two default Rust entry points | `cargo build --manifest-path rust/Cargo.toml` |
| Check pure-Rust consumer defaults | `just check-rust-consumer` |
| Check binding defaults without extension link mode | `just check-rust-binding-default` |
| Check the no-default (no-bot) binding module tree | `just check-rust-binding-no-default` |
| Run the no-default binding tests (the no-domain shape's runtime answers) | `just test-rust-binding-no-default` |
| Check the exact development-wheel features | `just check-rust-dev-features` |
| Check one development-tool lane (`default`, `fixture-sql-ledger`, `solver-capture-fixtures`, `solver-cache-lab`, `solver-cache-telemetry`, `solver-hotpath`, `solver-envelope`, `engine-jit`, `engine-prometheus`) | `just check-dev-tools <lane>` |
| Check the release-equivalent extension set | `just check-rust-extension-release` |
| Exhaustive diagnostic only | `just check-rust-all-features` |
| Build the extension with release-equivalent features | `just build-rust-extension` |
| Build/install the development Python extension | `just dev` |
| Authoritative default-feature lint and source/census checks | `just lint-rust-check` |
| Check Rust formatting | `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` or `just fmt-check` |
| Standalone consumer plus full workspace tests | `just test-rust` |
| Verify publishability | `just publish-dry-run` |

The development-wheel feature list is exactly `extension-module`,
`degenbot-bot/hotpath`, `degenbot-bot/hotpath-prometheus`,
`degenbot-pools/hotpath`, and `otel`, plus the explicit `evm2-jit` feature on
Linux (added by `scripts/build_extension.sh`; macOS/Windows stay JIT-less).
Development and release builds both use Rust's system allocator; `mimalloc` and
`degenbot-bot/allocator-ctrl` remain explicit opt-ins for allocator A/B
investigations. Release wheels retain `degenbot_rs` defaults and
`pyo3/extension-module`; the Linux wheel entries also enable `evm2-jit`, and they
exclude development-only profiling and telemetry features.

### Architecture gates

The gate bodies live in
[`crates/facade/degenbot/tests/architecture_gates.rs`](crates/facade/degenbot/tests/architecture_gates.rs).
The recipes make the following rules executable:

| Recipe | Rule |
| --- | --- |
| `just check-no-pyo3-in-cores` | Every core crate is PyO3-free under default features. Add new core crates to the census. |
| `just check-cli-core-purity` | `degenbot-cli-core` remains free of clap and indicatif. |
| `just check-cli-shell-purity` | `degenbot-cli` names only workspace members and its explicit argv/sink-plumbing allowlist. |
| `just check-engine-impl-blocks` | The engine has one implementation block and the PyO3 shell has only the compatibility name string. |
| `just check-no-inner-allow` | Rust sources do not use file-level inner `allow` attributes. |

The full workspace test suite runs every architecture gate once; the recipes
above are focused aliases for diagnosis. `just lint-rust-check` runs the cheap
source/census checks and workspace default-feature Clippy gate. `just lint-rust`
is its CI-identical, non-mutating alias; `just lint-rust-fix` is the opt-in
`clippy --fix` variant, which mutates the tree and is never part of a default
gate. The feature lanes above must remain separate so an exhaustive diagnostic
cannot hide a default or release regression.

### One `degenbot` console, two invocation paths

Two executables named `degenbot` exist, and they are one console by construction.
`cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-cli -- <args>`
runs the native binary; `uv run --no-sync degenbot` runs the venv shim installed
from `[project.scripts]` (`degenbot = "degenbot._cli:main"`). Both are thin
callers of the single composition root `degenbot_cli::run_args` over the one
clap tree (`degenbot-cli-core`) and one renderer (`degenbot_cli::render`), so
identical output and exit codes are structural, not a convention held by hand.
The wheel carries only the cdylib — maturin's `manifest-path` points at
`rust/crates/shells/degenbot-python/Cargo.toml` — so no binary is ever installed
into the venv and the shim is the only `degenbot` there. They differ in
preinstalled state: arriving through Python, the `#[pymodule]` init has already
installed the typed config and the Rust→Python log forwarder; the native path
installs both via `sinks::boot()`. Startup differs for the same reason:
`module-name = "degenbot._ffi"` makes the extension a child of the `degenbot`
package, so the shim imports the full driver package before reaching the
console. Pick the native path for fast CLI invocations; pick the shim when the
invocation must begin from installed Python state. Both are supported; neither
is deprecated.

## Python extension freshness

After a Rust source change, do not trust a fast or cached maturin/uv build by
itself. There is no build receipt or runtime staleness gate; freshness comes
from the rebuild being a mandatory, incremental step of the entrypoints:

- `just dev` rebuilds the editable extension (`maturin develop`).
- `just test-python` (and `just test`) depend on `just dev`, so the Python suite
  always rebuilds first and can never exercise a stale `.so`.
- A plain `uv sync` rebuilds it too - with the `dev-features` set - so it cannot
  clobber the extension with a default-features wheel.

After a Rust edit that a running bot must reflect, run `just dev` before it. The
recipe contract and rationale are in
[AGENTS.md](../AGENTS.md#building-the-rust-extension).
