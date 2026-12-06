## Architecture

`degenbot` is a Rust core of standalone crates with two equally first-class consumers. **Rust is the engine; Python is a driver shell, not a co-implementation.**

1. **Pure-Rust MEV bot.** A project must be able to access all of the components necessary to build a MEV bot using `cargo add degenbot`. The core owns **everything** an operator needs.

2. **Python-driven MEV bot.** The Python interface is a thin PyO3 **driver** over the same Rust core, translating Python calls into Rust calls.

## Comments

Avoid comments. Write self-documenting code. Comments describing **why** code is being executed is acceptable, if and only if its purpose is not obvious.

Sequencing rules belong in types, acceptance criteria in named tests, history in ADRs. Full rules and the first-home test: `docs/comments.md`.

## Concurrent Work Coordination

Check for other agents working concurrently before you begin work and any time you notice edits, files, or tree changes unrelated to your work. Do not revert or overwrite them.

pi-fabric announces peer root sessions in a `<fabric-peers>` transcript notice, re-sent only when that set changes; `Fabric peers:` is its one-line human UI form. `fabric_exec` here is the TypeScript kernel: every Fabric method (`agents`, `decisions`, `mesh`) and every `pi.*` tool takes a single options object, and booleans are `true`/`false`.

- `await agents.peers()` lists the other live root sessions, with `status` and `pendingMessages` to filter on. Their children and actors are not peers — use `agents.list({ scope: "project" })` or `agents.members({ scope: "project" })`. `await agents.sessions()` includes this root, flagged `local: true`; `agents.self()` and `agents.main()` give identity. A durable `agents.subscribe({ from: peer.id, events: ["pi.agent_settled"], delivery: "followUp", triggerTurn: true, once: true })` replaces re-polling.
- `await agents.steer({ id, message, triggerTurn, data })` and `agents.followUp({ ... })` deliver the same thing to a peer: hidden steering at its next turn boundary. For Main and one-shot agents, `steer` lands after the current turn's tool calls, never mid-turn, and `agents.setSteeringMode` defaults to one message per turn. Both are passive by default and never wake an idle peer: pass `triggerTurn: true` only when the peer must act, leave it off for informational updates, and never send acknowledgement-only replies. Delivery to a child is rechecked at dispatch, so a run that finished first refuses the message instead of receiving it late. A non-local target returns after owner acknowledgment and fails with "targets a previous owner incarnation" if that host restarted; Fabric does not retry, so re-read the participant and resend only if still wanted.
- `const { id: did } = await decisions.raise({ title: "...", kind: "question", holder: "root" })` files a durable decision; `await decisions.wait({ id: did })` returns its record once it is answered, expires, or is cancelled, or — with no `timeoutMs` and no decision deadline — still open at `executor.maxTimeoutMs`. The program deadline pauses while it waits, so inspect `status` instead of assuming an answer. `holder` defaults to `"user"`, which only a person answers (`/fabric decisions`, `pi-fabric decisions answer`), and `decisions.answer` never answers a user-held decision, so a question aimed at a peer must name it (`holder: "root"` or `"supervisor:<participantId>"`); never answer a decision you raised.
- `await mesh.get({ key })` returns `{key, value, version, updatedAt, updatedBy}`, or `null` when the key is absent. Claim with `mesh.put({ key, value, ifVersion: 0 })` to create or `ifVersion: <the version you read>` to take over; on a failed claim stop and re-read rather than overwrite a competitor's version. Release with `mesh.delete({ key, ifVersion })`, discover with `mesh.list({ prefix })`. Keys are project-shared, and `topology/`, `sessions/`, `actors/` are host-reserved.

## Build and test through `just`

Every build and test command goes through the justfile. **Never hand-type `cargo test`, `cargo build`, `maturin develop`, or `uv run pytest`** — the recipes alone carry the full contract (locking, the Python libdir export, canonical feature aliases, `RUSTFLAGS`, the nextest profile, the pytest marker filters), and CI and the hooks run the recipes.

- `just test` is the default gate: the Rust lint leg first (fail fast), then standalone smoke, the whole cargo workspace suite under nextest, and the full pytest suite, in one command. Run everything, not a slice — both tracks are fast, and scoped runs hide cross-module breakage.
- Tight red-green loops may narrow through the recipe (`just test-rust-nextest -p <crate>`, `-E 'test(name)'`); re-run `just test` whole before declaring work done.
- `just test-python` (and `just test`) depends on `just dev`, the sole editable-extension build path, so the suite can never test a stale `.so`. After a Rust edit that a running bot must reflect, run `just dev`.
- Every git hook is declared once in `scripts/gates.toml`; `prek.toml`'s hook lines are rendered from it by `just gates-regen` and checked by `just gates-check` (ADR-102, a pre-commit hook). Never hand-edit a hook line — declare the gate, then regenerate.
- Before pushing: `just pre-push` delegates to the pre-push stage; prek.toml's `stages = ["pre-push"]` entries are the one gate manifest (ADR-074). That stage is the **lint contract over the whole tree plus the tests of the packages the outgoing diff touches** (`just test-rust-affected`); the full matrix — `--workspace` tests, golden replay, maturin, pytest, the no-Python gates — belongs to CI, where its legs run as parallel jobs.

## ADRs

New and modified ADRs live in `docs/adr/` and follow `docs/adr/README.md`. Update the decisions table there in the same change as any ADR creation or status/decision change — a stale row misroutes work (ADR-080). Keep the row's status terse and true to the ADR file's own status line.

## Backwards Compatibility

Design standalone features without a backwards compatibility layer. Add a feature flag to allow parallel implementations if necessary, followed by a hard cutover and flag removal.

## Retirement hygiene

Deleting code is the complete retirement (ADR-087). No retirement tripwires — no tests, gates, or prose whose purpose is keeping a deleted thing gone (`assert not hasattr` on retired names, retired-name greps, "do not revive"), for any surface. The compiler, the owning ADR, review, and git history are the guards. When an external consumer may still send a retired key or subcommand, fail loud at the boundary in present, testable error-path code. Enforced for code and tests by the tripwire-ratchet commit gate (ADR-087 D4): it scans `tests/`, `scripts/`, the justfile, prek.toml and Rust test files for unambiguous tombstone shapes, and never scans prose. A Markdown revival ban is review's verdict, because the ban and a design note arguing the same words share one form (D4 amendment). Live-invariant gates (no-pyo3-in-cores, FFI seam privacy, stub drift, push-gate manifest) watch present code and are not tripwires.

## Planning

Use `ergo` for all planning (`ergo --help`, `ergo quickstart`). The `ergo` body is the scratchpad: temporary prose, todos, research notes, and checklists belong in the epic or task body (`ergo body <id>`), which is durable and portable with the backlog, instead of new docs or comment blocks in the tree. Include detailed implementation and planning notes in the task body. The `result` key is only for tasks with a durable document deliverable — most tasks close with `{"state":"done"}` and no `result`; the merged diff is the deliverable.

## Refactoring & Feature Development

Use red/green test-driven development when refactoring and adding new features. Guidelines: `/skill:tdd`.

## Complex System State

Use finite state machines to manage system state and transitions within and between systems.



## Web

Use `agent-browser`.

## Dispatched-agent lane rules

Workers arriving by dispatch follow `/skill:dispatched-agent` before touching anything: never commit or push; run only scoped gates (`just test-rust-nextest -p <crate>`, the pytest files you touched); run commands foreground and mark detached gates PENDING in the sign-off; leave unfamiliar tree modifications untouched.

## Formatting and commit staging

Commit with the whole tree staged (`git add -A` before `git commit`): partial staging makes the pre-commit stash dance conflict with hook-side formatting changes and the commit aborts. Run `cargo fmt` only through the justfile (`just fmt-check`) — the pre-commit formatter is the authority. The drift-gate and negative-probe idioms govern every machine-emitted artifact (see GLOSSARY.md).

**Two lanes: never `git add -A`.** The whole-tree rule exists so a single lane's
commit has no unstaged half for prek's stash dance to fight. With two agents
holding work it inverts: `git add -A` sweeps the other lane's files into your
commit. Stage only your own paths (`git add <paths>`). This is safe because
prek's pre-commit tier is staged-scoped — `rust-fmt-staged` runs
`skip_children=true` precisely so an unstaged sibling module cannot fail a
commit that does not contain it. `comment-hygiene` also derives its own
population, and it derives it from git's index rather than the working tree: one
lane's uncommitted violation cannot block another lane's commit, and this
commit's own staged content cannot escape the scan.

## Rust toolchain policy

One Rust version runs the repo (ADR-116): 1.100.0, the workspace MSRV floor (`rust/Cargo.toml` `rust-version = "1.100"`), compiled at exactly the floor by CI's `MSRV (Rust 1.100)` job (`just check-msrv` locally). Fedora 45's dnf stack provides it in the devcontainer (version-pinned there); `rust-toolchain.toml` records the same reference channel for rustup hosts; CI and release install the same upstream version. Do not raise the MSRV without an explicit dependency-compatibility decision and an update to this policy. Gates certify tiers, not a toolchain identity (`scripts/toolchain_tier.sh`): a compliant toolchain never fails a gate on lint/format vintage; the strict layer (clippy `--deny warnings`, exact fmt) is the reference channel's verdict.

## Rust workspace selection

Cargo commands without a package selector build the workspace's two pure-Rust entry points (`degenbot`, `degenbot-cli`); plain `cargo build` does not build the PyO3 `degenbot_rs` extension — build it through the recipes. Commands intended to cover every member retain an explicit `--workspace` selector.

Two executables named `degenbot` are one console by construction: the native path (`cargo run -p degenbot-cli`) and the Python venv shim (`uv run --no-sync degenbot`, from `[project.scripts]`), both thin callers of the single composition root `degenbot_cli::run_args` over the one clap tree. Pick the native path for a fast standalone invocation; pick the shim when the call must start from installed Python state. Both are supported; neither is deprecated. Reference: `docs/rust-cli.md`.

## Rust feature matrix

Rust validation is split into named lanes, not one `--all-features` gate; each recipe's comment states its intent:

- `just lint-rust-check` / `just check-rust-default` — default features, no `--all-features`.
- `just check-rust-consumer` — the pure-Rust umbrella and its examples, without the PyO3 binding crate.
- `just check-rust-binding-default` — focused `degenbot_rs` default-domain diagnostic; the workspace default lint already covers this shape.
- `just check-rust-binding-no-default` — the no-domain shape (`--no-default-features`): the module tree an explicit-domain consumer compiles, and the proof that every export carries the gate its module needs.
- `just test-rust-binding-no-default` — the same no-domain shape **executed**: a no-domain build's answers are runtime behavior (the Aave observation factory reports its typed `ObservationUnavailable` arm rather than failing to compile), so the refusals run as tests instead of being inferred from a compile. CI runs it beside the golden replay.
- `just check-rust-dev-features` — the canonical `dev-features` alias, intentionally outside package defaults.
- `just check-rust-extension-release` / `just build-rust-extension` — the release-equivalent extension set.
- `just check-rust-all-features` — on-demand diagnostic only, never a required local or CI gate.

CI runs the default, consumer, dev-only, and release checks, plus the no-default binding **test** lane. Binding-default is covered by the default workspace lint; the no-default binding *check* and the all-features diagnostic run on demand.

## Rust test scope

Whole-workspace runs go through `just test-rust-nextest` — never a hand-typed `cargo test`; `just test-timing [top]` ranks slow tests from its JUnit report. `just test-rust` (cargo) remains the canonical gate before declaring work done: nextest skips doc-tests, and CI runs cargo. Narrowing goes through the recipe; re-run the whole workspace suite before declaring work done.

A narrowed lane states its own configuration and refuses to be re-unified into another one: `just test-rust-binding-no-default` selects `-p degenbot_rs --no-default-features` outright, because resolver v3 unifies a `--workspace` build's features and every in-tree binding consumer enables its default domains.

A failure that passes locally and fails in CI gets `just test-rust-ci` first. If it reproduces there, the bug is real; if not, the build config is the story, and the test asserts a layout-level fact it should not (ADR-072).

## Python test scope

The canonical Python gate is `just test-python` (run locally and by CI's python job) — never a hand-typed `uv run pytest`. The pre-push stage runs no pytest: it carries the whole-tree lint and format gates plus `just test-rust-affected`, the Rust tests of the packages the outgoing diff touches. Prefer the whole suite: it is fast, and it is the run that surfaces seam and cross-module regressions. pytest-timeout fails a hung test with a timeout report instead of parking its xdist worker (budget in `pyproject.toml`). The ordering-sensitive suites have a repeat-run gate: `just test-flake-probe` runs them three consecutive times and fails on any failing run.

## Fork/RPC-gated suites (`just test-fork`)

The one on-demand lane for the legs every offline gate deliberately deselects: the pytest live-RPC tiers and the Rust live evm2 fork-truth legs (the `#[ignore]`d `live_*` tests in degenbot-simulation). Deployment-drift verification is excluded from this lane's pytest selection (`deployment_verify` marker) and owned by its own on-demand lane, `just verify-deployments` (capture recording: `just record-deployment-golden`); the offline golden replay stays in the default suite. Fails closed unless a declared endpoint answers an `eth_chainId` probe; the devcontainer's reth satisfies both, and any reachable Ethereum endpoint works. Minutes of live-RPC work — never in `test`, pre-push, or CI.

## Build-Artifact Housekeeping

`rust/target` holds several independently rebuildable cache families; `just gc-target` reports and sweeps them per-family (`DRY_RUN=1` previews, `AGE=N` sets the age threshold) across both environment roots. A large `rust/target` is feature-variant fan-out, not a debuginfo problem; sweep after bursts of lane-switching. Family policy: `scripts/gc-target.sh`.

## Python Environment

Use `uv`. The `--no-sync` prefix is defined once as the justfile `py_run` variable; `just venv` prints the active venv path, `just py <cmd>` runs ad-hoc commands against it. Python linters (`ruff`, `ty`) are `dev` dependencies executed out of the lock venv with `{{ py_run }}`, so `uv.lock` owns their versions and `just update-deps` advances them — a version move is a reviewable lock diff, never a floating `latest` that flips a shared gate's verdict with no diff to review. `ty` needs the project venv anyway (it resolves third-party imports and the generated stubs); `uvx` is left to off-gate triage tools. Python that stands on its own is a module under `scripts/`, never an inline interpreter (`python3 -c`, a heredoc inside a shell script): inline code escapes ruff, `ty` and formatting, and reads as shell in a diff. Shell keeps the orchestration — pipelines, environment, exit codes — and calls the module.

On the host, direnv loads a gitignored `.envrc` (template: `.envrc.example`) that redirects the venv, bytecode cache, and cargo target dir; the devcontainer sets equivalents in `containerEnv`.

## Node access

An archive-capable Ethereum mainnet node (reth) is ALWAYS available in this environment. The suite reaches it through the declared harness lists (`TEST_ETHEREUM_HEAD_NODE_URIS` / `TEST_ETHEREUM_HISTORY_NODE_URIS`, ordered and comma-separated); inside the container those resolve `host.containers.internal` (the host's `localhost:8545`, WS on `:8546`), which podman maps to the host loopback. The devcontainer's `containerEnv` endpoint entries are deliberately commented out, so the bind-mounted `tests.env` owns those values — the containerEnv override is create-time and inert as checked in. Never conclude "no node access" from tests.env alone, and never defer live-node work (golden-capture recording, probes, span reconnaissance) on that basis.

## Local node identity

The node this environment points at is **reth**, not anvil. Identify a node by asking it, never by which binary is installed: `just node-identity`. A locally spawned anvil is a separate node and fails closed on both `eth_callMany` bundle shapes, so nothing would ever be submitted against it. Measured shape matrix and sim-gate implications: `/skill:node-identity`.
