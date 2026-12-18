# ADR-126 — ReadHub single-read migration

- Status: **accepted (implemented)**
- Decides: how callers move from per-call single reads to the anchor-scoped `ReadHub`
- Related: [ADR-105](ADR-105-block-anchored-event-sourced-chain-state.md) (anchor identity)

## Context

The blocking leaf (`BlockingAsyncDb` over `AlloyAsyncDb`) reads one slot or one
account per call, so every cold read is its own RPC round trip and two fan-outs
pinned to the same block re-pay the same slot. `ReadHub` coalesces reads per
anchor and settles them in caller-drained rounds.

## Decision

A caller replacing a single read (`AlloyAsyncDb::get_storage`,
`AlloyAsyncDb::get_account`, or a bare `AlloyProvider::get_storage_at` /
`AlloyProvider::get_account_at`) moves in three steps:

1. own a `ReadHubCache` for the session and take `for_anchor(anchor)` where the
   caller used to pin a block number — the anchor is the block the reads are
   pinned to, never a lagging clock;
2. replace the read call with `ReadHub::read_storage` / `ReadHub::read_account`,
   keeping the returned future instead of awaiting it inline;
3. await the futures after a `ReadHub::drain_round` settled their round — the
   scheduler drains when no fiber can progress; a sequential caller registers
   its reads, drains once, then awaits.

The value shapes cross unchanged: `read_storage` answers the provider's
`StorageValue` for the pinned index, and `read_account` answers the provider's
`AccountRead` triple, so the all-empty → non-existent rule stays where it
already lives (the DB adapter's `get_account`), not in the hub.

The failure shape does change, and in the caller's favour: a single read
surfaces one failure as its own, while a hub read surfaces its member's refusal
as its own and leaves the round's other reads answered. A caller that used the
flat `AlloyProvider::get_storage_batch_at` (which collapses a batch to its first
failure) reads through the hub to keep the served slots.

## Consequences

- Callers batch through caller-drained rounds instead of per-call RPC traffic.
- A refused member fails only its own waiters and never poisons the round.
