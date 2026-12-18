//! The substrate→application telemetry port.
//!
//! The pipeline instruments registry is application-owned (the host crate's
//! `instruments` module, behind its `otel` feature). The substrate cannot
//! depend on the host, so these hot paths report through a function-pointer
//! bundle the host installs once at boot ([`register`]). Unregistered builds
//! (pure-Rust consumers without the bot shell) observe every hook as absent
//! — identical to the pre-extraction `pipeline() == None` no-op path.

use std::sync::OnceLock;

/// Host-installed pipeline telemetry hooks. Call sites pattern-match
/// `pipeline()` exactly as they did against the application registry.
#[derive(Clone, Copy)]
pub struct PipelineInstruments {
    /// Quarantine-set depth gauge (ADR-040).
    pub set_quarantined_pools: fn(usize),
    /// State-lock wait observation for `(site, mode, seconds)`.
    pub observe_state_lock_wait: fn(&'static str, &'static str, f64),
    /// State-lock hold observation for `(site, mode, seconds)`.
    pub observe_state_lock_hold: fn(&'static str, &'static str, f64),
    /// Log intake → apply funnel counters/observations.
    pub count_log_received: fn(),
    pub observe_log_decode: fn(f64),
    pub count_log_decoded: fn(),
    pub count_log_undecoded: fn(),
    pub count_log_apply_missed: fn(),
    pub observe_state_apply: fn(f64),
    pub count_log_applied: fn(),
    /// Backrun frame-decision family: one counter bucket per frame decision.
    pub count_backrun_frame: fn(&str, &str),
}

static PORT: OnceLock<Option<PipelineInstruments>> = OnceLock::new();

/// Install (or explicitly clear) the telemetry bundle. Later calls are
/// no-ops (`OnceLock`).
pub fn register(instruments: Option<PipelineInstruments>) {
    let _ = PORT.set(instruments);
}

/// The installed bundle, or `None` when the host never registered one.
#[must_use]
pub fn pipeline() -> Option<&'static PipelineInstruments> {
    PORT.get().and_then(|p| p.as_ref())
}

impl PipelineInstruments {
    pub fn set_quarantined_pools(&self, depth: usize) {
        (self.set_quarantined_pools)(depth);
    }
    pub fn observe_state_lock_wait(&self, site: &'static str, mode: &'static str, secs: f64) {
        (self.observe_state_lock_wait)(site, mode, secs);
    }
    pub fn observe_state_lock_hold(&self, site: &'static str, mode: &'static str, secs: f64) {
        (self.observe_state_lock_hold)(site, mode, secs);
    }
    pub fn count_log_received(&self) {
        (self.count_log_received)();
    }
    pub fn observe_log_decode(&self, secs: f64) {
        (self.observe_log_decode)(secs);
    }
    pub fn count_log_decoded(&self) {
        (self.count_log_decoded)();
    }
    pub fn count_log_undecoded(&self) {
        (self.count_log_undecoded)();
    }
    pub fn count_log_apply_missed(&self) {
        (self.count_log_apply_missed)();
    }
    pub fn observe_state_apply(&self, secs: f64) {
        (self.observe_state_apply)(secs);
    }
    pub fn count_log_applied(&self) {
        (self.count_log_applied)();
    }
    pub fn count_backrun_frame(&self, kind: &str, reason: &str) {
        (self.count_backrun_frame)(kind, reason);
    }
}
