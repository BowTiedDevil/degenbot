//! The soak binary's argv surface: the soak-gated harness invocation.
//!
//! One carded claim each: real help without a capture, unknown and duplicated
//! flags refused, a normal run refused without \`--database\`, the standard
//! configuration reachable from bare flags, every explicit knob applied, and the
//! engine child's own typed requirements. The tests drive \`Args::try_parse_from\`
//! directly, so they prove the parser without spawning a binary or touching a
//! database.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a fixture that misses its expected refusal must fail the test loudly"
)]

use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::Parser;
use degenbot::soak::args::{
    Args, ArgsError, ChildConfig, Role, DEFAULT_CHILD_BLOCKS, DEFAULT_WORK_DIR,
};

fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(std::iter::once("concurrent_soak").chain(argv.iter().copied()))
}

fn kind(argv: &[&str]) -> ErrorKind {
    parse(argv)
        .expect_err("this invocation must be refused")
        .kind()
}

#[test]
fn help_is_produced_with_no_capture() {
    let error = parse(&["--help"]).expect_err("help is clap's display-help outcome");
    assert_eq!(error.kind(), ErrorKind::DisplayHelp);
    let rendered = error.to_string();
    assert!(rendered.contains("concurrent_soak"), "{rendered}");
    assert!(rendered.contains("--database"), "{rendered}");
    assert!(rendered.contains("--soak-seconds"), "{rendered}");
    assert!(
        !rendered.contains("error:"),
        "help is not a usage failure: {rendered}"
    );
}

#[test]
fn an_unknown_flag_is_refused() {
    assert_eq!(
        kind(&["--database", "/tmp/soak.db", "--nonsense"]),
        ErrorKind::UnknownArgument
    );
}

#[test]
fn a_duplicated_single_value_flag_is_refused() {
    assert_eq!(
        kind(&["--database", "/tmp/a.db", "--database", "/tmp/b.db"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        kind(&["--database", "/tmp/a.db", "--seed", "1", "--seed", "2"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        kind(&[
            "--database",
            "/tmp/a.db",
            "--role",
            "soak",
            "--role",
            "soak"
        ]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn a_normal_run_without_the_database_is_a_typed_usage_error() {
    let error = parse(&[]).expect_err("a normal run requires its capture");
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    assert!(error.to_string().contains("--database"), "{error}");
    assert_eq!(kind(&["--seed", "7"]), ErrorKind::MissingRequiredArgument);
}

#[test]
fn the_standard_configuration_is_reachable_from_bare_flags() {
    let config = parse(&["--database", "/tmp/soak.db"])
        .expect("only the capture is required")
        .into_config();
    assert_eq!(config.database, PathBuf::from("/tmp/soak.db"));
    assert_eq!(config.work_dir, PathBuf::from(DEFAULT_WORK_DIR));
    assert_eq!(config.seed, 20_261_201);
    assert_eq!(config.blocks, 320);
    assert_eq!(config.max_seconds, 300);
    assert_eq!(config.soak_seconds, 60);
    assert_eq!(config.wal_cap_bytes, 64 * 1024 * 1024);
    assert_eq!(config.growth_cap_bytes, 256 * 1024 * 1024);
    assert_eq!(config.report, None);
}

#[test]
fn every_explicit_knob_reaches_the_configuration() {
    let config = parse(&[
        "--database",
        "/tmp/soak.db",
        "--work-dir",
        "/tmp/work",
        "--seed",
        "7",
        "--blocks",
        "64",
        "--max-seconds",
        "180",
        "--soak-seconds",
        "5",
        "--wal-cap-bytes",
        "1024",
        "--growth-cap-bytes",
        "2048",
        "--report",
        "/tmp/work/report.md",
    ])
    .expect("every flag here is well formed")
    .into_config();
    assert_eq!(config.database, PathBuf::from("/tmp/soak.db"));
    assert_eq!(config.work_dir, PathBuf::from("/tmp/work"));
    assert_eq!(config.seed, 7);
    assert_eq!(config.blocks, 64);
    assert_eq!(config.max_seconds, 180);
    assert_eq!(config.soak_seconds, 5);
    assert_eq!(config.wal_cap_bytes, 1024);
    assert_eq!(config.growth_cap_bytes, 2048);
    assert_eq!(config.report, Some(PathBuf::from("/tmp/work/report.md")));
}

#[test]
fn the_engine_child_projects_its_own_configuration() {
    let args = parse(&[
        "--role",
        "engine-child",
        "--database",
        "/tmp/copy.db",
        "--ready",
        "/tmp/copy.ready",
        "--blocks",
        "12",
        "--reorg-from",
        "9",
    ])
    .expect("the child's flags are well formed");
    assert_eq!(args.role, Role::EngineChild);
    assert_eq!(
        args.into_child().expect("the child states its marker"),
        ChildConfig {
            database: PathBuf::from("/tmp/copy.db"),
            blocks: 12,
            ready: PathBuf::from("/tmp/copy.ready"),
            reorg_from: Some(9),
        }
    );

    let defaults = parse(&[
        "--role",
        "engine-child",
        "--database",
        "/tmp/copy.db",
        "--ready",
        "/tmp/copy.ready",
    ])
    .expect("the marker is the child's only extra requirement")
    .into_child()
    .expect("the child states its marker");
    assert_eq!(defaults.blocks, DEFAULT_CHILD_BLOCKS);
    assert_eq!(defaults.reorg_from, None);
}

#[test]
fn an_engine_child_without_a_marker_is_a_typed_usage_error() {
    assert_eq!(
        parse(&["--role", "engine-child", "--database", "/tmp/copy.db"])
            .expect("the captured role parses")
            .into_child(),
        Err(ArgsError::MissingReady)
    );
}
