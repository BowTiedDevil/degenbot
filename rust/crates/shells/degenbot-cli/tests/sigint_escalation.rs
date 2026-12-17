//! The second interrupt terminates by SIGINT, never by a core-dumping SIGABRT.

#![cfg(unix)]
#![expect(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

const CHILD: &str = "SIGINT_ESCALATION_CHILD";

#[test]
fn second_interrupt_restores_sigint_default_disposition() {
    if std::env::var_os(CHILD).is_some() {
        run_child();
        return;
    }

    let current_exe = std::env::current_exe().expect("integration-test executable");
    let output = std::process::Command::new(current_exe)
        .args([
            "--exact",
            "sigint_escalation::second_interrupt_restores_sigint_default_disposition",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .expect("spawn SIGINT escalation child");
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGINT),
        "child must die by SIGINT rather than SIGABRT; status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_child() {
    let cancel = degenbot_cli_core::CancelHandle::new();
    let _guard = degenbot_cli::signal::install(cancel.clone());
    // SAFETY: raising SIGINT is valid in this dedicated subprocess. The parent
    // asserts that the second raise terminates it with the default disposition.
    unsafe {
        libc::raise(libc::SIGINT);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cancel.is_cancelled() {
        assert!(
            Instant::now() < deadline,
            "first interrupt was not consumed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // SAFETY: the listener must restore SIGINT's default disposition and
    // re-raise it, so this second interrupt terminates the subprocess.
    unsafe {
        libc::raise(libc::SIGINT);
    }
    std::thread::sleep(Duration::from_secs(5));
    panic!("second interrupt returned instead of terminating by SIGINT");
}
