//! The Python-side console seam (ADR-051 D3): argv passthrough into the
//! Rust-owned console.
//!
//! `cli_main` is the only call the Python driver makes (`_cli.py` raises
//! `SystemExit(_ffi.cli_main(sys.argv[1:]))`). This PyO3 seam forwards argv
//! VERBATIM into `degenbot_cli::run_args`, the ONE composition root the
//! `degenbot` binary also uses, so both entry surfaces share one command
//! model (degenbot-cli-core), one argv vocabulary, and one rendering. There
//! is no translation layer, no second argv vocabulary, and no re-implemented
//! semantics here.
//!
//! The GIL is released for the whole run ([`Python::detach`]): a console
//! command can spend minutes in RPC/DB work, and holding the GIL would wedge
//! every other Python thread.
//!
//! The host difference stays upstream of the composition root: the
//! `#[pymodule]` init has already installed the typed config and the driver's
//! log forwarder before this seam is called, and the facade's `sinks::boot()`
//! honors both with first-wins installs — including the typed-config refusal
//! exit (`2`) and the already-installed-subscriber warning.

use pyo3::exceptions::PyKeyboardInterrupt;
use pyo3::prelude::*;

/// Run the degenbot console with `args` (argv WITHOUT the program name) and
/// return the process exit code.
///
/// Args:
///     `args`: the console argv, verbatim (`sys.argv[1:]`).
///
/// Returns:
///     The process exit code: clap owns `--help`/`--version`/usage codes, a
///     refused typed config is `2` (the same refusal exit the Python module
///     init uses), and every command outcome maps through degenbot-cli-core's
///     single exit contract — a failure through `CliError -> ExitCode`, a
///     completed run through its terminal disposition (including the fleet boot
///     refusal, `EX_CONFIG` 78).
///
/// # Errors
///
/// Never in practice: every arm returns a numeric code rather than raising.
/// The `PyResult` return is the `#[pyfunction]` contract.
#[pyfunction]
pub fn cli_main(py: Python<'_>, args: Vec<String>) -> PyResult<i32> {
    // Release the GIL across the FULL run, then run the console.
    let code = py.detach(move || degenbot_cli::run_args(&args));
    discard_console_interrupt(py)?;
    Ok(code)
}

/// Discard the interpreter's echo of an interrupt the console owns.
///
/// The console installs the process's SIGINT handler for the run (ADR-051 D7),
/// and the handler it chains is the interpreter's own: a Ctrl+C leaves a
/// `KeyboardInterrupt` pending here even though the console consumed it,
/// rendered it as the run's verdict (`cancelled …`), and named the exit code. The
/// echo is cleared at this seam so it never becomes a host traceback overriding
/// that verdict. A pending exception the host's own handler raised is not the
/// console's and propagates untouched.
fn discard_console_interrupt(py: Python<'_>) -> PyResult<()> {
    match py.check_signals() {
        Err(error) if error.is_instance_of::<PyKeyboardInterrupt>(py) => Ok(()),
        other => other,
    }
}

#[cfg(all(test, unix))]
#[expect(clippy::expect_used, reason = "test assertions fail loudly")]
mod interrupt_tests {
    use super::discard_console_interrupt;

    use pyo3::exceptions::PyRuntimeError;
    use pyo3::prelude::*;

    const INSTALL_DEFAULT_INT_HANDLER: &std::ffi::CStr =
        c"import signal\nsignal.signal(signal.SIGINT, signal.default_int_handler)";

    const INSTALL_RAISING_HANDLER: &std::ffi::CStr = c"import signal

def raising(signum, frame):
    raise RuntimeError('the host handler raised')

signal.signal(signal.SIGINT, raising)";

    const INTERRUPT_MAIN_THREAD: &std::ffi::CStr =
        c"import signal, threading\nsignal.pthread_kill(threading.main_thread().ident, signal.SIGINT)";

    /// Trip the interpreter's pending-SIGINT flag as a console run does:
    /// the signal is delivered to the main thread while its GIL is released, so
    /// the eval loop cannot raise it before the seam sees it.
    fn interrupt_while_detached(py: Python<'_>) {
        py.detach(|| {
            std::thread::spawn(|| {
                Python::attach(|py| {
                    py.run(INTERRUPT_MAIN_THREAD, None, None)
                        .expect("SIGINT reaches the main thread");
                });
            })
            .join()
            .expect("the interrupt thread");
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
    }

    #[test]
    fn only_a_keyboard_interrupt_echo_is_discarded() {
        Python::attach(|py| {
            py.run(INSTALL_DEFAULT_INT_HANDLER, None, None)
                .expect("install the default SIGINT handler");
            interrupt_while_detached(py);
            assert!(discard_console_interrupt(py).is_ok());
            assert!(
                py.check_signals().is_ok(),
                "the console's echo was consumed, not left pending"
            );

            py.run(INSTALL_RAISING_HANDLER, None, None)
                .expect("install the raising SIGINT handler");
            interrupt_while_detached(py);
            let error = discard_console_interrupt(py)
                .expect_err("a host handler's exception is not the console's");
            assert!(error.is_instance_of::<PyRuntimeError>(py), "{error}");

            py.run(INSTALL_DEFAULT_INT_HANDLER, None, None)
                .expect("restore the default SIGINT handler");
        });
    }
}

#[cfg(test)]
mod tests {
    use degenbot_cli_core::{CliError, ExitCode};

    #[test]
    fn boot_refusal_maps_to_ex_config() {
        // The typed fleet boot refusal is the lone EX_CONFIG (78) arm. Pin it
        // at the Python seam so the passthrough cannot silently regress the
        // code.
        let error = CliError::BootRefused("fleet refused".to_string());
        assert_eq!(ExitCode::from(&error).code(), 78);
    }

    #[test]
    fn migration_required_maps_to_ex_unavailable_69() {
        // ADR-112 D11: an ordinary open of an unmigrated database refuses, and
        // the console points at the one explicit remedy. Pinned at the Python
        // seam so the passthrough cannot silently regress the code.
        let error = CliError::MigrationRequired {
            current: 2,
            required: 9,
        };
        assert_eq!(ExitCode::from(&error).code(), 69);
        let message = error.message();
        assert!(message.contains("version 2"), "{message}");
        assert!(message.contains("degenbot database upgrade"), "{message}");
    }
}
