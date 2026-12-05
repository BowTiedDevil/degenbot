# Config migration — the operator file's schema cutover

Every retired key, table, and environment name refuses the load loudly and names this page. This is the replacement table: what the old spelling was, what carries the setting now, and what is deliberately *not* a migration (a refused spelling that no key replaced).

## How a refusal looks

The typed loader (`degenbot_config::BotConfigLoader`) reports one problem per offending item and never boots on a failed load. A retired *file* item and a retired *export* each produce a pointed message naming the replacement and this page, for example:

```text
--config /home/op/.config/degenbot/config.toml: retired config-layout item [otel] is no longer supported — the [otel] table is retired: use the modern telemetry section (telemetry.otel, telemetry.jaeger_endpoint); see docs/config-migration.md
retired environment variable DEGENBOT_FLEET: fleet.stance is retired: the worker fleet is the only stance; see docs/config-migration.md
```

A spelling the schema never declared and no key replaced keeps the generic shape instead (`unknown section [rpc]`, `unknown key filepath in section [database]`) — the loader does not pretend a translation exists. The authority for both lists is the loader's own closed tables (`RETIRED_LAYOUT_ITEMS`, `RETIRED_ENV_FAMILIES`, `RETIRED_ENV_NAMES` in `rust/crates/foundation/degenbot-config/src/loader.rs`); this page is the operator-facing map of them, and a new retirement adds its row here in the same change.

## The current file vocabulary

One file, four layers (ADR-062). Precedence is CLI > environment > `--config` file > declared default, and every key records which layer won it as provenance.

```toml
# Per-chain ordered endpoint lists, keyed by chain id. Order IS priority.
[nodes.endpoints]
1 = ["ipc:///run/reth.ipc", "wss://mainnet.example/ws", "https://mainnet.example/rpc"]

[session]
chain_id = 1

[database]
path = "./degenbot.db"

[telemetry]
otel = true
jaeger_endpoint = "http://localhost:4318"
metrics_addr = "0.0.0.0:9464"

# Free-form per-bucket failure-reaction overrides (ADR-040). An empty or
# missing table runs the default matrix.
[failure_policy]
```

Two tables are sanctioned free-form sections, read as raw tables by their own consumers rather than typed into the schema: `[failure_policy]` (ADR-040 D3) and `[deployments]` (ADR-062 D7, the deployment-registry overlay). The loader skips them; anything else undeclared is an unknown section.

## Retired file spellings

| Retired spelling | Replacement | Refusal |
|---|---|---|
| `[otel]` table | the `[telemetry]` section (`telemetry.otel`, `telemetry.jaeger_endpoint`, `telemetry.metrics_addr`) | pointed (`retired config-layout item`), names the replacement |
| top-level `default_chain_id = <id>` | `[session] chain_id`, or the `DEGENBOT_DEFAULT_CHAIN_ID` export | pointed, names the replacement |
| `[rpc]` table | `[nodes.endpoints]` — one ordered list per chain id | generic `unknown section` (ADR-062 D13 declined a shim) |
| `[ws]` table | `[nodes.endpoints]`, same list (an entry's scheme names its transport) | generic `unknown section` |
| `[nodes.http]` / `[nodes.ws]` / `[nodes.ipc]` tables | `[nodes.endpoints]` | generic `unknown key ... in section [nodes]` |
| `[database] filepath` | `[database] path` | generic `unknown key filepath in section [database]` |

## Retired exports

The environment layer refuses a retired name by presence alone (a blank export is the same refusal), and refuses a retired *family* by prefix — the suffix is operator data, so a closed name list cannot express it:

| Retired export | Replacement |
|---|---|
| `DEGENBOT_RPC_HTTP_CHAINID_<id>` | `DEGENBOT_RPC_CHAINID_<chain_id>` — that chain's comma-separated ordered endpoint list |
| `DEGENBOT_RPC_WS_CHAINID_<id>` | `DEGENBOT_RPC_CHAINID_<chain_id>` |
| `DEGENBOT_RPC_IPC_CHAINID_<id>` | `DEGENBOT_RPC_CHAINID_<chain_id>` |
| `DEGENBOT_ERC6909_PROFIT` | no key: capture is the per-path encode axis (`EncodeOptions::capture = ProfitCapture::Erc6909`) |
| `DEGENBOT_SOLVE_EXECUTOR` | no key: the worker fleet hosts every bin |
| `DEGENBOT_LPT_PARTITION` | no key: bins are always LPT-pre-balanced |
| `DEGENBOT_FLEET` | no key: the worker fleet is the only stance |
| `DEGENBOT_SOLVE_SIM_INFLIGHT` | `fleet.sim_slot_cap` (SimDriver capacity) and `solve.inline_sim_workers` |
| `DEGENBOT_DETACHED_SOLVES` | no key: detached is the only solve arm |
| `DEGENBOT_STRATEGY_NAME` | the per-facet activation keys (`strategy.<arm>.active`) |
| `DEGENBOT_STRATEGY_SETTLEMENT_DEFAULT_ENDPOINTS` | stamp the pinned allowlist at activation (`degenbot strategy activate settlement --endpoints-default`) |
| `TOKIO_WORKER_THREADS` | the ambient runtime is sized from the cgroup CPU budget (`runtime.io_workers`) |

A retired export fails the load rather than silently doing nothing: the environment layer walks the SCHEMA, so an export no key reads would otherwise be a no-op on a session whose operator believed it had changed behaviour.

## Live names that look like the retired ones

| Name | Why it is not a retired spelling |
|---|---|
| `DEGENBOT_DEFAULT_CHAIN_ID` | the env layer of the declared `session.chain_id`; only the top-level *file* key is retired |
| `DEGENBOT_DB_PATH` | the env layer of the declared `database.path` |
| `DEGENBOT_RPC_CHAINID_<chain_id>` | the env family of `nodes.endpoints`; a list replaces that chain's file list wholesale |
| `DEGENBOT_CONFIG` | the file-location override (`$XDG_CONFIG_HOME/degenbot/config.toml` otherwise) |
| `DEGENBOT_OTEL`, `DEGENBOT_METRICS_ADDR`, `DEGENBOT_JAEGER_ENDPOINT`, `DEGENBOT_LOG_LEVEL`, `DEGENBOT_TELEMETRY_DIAG` | the `[telemetry]` section's own keys — the replacement for `[otel]`, not a leftover of it |

## The history this page records

The pre-0.6 cutover (Option B) retired the whole file vocabulary — `[rpc]`, `[ws]`, `[database]`, `default_chain_id`, `[otel]` — when the typed loader was the only consumer. ADR-062 reversed the first four the moment a *file* carrying them had to be booted by the Rust loader: node endpoints became `nodes.*` vocabulary, chain id and database path became ordinary typed keys with their own cascades (ADR-051 D8's driver-domain resolvers, amended), and the Python config model was deleted so one file has one authority. **`[otel]` stays retired** — its modern home is `[telemetry]`, which is why it is a pointed refusal rather than an undeclared section.

The cutover is hard and loud in both directions (ADR-062 D13): no shim translates a pre-0.6 spelling, and no key re-reads it. The retired lists above are therefore closed sets, not heuristics.

## Verify a file before booting

```bash
degenbot config path            # the file the cascade reads
degenbot config show --resolved # every key with the layer that won it
```

Both are read-only. `--resolved` is the first place to look when an edited file entry appears to be ignored: a lower-ranked layer (or a declared default) winning the key is visible there, not inferred from behaviour.

## Owner

- **Maintainer:** the `degenbot-config` owner — the crate that renders the schema (`src/schema.rs`) and the refusals (`src/loader.rs`).
- **Truth of the key inventory:** the generated {doc}`rust-config-keys` — every env name, file path, type, and default, rendered from the schema by `just gen-config-docs`.
- **Truth of the migration decisions:** ADR-062 (one operator file, four layers; the reversal of the pre-0.6 retirement) and ADR-051 D8 (driver-domain resolvers), with ADR-040 D3 for `[failure_policy]`.
- **Provenance of the claims:** every claim above was verified against the cited modules and tests when this page was written; re-verify against those, not against this prose.
