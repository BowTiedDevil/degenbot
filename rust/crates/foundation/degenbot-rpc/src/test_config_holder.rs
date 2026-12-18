//! The config holder is process-global, and cargo runs this binary's tests on
//! shared threads: every test that reinstalls it serialises on this one lock,
//! wherever in the crate the test lives. The returned guard restores the
//! schema-default config when it drops, so a panicking assertion cannot leak
//! the governed config into later tests.

static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds the holder-swap lock and restores the schema defaults on drop.
pub(crate) struct ConfigHolderGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for ConfigHolderGuard {
    #[expect(unused_must_use)]
    fn drop(&mut self) {
        ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(
            ::degenbot_config::BotConfig::default(),
        ));
    }
}

/// Reinstall a holder carrying `cfg`; the returned guard holds the
/// serialisation lock and restores the schema defaults on drop.
#[expect(unused_must_use)]
pub(crate) fn govern_config(cfg: ::degenbot_config::BotConfig) -> ConfigHolderGuard {
    let lock = CONFIG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));
    ConfigHolderGuard { _lock: lock }
}

/// Reinstall a holder declaring the given node rate-limit pair; the returned
/// guard holds the serialisation lock and restores the defaults on drop.
pub(crate) fn govern_nodes(
    rate_limit_rps: Option<usize>,
    rate_limit_burst: Option<usize>,
) -> ConfigHolderGuard {
    let mut cfg = ::degenbot_config::BotConfig::default();
    cfg.nodes.rate_limit_rps = rate_limit_rps;
    cfg.nodes.rate_limit_burst = rate_limit_burst;
    govern_config(cfg)
}
