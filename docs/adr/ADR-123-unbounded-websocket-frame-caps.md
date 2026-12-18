# ADR-123 — Unbounded WebSocket message and frame size caps for the operator node

- Status: **accepted (implemented)**
- Decides: the WS transport raises tungstenite's default message/frame size caps to unlimited
- Related: [ADR-041](ADR-041-block-epoch-pipeline.md) (pump/block pipeline)

## Context

The WS provider carries both subscriptions (`newHeads`/logs — tiny messages) and
batch `eth_getLogs` (the snapshot→WS backfill issues a 6-topic OR filter over up
to 2000 blocks → ~100k logs, ~90 MB), well over tungstenite's default 64 MiB
message / 16 MiB frame caps.

Without raising the caps, tungstenite returns `Error::Capacity(MessageTooLong)`
when an oversized response arrives, but `alloy-pubsub`'s `WsBackend` converts
that to `TransportErrorKind::backend_gone()` (a retryable error) at the
backend→service boundary, losing the Capacity specificity. The pubsub service
then enters an infinite reconnect→redispatch loop: `reconnect()` succeeds on the
first attempt (the WS handshake is fine; only the response is too big),
`max_retries` is never consumed, and the pending in-flight `eth_getLogs` is
re-dispatched each cycle (`service.rs: Reissuing pending requests count=1`). The
caller's `get_logs` future never resolves — small concurrent calls keep
succeeding on the same provider. The "`overly-broad catch`" is that
`is_non_retryable()` treats every backend death as retryable, so a
structurally-oversized request hangs forever.

## Decision

Raise tungstenite's message and frame caps to `None` (unlimited) on the
`WsConnect`. This matches HTTP transport behaviour (no body cap) and degenbot's
threat model: the RPC endpoint is the operator's own node, not an untrusted
server that would DoS via oversized messages.

## Consequences

- The oversized-backfill hang trigger is removed.
- The WS transport applies no body cap, matching HTTP.
