//! The concurrent continuous-sync acceptance soak driver (M2.6c).
//!
//! One on-demand binary behind the justfile's `concurrent-soak` recipe: it
//! copies the named production capture, drives the REAL continuous engine and
//! the real `run_frame` work-admission path concurrently under the seeded
//! fault schedule, prints the soak report, and exits nonzero on any failed
//! verdict. The `--role engine-child` re-execution is the SIGKILL phase's
//! updater process; nothing else uses it.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::expect_used,
    reason = "the driver is a harness binary: it prints its report, names its failures on \
              stderr, and parses its own argv"
)]

use std::path::PathBuf;

use degenbot::soak::{run, run_engine_child, SoakConfig};

fn value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if value(&args, "--role").as_deref() == Some("engine-child") {
        let database = PathBuf::from(value(&args, "--database").expect("--database"));
        let ready = PathBuf::from(value(&args, "--ready").expect("--ready"));
        let blocks = value(&args, "--blocks")
            .unwrap_or_else(|| String::from("96"))
            .parse()
            .expect("--blocks");
        let reorg_from = value(&args, "--reorg-from").and_then(|raw| raw.parse().ok());
        std::process::exit(run_engine_child(&database, blocks, &ready, reorg_from));
    }
    let database = PathBuf::from(
        value(&args, "--database").unwrap_or_else(|| String::from("/tmp/m26a/lprxio-probe.db")),
    );
    let work_dir = PathBuf::from(
        value(&args, "--work-dir").unwrap_or_else(|| String::from("rust/target/concurrent-soak")),
    );
    let mut config = SoakConfig::standard(database, work_dir);
    if let Some(seed) = value(&args, "--seed").and_then(|raw| raw.parse().ok()) {
        config.seed = seed;
    }
    if let Some(blocks) = value(&args, "--blocks").and_then(|raw| raw.parse().ok()) {
        config.blocks = blocks;
    }
    if let Some(seconds) = value(&args, "--max-seconds").and_then(|raw| raw.parse().ok()) {
        config.max_seconds = seconds;
    }
    if let Some(seconds) = value(&args, "--soak-seconds").and_then(|raw| raw.parse().ok()) {
        config.soak_seconds = seconds;
    }
    if let Some(wal) = value(&args, "--wal-cap-bytes").and_then(|raw| raw.parse().ok()) {
        config.wal_cap_bytes = wal;
    }
    if let Some(growth) = value(&args, "--growth-cap-bytes").and_then(|raw| raw.parse().ok()) {
        config.growth_cap_bytes = growth;
    }
    config.report = value(&args, "--report").map(PathBuf::from);

    println!(
        "concurrent acceptance soak: seed {} · blocks {} · soak-seconds {} · max-seconds {} · database {}",
        config.seed,
        config.blocks,
        config.soak_seconds,
        config.max_seconds,
        config.database.display()
    );
    let result = run(config.clone());
    let (report, failure) = match result {
        Ok(report) => (report, None),
        Err(failure) => (failure.report, Some(failure.failure)),
    };
    let rendered = report.render();
    println!("{rendered}");
    if let Some(path) = &config.report {
        let _ = std::fs::write(path, &rendered);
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
