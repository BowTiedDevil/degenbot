# ADR-051: The degenbot console is a Rust binary — one command model, an argv passthrough for Python

**Status: accepted** (2026-09-14; **D8's file-vocabulary clause superseded by [ADR-062](ADR-062-one-operator-file-four-layers.md)** (2026-09-25) — the resolvers keep their `Source` tagging and their env/CLI layers, and the operator file becomes layer 3 for node endpoints, chain id, and database path; settled in a grilling session. Implementation epics: `degenbot-cli` + `rust-db-robustness`, created as ergo **drafts** pending review).

## Context

The operator surface (`degenbot pool update`, `degenbot aave update`, `degenbot database|exchange|fleet|path …`) lives in a Python click tree (`src/degenbot/cli/`) that delegates execution to the Rust cores through typed PyO3 seams (`degenbot.updater`, `degenbot.database.operations`). The work was already Rust; Python owned argv declaration, prompts, error→exit-code mapping, and the UX copy. A pure-Rust consumer rebuilding the console therefore re-implemented it by hand: the settlement-bot parity example carries a hand-rolled argv parser plus mirrored cascades (`cascade_rpc_uri`, `resolve_db_path`), and the parity ledger (`docs/architecture/rust-settlement-bot-parity.md`) records rows 1/3/4 as DRIVER-POLICY — re-implemented per consumer. AGENTS.md requires the pure-Rust bot to be buildable from `cargo add degenbot`; a console that only exists in Python is the visible gap.

## Decision

**D1 — Command semantics live in a clap-free crate, `degenbot-cli-core`.** A `Command` enum (constructor-parsed), one execution entry returning typed reports, and `CliError → ExitCode` declared once (the `exit = "deny"` workspace lint stands — `run` returns codes). The typed fleet-boot-refusal → EX_CONFIG 78 mapping lifts out of `DegenbotCLI.invoke` into this crate.

The declared value set is the supervisor vocabulary [ADR-112](ADR-112-updater-aware-database-interface.md) D11 defines, and it stays declared at that one `From<&CliError> for ExitCode` site: `0` success, `1` a diagnosed failure, `64` EX_USAGE (the operator-action refusal), `69` EX_UNAVAILABLE (the database needs an explicit action), `75` EX_TEMPFAIL (the retryable refusal a moved run record produces, added by ADR-112's `database clear-updater`), and `78` EX_CONFIG (the fleet boot refusal).

**D2 — One argv façade crate, `degenbot-cli`** (clap, `[[bin]] name = "degenbot"`, publishable — joins the ADR-009 lockstep bump and the publish-dry-run set). It owns argv→Command mapping, report/prompt rendering, and the tracing-sink install (the `telemetry.rs` "the pure-Rust binary installs sinks" role finally has an owner). A dep-graph gate in the justfile (mirroring `check-no-pyo3-in-cores`) decrees the façade may depend only on clap, cli-core, degenbot-config, `indicatif`, and the sink crates — never the core implementation crates directly.

**D3 — The Python console script becomes a passthrough, not a tree.** `_cli.py` is five lines raising `SystemExit` over `_ffi.cli_main(sys.argv[1:])`; the click tree and `src/degenbot/cli/` are deleted and `click` leaves the runtime deps. The typed driver seams (`degenbot.updater`, `degenbot.database.operations` — Tier 2) stay public and unchanged: Tier 1 (argv) is a thin door in front of Tier 2, not a second definition. Q1 policy: execution returns typed results; rendering is the CLI's job; no byte-exact output parity is required between the two entry surfaces.

**D4 — Interactive policy is declared data, ported, never reinvented.** Each command carries a `PromptPlan` (none / unless-`--force` / on-condition, e.g. backup-target-exists) realized through a `Prompter` trait. Every command's prompt mirrors its current click behavior exactly; conditions were audited, not redesigned.

**D5 — The 34 exchange activate/deactivate handlers collapse to one data-driven command:** `degenbot exchange activate --chain base --name aerodrome_v2`, resolving `(chain, name)` through the `degenbot-uniswap` deployments registry (single byte-compared source) and writing via `degenbot-db` discovery functions. Retired flat names map deterministically; a coverage test pins every Python-era verb pair.

**D6 — `fleet`/`path` become a JSON-lines UDS client in Rust.** The versioned wire protocol documented in `src/degenbot/operator/operator_channel.py` is read-only contract; server-side validation (`PosturePolicyPatch::validate`) stays the authority.

**D7 — SIGINT is Rust-owned on both entry paths.** First Ctrl+C sets the cooperative cancel flag the update loops poll at chunk boundaries (chunk atomicity contract unchanged); a second Ctrl+C restores SIGINT's default disposition and re-raises it: the process terminates immediately by signal 2, without destructors, SIGABRT, or a core dump. The handler is registered before the command's first work, so the policy a run reports as installed is one every signal meets. The interpreter is a host, not a second reporter: the chained handler it leaves pending (CPython's `KeyboardInterrupt`) is discarded at the binding's `cli_main` seam, so an interrupt renders as the run's own verdict and its exit code — never a host traceback that overrides them.

**D8 — Driver-domain resolvers land in `degenbot-config`** with the loader's `Source` tagging and provenance: database path (`--database` > `DEGENBOT_DB_PATH` > `~/.config/degenbot/degenbot.db`), chain id (`--chain-id` > `DEGENBOT_DEFAULT_CHAIN_ID`), node URIs (`--node-http`/`--node-ws` > `DEGENBOT_RPC_{HTTP,WS}_CHAINID_<id>`). The retired `[rpc]`/`[ws]`/`[database]`/`default_chain_id` file keys stay refused (the config-migration Option-B cutover stands); these resolvers read env and argv only.

> **Header note (ADR-087 D5).** The vocabulary prohibition this paragraph used to
> carry was deleted under ADR-087 D1/D5 (deletion is the complete retirement; the
> vocabulary lives in the GLOSSARY's `_Avoid_` lines). The resolver layering the
> paragraph describes stands on its own terms, and [ADR-062](ADR-062-one-operator-file-four-layers.md)
> later made the operator file the third resolution layer.

**D9 — Progress renders at the façade.** `indicatif` paints on a TTY; the existing throttled `op_info!` lines (Q5IKHX) remain the non-TTY surface. Cores' `ProgressSink` shape is untouched. A run with no bounded range to paint has no percentage either, so the foreground follow loop (`aave sync`) renders one status line per `degenbot::aave` INFO event on stderr instead — the run's opening position, each committed block with the pre-commit verify gate's numbers, each captured checkpoint, each branch recovery and evidence reap, and a caught-up heartbeat while the chain serves no block. `--silent` is that command's own argv-only switch, read by the façade before the command model: it detaches every console surface the run declared (the status lines and the catch-up bar) and leaves the report and the log records untouched.

**D10 — Gates.** A no-Python CI job builds the binary and runs the smoke set (database inspect/backup/compact/heal, exchange activate idempotence, updater progress) against the frozen `parity.db` fixture with a seeded-divergence oracle, `boot_gate.rs`-style. `rust-settlement-bot-parity.md` rows 1/3/4 reclassify DRIVER-POLICY → REACHABLE with evidence links.

**D11 — One soak-gated harness binary takes its own argv library, outside the console.** The
on-demand acceptance soak (`concurrent_soak`) is a harness, not a second console: it declares no
`Command` tree, owns no exit-code taxonomy, and no shipped or publishable consumer reaches it. Its
argv surface therefore lives in the soak-gated library module (`facade/degenbot/src/soak/args.rs`)
with clap behind `dep:clap`, so the default consumer tree gains no argv library and D2's façade
stays the only argv declaration a consumer meets. The binary requires `--database` and reads no
environment; `scripts/concurrent-soak.sh` owns the one default and the `DEGENBOT_SOAK_DATABASE`
override, so no env allowlist widens and no command-wide self-override exists. The exception is
narrow by construction: the same `soak` feature that compiles the driver compiles the parser, and
the inventory sees its `required-features` test target.


## Consequences

One argv declaration exists (clap). Python and Rust operators run the same program; on a machine holding both installs, both spell `degenbot` and behave identically. The parity example sheds its hand-rolled parser/cascades in favor of the shared resolvers. The ADR registry's numbering note: ADR-051 deliberately follows 050 despite the ADR-037 duplicate in the index.
