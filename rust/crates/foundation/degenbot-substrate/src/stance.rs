//! Caller-facing re-exports of the process-wide typed `BotConfig` holder.
//!
//! The holder contract (single environment reader, first-wins install, and
//! the test seam) is owned by `degenbot_config::holder`.

use std::sync::Arc;

/// Install the loaded config (thin delegate to [`degenbot_config::holder::install`]).
///
/// Returns `true` for the first install; later calls are no-ops and return
/// `false` because a config is already installed.
#[must_use]
pub fn install(cfg: Arc<::degenbot_config::BotConfig>) -> bool {
    ::degenbot_config::holder::install(cfg)
}

/// The installed config, or the schema defaults when none was installed.
#[must_use]
pub fn config() -> &'static ::degenbot_config::BotConfig {
    ::degenbot_config::holder::config()
}

/// Was a config installed by a real boot (vs test defaults)?
#[must_use]
pub fn installed() -> bool {
    ::degenbot_config::holder::installed()
}
