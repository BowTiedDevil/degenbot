//! Fleet-hosted registration intake executor (ADR-042 F2):
//! `PoolStateUpdater`-role hosting of the registration crawl's pool-build
//! consumers — the fleet becomes the unit pool for the crawl's build work
//! under the `fleet.stance=Fleet` migration stance. The incumbent private
//! `ThreadPoolExecutor` (its own sizing rule — the per-era pile ADR-042 kills) retires onto the fleet's declared duty-counted
//! `PoolStateUpdater` slots; the legacy stance keeps the incumbent runtime
//! byte-for-byte.
//!
//! The seat pool is the budget's `pool_state_updater_slots` (default 4,
//! `fleet.pool_state_updater_slots` terminal override — the `SimDriver`
//! billing model exactly: duty-counted, spendable from the fractional
//! remainder, never part of the declared integer sum). Grants run strictly
//! BEHIND solve/sim/resolve precedence (host dispatch lane 5); a cordon
//! HOLDS intake entirely (Deferrable cordon class — `enqueue` refuses
//! while cordoned) and in-flight units are never cancelled.
//!
//! The pooled-seat machinery (`WorkQueue`, `seat_loop`,
//! `host_loop`, `apply_host_msg`/`pump` admission, the boot install/global
//! boilerplate) is SHARED with the sim executor — ONE seat host
//! (`arb_engine::seat_host`) parameterized by the `FleetBootRegistry`'s
//! `REG_ROLE` descriptor (candidate 4 moved the descriptor row there; this
//! module owns only the executor + boot fn). The solve executor's host-MESSAGE triple joins
//! that machinery too (the ONE [`HostPump`] behind all three fleet
//! hosts); its SEAT MODEL (per-seat keyed mailboxes, warm arenas) and
//! typed submit seam stay in `fleet_solve_executor.rs`;
//! design gate now covers only the seat models (see `seat_host`'s
//! module doc).
//!
//! Unit bodies are the crawl's pool-build callables: they ride the FFI at
//! the seat boundary (`Python::attach` in the closure), release the GIL
//! through the existing `py.detach` seams inside the Rust builders, and
//! return receipts over the caller's channel — the identical behavior the
//! legacy worker threads had (parity gate), now bounded by the fleet's
//! declared slots and visible in the worker census as
//! `fleet_pool_state_updater_slots`.
//!
//! Units carry no pin key (the role is pooled, T5: run → back-to-idle);
//! keyed admission is ENGINE-side (build flights), so the host FSM's
//! pin/merge lanes never fire here. The `BlockingAsyncDb` runtime-capture
//! caveat (the FFI boundary rule, `docs/architecture/worker-fleet.md` §8) is
//! unchanged: build callables already enter the
//! installed hooks via the existing seams.
use crate::arb_engine::fleet_intake::IntakeFaultWatch;
use crate::arb_engine::seat_host::{self, SeatHost};
use degenbot_workers::dispatcher::{BootError, FleetBoot};
use std::sync::Arc;
/// The fleet-hosted registration intake executor. Shared by the whole
/// process (the registry's global slot hands out `&'static`, mirroring the
/// fleet sim/solve executors' construction-once contract: warm pooled seats
/// for the process lifetime).
pub(crate) struct FleetRegistrationExecutor {
    /// The shared pooled-seat host (the channel submit end + the unit
    /// sequence).
    host: SeatHost,
    /// The budget's `PoolStateUpdater` slot cap (the pooled seat count).
    #[cfg(test)]
    seats: usize,
}
impl FleetRegistrationExecutor {
    /// Boot from a `FleetBoot` (quota + overrides + posture): boot the
    /// [`FleetHost`], spawn the pooled `PoolStateUpdater` seat threads (the
    /// budget's station slot cap, `work-fleet-poolupd-{n}` census naming),
    /// and run the dispatch loop on the host thread. Fail-loud (the typed
    /// [`BootError`]) when the declared shares cannot host the quota.
    ///
    /// candidate 4: the registration role's `IntakeFaultWatch` is
    /// an OPTION parameter on the shared boot path; `boot` supplies a fresh
    /// watch (the sim host passes `None`).
    ///
    /// # Errors
    /// [`BootError`] — the fleet budget sum check or a boot invariant.
    pub(crate) fn boot(boot: FleetBoot) -> Result<Self, BootError> {
        // The registration host reports a lane-death fault through a fresh
        // watch (the sim host passes `None`: its units carry no receipt owner).
        let desc = crate::arb_engine::fleet_boot::FleetBootRegistry::process()
            .registration()
            .descriptor();
        let host = SeatHost::boot(desc, boot, Some(Arc::new(IntakeFaultWatch::new())))?;
        Ok(Self {
            #[cfg(test)]
            seats: host.seat_count(),
            host,
        })
    }
    /// The budget's `PoolStateUpdater` slot cap (the pooled seat count).
    /// Test-facing (the intake submits without asking the cap).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn seat_count(&self) -> usize {
        self.seats
    }
}
seat_host::impl_seat_hosted!(FleetRegistrationExecutor, host);
#[cfg(test)]
// The panic-survival fixture panics deliberately (loud-assert test style;
// the module-level expect is the documented-permitted form). Mirror of the
// fleet sim executor's fixture set.
#[expect(clippy::expect_used, clippy::panic)]
mod tests {
    #[expect(
        clippy::print_stderr,
        reason = "the self-skip channel when a parallel test won the stamp race (the documented F1 skip semantics)"
    )]
    /// F1 white-box: the materializer's init closure aborts LOUD
    /// (the expect) when no construction ever installed a stamp — invoked
    /// directly so the expect fires WITHOUT a real `FleetHost` boot.
    #[test]
    fn fleet_registration_materializer_without_a_stamp_is_loud() {
        let slot = crate::arb_engine::fleet_boot::FleetBootRegistry::process().registration();
        if slot.boot_installed() {
            eprintln!(
                "skipping: another test already installed the registration boot stamp in this process"
            );
            return;
        }
        let closure = || {
            let _ = slot.global_executor(FleetRegistrationExecutor::boot);
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(closure));
        let err = result.expect_err("a stamp-less materialization must abort loud");
        let msg = err
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| err.downcast_ref::<&str>().copied())
            .expect("panic payload is the expect message");
        assert!(
            msg.contains("fleet registration boot stamp missing"),
            "the expect must name the loud construction abort: {msg}"
        );
    }
    use super::FleetRegistrationExecutor;
    use degenbot_workers::budget::{BudgetError, BudgetOverrides};
    use degenbot_workers::dispatcher::{BootError, FleetBoot};
    use degenbot_workers::posture::{FleetPosture, PostureOwner, PosturePolicy, ThrottleSample};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    /// A FRESH hermetic posture owner (leaked to `'static`): every test
    /// boot gets its own owner, never the process global.
    fn hermetic_owner() -> &'static PostureOwner {
        std::boxed::Box::leak(std::boxed::Box::new(PostureOwner::new(
            PosturePolicy::doc_defaults(),
        )))
    }
    /// A refused fleet boot is a TYPED, STICKY error at
    /// the process materializer — never a process abort. A below-host-floor
    /// stamp (quota 1.0: the typed boot refusal; the tier rules turn a
    /// pinned-floor refusal into serial placement or a
    /// marked-oversubscribed boot) is installed directly; the FIRST
    /// materialization surfaces the typed `BootError`, the SECOND
    /// re-surfaces the SAME refusal (the sticky `OnceLock` — “at every
    /// submit”), and the test process is alive throughout (reaching the
    /// asserts IS the survival proof). Skips if another test already
    /// installed the stamp (the F1 race discipline).
    #[expect(
        clippy::print_stderr,
        reason = "the self-skip channel when a parallel test won the stamp race (the documented F1 skip semantics)"
    )]
    #[test]
    fn a_refused_boot_is_typed_and_sticky_never_an_abort() {
        let slot = crate::arb_engine::fleet_boot::FleetBootRegistry::process().registration();
        if slot.boot_installed() {
            eprintln!(
                "skipping: another test already installed the registration boot stamp in this process"
            );
            return;
        }
        let stamp = crate::arb_engine::boot_stamp::BootStamp::of(FleetBoot {
            profile: degenbot_config::FleetProfile::Auto,
            quota_cpus: 1.0,
            overrides: BudgetOverrides::default(),
            posture: PosturePolicy::doc_defaults(),
            owner: None,
        });
        slot.set_boot_for_test(stamp);
        let first = slot.global_executor(FleetRegistrationExecutor::boot);
        let Err(err) = first else {
            panic!("a below-host-floor boot must refuse, typed")
        };
        assert!(
            matches!(
                &err,
                BootError::Budget(BudgetError::BelowHostFloor { quota })
                    if (*quota - 1.0).abs() < f64::EPSILON
            ),
            "the refusal must be the typed budget family (below the 2-core host floor), got {err:?}"
        );
        // Sticky: the second call re-surfaces the SAME typed refusal —
        // every later submit sees it, no retry loop, no abort.
        let second = slot.global_executor(FleetRegistrationExecutor::boot);
        assert!(
            second.is_err(),
            "the boot refusal is sticky at every submit (FF-T1)"
        );
        // The process survived; the budget derivation is the FIRST boot
        // step, so nothing (lane, thread, pipe) was created to refuse on.
    }
    fn hermetic_boot() -> FleetBoot {
        hermetic_boot_with_owner(hermetic_owner())
    }
    /// No new binding is reachable from `auto` yet — the
    /// serial arm lands. A sub-floor auto host refuses with the typed
    /// floor refusal; at a simulated 2-core quota the serial boot still
    /// executes callables on the named seat, returns receipts, and
    /// balances the ledger (every submitted unit completes exactly once
    /// — the same never-drop receipt contract the pooled seats hold).
    #[test]
    fn serial_boot_executes_callables_on_the_named_seat() {
        // AUTO on a 2-core host: the plan resolves the serial tier
        // and the binding seam instantiates the serial seat
        // model — ONE `work-fleet-serial-0` cycle thread over the same
        // HostPump (§10 never-drop unchanged).
        let executor = FleetRegistrationExecutor::boot(FleetBoot {
            quota_cpus: 2.0,
            profile: degenbot_config::FleetProfile::Auto,
            ..hermetic_boot()
        })
        .expect("auto on a 2-core host boots the serial binding");
        let (tx, rx) = mpsc::channel::<u64>();
        for id in 0..32_u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let mut got = await_receipts(&rx, 32, Instant::now() + Duration::from_secs(10));
        got.sort_unstable();
        let want: Vec<u64> = (0..32).collect();
        assert_eq!(
            got, want,
            "every serial-lane unit completes its receipt exactly once"
        );
    }
    /// The named seat: serial-lane units execute ON the
    /// `work-fleet-serial-0` cycle thread (the callable itself reports
    /// its thread).
    #[test]
    fn serial_units_execute_on_the_named_serial_seat() {
        let executor = FleetRegistrationExecutor::boot(FleetBoot {
            quota_cpus: 2.0,
            profile: degenbot_config::FleetProfile::Auto,
            ..hermetic_boot()
        })
        .expect("auto on a 2-core host boots the serial binding");
        let (tx, rx) = mpsc::channel::<String>();
        for _ in 0..8 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(std::thread::current().name().map_or_default(str::to_owned));
            });
        }
        drop(tx);
        let names = await_receipts(&rx, 8, Instant::now() + Duration::from_secs(10));
        for name in names {
            assert_eq!(
                name, "work-fleet-serial-0",
                "a serial-lane unit must execute on the named serial seat"
            );
        }
    }
    /// The forced serial profile on a PINNED-floor host also
    /// boots serial (the operator override is honored, never a silent
    /// narrow).
    #[test]
    fn forced_serial_boots_the_serial_seat() {
        let executor = FleetRegistrationExecutor::boot(FleetBoot {
            quota_cpus: 8.0,
            profile: degenbot_config::FleetProfile::Serial,
            ..hermetic_boot()
        })
        .expect("forced serial boots the serial binding");
        let (tx, rx) = mpsc::channel::<u64>();
        for id in 0..4_u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let mut got = await_receipts(&rx, 4, Instant::now() + Duration::from_secs(10));
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2, 3]);
    }
    /// AC 5: a FORCED pinned binding on a 4-core quota runs
    /// marked-oversubscribed (the projection's marks, never a refusal).
    #[test]
    fn forced_pinned_on_four_cores_runs_marked_oversubscribed() {
        let executor = FleetRegistrationExecutor::boot(FleetBoot {
            quota_cpus: 4.0,
            profile: degenbot_config::FleetProfile::Pinned,
            ..hermetic_boot()
        })
        .expect("forced pinned boots the marked projection");
        // The projection is marked oversubscribed and still RUNS: the
        // units complete on the pooled seats.
        let (tx, rx) = mpsc::channel::<u64>();
        for id in 0..8_u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let mut got = await_receipts(&rx, 8, Instant::now() + Duration::from_secs(10));
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }
    /// the census prints the lane-to-thread binding per
    /// entry — the fleet rows stamp `pinned` (dedicated seat threads)
    /// under the pinned binding.
    #[test]
    fn the_fleet_census_rows_stamp_the_lane_to_thread_binding() {
        let executor = FleetRegistrationExecutor::boot(hermetic_boot()).expect("fleet intake boot");
        drop(executor);
        let rows = degenbot_core::worker_census::snapshot();
        let fleet_rows: Vec<_> = rows
            .iter()
            .filter(|entry| entry.resource.starts_with("fleet_"))
            .collect();
        assert!(
            !fleet_rows.is_empty(),
            "the host registers the fleet census rows"
        );
        // the census is PROCESS-GLOBAL and the test
        // binary boots serial-binding hosts in parallel tests — a row
        // stamps whichever binding last registered that role. The
        // deterministic assertion is the VOCABULARY contract: every fleet
        // row stamps a member of {pinned, shared, logical}; the binding
        // RESOLUTION determinism is the plan tests.
        for row in fleet_rows {
            assert!(
                matches!(row.binding, "pinned" | "shared" | "logical"),
                "every fleet row stamps the lane-to-thread binding vocabulary (row {})",
                row.resource
            );
        }
    }
    fn hermetic_boot_with_owner(owner: &'static PostureOwner) -> FleetBoot {
        FleetBoot {
            profile: degenbot_config::FleetProfile::Auto,
            quota_cpus: 8.0,
            overrides: BudgetOverrides::default(),
            posture: PosturePolicy::doc_defaults(),
            owner: Some(owner),
        }
    }
    fn await_receipts<T: Send + 'static>(
        rx: &mpsc::Receiver<T>,
        want: usize,
        deadline: Instant,
    ) -> Vec<T> {
        let mut got: Vec<T> = Vec::new();
        while got.len() < want {
            assert!(
                Instant::now() < deadline,
                "fleet intake seats did not drain {want} units in time (got {})",
                got.len()
            );
            if let Ok(v) = rx.try_recv() {
                got.push(v);
                continue;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        got
    }
    /// The intake seats must run each submitted build unit to completion,
    /// every receipt delivered exactly once — the never-drop contract the
    /// legacy crawl worker threads provided.
    #[test]
    fn every_submitted_intake_unit_completes_exactly_once() {
        let executor = FleetRegistrationExecutor::boot(hermetic_boot()).expect("fleet intake boot");
        let (tx, rx) = mpsc::channel::<u64>();
        for id in 0..32_u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let mut got = await_receipts(&rx, 32, Instant::now() + Duration::from_secs(10));
        got.sort_unstable();
        let want: Vec<u64> = (0..32).collect();
        assert_eq!(got, want, "every intake unit completes exactly once");
    }
    /// Seats are the fleet `PoolStateUpdater` role: census thread-name
    /// pattern work-fleet-poolupd-{n}.
    #[test]
    fn intake_units_execute_on_named_fleet_poolupd_seats() {
        let executor = FleetRegistrationExecutor::boot(hermetic_boot()).expect("fleet intake boot");
        let (tx, rx) = mpsc::channel::<String>();
        for _ in 0..8 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(std::thread::current().name().map_or_default(str::to_owned));
            });
        }
        drop(tx);
        let names = await_receipts(&rx, 8, Instant::now() + Duration::from_secs(10));
        for name in names {
            assert!(
                name.starts_with("work-fleet-poolupd-"),
                "intake unit must execute on a fleet PoolStateUpdater seat, got {name:?}"
            );
        }
    }
    /// A panicking build closure must not kill its seat (the pool would
    /// strand the awaiting crawl workers' receipts): the surviving seat
    /// still drains later units.
    #[test]
    fn a_panicking_build_leaves_the_seat_alive() {
        let executor = FleetRegistrationExecutor::boot(hermetic_boot()).expect("fleet intake boot");
        // Panic in the middle of the flood.
        executor.spawn(move || panic!("deliberate build failure"));
        let (tx, rx) = mpsc::channel::<u64>();
        for id in 0..8_u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let got = await_receipts(&rx, 8, Instant::now() + Duration::from_secs(10));
        assert_eq!(got.len(), 8, "the seat pool survived the panic and drained");
    }
    /// The cordon HOLDS Deferrable intake, but submitted units are never
    /// dropped: they wait and drain when the seat pool next gets capacity.
    /// (In-process cordon orchestration is the posture crate's fixture
    /// domain — `dispatcher::tests::intake_units_admit_nominal_and_held_...`
    /// proves the FSM hold; this executor-level test proves the backlog
    /// preserves units across a queue-full spill.)
    #[test]
    fn a_full_per_role_queue_never_drops_units() {
        let executor = FleetRegistrationExecutor::boot(hermetic_boot()).expect("fleet intake boot");
        let cap = executor.seat_count();
        let (tx, rx) = mpsc::channel::<u64>();
        // A flood far past the seat pool AND the 2x queue bound.
        for id in 0..(4 * cap + 8) as u64 {
            let tx = tx.clone();
            executor.spawn(move || {
                let _ = tx.send(id);
            });
        }
        drop(tx);
        let want = (4 * cap + 8) as u64;
        let got = await_receipts(
            &rx,
            usize::try_from(want).unwrap_or(usize::MAX),
            Instant::now() + Duration::from_secs(30),
        );
        assert_eq!(
            got.len() as u64,
            want,
            "no unit dropped across the backlog spill"
        );
    }
    /// The design-gate admission policy, BEHAVIORAL and REACHED:
    /// `PoolStateUpdater` is Deferrable cordon class — a forced-Cordoned
    /// hermetic owner HOLDS intake (the unit waits in the unbounded backlog,
    /// no receipt), and the held unit COMPLETES once the clean hysteresis lifts
    /// the cordon (never dropped; in-flight units are never cancelled).
    ///
    /// The hold is asserted with the cordon UP and no timing window: each
    /// submission under the cordon is one HELD pump pass, so the flood below
    /// offers the no-progress watchdog more held passes than its K (8 by
    /// default) — a hold the watchdog misreads aborts the process here as soon
    /// as the host drains those submissions. Each unit body also records the
    /// posture it observed, so a unit that ran early fails on the witness
    /// instead of racing a timer. The hold stays a WAIT across any number of
    /// passes by contract, and the deterministic class proof is the pump
    /// seam's `a_cordon_hold_never_trips_the_no_progress_watchdog`.
    #[test]
    fn a_cordoned_posture_holds_registration_intake_until_the_cordon_lifts() {
        // Twice the default K: the held backlog is re-pumped once per
        // submission, so any watchdog threshold in range is crossed.
        const HELD: u64 = 16;
        let owner = hermetic_owner();
        let executor =
            FleetRegistrationExecutor::boot(hermetic_boot_with_owner(owner)).expect("fleet boot");
        // Force the shared owner Cordoned (the event-burst trigger the
        // dispatcher fixtures use).
        owner.feed_throttle(
            0,
            ThrottleSample {
                events: 3,
                throttled_usec: 0,
                elapsed_usec: 100_000,
            },
            crate::arb_engine::fleet_wake::no_hosts_to_wake,
        );
        assert!(owner.current().is_cordoned());
        let (tx, rx) = mpsc::channel::<u64>();
        let ran_cordoned = Arc::new(AtomicBool::new(false));
        for id in 1..=HELD {
            let tx = tx.clone();
            let witness = Arc::clone(&ran_cordoned);
            executor.spawn(move || {
                if owner.current().is_cordoned() {
                    witness.store(true, Ordering::Relaxed);
                }
                let _ = tx.send(id);
            });
        }
        // The Hold arm: no receipt while the cordon holds, and none is
        // possible — every unit waits in the backlog (admission consulted the
        // shared owner directly).
        assert!(
            rx.try_recv().is_err(),
            "a Cordoned posture HOLDS Deferrable registration intake"
        );
        // Lift: feed the full clean hysteresis (10 s of virtual clean
        // ticks since the dirty sample at now = 0).
        let mut now = 1_000;
        loop {
            owner.feed_throttle(
                now,
                ThrottleSample {
                    events: 0,
                    throttled_usec: 0,
                    elapsed_usec: 1_000,
                },
                crate::arb_engine::fleet_wake::no_hosts_to_wake,
            );
            if owner.current() == FleetPosture::Nominal {
                break;
            }
            now += 1_000;
            assert!(now <= 60_000, "the cordon never lifted");
        }
        // A fresh submission wakes the host loop: the held backlog drains
        // FIRST, then the new unit — every one of them completes.
        executor.spawn(move || {
            let _ = tx.send(u64::MAX);
        });
        let want = usize::try_from(HELD + 1).expect("the held flood fits a usize");
        let mut got = await_receipts(&rx, want, Instant::now() + Duration::from_secs(30));
        got.sort_unstable();
        let mut expected: Vec<u64> = (1..=HELD).collect();
        expected.push(u64::MAX);
        assert_eq!(got, expected, "every held unit completed (never dropped)");
        assert!(
            !ran_cordoned.load(Ordering::Relaxed),
            "no intake unit may run under the cordon: the hold is a wait, not an early execution"
        );
    }
}
