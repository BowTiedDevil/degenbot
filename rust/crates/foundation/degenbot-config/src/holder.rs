//! The process-wide typed `BotConfig` holder.
//!
//! Exactly one site reads the environment for `DEGENBOT_*` keys: the
//! 12-factor loader. The boot path loads the config once and installs the
//! resulting value via [`install`]; every call site that would otherwise read
//! per-key env vars at call time consults [`config`] and gets a typed schema
//! field. This module performs no environment access itself: it is a value
//! holder (the ADR-021 tripwire pattern, "carries data, never the
//! environment").
//!
//! Tests that never install a config observe the schema defaults, which is
//! byte-compatible with running in a clean environment. Per-process A/B
//! testing and a second bot instance install distinct values before the
//! first engine construction.
//!
//! # Snapshot, not a one-shot
//!
//! [`install`] keeps PRODUCTION first-wins semantics: the first boot to
//! install owns the snapshot and every later `install` is a no-op. Storage is
//! a swappable pointer rather than a `OnceLock`, because the sanctioned TEST
//! seam [`reinstall_for_tests`] must re-govern the snapshot from a fresh
//! env+file load. The seam does not exist to change production behavior — no
//! production code calls it — but a `OnceLock` cannot be cleared, and the
//! suite needs exactly that re-govern.
//!
//! ## Safety contract of [`reinstall_for_tests`]
//!
//! Engines constructed before a reinstall keep their minted snapshots: an
//! engine clones the [`config_arc`] value (or reads a typed field) at
//! CONSTRUCTION, never through a live holder pointer, so a reinstall
//! re-governs only future resolutions. The process-lifetime resources sized
//! from the first snapshot (the shared io runtime, the solve/io worker pools)
//! are deliberately NOT re-sized by the seam: they are process-lifetime, not
//! per-engine.
//!
//! Every published snapshot is leaked to a `'static` reference, because
//! snapshots are process-lifetime by design; [`reinstall_for_tests`]
//! therefore leaks one `Arc<BotConfig>` per reinstall, bounded by the test
//! that drives it.

use std::sync::{Arc, OnceLock, RwLock};

use crate::schema::BotConfig;

/// The INSTALLED snapshot: `None` until a real boot installs one (or the test
/// seam reinstalls). A bare read never sets it, so [`installed`] keeps meaning
/// "a boot installed a config" rather than "someone read the default".
static CFG: RwLock<Option<&'static Arc<BotConfig>>> = RwLock::new(None);

/// The schema-default fallback, built once on first read when nothing was
/// installed. Held SEPARATELY from [`CFG`] so reading the default never makes
/// [`installed`] report a boot; `OnceLock` makes the first-default publish
/// atomic (a read-then-write raced two leakers, the loser overwritten).
static DEFAULT: OnceLock<&'static Arc<BotConfig>> = OnceLock::new();

/// Read a snapshot slot, ignoring a poisoned writer (a panic while swapping
/// must not brick every later config read).
fn read_slot(slot: &RwLock<Option<&'static Arc<BotConfig>>>) -> Option<&'static Arc<BotConfig>> {
    *slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The one leak-and-publish rule: a snapshot is process-lifetime, so it is
/// leaked to `'static` and stored in the slot.
fn publish_slot(
    slot: &mut Option<&'static Arc<BotConfig>>,
    cfg: Arc<BotConfig>,
) -> &'static Arc<BotConfig> {
    let leaked: &'static Arc<BotConfig> = Box::leak(Box::new(cfg));
    *slot = Some(leaked);
    leaked
}

/// Publish `cfg` into `slot` as a process-lifetime reference.
fn write_slot(
    slot: &RwLock<Option<&'static Arc<BotConfig>>>,
    cfg: Arc<BotConfig>,
) -> &'static Arc<BotConfig> {
    let mut guard = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    publish_slot(&mut guard, cfg)
}

/// Install the loaded config (first caller wins — the boot path installs
/// before any pump/engine construction; later calls are no-ops and return
/// `false`).
#[must_use]
pub fn install(cfg: Arc<BotConfig>) -> bool {
    let mut slot = CFG
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_some() {
        return false;
    }
    let _ = publish_slot(&mut slot, cfg);
    true
}

/// The installed config, or the schema defaults when no owner installed one
/// (tests / standalone constructions in a clean environment).
#[must_use]
pub fn config() -> &'static BotConfig {
    config_arc().as_ref()
}

/// The same value as [`config`], behind the process-shared Arc — the
/// construction-time packer (`ArbitrageEngine::with_core`) clones this into
/// the engine instead of building a fresh default, so production boots
/// observe the loader's value for every construction stance.
#[must_use]
pub fn config_arc() -> &'static Arc<BotConfig> {
    if let Some(installed) = read_slot(&CFG) {
        return installed;
    }
    *DEFAULT.get_or_init(|| {
        let leaked: &'static Arc<BotConfig> = Box::leak(Box::new(Arc::new(BotConfig::default())));
        leaked
    })
}

/// Was a config installed by a real boot (vs test defaults)?
#[must_use]
pub fn installed() -> bool {
    read_slot(&CFG).is_some()
}

/// TEST-ONLY: re-govern the process-wide snapshot from a fresh load.
///
/// Unreachable from a production boot path (no production code calls it; the
/// only callers are the sanctioned test seam and the Rust guard test), and
/// deliberately loud. Unlike [`install`], this is NOT first-wins — overwriting
/// the snapshot is the whole point. Returns the newly published Arc so a
/// caller can assert identity. See the module docs for the safety contract
/// (engines constructed before the reinstall keep their minted snapshots).
#[doc(hidden)]
#[must_use]
pub fn reinstall_for_tests(cfg: Arc<BotConfig>) -> &'static Arc<BotConfig> {
    write_slot(&CFG, cfg)
}
