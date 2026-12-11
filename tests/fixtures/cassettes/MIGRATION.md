# Cassette migration note — canonical `aggregate3` envelopes

The batch entries in this corpus were recorded while `degenbot-rpc` emitted
`aggregate3((bool,address,bytes)[])` (`0x134dd343`) — a signature no Multicall3
deployment answers. One bootstrapping wave fixed the encoder to the canonical
`aggregate3((address,bool,bytes)[])` (`0x82ad56cb`), and this note records the
one-shot migration of the committed captures that were recorded through the defect.

**Provenance honesty.** A migrated entry is *not* a raw wire capture of a batch
response: no node answered the canonical envelope at these anchors during
recording. Each rewritten answer is either (a) assembled from the SAME cassette's
own recorded per-sub-call answers at their original capture block, or (b) the
fixture's own recorded batch answer carried over byte-for-byte, because the ABI
return shape `(bool,bytes)[]` does not depend on the argument-tuple order. Every
rewritten entry keeps its original capture anchor; none was re-recorded.

The two entries a derivation could not reach were re-recorded instead — see
"Re-recorded entries" below — so the corpus now holds no legacy envelope at all.

## Rewritten entries

| cassette | capture anchor | sub-calls | old digest | new digest | answer source |
|---|---|---|---|---|---|
| `aave_adversarial/w3_aave_price_source_resolution.json.zst` | blockHash `0xa71ca41918eda0f02f5b9d034207bc6da722ef3dbac84742f3e5c64d80fd55e5` | 2 | `0x14c3101aa3235b80cb0100ee1eaccef88bf06b4b534b1205244ec10f178d0600` | `0x14c3101aa3235b80cb0100ee1eaccef88bf06b4b534b1205244ec10f178d0600` | carried verbatim from the fixture's batch answer |
| `aave_adversarial/w3_aave_price_source_resolution.json.zst` | blockHash `0xa71ca41918eda0f02f5b9d034207bc6da722ef3dbac84742f3e5c64d80fd55e5` | 18 | `0x0aed0350ef9ab590852c8fec90d9acde4150c17b7d9fbdd393e52916192cc2c6` | `0x0aed0350ef9ab590852c8fec90d9acde4150c17b7d9fbdd393e52916192cc2c6` | carried verbatim from the fixture's batch answer |
| `aave_adversarial/w3_aave_price_source_resolution.json.zst` | blockHash `0xa71ca41918eda0f02f5b9d034207bc6da722ef3dbac84742f3e5c64d80fd55e5` | 18 | `0x0aed0350ef9ab590852c8fec90d9acde4150c17b7d9fbdd393e52916192cc2c6` | `0x0aed0350ef9ab590852c8fec90d9acde4150c17b7d9fbdd393e52916192cc2c6` | carried verbatim from the fixture's batch answer |
| `evm_oracle/w2_bitmap_5a17f7ce_early_termination.json.zst` | block 1004 | 5 | `0xefc333ceaa14e335ed032b3c7eb3a1737ea1fb114a022aec2e05f50655426380` | `0xefc333ceaa14e335ed032b3c7eb3a1737ea1fb114a022aec2e05f50655426380` | carried verbatim from the fixture's batch answer |
| `evm_oracle/w2_concentrated_liquidity_cross_chunk_flip_flip_swap.json.zst` | block 1001 | 4 | `0xbdca7388f299de45ff77578ce8257a2f14fcc824d5dcd63db7bb147dcb53de22` | `0xbdca7388f299de45ff77578ce8257a2f14fcc824d5dcd63db7bb147dcb53de22` | carried verbatim from the fixture's batch answer |
| `evm_oracle/w2_concentrated_liquidity_cross_chunk_flip_flip_swap.json.zst` | block 1003 | 5 | `0x2b1cbf3c3e5f75f0b35cd93bfbd74e20b18cb876fc1656eafb3368c70d626860` | `0x2b1cbf3c3e5f75f0b35cd93bfbd74e20b18cb876fc1656eafb3368c70d626860` | carried verbatim from the fixture's batch answer |
| `evm_oracle/w2_drained_pool_zero_mint.json.zst` | block 1001 | 4 | `0xbdca7388f299de45ff77578ce8257a2f14fcc824d5dcd63db7bb147dcb53de22` | `0xbdca7388f299de45ff77578ce8257a2f14fcc824d5dcd63db7bb147dcb53de22` | carried verbatim from the fixture's batch answer |
| `evm_oracle/w2_odd_spacing_negative_ticks_sign_extension.json.zst` | block 1004 | 6 | `0xc999c149a9558bcca20a41ff515101b05993dc66a9d42cd53215d9917bb6b4a6` | `0xc999c149a9558bcca20a41ff515101b05993dc66a9d42cd53215d9917bb6b4a6` | carried verbatim from the fixture's batch answer |
| `pool_update_chunk_26102622-26102626.json.zst` | block 26102626 | 4 | `0x94c2df24017733c98da47c8c4e3444f9a0c1b603b5ebb025e1fee906053ea8a8` | `0x8f0e7ca41724795a7c6f1323ec58b2679816182daae00b9b52840ba8ffbbaa82` | derived from the cassette's per-sub-call answers |

Every other entry of those cassettes is untouched, and each cassette keeps its
exact entry count: one legacy envelope was replaced by one canonical envelope.

## Re-recorded entries (new wire captures)

`aave_reserve_init_source_19859211.json.zst` carried two legacy envelopes whose
recorded answer was the node refusing them, with only part of their sub-call answers
recorded beside them (1 of 2, and 3 of 18). No canonical answer could be derived
from that evidence, so these two entries are **new wire captures**, not derivations:
`record_refused_aggregate3` answered each canonical request against the archive
endpoint declared in `tests.env` (`TEST_ETHEREUM_HISTORY_NODE_URIS`), pinned at the
envelope's own recorded `blockHash` (`requireCanonical: true`, block 19859211 —
`0x663ed8be0ad0d49f4c948f3e886306829f4a1d99e6deb1a00d31e74a87d86128`, the hash the
node reports for that height), and stored the node's answer verbatim.

| cassette | capture anchor | sub-calls | old digest | new digest | answer |
|---|---|---|---|---|---|
| `aave_reserve_init_source_19859211.json.zst` | blockHash `0x663ed8be0ad0d49f4c948f3e886306829f4a1d99e6deb1a00d31e74a87d86128` (block 19859211) | 2 | `0x94c2df24017733c98da47c8c4e3444f9a0c1b603b5ebb025e1fee906053ea8a8` | `0x14c3101aa3235b80cb0100ee1eaccef88bf06b4b534b1205244ec10f178d0600` | node result (384-byte `(bool,bytes)[]`) |
| `aave_reserve_init_source_19859211.json.zst` | blockHash `0x663ed8be0ad0d49f4c948f3e886306829f4a1d99e6deb1a00d31e74a87d86128` (block 19859211) | 18 | `0x94c2df24017733c98da47c8c4e3444f9a0c1b603b5ebb025e1fee906053ea8a8` | `0xc5a439aa8013c3b35d5c67dcbdaf4548f9378dbe1f54dac95ebb5454d698b887` | node result (3072-byte `(bool,bytes)[]`) |

Both replace the refused entry in place; the cassette keeps its exact entry count
(42), its provenance block, and the 20 per-sub-call answers the fallback originally
recorded (now unreferenced, and kept because they are honest recordings at the same
anchor). The capture's replay-surface authority
(`tests/fixtures/replay_surfaces/manifest.json`) moved with them: the canonical
batch answers inline instead of reverting into the fallback's 20 extra calls, so
`round_trips` 47 -> 27 and `response_bytes` 135137 -> 212968.

No documented refusal remains. The in-crate tripwire
`degenbot_rpc::cassette_migration::tests::no_committed_cassette_carries_a_legacy_aggregate3_envelope`
now allows NO exception and fails on any legacy envelope, so the defect class cannot
return quietly.

## Reproducing / checking

```text
cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --bin migrate_aggregate3_cassettes -- --check
#   writes nothing; exits 1 while any migratable legacy entry remains
cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --bin migrate_aggregate3_cassettes
#   rewrites in place, re-verifies each artifact, proves idempotency
```

A second migration run is a no-op; the tool asserts that on every cassette it writes.

```text
cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools --bin record_refused_aggregate3 -- \
    --cassette tests/fixtures/cassettes/aave_reserve_init_source_19859211.json.zst \
    --rpc http://host.containers.internal:8545/ [--block <h>] [--dry-run]
#   answers each unmigratable legacy envelope from the node pinned at the
#   envelope's own block, stores the answer verbatim, re-verifies the artifact,
#   and proves no legacy envelope remains (a second run reports no work)
```

A pinned envelope keeps its recorded `blockHash`/`requireCanonical` verbatim, so the
answer is always taken at the height the cassette was recorded at; `--block` exists
only for an unpinned envelope.

## Retirement

No cassette carries a legacy envelope any more, so `migrate_aggregate3_cassettes`
and `record_refused_aggregate3` both have no work and retire (ADR-087). Their
tripwire does not retire with them: the corpus test above keeps the migration
function alive and fails loudly if a legacy envelope is ever recorded again, and
`canonical_requests` (the recorder's planner) stays alive through that same path —
a future legacy capture is handled by re-creating the recorder from this note, not
by inventing a canonical answer.
