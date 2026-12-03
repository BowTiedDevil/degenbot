# ADR-114: Base node tiers are a routing distinction — head endpoints fall back, history endpoints do not

**Status: accepted (implemented).** Establishes what a node *tier* means for the
Base harness, and retires the endpoint literals that made the tier names advisory.

## Context

Base tests declare two tiers, `TEST_BASE_FULL_NODE_*` and
`TEST_BASE_ARCHIVE_NODE_*`, and three consumers read them as though the names
alone granted a capability:

- **The tiers are not a capability difference.** Both defaults point at the
  official endpoint, and the official endpoint answers state reads back to
  genesis (`eth_getBalance`, `eth_getCode`, `eth_getStorageAt`, and `eth_call`
  all answer at the pinned block and at block 0). "Archive" therefore describes
  what an endpoint is expected to serve — a pinned block — not what only that
  endpoint can serve.
- **Three Base parity modules hardcoded `https://mainnet.base.org`** for their
  record-mode forks, so the declared archive tier never reached the only reads
  that need it, and no operator could point them at an authenticated or local
  endpoint.
- **A local node cannot serve a pinned block at all.** A pruned full node
  answers current state cheaply and refuses anything past its retention, which
  is exactly the split worth exploiting: a local node wins on latency for
  head reads, and a pinned read belongs to an endpoint that keeps history.

## Decision

### D1 — Two requirement classes, classified by the consumer

`HEAD` covers current-state reads: an unpinned fork, pool construction, a
bytecode-presence check. `HISTORY` covers any read pinned to a historical block.
The classification is static — a reviewer can see which class a test belongs to
— rather than inferred at runtime from a failed call.

### D2 — A head requirement resolves through an ordered candidate pool

The pool is `(full, archive)`: the local node first for latency and an
unshared rate budget, the official endpoint as an availability fallback. A
candidate is demoted when it is unreachable, fails the transport, or answers a
chain id other than the declared one. An on-chain revert is chain truth and
never demotes — the pool only ever reasons about *endpoint availability*.

### D3 — A history requirement never demotes onto a head endpoint

A `HISTORY` consumer reads the declared archive tier only. The reason is not
that no other endpoint has the history: it is that a pruned node answers a
pinned request *partially* before refusing, and anvil caches fork storage per
block on disk, so a cache entry written while an endpoint could not answer
consistently corrupts every later fork at that block. A demotion that samples
the head tier on the way to the archive tier risks exactly that, and buys one
avoidable round trip.

### D4 — The declared names are the only spelling

`endpoint_candidates()` / `first_reachable_endpoint()` and the declared
`TEST_*_{HEAD,HISTORY}_NODE_URIS` lists are the harness's endpoint vocabulary; the four hardcoded
`mainnet.base.org` literals in the Base parity modules and the construction
cassette recorder are retired. A recorded cassette's endpoint is the declared
archive tier, defaulting to the official endpoint when no layer declares one.

### D5 — The lane fails closed

`just test-base-full` runs the `base`-marked head tests, but only after a probe
resolves a declared candidate that answers `eth_chainId` with 8453. A lane that
started pytest against an endpoint the fixtures would reject would report a
fixture error instead of the endpoint problem.

## Amendment 2026-12-02 — the tier pair becomes a declared ordered list

D1-D3 stand unchanged. The vocabulary moved: each chain now declares one ordered
comma-separated list per capability (`TEST_<CHAIN>_<HEAD|HISTORY>_NODE_URIS`);
the two fixed tiers and the per-transport WS twins retire. Priority is
declaration order, and the first entry that answers `eth_chainId` for the chain
wins, so "the local node leads a head list" is declared rather than assembled in
code. The operator cascade gains the same shape independently (epic `BJI6S7`):
one `nodes.endpoints[chain]` list with transport implied per entry, env
replacing the file list wholesale.

## Non-goals

- The Rust oracle corpus recorder stays archive-primary. Its pin is historical
  by construction, so a head-first order would add a guaranteed-failing attempt
  without ever succeeding.
- Arbitrum keeps its single declared tier; the camelot parity module's endpoint
  literal is a separate, unmeasured case.

## Consequences

- A downed local node no longer fails a head test; it slows the first selection
  probe and then runs on the official endpoint.
- An endpoint labeled archive that cannot serve a pinned block is now a
  selection-time report naming the capability it failed, rather than a failure
  surfacing mid-fork in whichever test happened to reach the pin first.
- The Base history lane still needs a real archive endpoint. This decision fixes
  routing; it does not make a pruned node capable of history.
