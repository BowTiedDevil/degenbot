# ADR-122 — Planning workspace admits through the canonical BotState registrations

- Status: **accepted (implemented)**
- Decides: the planning workspace adds no parallel `BotState` admission API; explicit-state admission calls the canonical `register_*_pool` methods
- Related: [ADR-003](ADR-003-botcore-state-layer.md) (single state owner), [ADR-014](ADR-014-pool-state-deepening-layer.md) (pool-state deepening), [ADR-061](ADR-061-pool-ingress-plane-capability.md) (pool ingress)

## Context

`degenbot_substrate::planning::Workspace` is a strategy-scoped scratch registry over a private `BotState`. It admits pools with explicit typed state (`ExplicitPoolState`) from frame replay, RPC reads, or anywhere else, stages deterministic overlays, and drops the whole scope.

`BotState::register_v2_pool` and `BotState::register_v3_pool` are already explicit-state admissions: the typed params plus state carry the full state (reserves / slot0 / liquidity / tick map), the seed stamp rides the same payload, and neither writes outside its own instance nor wires event lifecycle. A registered pool joins event machinery only when the pump routes events into that `BotState` instance, and a workspace instance is unreachable from there.

## Decision

The workspace adds NO `BotState` API. `Workspace::register_with_state` stamps the planning `seed_block` over the state's `update_block` and calls the canonical registrations.

Growing a second parallel admission path on `BotState` would drift from its spec-bound validation and genesis-journal discipline. Strategies needing admission shapes beyond `ExplicitPoolState`'s variants extend that enum, not `BotState`.
