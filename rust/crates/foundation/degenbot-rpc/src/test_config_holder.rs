//! The config holder is process-global, and cargo runs this binary's tests on
//! shared threads: every test that reinstalls it serialises on this one lock,
//! wherever in the crate the test lives.

pub(crate) static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reinstall a holder declaring the given node rate-limit pair.
pub(crate) fn govern_nodes(rate_limit_rps: Option<usize>, rate_limit_burst: Option<usize>) {
    let mut cfg = ::degenbot_config::BotConfig::default();
    cfg.nodes.rate_limit_rps = rate_limit_rps;
    cfg.nodes.rate_limit_burst = rate_limit_burst;
    let _ = ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));
}
