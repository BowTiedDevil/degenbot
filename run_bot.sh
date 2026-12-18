#!/usr/bin/env bash
# Drive the settlement-arbitrage bot with all output teed to a log file.
#
# A self-contained launcher so the bot can be started/stopped deterministically
# without rediscovering the launch mechanics each time.
#
# One launcher, two drivers:
#
#   ./run_bot.sh [--python|--rust] [--strategy settlement|backrun] [start|stop|status|foreground|print-cmd] [-- args...]
#
#   --python (default)    the Python driver over the PyO3-bound Rust core —
#                         legacy command/env, byte-identical
#   --rust                the pure-Rust parity driver
#                         (rust/examples/settlement_bot), built on demand
#
#   --strategy NAME       Accepted for muscle-memory (settlement|backrun),
#                         but activation is NOT a launcher concern anymore:
#                         the per-facet `active` keys in the holder config
#                         (`degenbot strategy activate <facet> ...`) own it
#                         (ADR-055; the single-arm selector key is gone from
#                         the schema). `settlement` is a
#                         no-op; `backrun` likewise — the backrun arm runs
#                         as a hosted driver in the SAME process this
#                         launcher starts when its facet is active. Ignored
#                         by stop/status.
#
#   ./run_bot.sh            # foreground (output -> console + log)
#   ./run_bot.sh start      # detached (setsid), pid -> logs/bot_run.pid
#   ./run_bot.sh stop       # kill the running bot (by pidfile + pkill; both drivers)
#   ./run_bot.sh status     # is it running? (both drivers)
#   ./run_bot.sh print-cmd  # resolved driver/command/exports; no build, no launch
#
# `--` ends launcher parsing: every following token is appended verbatim to the
# driver argv (e.g. `./run_bot.sh --rust start -- --live --permutation V2-V3-V4`).
# The launcher NEVER implies --live.
set -u
cd /workspaces/degenbot
LOGDIR=/workspaces/degenbot/logs
LOG="$LOGDIR/bot_run.log"
PIDFILE="$LOGDIR/bot_run.pid"
mkdir -p "$LOGDIR"

# --------------------------------------------------------------------------
# The fleet executor is the ONLY stance: registration/sim/solve host on the
# ADR-042 fleet unconditionally. DEGENBOT_FLEET is not a config key —
# exporting it fails the config load loudly; do NOT set it here.
#
# The typed config schema owns operator defaults. DEGENBOT_WS_COMPLETENESS
# (`pump.ws_completeness`) is default-ON (true): per-block eth_getLogs vs WS
# delivery cross-check, so a live WS log drop aborts loudly; opt OUT with =0.
# DEGENBOT_SIM_EXIT_ON_FAIL (`simulation.sim_exit_on_fail`) is default-OFF
# (false) and this script also defaults it to 0 — failing sims are identified
# via OTel traces; override to 1 for fail-fast. DEGENBOT_DUMP_CALL_TRACE is
# retired: the loader warns and never honors it; use `degenbot=trace` in
# RUST_LOG for call traces.
# The verify-dbg / V2-calc / reverted-swap diagnostics are always-on DEBUG
# events on the sim/state OTel domains, gated only by the sink filter.
# High-noise per-event traces (WS delivery, drain, apply-route, swap-apply,
# register-seed) are always-on DEBUG events on the ingest/pump/state/path
# domains. They do not reach the console unless the Rust log level enables
# `degenbot=debug` / `degenbot=trace`; see docs/logging.md.
# Forensic full-field dumps (sim call traces, seed/verifier tick maps) are
# TRACE-level events on the sim/state/verify domains; enable with
# `degenbot=trace` in RUST_LOG for an investigation (high volume).
#
# Sim-failure policy: this script DEFAULTS DEGENBOT_SIM_EXIT_ON_FAIL=0 (keep
# running through thin-margin/no-profit reverts - the routine arb-filter
# outcome). Failing simulations are identified from OTel traces/metrics going
# forward, not by killing the bot. Override to 1 for fail-fast.
# --------------------------------------------------------------------------

# --------------------------------------------------------------------------
# INFO-visible runs (default).
#
# The default posture prints INFO status lines ([sim], [bundle]-summaries,
# pump/block lifecycle) and WARN/ERROR only — no debug/trace diagnostics.
# The Rust core's granular diagnostics ([solver-dbg], [solver-st],
# [v2-calc-trace], [path] registered, [bundle] inline payload settle) stay in
# the code but are gated behind the `debug` tracing level AND the Python-side
# DEBUG logger (see docs/logging.md). To run an instrumented run, set BOTH:
#
#   * RUST_LOG         is the Rust `tracing` EnvFilter gate; raise degenbot_*
#                      crates to `debug` (docs/logging.md has the recipes).
#   * DEGENBOT_DEBUG=1 is the Python `logging` gate for forwarded records.
#
# Duplication control (ADR-043 §6 / docs/logging.md): exactly ONE console
# writer per process, derived from binding-present. In the Python driver the
# Rust→Python bridge owns the console and the Rust stderr `fmt` layer is
# routed to a sink, so every record reaches bot_run.log exactly once (the
# DEGENBOT_LOG_FMT two-tunnel switch is gone and warns at boot).
# The console filter comes from the typed telemetry config (Python-driver
# default `info`, plus the alloy noise throttles) — no RUST_LOG needed here;
# set RUST_LOG yourself for a one-off (`RUST_LOG=warn ./run_bot.sh` wins
# verbatim on every sink and turns the config log knobs off).
# All values respect a pre-set environment.
# --------------------------------------------------------------------------
export DEGENBOT_DEBUG="${DEGENBOT_DEBUG:-0}"
export DEGENBOT_OTEL="${DEGENBOT_OTEL:-1}"
# The ENGINE-side inline sim (worker seam): default ON (=1); =0 selects the
# legacy option-A FFI pipeline.
export DEGENBOT_SOLVE_INLINE_SIM="${DEGENBOT_SOLVE_INLINE_SIM:-1}"
export DEGENBOT_SIM_EXIT_ON_FAIL="${DEGENBOT_SIM_EXIT_ON_FAIL:-0}"
# Fixed-mode publish-debounce window (ms) (`pump.pump_debounce_ms`). The
# default `pump.quiesce_mode` is `adaptive`, an EWMA trailing-quiesce
# estimator bounded by quiesce_floor_ms/quiesce_ceil_ms; this window is read
# only in `fixed` mode. Zero is refused when the configuration loads.
export DEGENBOT_PUMP_DEBOUNCE_MS="${DEGENBOT_PUMP_DEBOUNCE_MS:-15}"
# Registration crawl hosting: the crawl is FLEET-HOSTED ONLY. DEGENBOT_FLEET
# / fleet.stance in a config FAIL the config load loudly if
# set — the fleet is unconditional. Alongside it, DEGENBOT_REG_QUEUE_BOUND /
# DEGENBOT_REG_WORKERS (crawl shell) and DEGENBOT_SOLVE_SIM_INFLIGHT
# (solve.solve_sim_inflight, sim-slots shadow cap) all fail the load loudly
# too; survivals are fleet.pool_state_updater_slots / fleet.sim_slot_cap and
# solve.inline_sim_workers.
# Typed-config parity: every DEGENBOT_* env above still works
# (12-factor parity) but each key also has a typed TOML path — these exports
# map to telemetry.otel, solve.solve_inline_sim, simulation.sim_exit_on_fail,
# pump.ws_completeness, and pump.pump_debounce_ms in config.toml; the full key
# table lives in docs/rust-config-keys.md. Observability: the pump/queue
# surface (spans degenbot.pump.block / pump.log_wait /
# pump.apply_stream, series degenbot_drain_queue_depth) is succeeded by the
# stage telemetry — spans degenbot.epoch.run + degenbot.stage.{streaming,quiesced,
# publish,finalize,rewind}, series degenbot_stage_publish_cycle_seconds /
# degenbot_stage_rewind_total / _duration_seconds; the metrics endpoint is
# DEGENBOT_METRICS_ADDR (default 127.0.0.1:9464).
# Solver-state verification policy: ON-DEMAND ONLY (the ADR-021 publish
# tripwire and its DEGENBOT_ASSERT_SOLVER_STATE knob are gone — the key is
# not in the config schema, so exporting it here would be a dead knob).
# Standing verification: sim failures arm a divergence probe on the failing
# path's next sim (the sim-divergence probe merges the engine-vs-RPC
# divergence logs), DEGENBOT_VERIFY_SPOTCHECK_PERMYRIAD adds random spot-
# checks for operators, and DEGENBOT_WS_COMPLETENESS (default ON) aborts
# loudly on a dropped WS log before state can drift. Desync containment runs
# through the resolve-seam quarantine gate (watch the
# degenbot_engine_quarantined_pools gauge / DegenbotDesyncQuarantine alert).

# Two-runtime contract: solve bins, rayon resolve, sim runtime,
# and the sim-driver cap all derive from the detected cgroup budget inside
# the Rust core (cpu_budget::leftover_worker_budget), leaving the I/O
# headroom to the ambient runtime by construction. An operator export of
# DEGENBOT_SOLVE_CPUS / DEGENBOT_INLINE_SIM_WORKERS / DEGENBOT_FLEET_SIM_SLOT_CAP
# still wins when set explicitly - none are pre-set here.
# (DEGENBOT_SOLVE_SIM_INFLIGHT fails the config load loudly.)

# --------------------------------------------------------------------------
# Driver selection: one launcher, two drivers.
#
#   --python  runs examples/eth_settlement_arbitrage_v2_v3_v4_rust.py over the
#             PyO3-bound Rust core — the legacy command/env, byte-identical,
#             and the default when no driver flag is given.
#   --rust    runs the standalone `cargo add degenbot` consumer
#             (rust/examples/settlement_bot, package
#             `degenbot-settlement-bot-example`), built on demand.
#
# RUST_PROFILE selects the cargo profile for --rust: `release` (default; a COLD
# release build takes minutes) or `dev` (the workspace opt-level 1 development
# profile, for fast iteration).
# --------------------------------------------------------------------------
RUST_PROFILE="${RUST_PROFILE:-release}"
case "$RUST_PROFILE" in
    release) RUST_PROFILE_DIR=release; RUST_BUILD_FLAGS=(--release) ;;
    dev)     RUST_PROFILE_DIR=debug;   RUST_BUILD_FLAGS=() ;;
    *)
        echo "error: unknown RUST_PROFILE '$RUST_PROFILE' (expected release|dev)" >&2
        exit 2
        ;;
esac
RUST_PKG=degenbot-settlement-bot-example
RUST_BIN="rust/target/$RUST_PROFILE_DIR/$RUST_PKG"

# The Python driver's byte-identical legacy invocation (uv rebuilds the Rust
# extension if any rust source / Cargo.toml is newer than the installed build).
PY_BOT_CMD=(uv run python examples/eth_settlement_arbitrage_v2_v3_v4_rust.py)

# Process-name patterns `stop`/`status` match in addition to the pidfile — one
# per driver (see stop/status).
DRIVER_NAME_PATTERNS=(eth_settlement_arbitrage_v2_v3_v4 degenbot-settlement-bot-example)

DRIVER=python
DRIVER_SET=0
ACTION=""
STRATEGY=""
STRATEGY_SET=0
PASSTHROUGH=()

usage() {
    echo "usage: $0 [--python|--rust] [--strategy settlement|backrun] {start|stop|status|foreground|print-cmd} [-- extra bot args]" >&2
}

while [ $# -gt 0 ]; do
    case "$1" in
        --python|--rust)
            if [ "$DRIVER_SET" = 1 ]; then
                echo "error: driver flags are mutually exclusive (got '$1' after '--$DRIVER')" >&2
                usage
                exit 2
            fi
            DRIVER="${1#--}"
            DRIVER_SET=1
            ;;
        --strategy)
            if [ "$STRATEGY_SET" = 1 ]; then
                echo "error: --strategy given more than once" >&2
                usage
                exit 2
            fi
            if [ $# -lt 2 ]; then
                echo "error: --strategy requires an argument (settlement|backrun)" >&2
                usage
                exit 2
            fi
            case "$2" in
                settlement|backrun) STRATEGY="$2" ;;
                *)
                    echo "error: unknown --strategy '$2' (expected settlement|backrun)" >&2
                    usage
                    exit 2
                    ;;
            esac
            STRATEGY_SET=1
            # Consume the value; the loop's trailing shift consumes the flag.
            shift
            ;;
        --)
            # Everything after `--` is the driver's own argv, verbatim. The
            # launcher NEVER implies --live; pass it here explicitly.
            shift
            PASSTHROUGH=("$@")
            break
            ;;
        start|stop|status|foreground|print-cmd)
            ACTION="$1"
            ;;
        -*)
            echo "error: unknown driver flag '$1'" >&2
            usage
            exit 2
            ;;
        *)
            usage
            exit 1
            ;;
    esac
    shift
done

# Strategy selector (ADR-055): accepted for muscle-memory only; activation
# lives in the holder config. Both spellings are no-ops here — the backrun
# arm runs as a hosted driver in the process this launcher starts. stop and
# status ignore the selector entirely so a running bot stays stoppable.
case "${ACTION:-foreground}" in
    start|foreground|print-cmd)
        case "$STRATEGY" in
            "") : ;;
            settlement) : ;;
            backrun) : ;;
        esac
        ;;
esac

if [ "$DRIVER" = rust ]; then
    BOT_CMD=("$RUST_BIN" "${PASSTHROUGH[@]}")
else
    BOT_CMD=("${PY_BOT_CMD[@]}" "${PASSTHROUGH[@]}")
fi

# Restore-manifest guard: an external launcher check that works for BOTH drivers
# (including a previous release binary with no manifest-aware open guard). It
# refuses every launch whose resolved database path has a sibling
# .restore-manifest.json, because that manifest means an interrupted restore is
# unresolved and only the NEW binary's recovery-only entrypoint may touch the
# path first.
guard_database_path() {
    local db="" arg expect_database=0
    for arg in "${PASSTHROUGH[@]}"; do
        if [ "$expect_database" = 1 ]; then
            db="$arg"
            expect_database=0
            continue
        fi
        case "$arg" in
            --database) expect_database=1 ;;
            --database=*) db="${arg#--database=}" ;;
        esac
    done
    if [ -z "$db" ] && [ -n "${DEGENBOT_DB_PATH:-}" ]; then
        db="$DEGENBOT_DB_PATH"
    fi
    if [ -z "$db" ]; then
        local cfg="${DEGENBOT_CONFIG:-${XDG_CONFIG_HOME:-${HOME:-/root}/.config}/degenbot/config.toml}"
        if [ -f "$cfg" ]; then
            db="$(sed -n '/^[[:space:]]*\[database\]/,/^[[:space:]]*\[/p' "$cfg" | sed -n -e 's/^[[:space:]]*path[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' -e "s/^[[:space:]]*path[[:space:]]*=[[:space:]]*'\([^']*\)'.*/\1/p" | head -1)"
        fi
    fi
    if [ -z "$db" ]; then
        local state="${XDG_STATE_HOME:-${HOME:-/root}/.local/state}"
        db="$state/degenbot/db/degenbot.db"
    fi
    printf '%s' "$db"
}

restore_manifest_guard() {
    local db manifest
    db="$(guard_database_path)"
    case "$db" in
        ""|":memory:") return 0 ;;
    esac
    manifest="${db}.restore-manifest.json"
    if [ -e "$manifest" ]; then
        echo "REFUSED — RecoveryRequired: an interrupted database restore left $manifest." >&2
        echo "Run the NEW binary first: degenbot database restore --recover \"$db\"" >&2
        echo "Keep the new binary until recovery removes the manifest; never open $db with a previous binary." >&2
        return 1
    fi
    return 0
}

# A thin bash supervisor becomes the detached session leader so the driver's
# REAL pid is what lands in the pidfile (stop is a direct TERM to the driver)
# and its exit status is recorded in the log — `setsid <driver>` alone would
# leave no parent to report rc. $1 = log path, $2 = pidfile, rest = driver argv.
DETACH_WRAPPER='
log="$1"; pidfile="$2"; shift 2
"$@" >>"$log" 2>&1 </dev/null &
child=$!
printf "%s\n" "$child" > "$pidfile"
wait "$child"
rc=$?
printf "[runner] bot exited rc=%s %s\n" "$rc" "$(date -Is)" >>"$log"
'

# Print the EFFECTIVE chain-1 RPC URIs — exactly what the bot's cascade
# (degenbot.config.resolve_rpc_uris: CLI > OS env > config.toml) will resolve —
# into console + log BEFORE the first provider call. A later-applied shell
# export can shadow the devcontainer containerEnv (the resolver reads
# os.environ), and this surfaces such a stomp immediately instead of as a
# connection-refused chain-ID failure (2026-09-10 incident).
resolve_rpc_line() {
    uv run python -c 'from degenbot.config import resolve_rpc_uris as _r; _h, _w = _r(1); print(f"[runner] resolved rpc http={_h} ws={_w}")'
}

# Log the resolved cascade line (console + log), remembering the ws URI.
# A resolver failure refuses the launch instead of collapsing into the same
# empty RESOLVED_WS that means "no ws endpoint declared".
RESOLVED_WS=""
log_resolved_rpcs() {
    local line
    if ! line="$(resolve_rpc_line 2>>"$LOG")"; then
        echo "[runner] error: RPC resolution failed — launch refused (see $LOG)" | tee -a "$LOG" >&2
        return 1
    fi
    if [ -z "$line" ]; then
        echo "[runner] error: RPC resolver produced no resolved line — launch refused" | tee -a "$LOG" >&2
        return 1
    fi
    printf '%s\n' "$line" | tee -a "$LOG" >&2
    RESOLVED_WS="${line##*ws=}"
}

# The pure-Rust driver's live arm is gated on SMOKE_RPC_URL (the analogue of
# the Python driver's own cascade read); bind the ws URI the SAME Python cascade
# resolves so both drivers arm the same endpoint. An empty/absent ws leaves
# SMOKE_RPC_URL unset — the example then stops after the offline parity-ledger
# print (its CI-safe posture). Never implies --live.
arm_smoke_rpc() {
    [ "$DRIVER" = rust ] || return 0
    if [ -z "$RESOLVED_WS" ]; then
        echo "[runner] warning: no resolved ws URI — SMOKE_RPC_URL unset, rust driver stays offline" | tee -a "$LOG" >&2
        return 0
    fi
    export SMOKE_RPC_URL="$RESOLVED_WS"
}

# Build-on-demand for --rust: a deliberately cheap mtime probe (binary missing,
# or any rust source/manifest newer). Cargo owns the real dependency graph and
# is incremental, so over-triggering costs only a fast no-op cargo run.
rust_binary_stale() {
    if [ -x "$RUST_BIN" ] \
        && [ -z "$(find rust/Cargo.toml rust/Cargo.lock rust/crates rust/examples -type f -newer "$RUST_BIN" -print -quit 2>/dev/null)" ]; then
        return 1
    fi
    return 0
}

ensure_rust_binary() {
    [ "$DRIVER" = rust ] || return 0
    rust_binary_stale || return 0
    echo "[runner] building $RUST_PKG ($RUST_PROFILE profile — a cold release build takes minutes)" | tee -a "$LOG" >&2
    if ! ( cd rust && cargo build -p "$RUST_PKG" "${RUST_BUILD_FLAGS[@]}" ) >>"$LOG" 2>&1; then
        echo "[runner] cargo build failed — see $LOG" >&2
        return 1
    fi
}

start() {
    if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
        echo "[runner] bot already running (pid $(cat "$PIDFILE"))" >&2
        return 1
    fi
    restore_manifest_guard || return 1
    : > "$LOG"
    : > "$PIDFILE"
    ensure_rust_binary || return 1
    log_resolved_rpcs || return 1
    arm_smoke_rpc
    # setsid: new session + no controlling terminal, so the launching shell can
    # exit without the pump dying (SIGHUP) and the tool shell's return isn't
    # entangled with the bot's life. The supervisor records the driver's own pid
    # and its exit status (see DETACH_WRAPPER). BOTH halves of the detached pair
    # reach the log by direct fd redirection (never a tee pipeline), so the log
    # is authoritative and survives the launching shell going away: the DRIVER
    # redirects inside DETACH_WRAPPER, and the SUPERVISOR's own stdout/stderr are
    # redirected at this setsid call. The supervisor's redirect is what makes
    # `start`'s return independent of the bot: a descriptor inherited from the
    # caller outlives the launcher, so a supervisor still holding the caller's
    # stdout would keep a capturing caller (subprocess.run(capture_output=True),
    # as the bankroll runner does) blocked until the bot itself exited.
    local wrapper_pid _i bot_pid
    setsid bash -c "$DETACH_WRAPPER" runner "$LOG" "$PIDFILE" "${BOT_CMD[@]}" \
        < /dev/null >>"$LOG" 2>&1 &
    wrapper_pid=$!
    # The supervisor writes the driver pid as soon as it forks it. If it never
    # does, the driver did not start: fail the launch rather than recording the
    # supervisor as the bot.
    for _i in 1 2 3 4 5 6 7 8 9 10; do
        [ -s "$PIDFILE" ] && break
        sleep 0.1
    done
    if [ ! -s "$PIDFILE" ]; then
        echo "[runner] error: driver did not report a pid within 1s — launch failed (see $LOG)" | tee -a "$LOG" >&2
        kill "$wrapper_pid" 2>/dev/null
        rm -f "$PIDFILE"
        return 1
    fi
    bot_pid="$(cat "$PIDFILE")"
    if ! kill -0 "$bot_pid" 2>/dev/null; then
        echo "[runner] error: driver pid $bot_pid exited immediately — launch failed (see $LOG)" | tee -a "$LOG" >&2
        rm -f "$PIDFILE"
        return 1
    fi
    # Runner diagnostics go to the log too, so the whole launch is in one place.
    echo "[runner] started bot pid $bot_pid $(date -Is)" | tee -a "$LOG" >&2
}

stop() {
    if [ -f "$PIDFILE" ]; then
        kill -TERM "$(cat "$PIDFILE")" 2>/dev/null
        sleep 1
        kill -9 "$(cat "$PIDFILE")" 2>/dev/null
        rm -f "$PIDFILE"
    fi
    # The supervisor (or the uv wrapper) may exit while its child lingers; kill
    # by name too, covering BOTH drivers.
    pkill -9 -f eth_settlement_arbitrage_v2_v3_v4 2>/dev/null
    pkill -9 -f degenbot-settlement-bot-example 2>/dev/null
    echo "[runner] stopped $(date -Is)"
}

status() {
    if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
        echo "[runner] running pid $(cat "$PIDFILE")"
        ps -o pid,etime,cmd -p "$(cat "$PIDFILE")" 2>/dev/null | tail -1
        return 0
    fi
    # A stale/empty pidfile doesn't mean no driver is live — match BOTH driver
    # process names (the Python example script and the Rust binary).
    local name pids
    pids=""
    for name in "${DRIVER_NAME_PATTERNS[@]}"; do
        pids="$pids $(pgrep -f "$name" 2>/dev/null | tr '\n' ' ')"
    done
    pids="${pids// /}"
    if [ -n "$pids" ]; then
        echo "[runner] running pid $pids"
        return 0
    fi
    echo "[runner] not running"
}

foreground() {
    if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
        echo "[runner] bot already running (pid $(cat "$PIDFILE")) — stop it first" >&2
        return 1
    fi
    restore_manifest_guard || return 1
    # Fresh truncation, same as `start`, so the log always reflects this run
    # (the append-only `tee -a` behaviour is gone for determinism).
    : > "$LOG"
    : > "$PIDFILE"
    ensure_rust_binary || return 1
    echo "[runner] starting bot $(date -Is)" | tee -a "$LOG" >&2
    log_resolved_rpcs || return 1
    arm_smoke_rpc
    # Bot output goes to the log by direct fd redirection — authoritative and
    # immune to a closing console (no `tee` pipeline to SIGPIPE and drop the
    # tail). The console is only a live mirror fed by `tail -f`.
    "${BOT_CMD[@]}" >>"$LOG" 2>&1 < /dev/null &
    BOTPID=$!
    echo "$BOTPID" > "$PIDFILE"
    tail -f -n +1 "$LOG" &
    TAILPID=$!
    # Forward Ctrl-C / TERM to the bot so it stops cleanly (the pump then gets
    # its exit path rather than being killed out from under the lock).
    trap 'kill -TERM "$BOTPID" 2>/dev/null' INT TERM
    wait "$BOTPID"
    BOTRC=$?
    kill "$TAILPID" 2>/dev/null
    wait "$TAILPID" 2>/dev/null
    rm -f "$PIDFILE"
    trap - INT TERM
    echo "[runner] bot exited rc=$BOTRC $(date -Is)" | tee -a "$LOG" >&2
    return "$BOTRC"
}

# CI-verifiable surface: print the resolved driver, the full command array
# (passthrough included), the effective profile, and every export — then exit 0
# without building or launching.
print_cmd() {
    local line ws
    echo "[runner] driver=$DRIVER"
    echo "[runner] strategy=${STRATEGY:-settlement} (activation is owned by the holder config)"
    if [ "$DRIVER" = rust ]; then
        echo "[runner] rust-profile=$RUST_PROFILE"
        echo "[runner] rust-binary=$RUST_BIN"
    fi
    echo "[runner] bot-cmd: $(printf '%q ' "${BOT_CMD[@]}")"
    echo "[runner] export DEGENBOT_DEBUG=$DEGENBOT_DEBUG"
    echo "[runner] export DEGENBOT_OTEL=$DEGENBOT_OTEL"
    echo "[runner] export DEGENBOT_SOLVE_INLINE_SIM=$DEGENBOT_SOLVE_INLINE_SIM"
    echo "[runner] export DEGENBOT_SIM_EXIT_ON_FAIL=$DEGENBOT_SIM_EXIT_ON_FAIL"
    echo "[runner] export DEGENBOT_PUMP_DEBOUNCE_MS=$DEGENBOT_PUMP_DEBOUNCE_MS"
    if [ "$DRIVER" = rust ]; then
        if ! line="$(resolve_rpc_line 2>&1)"; then
            echo "[runner] error: RPC resolution failed: $line" >&2
            return 1
        fi
        ws="${line##*ws=}"
        if [ -n "$ws" ]; then
            echo "[runner] export SMOKE_RPC_URL=$ws"
        else
            echo "[runner] export SMOKE_RPC_URL=<unset: no resolved ws URI — rust driver stays offline>"
        fi
    fi
}

case "${ACTION:-foreground}" in
    start) start ;;
    stop) stop ;;
    status) status ;;
    foreground) foreground ;;
    print-cmd) print_cmd ;;
    *)
        usage
        exit 2
        ;;
esac
