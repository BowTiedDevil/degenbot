//! Teardown hooks drained by libc's exit handlers, and the repeatable chain a
//! clean stop drains.
//!
//! Rust never runs `Drop` for `static` items, so a process-global that owns OS
//! threads or compiler state — the JIT holder and its compile worker pool — is
//! never dropped. Those threads then outlive `main`, and libc's
//! `__run_exit_handlers` destroys C++ statics (LLVM's `cl::opt`) while the
//! threads still use them.
//!
//! A crate that owns such a `static` registers its drain here and gets two
//! orderings it cannot write itself:
//!
//! - **Before the C++ destructors.** LLVM registers its destructors with
//!   `__cxa_atexit` at static-init (before `main`); this chain registers its one
//!   libc handler lazily from `main`'s runtime; `__run_exit_handlers` runs
//!   handlers LIFO, so the drain runs first.
//! - **Explicitly among our own hooks.** Both chains drain in reverse
//!   registration order, so a hook registered later is torn down earlier — the
//!   consumer before the thing it reads.
//! - **After the thread's TLS destructors.** libc's `__run_exit_handlers` runs
//!   thread-local destructors before the exit-function list. An exit hook
//!   therefore runs after TLS-backed state may already be destroyed (including
//!   `tracing`'s fmt layer thread-local buffer): exit hooks must be TLS-free,
//!   must not emit through `tracing`, and must not panic. The panic hook checks
//!   the exit-in-progress latch set by the libc handler and switches to a plain
//!   raw-fd line; a panic raised before the handler runs — in a TLS destructor
//!   or in an exit handler that libc's LIFO order runs first — is outside that
//!   latch.
//!
//! The two chains differ in what they promise:
//!
//! - [`install_exit_handler`] / [`register_exit`] / [`drain_exit`]: one-shot,
//!   terminal, panic-guarded. Each hook runs at most once whatever path reaches
//!   it first, and a panic in a hook is caught and reported rather than crossing
//!   the `extern "C"` handler, where it would abort the process (a SIGABRT and a
//!   core) instead of finishing the exit. Installation is SEPARATE from
//!   registration ([`install_exit_handler`]) because the position in libc's
//!   handler list is what orders the drain: a C++ library constructs statics
//!   lazily on first use and registers their destructors THEN, so a process
//!   installs the handler only after those statics exist — see
//!   [`install_exit_handler`].
//!
//! - [`register_clean_stop`] / [`drain_clean_stop`]: repeatable, for a process
//!   that stops a session and keeps running. A clean stop drains the same pools
//!   before the process ends, so the exit hook has nothing left to join.
//!
//! On non-unix the chains and their drains work unchanged (the clean-stop path);
//! no libc exit handler is installed, so a process that exits without a clean
//! stop does not drain them.

use std::sync::atomic::{AtomicBool, Ordering};

/// One hook in the process-exit chain.
struct ExitHook {
    /// Named in the report when the hook panics.
    label: &'static str,
    run: Box<dyn FnOnce() + Send + 'static>,
}

/// One hook in the clean-stop chain. Repeatable: every clean stop runs it again.
struct CleanStopHook {
    label: &'static str,
    run: std::sync::Arc<dyn Fn() + Send + Sync + 'static>,
}

/// The hook label, named in the report when the hook panics.
type Label = &'static str;

/// The exit chain, in registration order. [`drain_exit`] takes it whole, so a
/// hook runs at most once whichever path gets to it first.
static EXIT_CHAIN: parking_lot::Mutex<Vec<ExitHook>> = parking_lot::Mutex::new(Vec::new());

/// The clean-stop chain, in registration order.
static CLEAN_STOP_CHAIN: parking_lot::Mutex<Vec<CleanStopHook>> =
    parking_lot::Mutex::new(Vec::new());

/// Set by the libc exit handler before the exit chain drains. The panic hook
/// reads it to switch to its TLS-free fallback line.
static EXIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Whether process exit has entered the libc handler's drain.
pub(crate) fn exit_in_progress() -> bool {
    EXIT_IN_PROGRESS.load(Ordering::Acquire)
}

/// Whether this process installed its libc exit handler. Installed on the first
/// [`register_exit`], never before: a process that registers no exit hook pays
/// no exit-time work.
#[cfg(unix)]
static EXIT_HANDLER: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Registers `hook` to run at process exit, under `label`.
///
/// Runs in reverse registration order ([`drain_exit`]), so the last hook
/// registered is torn down first. Registering does NOT install the libc exit
/// handler: the order of [`install_exit_handler`] against the C++ destructors is
/// the drain's whole guarantee, so the owner of those statics names when it is
/// installed.
///
/// Exit hooks run after libc has destroyed the exiting thread's TLS values, so
/// `hook` must be TLS-free, must not call `tracing` or a locking I/O path, and
/// must not panic. A panic is caught here and reported through the raw-fd exit
/// diagnostic, but it still runs the process panic hook first; that hook is
/// exit-safe only once the libc handler has set the exit latch.
pub fn register_exit(label: &'static str, hook: impl FnOnce() + Send + 'static) {
    EXIT_CHAIN.lock().push(ExitHook {
        label,
        run: Box::new(hook),
    });
}

/// Installs the libc exit handler that drains the exit chain, once per process.
///
/// Its POSITION in libc's handler list is the ordering the drain needs: libc
/// runs handlers LIFO, so the drain precedes every destructor registered before
/// this call. C++ statics are not all registered at load — a library
/// constructs them lazily on first use and registers each destructor then — so
/// calling this BEFORE the first use of such a library puts its destructors
/// AHEAD of the drain; a process calls it after the static state its drain
/// needs has been constructed.
pub fn install_exit_handler() {
    #[cfg(unix)]
    install_handler_once();
}

/// Registers `hook` for every clean stop, under `label`.
///
/// Unlike the exit chain, a clean-stop hook is repeatable: a process may stop a
/// session and arm its pool again, so each [`drain_clean_stop`] runs it once
/// more. It runs in reverse registration order, like the exit chain.
pub fn register_clean_stop(label: &'static str, hook: impl Fn() + Send + Sync + 'static) {
    CLEAN_STOP_CHAIN.lock().push(CleanStopHook {
        label,
        run: std::sync::Arc::new(hook),
    });
}

/// Drains the clean-stop chain in reverse registration order.
///
/// Idempotent per hook and repeatable as a whole: the hooks stay registered, so
/// the next clean stop runs them again. A panicking hook is caught and reported
/// and the remaining hooks still run.
pub fn drain_clean_stop() {
    let hooks: Vec<(Label, std::sync::Arc<dyn Fn() + Send + Sync>)> = CLEAN_STOP_CHAIN
        .lock()
        .iter()
        .map(|hook| (hook.label, std::sync::Arc::clone(&hook.run)))
        .collect();
    for (label, run) in hooks.into_iter().rev() {
        run_guarded(label, move || run(), HookPhase::CleanStop);
    }
}

/// Drains the exit chain in reverse registration order, once.
///
/// Each hook is taken out of the chain by the first drain, so a later call runs
/// only hooks registered since. A hook that registers another hook during the
/// drain lands in the emptied chain and waits for the next drain. A panicking
/// hook is caught and reported and the remaining hooks still run.
pub fn drain_exit() {
    let hooks: Vec<ExitHook> = std::mem::take(&mut *EXIT_CHAIN.lock());
    for hook in hooks.into_iter().rev() {
        let label = hook.label;
        run_guarded(label, hook.run, HookPhase::Exit);
    }
}

/// Ends the process immediately, running no further exit handlers.
///
/// The bounded-drain fallback: a hook whose own wait overran uses it so the
/// handlers that follow — the C++ static destructors the drain exists to
/// precede — never run against still-live threads. `status` is the caller's
/// because an exit handler is given none to preserve.
#[cfg(unix)]
pub fn exit_without_handlers(status: i32) -> ! {
    // SAFETY: `_exit` is async-signal-safe, runs no handler and no
    // standard-library cleanup, and does not return.
    unsafe { sys::_exit(status) }
}

/// Ends the process without running the rest of the exit handlers.
///
/// The platform exposes no `_exit` here, so this aborts: the one reachable way
/// to leave without running the handlers that follow.
#[cfg(not(unix))]
pub fn exit_without_handlers(_status: i32) -> ! {
    std::process::abort()
}

/// Which chain is running a hook, and therefore which reporter is safe.
#[derive(Clone, Copy)]
enum HookPhase {
    /// After libc's TLS destructors: only the raw-fd reporter is safe.
    Exit,
    /// Normal runtime: structured tracing is safe and required.
    CleanStop,
}

/// Runs one hook with a panic boundary: a panic must not cross the
/// `extern "C"` exit handler, and one hook's panic must not skip the rest.
fn run_guarded(label: Label, run: impl FnOnce() + Send, phase: HookPhase) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        match phase {
            HookPhase::Exit => report_exit_hook_panic(label, payload.as_ref()),
            HookPhase::CleanStop => {
                crate::op_warn!(
                    domain = sim,
                    hook = label,
                    "a teardown hook panicked; the teardown continues without it"
                );
            }
        }
    }
}

/// Reports a panicking exit hook on fd 2 without allocation, locking, or TLS.
fn report_exit_hook_panic(label: Label, payload: &(dyn std::any::Any + Send)) {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>");
    exit_diagnostic(core::format_args!(
        "[degenbot exit] hook '{label}' panicked: {message}; teardown continues"
    ));
}

/// Writes one plain diagnostic line to stderr without allocation, locking, or
/// thread-local state, for use by exit hooks after TLS teardown.
///
/// Best-effort: write errors are ignored and no panic path is reachable. On
/// non-unix platforms no libc exit handler is installed, so this is a no-op.
pub fn exit_diagnostic(args: core::fmt::Arguments<'_>) {
    write_exit_diagnostic(args);
}

#[cfg(unix)]
fn write_exit_diagnostic(args: core::fmt::Arguments<'_>) {
    struct RawStderr {
        buf: [u8; 256],
        len: usize,
    }

    impl RawStderr {
        fn flush(&mut self) {
            let mut offset = 0usize;
            while offset < self.len {
                // SAFETY: `write` reads `self.len - offset` bytes from the live
                // stack buffer at a valid pointer and writes them to fd 2.
                let written =
                    unsafe { sys::write(2, self.buf[offset..].as_ptr().cast(), self.len - offset) };
                if written <= 0 {
                    break;
                }
                let Ok(chunk) = usize::try_from(written) else {
                    break;
                };
                offset += chunk;
            }
            self.len = 0;
        }
    }

    impl core::fmt::Write for RawStderr {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let mut bytes = text.as_bytes();
            while !bytes.is_empty() {
                let room = self.buf.len() - self.len;
                let take = bytes.len().min(room);
                self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
                self.len += take;
                bytes = &bytes[take..];
                if self.len == self.buf.len() {
                    self.flush();
                }
            }
            Ok(())
        }
    }

    let mut stderr = RawStderr {
        buf: [0; 256],
        len: 0,
    };
    let _ = core::fmt::write(&mut stderr, args);
    let _ = core::fmt::write(&mut stderr, core::format_args!("\n"));
    stderr.flush();
}

#[cfg(not(unix))]
fn write_exit_diagnostic(_args: core::fmt::Arguments<'_>) {}

/// Installs the libc exit handler that drains the exit chain, once.
#[cfg(unix)]
fn install_handler_once() {
    EXIT_HANDLER.get_or_init(|| {
        // SAFETY: `on_exit` sets the exit latch and drains only process-wide
        // chains after libc's TLS destructors. The hooks and reporters it calls
        // are TLS-free and panic-guarded; the panic hook checks the latch before
        // any TLS access.
        if unsafe { sys::atexit(on_exit) } != 0 {
            crate::op_warn!(
                domain = sim,
                "the C library refused the exit handler; only a clean stop drains the teardown chain"
            );
        }
    });
}

/// The libc exit handler: latches exit-in-progress, then drains the exit chain.
#[cfg(unix)]
extern "C" fn on_exit() {
    EXIT_IN_PROGRESS.store(true, Ordering::Release);
    drain_exit();
}

/// The C entry points this module uses, declared here rather than pulling
/// `libc` into this leaf crate.
#[cfg(unix)]
mod sys {
    use core::ffi::c_int;

    unsafe extern "C" {
        /// Registers `callback` for `exit`, in LIFO order with the C++
        /// static destructors registered before it. Non-zero when refused.
        pub fn atexit(callback: extern "C" fn()) -> c_int;
        /// Leaves the process at once, running no handler.
        pub fn _exit(status: c_int) -> !;
        /// Writes to a file descriptor; returns the byte count or `-1`.
        pub fn write(fd: c_int, buf: *const core::ffi::c_void, count: usize) -> isize;
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    struct Capture {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut text = String::new();
            event.record(&mut Visitor(&mut text));
            self.events.lock().expect("the capture").push(text);
        }
    }

    struct Visitor<'a>(&'a mut String);

    impl tracing::field::Visit for Visitor<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let _ = write!(self.0, "{}={value:?} ", field.name());
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            let _ = write!(self.0, "{}={value} ", field.name());
        }
    }

    /// One test walks the process-global chains: a second test in this binary
    /// would register into the same chains and race the drain it asserts on.
    #[test]
    #[expect(
        clippy::panic,
        reason = "the test deliberately panics inside registered hooks to prove both drains catch it"
    )]
    fn the_chains_drain_in_reverse_and_a_panicking_hook_skips_nothing() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let clean_stops = Arc::new(AtomicUsize::new(0));

        let rec = Arc::clone(&order);
        super::register_exit("first", move || {
            rec.lock().expect("the recorder").push("first");
        });
        let rec = Arc::clone(&order);
        super::register_exit("panics", move || {
            rec.lock().expect("the recorder").push("panics");
            panic!("the hook's own failure");
        });
        let rec = Arc::clone(&order);
        super::register_exit("last", move || {
            rec.lock().expect("the recorder").push("last");
        });
        let stops = Arc::clone(&clean_stops);
        super::register_clean_stop("clean", move || {
            stops.fetch_add(1, Ordering::Relaxed);
        });
        super::register_clean_stop("clean-panics", move || {
            panic!("the clean-stop hook's own failure");
        });

        // Reverse of registration: the last hook runs first, and the panicking
        // hook neither skips the one after it nor escapes the drain.
        super::drain_exit();
        assert_eq!(
            *order.lock().expect("the recorder"),
            ["last", "panics", "first"],
            "the exit chain drains in reverse registration order, past a panic"
        );
        assert!(
            capture.events.lock().expect("the capture").is_empty(),
            "the exit drain emits no tracing after TLS teardown: {:?}",
            capture.events.lock().expect("the capture")
        );

        // A second drain has nothing left: each exit hook runs at most once.
        super::drain_exit();
        assert_eq!(
            order.lock().expect("the recorder").len(),
            3,
            "the exit chain is taken whole by the first drain"
        );

        // The clean-stop chain is repeatable, so a process that stops twice
        // runs its hooks twice, and its panicking hook still reports through
        // tracing at normal runtime.
        super::drain_clean_stop();
        super::drain_clean_stop();
        assert_eq!(
            clean_stops.load(Ordering::Relaxed),
            2,
            "the clean-stop chain runs on every drain"
        );
        let events = capture.events.lock().expect("the capture");
        assert!(
            events.iter().any(|event| {
                event.contains("a teardown hook panicked") && event.contains("hook=clean-panics")
            }),
            "clean-stop hook panics still report through tracing: {events:?}"
        );
    }
}
