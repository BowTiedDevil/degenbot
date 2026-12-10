## Architecture

`degenbot` is a standalone Rust core with two first-class consumers. **Rust is the engine; Python is an optional PyO3 driver, not a co-implementation.**

1. **Pure-Rust MEV bot.** A project must be able to access all of the components necessary to build a MEV bot using `cargo add degenbot`. The core owns **everything** an operator needs.

2. **Python-driven MEV bot.** The Python interface is a thin PyO3 **driver** over the same Rust core, translating Python calls into Rust calls.

## Comments

Prefer self-documenting code. Comment only to explain a **why** that is not obvious from the code.

Sequencing rules belong in types, acceptance criteria in named tests, history in ADRs. Full rules and the first-home test: `docs/comments.md`.

## Concurrent Work Coordination

Before starting work, and whenever you notice unfamiliar edits or tree changes, call `agents.peers()` and coordinate with relevant running peers or peers with `pendingMessages`. Treat their changes as owned work: preserve them and partition paths before editing.

Use `agents.steer` or `agents.followUp` for peer coordination. Send actionable information; keep routine messages passive and use `triggerTurn: true` only when the peer must act.

For participant discovery, subscriptions, delivery and retry semantics, decisions, or mesh compare-and-swap claims, consult `/skill:fabric-exec` and its `references/agents.md` or `references/mesh.md`. For persistent actor teams or restart-resumable human workflows, choose `/skill:fabric-swarm` or `/skill:fabric-graph` respectively.

## Commits and dispatched work

Stage explicit paths when other lanes are active; reserve `git add -A` for a single-lane commit. Run formatting through `just fmt-check`.

Dispatched workers load `/skill:dispatched-agent` before edits or gates and follow its no-commit, scoped-gate, and detached-job rules.

## Build and test through `just`

Every build and test command goes through the justfile. **Never hand-type `cargo test`, `cargo build`, `maturin develop`, or `uv run pytest`** — the recipes alone carry the full contract (locking, the Python libdir export, canonical feature aliases, `RUSTFLAGS`, the nextest profile, the pytest marker filters), and CI and the hooks run the recipes.

- `just test` is the default gate: the Rust lint leg first (fail fast), then standalone smoke, the whole cargo workspace suite under nextest, and the full pytest suite, in one command. Run everything, not a slice — both tracks are fast, and scoped runs hide cross-module breakage.
- Tight red-green loops may narrow through the recipe (`just test-rust-nextest -p <crate>`, `-E 'test(name)'`); re-run `just test` whole before declaring work done.
- Before declaring Rust work done, also run `just test-rust`. Nextest skips doc-tests, and the default gate omits the release test leg.
- `just test-python` (and `just test`) depends on `just dev`, the sole editable-extension build path, so the suite can never test a stale `.so`. After a Rust edit that a running bot must reflect, run `just dev`.
- Every git hook is declared once in `scripts/gates.toml`; `prek.toml`'s hook lines are rendered from it by `just gates-regen` and checked by `just gates-check` (ADR-102, a pre-commit hook). Never hand-edit a hook line — declare the gate, then regenerate.
- Before pushing: `just pre-push` delegates to the pre-push stage; prek.toml's `stages = ["pre-push"]` entries are the one gate manifest (ADR-074). That stage is the **lint contract over the whole tree plus the tests of the packages the outgoing diff touches** (`just test-rust-affected`); the full matrix — `--workspace` tests, golden replay, maturin, pytest, the no-Python gates — belongs to CI, where its legs run as parallel jobs.

## Tool output caps

Tool results are bounded views, not whole files: `pi.read` clips at 2000 lines / 50KB and
appends a continuation marker (`[Showing lines …]`, `[… more lines in file …]`) that is harness
prose, not file content; `pi.bash` output is bounded and may truncate mid-stream. Move large text
through files — extract with a small `python3` script to a temp path rather than shuttling it
through tool outputs. When assembly from tool results is unavoidable: chunk with `offset`/`limit`
under both caps, strip continuation markers, join chunk edges with exactly one trailing newline,
then hash-compare (`sha256sum`) the assembled text against the source before relying on it.

## Python

Use `uv` and `just py <cmd>`. Put standalone Python in `scripts/` rather than inline shell so linting and formatting cover it.

## ADRs

New and modified ADRs live in `docs/adr/` and follow `docs/adr/README.md`. Update the decisions table there in the same change as any ADR creation or status/decision change — a stale row misroutes work (ADR-080). Keep the row's status terse and true to the ADR file's own status line.

## Backwards Compatibility

Design standalone features without a backwards compatibility layer. Add a feature flag to allow parallel implementations if necessary, followed by a hard cutover and flag removal.

## Retirement hygiene

Deleting code also retires its tripwires (ADR-087). Keep live-invariant gates focused on present code, and fail retired external inputs loudly at their boundaries. Follow ADR-087 for ratchet scope, boundary errors, and review rules.

## Planning

Use `ergo` for all planning (`ergo --help`, `ergo quickstart`). The `ergo` body is the scratchpad: temporary prose, todos, research notes, and checklists belong in the epic or task body (`ergo body <id>`), which is durable and portable with the backlog, instead of new docs or comment blocks in the tree. Include detailed implementation and planning notes in the task body. The `result` key is only for tasks with a durable document deliverable — most tasks close with `{"state":"done"}` and no `result`; the merged diff is the deliverable.

## Goal continuity

Establish checkpoints before starting work that may span a compaction.

- Initialize `compact.carry({ items: [...] })` with a stable recall key (`<ticket>/<phase>`), the goal, verified completed work, current and next actions, blockers, and commit IDs. Refresh it at every phase boundary; Fabric renders it in every summary.
- Include the recall key in each milestone's `fabric_exec` `display.name`, with its acceptance criterion in `display.description`. Verify that `memory.recall` finds the milestone and that `tools.call(hit.follow)` expands its evidence. A phase is checkpointed when carry reflects its verified outcome and memory can retrieve it.
- Resume from `[Carry Forward]` after compaction. When exact prior evidence is needed, query the carried key directly with `memory.recall({ scope: "session", query: key, queryMatch: "all" })`; use `scope: "project"` for earlier sessions. Pass `follow` and `next` intact and check coverage before treating an empty result as authoritative.

## Refactoring & Feature Development

Use red/green test-driven development when refactoring and adding new features. Guidelines: `/skill:tdd`.

## Complex System State

Use finite state machines to manage system state and transitions within and between systems.

## Web

Use `/skill:agent-browser`.

## Node access

An archive-capable Ethereum mainnet node is available in this environment. The suite reaches it through the declared harness lists (`TEST_ETHEREUM_HEAD_NODE_URIS` / `TEST_ETHEREUM_HISTORY_NODE_URIS`, ordered and comma-separated); inside the container those resolve `host.containers.internal` (the host's `localhost:8545`, WS on `:8546`), which podman maps to the host loopback. The devcontainer's `containerEnv` endpoint entries are deliberately commented out, so the bind-mounted `tests.env` owns those values — the containerEnv override is create-time and inert as checked in. Never conclude "no node access" from tests.env alone, and never defer live-node work (golden-capture recording, probes, span reconnaissance) on that basis.

Identify the endpoint with `just node-identity`. Use the declared reth endpoint for `eth_callMany` bundle work; a locally spawned anvil is a separate node and fails those bundle shapes.
