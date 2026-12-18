//! The concurrent continuous-sync acceptance soak driver.
//!
//! One on-demand binary behind the justfile's `concurrent-soak` recipe: it
//! copies the named production capture, drives the REAL continuous runner and
//! the real `run_frame` work-admission path concurrently under the seeded
//! fault schedule, prints the soak report, and exits nonzero on any failed
//! verdict. The `--role engine-child` re-execution is the SIGKILL phase's
//! updater process; nothing else uses it.
//!
//! The argv surface lives in the soak-gated library (`degenbot::soak::args`):
//! this file is the process edge only — parse, dispatch the role, and map the
//! typed outcome onto an exit code.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the driver is a harness binary: it prints its report and names its failures on \
              stderr"
)]

use clap::Parser;
use degenbot::soak::args::{Args, Role};
use degenbot::soak::{run, run_engine_child};

fn main() {
    let args = Args::parse();
    match args.role {
        Role::Soak => {
            let config = args.into_config();
            println!(
                "concurrent acceptance soak: seed {} · blocks {} · soak-seconds {} · max-seconds {} · database {}",
                config.seed,
                config.blocks,
                config.soak_seconds,
                config.max_seconds,
                config.database.display()
            );
            let (report, failure) = match run(config.clone()) {
                Ok(report) => (report, None),
                Err(failure) => (failure.report, Some(failure.failure)),
            };
            let rendered = report.render();
            println!("{rendered}");
            if let Some(path) = &config.report {
                if let Err(error) = std::fs::write(path, &rendered) {
                    eprintln!("failed to write report to {}: {error}", path.display());
                    std::process::exit(2);
                }
                println!("report written to {}", path.display());
            }
            match failure {
                None => println!("SOAK PASSED: every verdict held"),
                Some(failure) => {
                    eprintln!("SOAK FAILED: {failure}");
                    std::process::exit(1);
                }
            }
        }
        Role::EngineChild => {
            let child = match args.into_child() {
                Ok(child) => child,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(2);
                }
            };
            std::process::exit(run_engine_child(
                &child.database,
                child.blocks,
                &child.ready,
                child.reorg_from,
            ));
        }
    }
}
