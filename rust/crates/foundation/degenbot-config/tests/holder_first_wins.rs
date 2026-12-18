use std::sync::Arc;

use degenbot_config::holder::{config, config_arc, install, installed, reinstall_for_tests};
use degenbot_config::schema::BotConfig;

/// install-once stays first-wins; the test seam re-governs future reads.
///
/// This integration test owns its own process binary, so the process-global
/// holder slot has exactly one writer for the whole run.
#[test]
fn install_is_first_wins_and_the_test_seam_re_governs() {
    assert!(!installed(), "nothing has installed in this binary yet");

    let first = Arc::new(BotConfig::default());
    assert!(
        install(Arc::clone(&first)),
        "the first install owns the slot"
    );
    assert!(installed());
    assert!(
        Arc::ptr_eq(config_arc(), &first),
        "the installed Arc is handed back verbatim"
    );

    let mut second = BotConfig::default();
    second.session.chain_id = Some(4242);
    assert!(
        !install(Arc::new(second)),
        "a second install is a no-op (first-wins)"
    );
    assert!(
        Arc::ptr_eq(config_arc(), &first),
        "the first install still owns the slot"
    );

    let mut reinstated = BotConfig::default();
    reinstated.session.chain_id = Some(777);
    let leaked = reinstall_for_tests(Arc::new(reinstated));
    assert!(installed());
    assert!(Arc::ptr_eq(config_arc(), leaked));
    assert_eq!(config().session.chain_id, Some(777));
}
