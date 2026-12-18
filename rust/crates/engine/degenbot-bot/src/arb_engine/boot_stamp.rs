//! THE construction-stamped fleet boot carrier.
//!
//! `ArbitrageEngine::with_core_cfg` derives its `FleetBoot` from the
//! CALLER's own config (the trajectory completed for the boot path)
//! and packs it as a `BootStamp`: the boot value PLUS the constructing
//! engine's identity (`engine_id`) and a deterministic hash of the boot
//! (`cfg_hash`). The per-role `OnceLock<BootStamp>` statics in the three
//! fleet executors are now identified COURIERS, not anonymous stance
//! carriers: the first construction wins the fleet materialization, every
//! later construction RIDES, and a divergent-cfg ride is REFUSED — in every
//! build — with a typed [`FleetBootMismatch`] carried to the fleet seam.
//!
//! The refusal is a process fact, not a build fact. It used to be a `panic!`
//! behind `#[cfg(test)]` beside a production warn log, so the operator's build
//! quietly shared one fleet between two divergent boots and only a test build
//! could see it. [`REFUSED_RIDE`] latches the first refusal for the whole
//! process and [`crate::arb_engine::fleet_boot::global_executor`] turns it into
//! the typed boot refusal no fleet submit can miss.
//!
//! The `cfg_hash` recipe is FNV-1a over the boot's fields with the f64
//! quota folded in BIT-EXACTLY via `f64::to_bits` — never a
//! `format!("{:?}")`/Debug byte stream (float Debug padding is not a
//! contract and would make equal boots hash differently across rustc
//! versions).
//!
//! R3 (the design's accepted floor): an FNV-1a collision between two
//! DIFFERENT boots would misclassify a divergent rider as identical
//! (silencing a warn, never firing a false positive); the probability is
//! about 2^-64 per pair — documented here as the accepted floor.
use degenbot_workers::dispatcher::FleetBoot;
use std::sync::atomic::{AtomicU64, Ordering};
/// The fleet roles a boot stamps (one ledger row per role, first writer
/// wins). The census/thread-names identity stays KEYED BY ROLE (V5) —
/// the ledger's rows are keyed the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootRole {
    /// The Solver-role fleet (solve bins).
    Solve,
    /// The SimDriver-role fleet (inline sims).
    Sim,
    /// The PoolStateUpdater-role fleet (registration intake).
    Registration,
}
impl BootRole {
    /// Ledger label (the census resource string verbatim, for grep-ability).
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Solve => "fleet_solver_slots",
            Self::Sim => "fleet_simdriver_slots",
            Self::Registration => "fleet_pool_state_updater_slots",
        }
    }
}
/// A construction-stamped fleet boot: the boot value PLUS who constructed
/// it (`engine_id`) and what it hashed to (`cfg_hash`). NOT `Copy` — the
/// ledger's rows own a `Vec` of rides, so the stamp moves once and the
/// three `install_boot` call sites clone explicitly.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BootStamp {
    /// The boot the constructing engine derived from ITS OWN cfg.
    pub(crate) boot: FleetBoot,
    /// Monotonic per-process engine construction counter (NEVER used for
    /// ordering decisions — the ledger only ever compares cfg hashes).
    pub(crate) engine_id: u64,
    /// FNV-1a over the boot fields — deterministic across hosts and
    /// builds; equal boots hash equal.
    pub(crate) cfg_hash: u64,
}
/// Monotonic engine construction counter (the stamp's identity half).
static ENGINE_SEQ: AtomicU64 = AtomicU64::new(0);
/// Fold one byte buffer into the FNV-1a state.
fn fnv_mix(state: u64, bytes: &[u8]) -> u64 {
    let mut state = state;
    let mut i = 0;
    while i < bytes.len() {
        state ^= u64::from(bytes[i]);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    state
}
/// FNV-1a 64-bit over the boot's fields, the f64 quota folded in
/// BIT-EXACTLY via `f64::to_bits` (never a Debug-format byte stream).
fn fnv1a_boot(boot: &FleetBoot) -> u64 {
    let mut state = fnv_mix(
        0xcbf2_9ce4_8422_2325,
        &boot.quota_cpus.to_bits().to_le_bytes(),
    );
    // overrides: the Option<u64> tags fold the discriminant in (None -> 0,
    // Some -> 1) so a None never collides with a zero value.
    let overrides_64 = [
        boot.overrides.reserve_cpus,
        boot.overrides.ambient_io_workers,
        boot.overrides.solver_cpus,
    ];
    let overrides_usize = [
        boot.overrides.sim_slot_cap,
        boot.overrides.pool_state_updater_slots,
        boot.overrides.solve_headroom,
    ];
    let mut i = 0;
    while i < overrides_64.len() {
        state = fnv_mix(state, &u64::from(overrides_64[i].is_some()).to_le_bytes());
        state = fnv_mix(state, &overrides_64[i].unwrap_or(0).to_le_bytes());
        i += 1;
    }
    i = 0;
    while i < overrides_usize.len() {
        state = fnv_mix(
            state,
            &u64::from(overrides_usize[i].is_some()).to_le_bytes(),
        );
        state = fnv_mix(state, &overrides_usize[i].unwrap_or(0).to_le_bytes());
        i += 1;
    }
    // posture: every threshold, the f64 duty percent bit-exact.
    state = fnv_mix(state, &(boot.posture.enter_events as u64).to_le_bytes());
    state = fnv_mix(state, &boot.posture.enter_window_ms.to_le_bytes());
    state = fnv_mix(state, &boot.posture.duty_percent.to_bits().to_le_bytes());
    state = fnv_mix(state, &boot.posture.duty_window_ms.to_le_bytes());
    state = fnv_mix(state, &boot.posture.exit_clean_ms.to_le_bytes());
    state = fnv_mix(
        state,
        &u64::from(boot.posture.sim_intake_floor_override.is_some()).to_le_bytes(),
    );
    state = fnv_mix(
        state,
        &(boot.posture.sim_intake_floor_override.unwrap_or(0) as u64).to_le_bytes(),
    );
    // the fleet profile folds in as the enum discriminant
    // (auto | pinned | serial) — a forced profile is a DIFFERENT boot.
    state = fnv_mix(
        state,
        &[match boot.profile {
            degenbot_config::FleetProfile::Auto => 0_u8,
            degenbot_config::FleetProfile::Pinned => 1,
            degenbot_config::FleetProfile::Serial => 2,
        }],
    );
    state
}
impl BootStamp {
    /// Stamp a construction boot: the NEXT engine id + the deterministic
    /// boot hash. Called by `with_core_cfg` (the packer) only.
    #[must_use]
    pub(crate) fn of(boot: FleetBoot) -> Self {
        Self {
            engine_id: ENGINE_SEQ.fetch_add(1, Ordering::Relaxed),
            cfg_hash: fnv1a_boot(&boot),
            boot,
        }
    }
    /// The stamp's boot value (`install_boot` hands this to the executor).
    #[must_use]
    pub(crate) fn boot(&self) -> FleetBoot {
        self.boot
    }
    /// Identical-boot check: the ledger's ONLY divergence test (R2/R3 —
    /// `engine_id` is identity, never a comparison key). Read by the
    /// F-suite's white-box probes (test builds).
    #[cfg_attr(not(test), expect(dead_code))]
    #[must_use]
    pub(crate) fn same_cfg(&self, other: &Self) -> bool {
        self.cfg_hash == other.cfg_hash
    }
}
/// One fleet-boot ledger row: the role label, the winning stamp's engine
/// id + cfg hash, and the identical-cfg riders that later installed the
/// same boot.
type Ride = (u64, u64);
type LedgerRow = (&'static str, u64, u64, Vec<Ride>);
/// The boot-audit ledger (the honesty molecule): the first writer per role
/// records the BOOT row and owns the ride list; every later construction
/// appends itself as a ride under that row. A byte-identical ride is a legal
/// rider. A DIVERGENT ride is appended too, and additionally latches the
/// process-wide refusal ([`refused_ride`]) — nothing panics, nothing aborts.
static LEDGER: parking_lot::Mutex<Vec<LedgerRow>> = parking_lot::Mutex::new(Vec::new());
/// A second engine that rode a fleet booted for a DIFFERENT cfg.
///
/// First-fleet-wins means the rider cannot be served: the fleet's slots,
/// queues, and budget describe the winner's boot, so the refusal is the only
/// answer that keeps one process on one fleet contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "mixed-boot fleet ride refused: engine {rider_engine} rode role {role} booted by engine {winner_engine} (winner cfg {winner_cfg:016x}, rider cfg {rider_cfg:016x})"
)]
pub(crate) struct FleetBootMismatch {
    /// The role whose ledger row the rider diverged from.
    pub(crate) role: &'static str,
    /// The engine that installed the winning boot.
    pub(crate) winner_engine: u64,
    /// The winning boot's cfg hash.
    pub(crate) winner_cfg: u64,
    /// The refused rider's engine id.
    pub(crate) rider_engine: u64,
    /// The refused rider's cfg hash.
    pub(crate) rider_cfg: u64,
}
/// The process's FIRST refused ride. Latched by [`record_ride`] the moment a
/// divergent ride is refused, so the fleet seam answers every submitter with
/// the same typed refusal instead of materializing a fleet nobody booted for.
static REFUSED_RIDE: parking_lot::Mutex<Option<FleetBootMismatch>> = parking_lot::Mutex::new(None);
fn latch() -> parking_lot::MutexGuard<'static, Option<FleetBootMismatch>> {
    REFUSED_RIDE.lock()
}
/// The process's first refused ride, if a construction was refused.
pub(crate) fn refused_ride() -> Option<FleetBootMismatch> {
    *latch()
}
/// Clear the refusal latch. TEST-ONLY: the latch is a PROCESS fact, so the
/// canonical single-process test lane (one process per test binary) would carry
/// one test's refusal into the next. Production never clears it — the first
/// divergence latches for the life of the process.
#[cfg(test)]
pub(crate) fn reset_refused_ride() {
    *latch() = None;
}

/// Test-only RAII scope for the process refusal latch: entering clears any
/// stale latch and dropping clears whatever this test latched, even when an
/// assertion panics — a manual reset in a test body leaks the latch and poisons
/// every later test in the binary.
#[cfg(test)]
#[must_use]
pub(crate) struct RefusedRideGuard;

#[cfg(test)]
impl RefusedRideGuard {
    /// Start a clean refusal scope.
    pub(crate) fn enter() -> Self {
        reset_refused_ride();
        Self
    }
}

#[cfg(test)]
impl Drop for RefusedRideGuard {
    fn drop(&mut self) {
        reset_refused_ride();
    }
}
/// Record a construction's fleet-boot install for `role` (called at each
/// `install_boot`'s head). An identical-cfg rider is a legal, silent ride; a
/// divergent-cfg rider is refused with the [`FleetBootMismatch`] naming both
/// engines and both cfg hashes, and latched in [`REFUSED_RIDE`]. A refused
/// ride is NOT ledgered as a rider: it never rode.
pub(crate) fn record_ride(role: BootRole, stamp: &BootStamp) -> Result<(), FleetBootMismatch> {
    let mut rows = LEDGER.lock();
    match rows.iter_mut().find(|(r, ..)| *r == role.label()) {
        Some((_, _, winner_cfg, rides)) if *winner_cfg == stamp.cfg_hash => {
            rides.push((stamp.engine_id, stamp.cfg_hash));
            Ok(())
        }
        Some((_, winner_engine, winner_cfg, _)) => {
            let mismatch = FleetBootMismatch {
                role: role.label(),
                winner_engine: *winner_engine,
                winner_cfg: *winner_cfg,
                rider_engine: stamp.engine_id,
                rider_cfg: stamp.cfg_hash,
            };
            let mut latched = latch();
            latched.get_or_insert(mismatch);
            Err(mismatch)
        }
        None => {
            rows.push((role.label(), stamp.engine_id, stamp.cfg_hash, Vec::new()));
            Ok(())
        }
    }
}
#[cfg(all(test, not(miri)))]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "a fixture asserting an impossible arm states the invariant in its message; the arm cannot occur"
)]
mod tests {
    use super::{fnv1a_boot, BootRole, BootStamp, LEDGER};
    use crate::arb_engine::lifecycle::register_and_solve_path;
    use crate::arb_engine::test_harness::fleet_boot_stamp;
    use crate::arb_engine::{ArbitrageEngine, BlockMetadata};
    use alloy::primitives::Address;
    use degenbot_config::BotConfigLoader;
    use degenbot_workers::budget::BudgetOverrides;
    use degenbot_workers::dispatcher::FleetBoot;
    use degenbot_workers::posture::{PostureOwner, PosturePolicy};
    use hashbrown::HashSet;
    const GAMMA_03_TEST: u64 = 997;
    const FEE_DENOM_03_TEST: u64 = 1_000;
    fn usdc_test(amount: u64) -> alloy::primitives::aliases::U112 {
        use alloy::primitives::{aliases::U112, U256};
        (U256::from(amount) * U256::from(10u64).pow(U256::from(6))).to::<U112>()
    }
    fn weth_test(amount: u64) -> alloy::primitives::aliases::U112 {
        use alloy::primitives::{aliases::U112, U256};
        (U256::from(amount) * U256::from(10u64).pow(U256::from(18))).to::<U112>()
    }
    fn hermetic_boot() -> FleetBoot {
        FleetBoot {
            profile: degenbot_config::FleetProfile::Auto,
            quota_cpus: 8.0,
            overrides: BudgetOverrides {
                sim_slot_cap: Some(4),
                ..BudgetOverrides::default()
            },
            posture: PosturePolicy::doc_defaults(),
            // A fresh hermetic owner per boot — never the process global
            // ( these tests never boot a host anyway).
            owner: Some(std::boxed::Box::leak(std::boxed::Box::new(
                PostureOwner::new(PosturePolicy::doc_defaults()),
            ))),
        }
    }
    /// The hash is deterministic for byte-equal boots and diverges for the
    /// divergence knob — the F2/F3 premise (R3's accepted 2^-64 floor).
    #[test]
    fn cfg_hash_is_deterministic_and_diverges_on_quota() {
        let base = hermetic_boot();
        assert_eq!(
            fnv1a_boot(&base),
            fnv1a_boot(&base),
            "byte-equal boots hash equal"
        );
        let mut other = base;
        other.quota_cpus = 4.5;
        let base_hash = fnv1a_boot(&hermetic_boot());
        assert_ne!(base_hash, fnv1a_boot(&other), "a quota change must re-hash");
        let stamp = BootStamp::of(hermetic_boot());
        assert_eq!(
            fnv1a_boot(&hermetic_boot()),
            fnv1a_boot(&stamp.boot()),
            "the stamp carries the value it hashed"
        );
    }
    /// Equal-boot stamps are a legal ride (`same_cfg`); divergent boots
    /// are not — the F2/F3 discriminator is the HASH, never the engine id.
    #[test]
    fn same_cfg_follows_the_hash_not_the_engine() {
        let a = BootStamp::of(hermetic_boot());
        let b = BootStamp::of(hermetic_boot());
        assert!(a.same_cfg(&b), "byte-equal boots ride legal");
        assert_ne!(a.engine_id, b.engine_id, "distinct constructions");
        let mut other = hermetic_boot();
        other.quota_cpus = 2.0;
        let c = BootStamp::of(other);
        assert!(!a.same_cfg(&c), "a divergent cfg is NOT a legal ride");
    }
    /// F2: the mixed-cfg fire drill — a SECOND engine's construction with a
    /// DIVERGENT cfg must be REFUSED with the typed `FleetBootMismatch`, in the
    /// same build the operator runs.
    ///
    /// The divergence knob must diverge on EVERY host tier: a pure
    /// `fleet.quota_cpus` override can hash byte-equal to the default
    /// construction on a host whose detected quota IS that value (a
    /// 4-vCPU CI runner detects exactly 4.0, making the quota-only ride
    /// legal and the fire drill mute). The `runtime.fleet_profile=pinned`
    /// fold is tier-proof — a schema-default boot is always `Auto` — and
    /// `fleet.quota_cpus=4.0` rides along for the original intent.
    ///
    /// Route (the REV 2 contract): engine B goes through
    /// `ArbitrageEngine::with_core_cfg` DIRECTLY with a LOCALLY
    /// loader-built config (`BotConfigLoader::new().without_env()` + the
    /// CLI overrides) — never through the config holder (no holder- or
    /// stance-side `install` call of any name) and no default-installing
    /// `with_core` construction anywhere between the snapshots: the
    /// divergent value stays a LOCAL construction fact and cannot leak
    /// into any parallel or later construction (R10).
    #[test]
    fn a_second_engine_with_a_divergent_boot_is_refused() {
        use degenbot_substrate::state_lock::StateLock;
        use degenbot_substrate::BotState;
        use std::sync::Arc;
        // Non-leak snapshot #1: the process holder is (still) untouched.
        let installed_before = degenbot_config::holder::installed();
        // Engine A: the default-cfg construction (leases its cfg from the
        // holder's schema DEFAULTS; never installs anything).
        let engine_a = ArbitrageEngine::new();
        assert!(
            !degenbot_config::holder::installed(),
            "an engine construction must never install the process holder"
        );
        // The DIVERGENT cfg, built from EXPLICIT LOCAL sources only (no
        // env layer, no file layer, no process-global read anywhere in
        // the chain).
        let loaded = BotConfigLoader::new()
            .without_env()
            .with_cli("fleet.quota_cpus", "4.0")
            // The tier-proof divergence knob (see the F2 doc): a default
            // boot is profile-Auto on every host, so profile=Pinned cannot
            // byte-match the winner's hash anywhere.
            .with_cli("runtime.fleet_profile", "pinned")
            .load()
            .expect("the divergent cfg must load from explicit sources");
        let cfg_b = Arc::new(loaded.config);
        // Engine B: constructed DIRECTLY with the local cfg. Its construction's
        // install_boot records a DIVERGENT-cfg ride, which is refused with the
        // typed error and latched process-wide — no panic, no catch_unwind.
        let cfg_ref = Arc::clone(&cfg_b);
        let core = Arc::new(StateLock::new(BotState::new()));
        let engine_b = ArbitrageEngine::with_core_cfg(core, &cfg_ref);
        // Non-leak snapshot #2, AFTER the ride.
        let installed_after = degenbot_config::holder::installed();
        let Some(mismatch) = crate::arb_engine::boot_stamp::refused_ride() else {
            panic!("a divergent-cfg ride is refused, and the refusal is latched")
        };
        assert_eq!(
            mismatch.rider_cfg,
            fleet_boot_stamp(&engine_b,).cfg_hash,
            "the refusal names the rider's own boot"
        );
        assert_ne!(
            mismatch.winner_cfg, mismatch.rider_cfg,
            "the refusal names two DIFFERENT boots"
        );
        assert!(
            mismatch
                .to_string()
                .contains("mixed-boot fleet ride refused"),
            "the typed refusal states the rule: {mismatch}"
        );
        // The fleet seam refuses every submitter: the pooled sim executor
        // materializes a TYPED boot refusal, never a fleet.
        let sim = crate::arb_engine::fleet_boot::FleetBootRegistry::process()
            .sim()
            .global_executor(crate::arb_engine::fleet_sim_executor::FleetSimExecutor::boot);
        match sim {
            Err(degenbot_workers::dispatcher::BootError::Invariant(reason)) => assert!(
                reason.contains("mixed-boot fleet ride refused"),
                "the fleet seam states the refused ride: {reason}"
            ),
            Err(other) => panic!("the fleet seam refuses with its own invariant arm: {other}"),
            Ok(_) => panic!("a divergent construction's fleet must be refused, never materialized"),
        }
        assert_eq!(
            installed_before, installed_after,
            "the divergent cfg must NEVER cross the process-global holder boundary"
        );
        // The SOLVE arm refuses too, on the same latch: the pooled sim slot's
        // typed refusal is not the only door a divergent construction can use.
        let solve = crate::arb_engine::fleet_solve_executor::global_fleet_solve_executor();
        match solve {
            Err(degenbot_workers::dispatcher::BootError::Invariant(reason)) => assert!(
                reason.contains("mixed-boot fleet ride refused"),
                "the solve arm states the refused ride: {reason}"
            ),
            Err(other) => panic!("the solve arm refuses with its own invariant arm: {other}"),
            Ok(_) => panic!("a divergent construction must not solve through the fleet"),
        }
        // A refused ride never RODE: every admitted rider is byte-identical to
        // its winner.
        let rows = LEDGER.lock();
        let divergent_rides: usize = rows
            .iter()
            .map(|(_, _, winner_cfg, rides)| {
                rides.iter().filter(|&&(_, h)| h != *winner_cfg).count()
            })
            .sum();
        assert_eq!(
            divergent_rides, 0,
            "a refused ride is not an admitted rider"
        );
        assert_eq!(
            fleet_boot_stamp(&engine_a, ).boot(),
            degenbot_workers::dispatcher::FleetBoot::from_config(
                &<::degenbot_config::BotConfig as Default>::default()
            )
            .expect("quota detection"),
            "engine A's construction boot is the schema-default boot (the divergent cfg stayed local to B)"
        );
        // The latch is a PROCESS fact: the canonical single-process test lane
        // (one process per test binary) would carry this refusal into the next
        // test, so it is cleared here — after this test's assertions have proved
        // it latched.
        crate::arb_engine::boot_stamp::reset_refused_ride();
    }
    /// BLOCKER-2 regression: the latch is a process fact, and meeting it can
    /// only produce a TYPED refusal — a solve seam asked from a concurrent
    /// thread returns Err and the process lives. The previous shape aborted
    /// inside the seam, which killed the whole single-process test binary.
    #[test]
    fn a_latched_refusal_refuses_a_concurrent_solve_seam_without_killing_the_process() {
        use degenbot_substrate::state_lock::StateLock;
        use degenbot_substrate::BotState;
        use std::sync::Arc;
        // The canonical single-process lane is sequential, so a latch left by
        // an earlier test is not concurrent with this one.
        crate::arb_engine::boot_stamp::reset_refused_ride();
        let _engine_a = ArbitrageEngine::new();
        let loaded = BotConfigLoader::new()
            .without_env()
            .with_cli("runtime.fleet_profile", "pinned")
            .load()
            .expect("the divergent cfg must load from explicit sources");
        let cfg_b = Arc::new(loaded.config);
        let core = Arc::new(StateLock::new(BotState::new()));
        let _engine_b = ArbitrageEngine::with_core_cfg(core, &cfg_b);
        assert!(
            crate::arb_engine::boot_stamp::refused_ride().is_some(),
            "the divergent ride is latched before any seam is asked"
        );
        let seam = std::thread::spawn(|| {
            (
                crate::arb_engine::fleet_solve_executor::global_fleet_solve_executor().is_err(),
                crate::arb_engine::executor::global_executor().is_err(),
                crate::arb_engine::workload_partition::solve_bin_count().is_err(),
            )
        });
        let Ok(refused) = seam.join() else {
            unreachable!(
                "the seam thread returns a value; an abort would have killed this harness"
            );
        };
        assert_eq!(
            refused,
            (true, true, true),
            "every solve seam refuses with its typed error from a concurrent thread"
        );
        crate::arb_engine::boot_stamp::reset_refused_ride();
    }
    /// F3: the positive control — a second engine with a
    /// byte-IDENTICAL boot is a legal, silent rider: no panic, the shared
    /// fleet materializes exactly ONCE (`std::ptr::eq` on the `&'static`
    /// handles across A's and B's submits), and the ledger holds ONE boot
    /// row whose rides are all identical-cfg.
    #[expect(
        clippy::too_many_lines,
        reason = "the F3 positive control carries the whole legal-ride story in one deterministic body (twin stamp asserts + materialization identity + ledger probe)"
    )]
    #[test]
    fn same_cfg_ride_stays_legal() {
        use degenbot_pools::solve::PoolHop;
        use degenbot_substrate::state_lock::StateLock;
        use degenbot_substrate::BotState;
        use std::sync::Arc;
        let installed_before = degenbot_config::holder::installed();
        // Both engines: byte-identical default cfgs (the holder's schema
        // defaults) — the prod-twin shape.
        let mut engine_a = ArbitrageEngine::new();
        let core_b = Arc::new(StateLock::new(BotState::new()));
        let mut engine_b = ArbitrageEngine::with_core_cfg(
            core_b,
            &Arc::new(<::degenbot_config::BotConfig as Default>::default()),
        );
        // White-box: the twins' stamps hash EQUAL (a legal ride by
        // construction) while the engine identities stay distinct.
        assert!(
            fleet_boot_stamp(&engine_a,).same_cfg(fleet_boot_stamp(&engine_b,)),
            "byte-identical twin constructions must produce identical cfg hashes"
        );
        assert_ne!(
            fleet_boot_stamp(&engine_a,).engine_id,
            fleet_boot_stamp(&engine_b,).engine_id,
            "two distinct construction identities over one shared boot value"
        );
        let hub_a = engine_a.register_v2_pool(
            Address::from([0xAA_u8; 20]),
            usdc_test(1_000_000),
            weth_test(700),
            GAMMA_03_TEST,
            FEE_DENOM_03_TEST,
        );
        let hub_b = engine_a.register_v2_pool(
            Address::from([0xBB_u8; 20]),
            weth_test(900),
            usdc_test(1_200_000),
            GAMMA_03_TEST,
            FEE_DENOM_03_TEST,
        );
        // Two hops: the registration gate refuses structurally unroutable
        // single-hop paths (the A/B fixture's shape).
        let path_a = register_and_solve_path(
            &mut engine_a,
            vec![
                PoolHop {
                    pool_id: hub_a,
                    zero_for_one: true,
                },
                PoolHop {
                    pool_id: hub_b,
                    zero_for_one: false,
                },
            ],
        )
        .expect("two-hop path registers over the default-cfg core");
        let b_hub_a = engine_b.register_v2_pool(
            Address::from([0xAA_u8; 20]),
            usdc_test(1_000_000),
            weth_test(700),
            GAMMA_03_TEST,
            FEE_DENOM_03_TEST,
        );
        let b_hub_b = engine_b.register_v2_pool(
            Address::from([0xBB_u8; 20]),
            weth_test(900),
            usdc_test(1_200_000),
            GAMMA_03_TEST,
            FEE_DENOM_03_TEST,
        );
        let path_b = register_and_solve_path(
            &mut engine_b,
            vec![
                PoolHop {
                    pool_id: b_hub_a,
                    zero_for_one: true,
                },
                PoolHop {
                    pool_id: b_hub_b,
                    zero_for_one: false,
                },
            ],
        )
        .expect("two-hop path registers over the twin core");
        // Both engines drive a solve: A's first solve MATERIALIZES the
        // fleet; B's rides it. The `&'static` handle identity across the
        // two submits PROVES the single shared fleet.
        engine_a.cycle.run_epoch(
            crate::arb_engine::test_harness::cycle_ticket(
                &crate::arb_engine::tests::test_keys::affected_keys(
                    &HashSet::from([hub_a, hub_b]),
                    &HashSet::new(),
                    &HashSet::new(),
                ),
            ),
            500,
            &BlockMetadata::default(),
            &engine_a.registry,
            &mut engine_a.delivery,
        );
        let handle_after_a = crate::arb_engine::fleet_solve_executor::global_fleet_solve_executor()
            .expect("engine A's twin construction materializes the shared solve fleet");
        engine_b.cycle.run_epoch(
            crate::arb_engine::test_harness::cycle_ticket(
                &crate::arb_engine::tests::test_keys::affected_keys(
                    &HashSet::from([b_hub_a, b_hub_b]),
                    &HashSet::new(),
                    &HashSet::new(),
                ),
            ),
            501,
            &BlockMetadata::default(),
            &engine_b.registry,
            &mut engine_b.delivery,
        );
        let handle_after_b = crate::arb_engine::fleet_solve_executor::global_fleet_solve_executor()
            .expect("engine B rides engine A's solve fleet");
        assert!(
            std::ptr::eq(handle_after_a, handle_after_b),
            "the fleet must materialize EXACTLY ONCE: engine B must ride the shared executor"
        );
        let installed_after = degenbot_config::holder::installed();
        assert_eq!(
            installed_before, installed_after,
            "the legal twin must NEVER touch the process holder either"
        );
        // White-box (scoped to OUR twin: the ledger is process-shared and a
        // parallel F-suite stranger may co-record, so the row-level purity
        // claim is made for THIS test's engine B only — its (engine_id,
        // cfg_hash) pair is unique to F3's construction).
        let my_stamp = fleet_boot_stamp(&engine_b);
        let rows = LEDGER.lock();
        let solve_row = rows
            .iter()
            .find(|(r, ..)| *r == BootRole::Solve.label())
            .expect("the Solve role boot row exists (engine A materialized)");
        assert!(
            solve_row.3
                .iter()
                .any(|&(id, h)| id == my_stamp.engine_id && h == my_stamp.cfg_hash),
            "engine B's construction rode the Solve static as an IDENTICAL-cfg rider (silent-legal): {my_stamp:?}",
        );
        let _ = (path_a, path_b);
    }
}
