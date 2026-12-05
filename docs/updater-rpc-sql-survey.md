# The updater RPC/SQL survey

The measured description of what the pool and Aave updaters actually ask the chain and actually write to SQLite — and the documented home of the replay-surface authority that pins those counts. Cited from `degenbot-rpc` (`replay_surface`, `cassette`), `degenbot-db` (`sql_ledger`), the governed replay suites, and `just bench-updaters`.

The one coherence mechanism both updaters had was the pre-commit chunk verification against live RPC — a production gate. The SQL apply path was tested with synthetic inputs, the fetch/decode/verify span was untested, and the verification gate had no negative probe. Recording a span once and replaying it deterministically is what turned "suspected inefficiency" into a counted surface.

## The replay-surface authority

One committed, machine-readable file pins the counters each golden capture must produce when the REAL chunk loop replays it:

```text
tests/fixtures/replay_surfaces/manifest.json      schema tag: degenbot.replay-surface/v1
```

| Field | Meaning |
|---|---|
| `id` | the capture's artifact name without `.json.zst`; also the replay suite's name for the workload |
| `kind` | `pool_update` (governs `run_pool_update`) or `aave_update` (governs `run_aave_update` / `run_aave_backfill`) |
| `cassette` | the committed cassette package the replay serves from |
| `span.from_block` / `span.to_block` | the recorded span (provenance; always forward) |
| `rpc.round_trips`, `rpc.response_bytes` | the RPC surface the replayed run must serve |
| `sql.statements` | the SQL surface the replayed chunk apply must run |
| `applied` | the deltas/events the replayed apply must report — `pools_written` + `liquidity_applies` for a pool capture, `events_applied` for an Aave capture |

Parse-time validation keeps the authority self-consistent: the schema tag must match, capture ids are unique, spans are forward, and an entry's `kind` must agree with the `applied` counts it carries (`unknown` fields are refused outright).

**Both** the replay suites and `updater_replay_bench` read the same entry, so a bench row and a replay assertion cannot drift into two independently maintained literals. The values are never derived from the run being measured: every assertion compares an observed run against committed, reviewed data. Refreshing an entry — a legitimate re-record, or a chunk loop whose RPC/SQL surface really changed — is a reviewed manifest diff, and the negative probe is one manifest edit (changing an entry's round trips fails both the replay suite and the bench row with no second literal edited; restoring it passes with the observed counters equal again).

Named captures the code addresses by constant: the seed corpus's pool chunk (`pool_update_chunk_26102622-26102626`), the current-era Aave chunk (`aave_update_chunk_26130440-26130445`), and the GHO-discount-era Aave config chunk (`aave_config_chunk_19091050-19091059` — the cross-transaction fact-dependence corpus).

## Cassette hex canonicalization

The cassette's canonical form has to be replayable, not merely comparable, so its rules are explicit:

- a quantity is canonicalized to minimal hex — decoding it back as a quantity is lossless;
- a leading-zero digit marks a NON-minimal string, i.e. byte-hex rather than a quantity (`0x00`, `0x00000000`, `0x06fdde03`) — decimalizing would mangle it (`0x00000000` → `0` → replayed `0x0`: different bytes, in an odd-length form `Bytes` decoding rejects), so non-minimal hex is preserved verbatim;
- everything else recorded on the wire stays verbatim: addresses and data hex are NOT rewritten (the wire form is already canonical for them), and ≥17-digit hex was never parsed as a quantity anyway;
- entries live in a `BTreeMap`, so the ledger serializes sorted by `(method, canonical params)`.

Replay restores the wire form byte-exactly for both classes. The residual — deciding quantity-vs-data by FIELD instead of by shape — is the field-aware canonicalization note for a future format version, tracked at `cassette.rs`.

Because responses are canonicalized the same way, any byte-level mutation of a recorded response changes the canonical bytes and the drift gate goes red. The pipeline that writes a capture is the same pipeline the gate runs.

## Statement ledger and SQL goldens

`degenbot_db::sql_ledger` captures every statement a chunk apply runs through the rusqlite trace callback (one process-global capture session at a time; a second arm refuses), and serializes the DETERMINISTIC projection: statement order, normalized SQL, argument count, rows changed. Dump tables follow caller order, columns follow table order, rows are sorted by their canonical JSON form, and hex values are lowercased.

The gate is byte-identical regeneration through that exact code, so the volatile `profile_us` wall-clock measurement is deliberately NOT in the committed golden — it stays on the ledger's live records for the perf program's measurements.

## Baseline

`just bench-updaters` reproduces the updater's per-chunk baseline: the real chunk loops over the committed seed cassettes through the replay transport (zero network), reporting RPC round trips and response bytes, SQL statement count, stage wall times, the write-lock hold, and chunks/sec. It uses the bench profile and the two declared `required-features` (`sql-ledger` for the statement ledger, `fixture-seed` for the typed fixture capability), both default OFF.

The table that recipe prints IS this survey's baseline. Current counters live in the manifest above and are not re-typed here: a second literal is a second source, and the authority is a transcript of the manifest. Historical measurement tables from earlier revisions of this survey are history — they stay in place as recorded measurements and are never treated as current expectations (ADR-105). Perf work re-ranks against the bench, not against a prose table.

## Refreshing a measurement

1. Re-record the capture (a reviewed artifact, not a by-product of a test run).
2. Re-derive its entry in the manifest — the numbers come from a replay of the new cassette.
3. Let the governed replay suites and the bench consume the same entry, then land the manifest diff with the cassette.

No step derives an expectation from the run it is checking; a step that did would make the gate a tautology.

## Owner

- **Maintainer:** the updater owners (`degenbot-pool-updater`, `degenbot-aave`) with `degenbot-rpc` owning the cassette/replay-surface readers and `degenbot-db` owning the statement ledger.
- **Truth of the counters:** `tests/fixtures/replay_surfaces/manifest.json`, and the suites that consume it.
- **Truth of the decisions:** ADR-068 (golden capture replay is the updater coherence harness; D6 is the bench authority) and ADR-105 (block-anchored, event-sourced chain state — historical measurement tables stay history).
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
