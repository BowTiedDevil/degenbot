//! Path registration, buffer management, and engine accessors.

use super::solve_cycle::ClampReport;
use super::{ArbitrageEngine, HashMap};
use ::degenbot_pools::solve::PoolHop;
/// the solve tree's runtime stance is INSTANCE-SCOPED — built
/// fresh per engine from the typed config and passed down; no `OnceLock`.
#[must_use]
pub(crate) fn solve_runtime_config_from_cfg(
    cfg: &::degenbot_config::BotConfig,
) -> ::degenbot_pools::SolveRuntimeConfig {
    ::degenbot_pools::SolveRuntimeConfig {
        event_solver_legacy: cfg.solve.walk_event_solver_legacy,
        walk_event_census: cfg.solve.walk_event_census,
        anchor_sweep: match cfg.solve.walk_anchor_sweep {
            ::degenbot_config::AnchorSweep::Off => ::degenbot_pools::AnchorSweep::Off,
            ::degenbot_config::AnchorSweep::CenterOnly => ::degenbot_pools::AnchorSweep::CenterOnly,
            ::degenbot_config::AnchorSweep::Full => ::degenbot_pools::AnchorSweep::Full,
        },
        max_tangent_lines: cfg.solve.envelope_max_tangent_lines,
        sampled_compose_lines: cfg.solve.envelope_sampled_compose_lines,
        memo_on: cfg.solve.solver_walk_memo,
        memo_stats: cfg.solve.solver_walk_memo_stats,
        refine_model_anchor: cfg.solve.walk_refine_model_anchor,
        tangent_sample_by_mass: cfg.solve.walk_tangent_sample_by_mass,
        envelope_pruned_refine: cfg.solve.walk_envelope_pruned_refine,
    }
}
/// The ONE config parse point for the engine's runtime stances —
/// called at engine construction with the typed `BotConfig`; hot paths read
/// the parsed statics. The crate performs ZERO environment reads: every stance
/// is a schema key (env or TOML loads into it via the degenbot-config loader).
/// The solver-runtime stance is NOT installed globally anymore — the engine
/// holds an instance value built by [`solve_runtime_config_from_cfg`] and
/// threads it down.
///
/// the boots installed here are the CONSTRUCTION-STAMPED values —
/// the engine derived its own `FleetBoot` from THIS caller cfg and stamped it
/// (`BootStamp`: engine id + deterministic cfg hash); the per-role fleet
/// executors courier the identified stamp to the single fleet
/// materialization, and a divergent-cfg rider is refused
/// (`boot_stamp::record_ride`) instead of silently winning the fleet.
///
/// # Errors
///
/// [`FleetBootMismatch`] when this construction's boot diverges from the cfg the
/// role fleets were booted for. The refusal is latched process-wide by
/// `record_ride`, so the fleet executors refuse their own materialization even
/// if a caller ignores this value.
pub(crate) fn install_engine_stances(
    _cfg: &::degenbot_config::BotConfig,
    boot_stamp: &crate::arb_engine::boot_stamp::BootStamp,
) -> Result<(), crate::arb_engine::boot_stamp::FleetBootMismatch> {
    // The solve bins ALWAYS ride the fleet-hosted executor; the typed boot
    // descriptor (quota + overrides + posture) is parsed here once. The
    // engine's OWN construction boot is stamped, and each role's install
    // records the identified ride (first-fleet-wins per role).
    crate::arb_engine::fleet_solve_executor::install_boot(boot_stamp.clone())?;
    // The two POOLED roles install through the ONE
    // registry. Sim installs BEFORE registration, so the registry's
    // first-wins canonical process boot is sim's (same descriptor value as
    // registration's — the boot is shared). ADR-042 F4: the SimDriver seat
    // pool shares the boot descriptor; registration shares it too
    // (duty-counted PoolStateUpdater slots, Deferrable cordon class).
    let registry = crate::arb_engine::fleet_boot::FleetBootRegistry::process();
    let pooled = registry
        .install_boot(
            crate::arb_engine::boot_stamp::BootRole::Sim,
            boot_stamp.clone(),
        )
        .and_then(|()| {
            registry.install_boot(
                crate::arb_engine::boot_stamp::BootRole::Registration,
                boot_stamp.clone(),
            )
        });
    // C2: the cycle's stance values are ENGINE instance values now
    // (`SolveCycle::min_profit_floor` / `::inline_sim_enabled`, packed at
    // construction) — no process statics remain for the solve cycle.
    // the chunked parallel resolve stance is an ENGINE
    // instance value now — packed per construction from
    // cfg.solve.solve_resolve_par (the construction-stance
    // trajectory); no installer store remains here.
    pooled
}
/// `PathRegistrationError` moved to
/// [`super::path_registry`] (ADR-045); re-exported here at its old
/// path so the `PyO3` mapper (`degenbot-python`) and white-box tests compile
/// unchanged.
pub use super::path_registry::PathRegistrationError;

/// Register a mixed path and return its ID (machine-direct free-function route).
///
/// Each hop's family is derived from the associated `BotState`'s `PoolEntry`
/// variant; a `pool_id` not registered in the `BotState` is rejected with a
/// clear error (ADR-006 D3). The path is resolved immediately. If all pool
/// states are available, the path is marked valid and will be solved on the
/// next dirty cycle or `solve_all_paths` call.
///
/// # Errors
///
/// Returns `Err` if any `pool_id` is not registered in the associated
/// `BotState`.
pub(crate) fn register_path(
    engine: &mut ArbitrageEngine,
    hops: Vec<PoolHop>,
) -> Result<u64, PathRegistrationError> {
    register_path_record(engine, hops).map(|registration| registration.path_id)
}

/// Register a mixed path and return the registry's own registration record:
/// the path id plus the `created` fact (false for a dedup hit), owned by the
/// cycle/registry insert rather than re-derived from a path-count diff.
///
/// # Errors
///
/// Returns `Err` if any `pool_id` is not registered in the associated
/// `BotState`.
pub(crate) fn register_path_record(
    engine: &mut ArbitrageEngine,
    hops: Vec<PoolHop>,
) -> Result<super::solve_cycle::Registration, PathRegistrationError> {
    engine.cycle.register_path(hops, &mut engine.registry)
}
/// Register a path and eagerly solve it (machine-direct free-function route).
///
/// Like `register_path`, but also solves the path immediately and appends the
/// result to `engine.cycle.results`. The `pending_new_paths` set tracks the
/// path so the next dirty-cycle merge doesn't discard it.
///
/// # Errors
///
/// Returns `Err` if any `pool_id` is not registered in the associated
/// `BotState` (see [`register_path`]).
#[cfg(test)]
pub(crate) fn register_and_solve_path(
    engine: &mut ArbitrageEngine,
    hops: Vec<PoolHop>,
) -> Result<u64, PathRegistrationError> {
    register_and_solve_path_record(engine, hops).map(|registration| registration.path_id)
}

/// The eager-solve twin of [`register_path_record`]: the same registration
/// record, with the creation's resolved snapshot already solved.
///
/// # Errors
///
/// Returns `Err` if any `pool_id` is not registered in the associated
/// `BotState`.
pub(crate) fn register_and_solve_path_record(
    engine: &mut ArbitrageEngine,
    hops: Vec<PoolHop>,
) -> Result<super::solve_cycle::Registration, PathRegistrationError> {
    engine
        .cycle
        .register_and_solve_path(hops, &mut engine.registry)
}
/// Set the maximum age for buffered events in the V3/V4 buffers (ADR-003:
/// both live on `BotState`).
///
/// Caches the stance ON the engine - with `None` the expiry is a
/// provable no-op and `expire_buffered_events` skips the core write (each
/// write bought a ~2.9s writer-queue slot under the block-apply stream).
pub(crate) fn set_event_buffer_max_age(engine: &mut ArbitrageEngine, max_age: Option<u64>) {
    engine.event_buffer_expiry_enabled = max_age.is_some();
    engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .concentrated_liquidity_mut()
        .set_v3_buffer_max_age(max_age);
    engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .concentrated_liquidity_mut()
        .set_v4_buffer_max_age(max_age);
}
/// Flush all buffered events in the V3/V4 buffers on `BotState` (ADR-003).
pub(crate) fn flush_event_buffer(engine: &mut ArbitrageEngine) {
    engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .concentrated_liquidity_mut()
        .flush_v3_buffer();
    engine
        .core
        .write_at(degenbot_substrate::state_lock::LockSite::Solver)
        .concentrated_liquidity_mut()
        .flush_v4_buffer();
}
/// Read the last solved results and block number.
///
/// Snaps a snapshot of the `DashMap`
/// shards into an owned `HashMap` so the caller never holds a lock into the
/// engine. `O(n_results)` — typically <50 entries (profitable solves only)
/// per drain.
#[must_use]
pub(crate) fn latest_results(engine: &ArbitrageEngine) -> (HashMap<u64, ClampReport>, u64) {
    (
        engine
            .cycle
            .results
            .iter()
            .map(|r| (*r.key(), r.value().clone()))
            .collect(),
        engine.cycle.cursor.coordinates().results_block,
    )
}
/// Return the last block number processed by `process_block`.
/// Returns `None` if no block has been processed yet.
#[must_use]
pub(crate) fn last_processed_block(engine: &ArbitrageEngine) -> Option<u64> {
    engine.cycle.cursor.coordinates().last_processed_block
}
/// Set the last processed block manually (machine-direct cursor poke).
///
/// Called by Python after backfill completes, so the Rust pump knows not to
/// re-process the backfilled range. A monotone advance on the block
/// cursor — a lower value cannot pull the processed boundary backwards.
pub(crate) fn set_last_processed_block(engine: &mut ArbitrageEngine, block: u64) {
    engine.cycle.cursor.advance_processed(block);
}
/// install the deferred-path re-record hook (the ledger carry). The
/// `EngineStages` constructor is the production installer — it captures the
/// shared `EpochDelta` and re-records a deferred path's hop-pool keys at the
/// cycle's solve block. Direct engine drives (unit tests, the cold-start
/// `solve_all`) leave it unset, and the deferral falls back to today's
/// dropped behavior.
pub(crate) fn set_deferred_re_record(
    engine: &mut ArbitrageEngine,
    hook: super::DeferredReRecordHook,
) {
    engine.cycle.deferred_re_record = Some(hook);
}
/// Resolve and solve all registered paths (machine-direct cycle route).
/// **Solve-only — does NOT dispatch a batch** (matches the cycle's contract;
/// dispatch is the pump's job via `compute_diff_and_send`, driven by the
/// debounce timer).
///
/// Cold-start / test synchronization entry point. Populates
/// `engine.cycle.results` and advances
/// `results_block`; leaves `delivered` untouched (Python has not yet
/// received anything). Callers read results via `latest_results`.
#[tracing::instrument(name = "degenbot.arb.solve_all", skip(engine), fields(block_number, path_count = engine.registry.len()))]
pub(crate) fn solve_all_paths(engine: &mut ArbitrageEngine, block_number: u64) {
    engine.cycle.solve_all_paths(block_number, &engine.registry);
}
/// Number of registered pools the V2 solve lane ADMITS — the reserve-pair
/// family's volatile designs (V2 + Aerodrome volatile; ADR-059 D6, one
/// dispatch row, two entry arms). A Camelot `stable_swap` V2 entry and a
/// stable Aerodrome entry are the `SolidlyStable` lane's designs that this
/// lane refuses; they are not counted here.
#[must_use]
pub(crate) fn reserve_pair_pool_count(engine: &ArbitrageEngine) -> usize {
    engine
        .core
        .read_at(degenbot_substrate::state_lock::LockSite::Solver)
        .reserve_pair_pool_count()
}
/// Number of registered V3 pools (state lives in `BotState` under ADR-003).
#[must_use]
pub(crate) fn v3_pool_count(engine: &ArbitrageEngine) -> usize {
    engine
        .core
        .read_at(degenbot_substrate::state_lock::LockSite::Solver)
        .pool_count_of::<degenbot_pools::V3PoolState>()
}
/// Number of registered V4 pools (state lives in `BotState` under ADR-003).
#[must_use]
pub(crate) fn v4_pool_count(engine: &ArbitrageEngine) -> usize {
    engine
        .core
        .read_at(degenbot_substrate::state_lock::LockSite::Solver)
        .registered_v4_pool_count()
}
/// Number of registered mixed paths.
#[must_use]
pub(crate) fn path_count(engine: &ArbitrageEngine) -> usize {
    engine.registry.len()
}
/// the engine path registry owns the registered-path cap (was
/// the Python `MAX_REGISTERED_PATHS` counter). `None` = unlimited. The
/// `PyO3` driver sets it once at boot from the typed config value.
pub(crate) fn set_path_cap(engine: &mut ArbitrageEngine, cap: Option<usize>) {
    engine.registry.set_cap(cap);
}
/// dedup hits counted engine-side — a duplicate registration returns
/// the existing id and never surfaces to the driver as a skip, so the `dup`
/// telemetry needs this witness.
#[must_use]
pub(crate) fn path_dedups(engine: &ArbitrageEngine) -> u64 {
    engine.registry.dedups()
}

#[cfg(test)]
mod tests {
    use degenbot_config::{BotConfig, BotConfigLoader};
    use degenbot_pools::SolveRuntimeConfig;

    use super::solve_runtime_config_from_cfg;

    fn temp_toml(name: &str, body: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "degenbot-bot-solve-stances-{}-{name}.toml",
            std::process::id()
        ));
        if let Err(e) = std::fs::write(&path, body) {
            unreachable!("temp toml write failed: {e}");
        }
        path
    }

    fn runtime_from_file(name: &str, body: &str) -> SolveRuntimeConfig {
        let path = temp_toml(name, body);
        let loaded = match BotConfigLoader::new()
            .without_env()
            .with_config_path(&path)
            .load()
        {
            Ok(loaded) => loaded,
            Err(e) => unreachable!("load constructed to succeed: {e}"),
        };
        let _ = std::fs::remove_file(&path);
        solve_runtime_config_from_cfg(&loaded.config)
    }

    /// The engine constructs no stance the schema does not name: the default
    /// config and the solve tree's default are one value, so the stance pack has
    /// a single home.
    #[test]
    fn solve_runtime_config_is_the_single_default_home() {
        assert_eq!(
            solve_runtime_config_from_cfg(&BotConfig::default()),
            SolveRuntimeConfig::default()
        );
    }

    /// The two implemented solver refinements that had no key are reachable
    /// from the operator's file, and the production default stays put.
    #[test]
    fn solve_refinement_stances_come_from_config() {
        let runtime = runtime_from_file(
            "refine",
            "[solve]\nwalk_refine_model_anchor = true\nwalk_tangent_sample_by_mass = true\nwalk_envelope_pruned_refine = false\n",
        );
        assert!(runtime.refine_model_anchor, "model-anchor refinement");
        assert!(
            runtime.tangent_sample_by_mass,
            "mass-weighted tangent sampling"
        );
        assert!(!runtime.envelope_pruned_refine, "envelope pruning OFF");
    }

    /// Each refinement stance key owns exactly one field: flipping it moves that
    /// field and nothing else in the pack.
    #[test]
    fn each_refinement_stance_key_owns_one_field() {
        let default = SolveRuntimeConfig::default();
        let cases: [(&str, &str, SolveRuntimeConfig); 3] = [
            (
                "model_anchor",
                "walk_refine_model_anchor = true\n",
                SolveRuntimeConfig {
                    refine_model_anchor: true,
                    ..default
                },
            ),
            (
                "by_mass",
                "walk_tangent_sample_by_mass = true\n",
                SolveRuntimeConfig {
                    tangent_sample_by_mass: true,
                    ..default
                },
            ),
            (
                "pruned",
                "walk_envelope_pruned_refine = false\n",
                SolveRuntimeConfig {
                    envelope_pruned_refine: false,
                    ..default
                },
            ),
        ];
        for (name, body, expected) in cases {
            assert_eq!(
                runtime_from_file(name, &format!("[solve]\n{body}")),
                expected,
                "solve key in case {name}"
            );
        }
    }

    /// Every field of the stance pack names a schema key, and this module is its
    /// reader: the exhaustive destructure makes a new stance field a compile
    /// error here, so a stance cannot land without its key.
    #[test]
    fn every_solve_runtime_stance_is_a_schema_key() {
        let SolveRuntimeConfig {
            event_solver_legacy,
            walk_event_census,
            anchor_sweep,
            max_tangent_lines,
            sampled_compose_lines,
            memo_on,
            memo_stats,
            refine_model_anchor,
            tangent_sample_by_mass,
            envelope_pruned_refine,
        } = SolveRuntimeConfig::default();
        let _ = (
            event_solver_legacy,
            walk_event_census,
            anchor_sweep,
            max_tangent_lines,
            sampled_compose_lines,
            memo_on,
            memo_stats,
            refine_model_anchor,
            tangent_sample_by_mass,
            envelope_pruned_refine,
        );
        let declared = [
            "solve.walk_event_solver_legacy",
            "solve.walk_event_census",
            "solve.walk_anchor_sweep",
            "solve.envelope_max_tangent_lines",
            "solve.envelope_sampled_compose_lines",
            "solve.solver_walk_memo",
            "solve.solver_walk_memo_stats",
            "solve.walk_refine_model_anchor",
            "solve.walk_tangent_sample_by_mass",
            "solve.walk_envelope_pruned_refine",
        ];
        let schema = degenbot_config::SCHEMA;
        for path in declared {
            assert!(
                schema.iter().any(|key| key.toml_path == path),
                "solve runtime stance {path} is not a schema key"
            );
        }
    }
}
