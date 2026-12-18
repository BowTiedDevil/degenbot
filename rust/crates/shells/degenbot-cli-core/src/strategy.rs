//! The `strategy` command arms: the console's typed view AND write path over
//! the strategy facets.
//!
//! A strategy **facet** is one typed per-strategy config section
//! (`strategy.settlement`, `strategy.mevblocker_backrun`, `strategy.txpool_backrun`); each facet's `active` key
//! selects it (one host runs any subset of facets). Activation settles an
//! endpoint posture: EITHER an
//! explicit `--endpoints` set OR the explicit `--endpoints-default` choice,
//! and the typed readiness validation is the single authority for what
//! counts as settled.
//!
//! All config mutation flows through the `degenbot-config` writer (nothing
//! else in the workspace edits a config.toml programmatically), and every
//! write is mirrored through the loader so a shadowing env var is reported
//! rather than silently masking the file.

use std::path::Path;

use degenbot_config::readiness::StrategyArm;
use degenbot_config::writer::{write_key_with_env, WriteOutcome};
use degenbot_config::{strategy_readiness, SCHEMA};

use crate::context::CliContext;
use crate::error::CliError;
use crate::prompt::PromptPlan;
use crate::report::StrategyReport;

/// One strategy arm — the per-ecosystem selection surface. Settlement plus the
/// two per-ecosystem pending-transaction backruns (ADR-055 D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyFacet {
    /// The settled-block strategy (settlement arbitrage).
    Settlement,
    /// The MEVBlocker-ecosystem pending-transaction strategy.
    MevblockerBackrun,
    /// The public-mempool pending-transaction strategy.
    TxpoolBackrun,
}

impl StrategyFacet {
    pub const ALL: [Self; 3] = [
        Self::Settlement,
        Self::MevblockerBackrun,
        Self::TxpoolBackrun,
    ];

    /// The canonical lowercase spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Settlement => "settlement",
            Self::MevblockerBackrun => "mevblocker_backrun",
            Self::TxpoolBackrun => "txpool_backrun",
        }
    }

    /// The reaction kind this facet implements (ADR-055 D1).
    #[must_use]
    pub const fn trigger_kind(self) -> &'static str {
        match self {
            Self::Settlement => "settled-block",
            Self::MevblockerBackrun | Self::TxpoolBackrun => "pending-transaction",
        }
    }

    #[must_use]
    pub const fn config_section(self) -> &'static str {
        match self {
            Self::Settlement => "strategy.settlement",
            Self::MevblockerBackrun => "strategy.mevblocker_backrun",
            Self::TxpoolBackrun => "strategy.txpool_backrun",
        }
    }

    #[must_use]
    pub fn activation_key(self) -> &'static degenbot_config::KeyDecl {
        facet_key(self.config_section(), "active")
    }

    #[must_use]
    pub fn endpoints_key(self) -> &'static degenbot_config::KeyDecl {
        facet_key(self.config_section(), "endpoints")
    }

    /// The pinned default endpoint set `--endpoints-default` stamps into
    /// the facet's `endpoints` list at activation time.
    #[must_use]
    pub fn default_endpoint_set(self) -> Vec<String> {
        let urls: &[&str] = match self {
            Self::Settlement => degenbot_config::SETTLEMENT_DEFAULT_ENDPOINTS,
            Self::MevblockerBackrun => {
                std::slice::from_ref(&degenbot_config::DEFAULT_BACKRUN_STREAM_URL)
            }
            Self::TxpoolBackrun => degenbot_config::DEFAULT_TXPOOL_BACKRUN_RELAYS,
        };
        urls.iter().map(|url| (*url).to_string()).collect()
    }

    /// Parse a facet selector case-insensitively.
    ///
    /// # Errors
    ///
    /// [`CliError::InvalidArgument`] naming the accepted spellings.
    #[expect(clippy::result_large_err)]
    pub fn parse(raw: &str) -> Result<Self, CliError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "settlement" => Ok(Self::Settlement),
            "mevblocker_backrun" => Ok(Self::MevblockerBackrun),
            "txpool_backrun" => Ok(Self::TxpoolBackrun),
            other => Err(CliError::InvalidArgument(format!(
                "unknown strategy facet {other:?} (expected one of: settlement \
                 mevblocker_backrun txpool_backrun)"
            ))),
        }
    }
}

/// Lookup a schema key by dotted section + field.
///
/// # Panics
///
/// Panics when the facet's declared section carries no such field; callers
/// pair a facet's own section with one of its declared fields.
#[expect(clippy::panic)] // both the section and the field are schema-registry facts
fn facet_key(section: &str, field: &str) -> &'static degenbot_config::KeyDecl {
    SCHEMA
        .iter()
        .find(|k| k.section == section && k.field == field)
        .unwrap_or_else(|| panic!("{section}.{field} must be declared"))
}

/// A console descriptor entry for one strategy facet: the typed data the
/// `list`/`show` arms render. The declared keys come straight from `SCHEMA`
/// (the one declaration site), so the descriptor cannot drift from the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategyFacetDescriptor {
    pub facet: StrategyFacet,
    pub config_section: &'static str,
    pub trigger_kind: &'static str,
    /// The declared config fields under this facet, sourced from the schema
    /// registry.
    pub fields: Vec<&'static str>,
    /// The declared `DEGENBOT_*` env names under this facet, sourced from the
    /// schema registry.
    pub envs: Vec<&'static str>,
}

#[must_use]
pub fn descriptor(facet: StrategyFacet) -> StrategyFacetDescriptor {
    let section = facet.config_section();
    let mut fields = Vec::new();
    let mut envs = Vec::new();
    for key in SCHEMA {
        if key.section == section {
            fields.push(key.field);
            envs.push(key.env);
        }
    }
    StrategyFacetDescriptor {
        facet,
        config_section: section,
        trigger_kind: facet.trigger_kind(),
        fields,
        envs,
    }
}

#[must_use]
pub fn descriptors() -> Vec<StrategyFacetDescriptor> {
    StrategyFacet::ALL.into_iter().map(descriptor).collect()
}

/// The endpoint posture one facet renders for `show`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSummary {
    /// The facet is dormant.
    Inactive,
    /// The facet is active but no endpoint choice is recorded.
    Unset,
    /// The explicit default choice, resolved.
    Default(Vec<String>),
    /// The operator's endpoint set, resolved.
    Explicit(Vec<String>),
    /// The facet is active but its endpoint readiness refused, with the
    /// readiness error carried verbatim so `show` can name why it will not boot.
    Unresolved(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrategyCommand {
    List,
    Show {
        facet: StrategyFacet,
    },
    /// `strategy activate <facet>`: activate the facet and settle its endpoint
    /// posture (`--endpoints <csv>` or `--endpoints-default`, exactly one;
    /// neither is allowed only when the facet already carries a settled
    /// choice).
    Activate {
        facet: StrategyFacet,
        /// The explicit endpoint set (comma-separated).
        endpoints: Option<String>,
        /// Adopt the pinned default endpoint set as the facet's endpoints.
        endpoints_default: bool,
    },
    /// `strategy deactivate <facet>`: deactivate the facet; its recorded
    /// endpoint choice stays put for a later re-activation.
    Deactivate {
        facet: StrategyFacet,
    },
    /// `strategy set <facet> <key> <value>`: write one declared facet key.
    Set {
        facet: StrategyFacet,
        key: String,
        value: String,
    },
    /// `strategy default <facet> <key>`: drop one key's override so the
    /// declared schema default applies again.
    Default {
        facet: StrategyFacet,
        key: String,
    },
}

impl StrategyCommand {
    /// No strategy arm prompts: writes are config-only and reversible.
    #[must_use]
    pub const fn prompt_plan(&self, _ctx: &CliContext<'_>) -> PromptPlan {
        PromptPlan::None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationOutcome {
    /// The write took effect.
    Applied,
    /// The write landed in the file but the env layer will shadow it at load
    /// time (the rendered line says so loudly).
    Shadowed {
        /// The env var name holding the shadowing value (for a `str_map`
        /// entry, the family prefix plus the entry key).
        env: String,
    },
}

impl From<WriteOutcome> for MutationOutcome {
    fn from(outcome: WriteOutcome) -> Self {
        match outcome {
            WriteOutcome::Written => Self::Applied,
            WriteOutcome::Shadowed { env } => Self::Shadowed { env },
        }
    }
}

/// Execute a `strategy` command.
///
/// # Errors
///
/// [`CliError`] for an unsettled activation, an off-allowlist endpoint, an
/// unknown or facet-foreign key, or a config read/write failure.
#[expect(clippy::result_large_err)]
pub(crate) fn execute(
    command: &StrategyCommand,
    ctx: &CliContext<'_>,
    _prompter: &dyn crate::prompt::Prompter,
) -> Result<StrategyReport, CliError> {
    match command {
        StrategyCommand::List => Ok(StrategyReport::Listed {
            rows: descriptors(),
        }),
        StrategyCommand::Show { facet } => {
            let file = ctx.resolve_config_file()?;
            let loaded = load(&file, ctx)?;
            let readiness = strategy_readiness(&loaded.config);
            let summary = endpoint_summary(*facet, &loaded.config, &readiness);
            Ok(StrategyReport::Shown {
                descriptor: descriptor(*facet),
                activation: Some(summary),
            })
        }
        StrategyCommand::Activate {
            facet,
            endpoints,
            endpoints_default,
        } => {
            let file = ctx.resolve_config_file()?;
            activate(*facet, endpoints.as_ref(), *endpoints_default, &file, ctx)
        }
        StrategyCommand::Deactivate { facet } => {
            let file = ctx.resolve_config_file()?;
            let outcome = write_key_with_env(&file, facet.activation_key(), "false", ctx.env())
                .map_err(|error| strategy_write_error(&error))?
                .into();
            Ok(StrategyReport::Deactivated {
                facet: *facet,
                outcome,
            })
        }
        StrategyCommand::Set { facet, key, value } => {
            let file = ctx.resolve_config_file()?;
            let key = facet_lookup(*facet, key)?;
            let outcome = write_key_with_env(&file, key, value, ctx.env())
                .map_err(|error| strategy_write_error(&error))?
                .into();
            Ok(StrategyReport::Set {
                facet: *facet,
                key: key.field,
                outcome,
            })
        }
        StrategyCommand::Default { facet, key } => {
            let file = ctx.resolve_config_file()?;
            let key = facet_lookup(*facet, key)?;
            let loaded = load(&file, ctx)?;
            if loaded.source_of(key.env) != Some(degenbot_config::loader::Source::File) {
                return Err(CliError::InvalidArgument(format!(
                    "{} has no file override to remove (its present value is default or env)",
                    key.toml_path
                )));
            }
            degenbot_config::writer::remove_key(&file, key)
                .map_err(|error| strategy_write_error(&error))?;
            Ok(StrategyReport::Defaulted {
                facet: *facet,
                key: key.field,
            })
        }
    }
}

/// Resolve one facet's endpoint summary for `show`.
fn endpoint_summary(
    facet: StrategyFacet,
    cfg: &degenbot_config::schema::BotConfig,
    readiness: &Result<degenbot_config::StrategyReadiness, degenbot_config::StrategyReadinessError>,
) -> EndpointSummary {
    let active = match facet {
        StrategyFacet::Settlement => cfg.strategy.settlement.active,
        StrategyFacet::MevblockerBackrun => cfg.strategy.mevblocker_backrun.active,
        StrategyFacet::TxpoolBackrun => cfg.strategy.txpool_backrun.active,
    };
    if !active {
        return EndpointSummary::Inactive;
    }
    match readiness {
        Ok(readiness) => {
            let arm = match facet {
                StrategyFacet::Settlement => &readiness.settlement,
                StrategyFacet::MevblockerBackrun => &readiness.mevblocker_backrun,
                StrategyFacet::TxpoolBackrun => &readiness.txpool_backrun,
            };
            match arm {
                StrategyArm::Active(urls) => {
                    // Report provenance: an endpoints list that equals the
                    // pinned default set reads as "pinned default",
                    // anything else as the operator's own set.
                    if *urls == facet.default_endpoint_set() {
                        EndpointSummary::Default(urls.clone())
                    } else {
                        EndpointSummary::Explicit(urls.clone())
                    }
                }
                StrategyArm::Inactive => EndpointSummary::Unset,
            }
        }
        Err(error) => EndpointSummary::Unresolved(error.to_string()),
    }
}

/// Load the file-backed config through the standard loader (env included).
#[expect(clippy::result_large_err)]
fn load(file: &Path, ctx: &CliContext<'_>) -> Result<degenbot_config::LoadedConfig, CliError> {
    ctx.load_bot_config_at(file)
}

/// The activate arm: settle the posture THEN set `active` (an activation can
/// never leave the config in a state the readiness gate would refuse).
#[expect(clippy::result_large_err)]
fn activate(
    facet: StrategyFacet,
    endpoints: Option<&String>,
    endpoints_default: bool,
    file: &Path,
    ctx: &CliContext<'_>,
) -> Result<StrategyReport, CliError> {
    if endpoints.is_some() && endpoints_default {
        return Err(CliError::InvalidArgument(format!(
            "strategy {}: choose exactly one of --endpoints and --endpoints-default",
            facet.as_str()
        )));
    }
    // `--endpoints-default` resolves to the pinned set and takes the same
    // single write path: the persisted `endpoints` list IS the posture (no
    // denormalized marker key to keep in step with it).
    let stamped = endpoints_default.then(|| facet.default_endpoint_set().join(","));
    let chosen = endpoints.cloned().or(stamped);
    let loaded = load(file, ctx)?;
    let already_settled = facet_has_settled_choice(facet, &loaded.config);
    if chosen.is_none() && !already_settled {
        return Err(CliError::InvalidArgument(format!(
            "activating strategy {} requires an endpoint choice: pass exactly one of \
             --endpoints <urls> or --endpoints-default",
            facet.as_str()
        )));
    }

    // The write plan applied to an in-memory candidate first: readiness over
    // the candidate refuses an activation the boot would later reject (an
    // off-allowlist endpoint), so a refused command leaves the file untouched.
    let mut candidate = loaded.config.clone();
    if let Some(urls) = &chosen {
        candidate
            .assign(
                facet.endpoints_key().section,
                facet.endpoints_key().field,
                urls,
            )
            .map_err(CliError::InvalidArgument)?;
    }
    let activation = facet.activation_key();
    candidate
        .assign(activation.section, activation.field, "true")
        .map_err(CliError::InvalidArgument)?;
    let readiness = strategy_readiness(&candidate)
        .map_err(|error| CliError::InvalidArgument(error.to_string()))?;
    let arm = match facet {
        StrategyFacet::Settlement => &readiness.settlement,
        StrategyFacet::MevblockerBackrun => &readiness.mevblocker_backrun,
        StrategyFacet::TxpoolBackrun => &readiness.txpool_backrun,
    };
    let StrategyArm::Active(urls) = arm else {
        return Err(CliError::InvalidArgument(format!(
            "strategy {} did not settle to an active arm: this is a CLI bug",
            facet.as_str()
        )));
    };

    // Only now touch the file, and only through the all-or-nothing pair
    // writer: a failure on the second key restores the bytes the first write
    // replaced, so a refused command leaves the file untouched.
    let outcome = write_activation_pair(
        file,
        facet.endpoints_key(),
        chosen.as_deref(),
        facet.activation_key(),
        ctx.env(),
    )?;

    let summary = if endpoints_default {
        EndpointSummary::Default(urls.clone())
    } else {
        EndpointSummary::Explicit(urls.clone())
    };
    Ok(StrategyReport::Activated {
        facet,
        summary,
        outcome,
    })
}

/// Write the optional endpoints key and the required activation key as one
/// command-level transaction: snapshot the file, apply each write through the
/// one config writer, and restore the snapshot if the second write fails.
#[expect(clippy::result_large_err)]
fn write_activation_pair(
    file: &Path,
    endpoints_key: &'static degenbot_config::KeyDecl,
    endpoints: Option<&str>,
    activation_key: &'static degenbot_config::KeyDecl,
    env: &dyn degenbot_config::loader::EnvVars,
) -> Result<MutationOutcome, CliError> {
    let prior = match std::fs::read(file) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(CliError::Io(error)),
    };
    let mut outcome = MutationOutcome::Applied;
    if let Some(urls) = endpoints {
        outcome = write_key_with_env(file, endpoints_key, urls, env)
            .map_err(|error| strategy_write_error(&error))?
            .into();
    }
    match write_key_with_env(file, activation_key, "true", env) {
        Ok(activation) => {
            let activation_outcome: MutationOutcome = activation.into();
            Ok(if matches!(outcome, MutationOutcome::Applied) {
                activation_outcome
            } else {
                outcome
            })
        }
        Err(error) => {
            let restore = match prior {
                Some(bytes) => std::fs::write(file, bytes).map_err(CliError::Io),
                None => match std::fs::remove_file(file) {
                    Ok(()) => Ok(()),
                    Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(())
                    }
                    Err(remove_error) => Err(CliError::Io(remove_error)),
                },
            };
            if let Err(restore_error) = restore {
                return Err(CliError::InvalidArgument(format!(
                    "strategy activation write failed: {error}; restoring the previous \
                     config also failed: {restore_error}"
                )));
            }
            Err(strategy_write_error(&error))
        }
    }
}

/// Whether the loaded config already settles this facet's endpoint choice.
fn facet_has_settled_choice(
    facet: StrategyFacet,
    cfg: &degenbot_config::schema::BotConfig,
) -> bool {
    let endpoints = match facet {
        StrategyFacet::Settlement => cfg.strategy.settlement.endpoints.as_deref(),
        StrategyFacet::MevblockerBackrun => cfg.strategy.mevblocker_backrun.endpoints.as_deref(),
        StrategyFacet::TxpoolBackrun => cfg.strategy.txpool_backrun.endpoints.as_deref(),
    };
    endpoints.is_some_and(|raw| raw.split(',').any(|s| !s.trim().is_empty()))
}

/// Resolve a `set`/`default` key against the facet's declared section.
#[expect(clippy::result_large_err)]
fn facet_lookup(
    facet: StrategyFacet,
    key: &str,
) -> Result<&'static degenbot_config::KeyDecl, CliError> {
    let matched = SCHEMA
        .iter()
        .find(|k| k.section == facet.config_section() && k.field == key);
    let Some(key) = matched else {
        let declared = descriptor(facet).fields.clone().join(", ");
        return Err(CliError::InvalidArgument(format!(
            "unknown key {key:?} on facet {} (declared: {declared})",
            facet.config_section()
        )));
    };
    // The activation, endpoint, and default keys carry CLI verbs of their own;
    // routing them through `set`/`default` bypasses the readiness gates.
    if matches!(key.field, "active" | "endpoints") {
        return Err(CliError::InvalidArgument(format!(
            "key {key:?} is owned by `strategy activate`; use the activate verb \
             (or --endpoints / --endpoints-default) instead"
        )));
    }
    Ok(key)
}

fn strategy_write_error(error: &degenbot_config::ConfigError) -> CliError {
    CliError::InvalidArgument(error.to_string())
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "unit tests: a malformed fixture must fail the test loudly"
)]
mod tests {
    use super::*;
    use crate::report::StrategyReport;
    use degenbot_config::{BotConfigLoader, MapEnv, SECTION_PATHS};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    struct NoPrompt;
    impl crate::prompt::Prompter for NoPrompt {
        fn confirm(&self, _message: &str, default: bool) -> bool {
            default
        }
    }

    fn test_file(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix(&format!("strategy-cli-{name}-"))
            .tempdir()
            .expect("the test temp directory creates");
        let file = dir.path().join("config.toml");
        (dir, file)
    }

    fn empty_env() -> MapEnv {
        MapEnv::new(BTreeMap::new())
    }

    fn ctx_at<'e>(env: &'e MapEnv, file: &Path) -> CliContext<'e> {
        let path = file.to_string_lossy().into_owned();
        CliContext::new(env).with_config(path)
    }

    #[test]
    fn facets_name_their_typed_sections_and_trigger_kinds() {
        for descriptor in descriptors() {
            assert!(
                SECTION_PATHS.contains(&descriptor.config_section),
                "{} must be a declared schema section",
                descriptor.config_section
            );
        }
    }

    #[test]
    fn facet_descriptors_mirror_their_schema_keys() {
        for descriptor in descriptors() {
            let expected_fields: Vec<&str> = SCHEMA
                .iter()
                .filter(|key| key.section == descriptor.config_section)
                .map(|key| key.field)
                .collect();
            assert_eq!(descriptor.fields, expected_fields);
            let expected_envs: Vec<&str> = SCHEMA
                .iter()
                .filter(|key| key.section == descriptor.config_section)
                .map(|key| key.env)
                .collect();
            assert_eq!(descriptor.envs, expected_envs);
        }
        assert!(
            !descriptor(StrategyFacet::Settlement).fields.is_empty(),
            "strategy.settlement declares its keys"
        );
    }

    #[test]
    fn facet_selector_parses_case_insensitively_and_refuses_unknown() {
        assert_eq!(
            StrategyFacet::parse("Settlement").unwrap(),
            StrategyFacet::Settlement
        );
        assert_eq!(
            StrategyFacet::parse("  mevblocker_backrun ").unwrap(),
            StrategyFacet::MevblockerBackrun
        );
        assert_eq!(
            StrategyFacet::parse("txpool_backrun").unwrap(),
            StrategyFacet::TxpoolBackrun
        );
        assert!(
            StrategyFacet::parse("backrun").is_err(),
            "the retired single backrun spelling must not resolve"
        );
        assert!(StrategyFacet::parse("sandwich").is_err());
    }

    #[test]
    fn both_backrun_facets_activate_independently() {
        let (_dir, file) = test_file("activate-both-backruns");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate mevblocker");
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::TxpoolBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate peer");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("config loads");
        assert!(loaded.config.strategy.mevblocker_backrun.active);
        assert!(loaded.config.strategy.txpool_backrun.active);
        assert_eq!(
            loaded.config.strategy.txpool_backrun.endpoints.as_deref(),
            Some(
                degenbot_config::DEFAULT_TXPOOL_BACKRUN_RELAYS
                    .join(",")
                    .as_str()
            )
        );
    }

    // ── list / show ──

    #[test]
    fn list_reports_every_facet() {
        let env = empty_env();
        let ctx = CliContext::new(&env);
        let report = execute(&StrategyCommand::List, &ctx, &NoPrompt).expect("list executes");
        let StrategyReport::Listed { rows } = report else {
            panic!("list must produce Listed");
        };
        assert_eq!(rows.len(), StrategyFacet::ALL.len());
    }

    #[test]
    fn show_reports_activation_and_posture() {
        let (_dir, file) = test_file("show");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        // Activate with the default posture first: show then renders it.
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate executes");
        let report = execute(
            &StrategyCommand::Show {
                facet: StrategyFacet::MevblockerBackrun,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("show executes");
        let StrategyReport::Shown {
            activation: Some(summary),
            ..
        } = report
        else {
            panic!("show must produce Shown with activation");
        };
        assert_eq!(
            summary,
            EndpointSummary::Default(vec![degenbot_config::DEFAULT_BACKRUN_STREAM_URL.to_string()])
        );
    }

    // ── activate ──

    #[test]
    fn activate_with_endpoints_default_stamps_the_pinned_set_and_active() {
        let (_dir, file) = test_file("activate-default");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate executes");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("written config loads");
        assert!(loaded.config.strategy.mevblocker_backrun.active);
        assert_eq!(
            loaded
                .config
                .strategy
                .mevblocker_backrun
                .endpoints
                .as_deref(),
            Some(degenbot_config::DEFAULT_BACKRUN_STREAM_URL),
            "the pinned default must be stamped into the persisted list"
        );
    }

    #[test]
    fn activate_with_explicit_endpoints_writes_them() {
        let (_dir, file) = test_file("activate-explicit");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::Settlement,
                endpoints: Some("https://rpc.mevblocker.io/noreverts".to_string()),
                endpoints_default: false,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate executes");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("written config loads");
        assert!(loaded.config.strategy.settlement.active);
        assert_eq!(
            loaded.config.strategy.settlement.endpoints.as_deref(),
            Some("https://rpc.mevblocker.io/noreverts")
        );
    }

    #[test]
    fn a_refused_activation_leaves_no_file_residue() {
        let (_dir, file) = test_file("activate-atomic");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        let error = execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::Settlement,
                endpoints: Some("https://rpc.mevblocker.io/fast".to_string()),
                endpoints_default: false,
            },
            &ctx,
            &NoPrompt,
        )
        .expect_err("off-allowlist activation must refuse");
        assert!(
            error.message().contains("SETTLEMENT_DEFAULT_ENDPOINTS"),
            "{}",
            error.message()
        );
        assert!(
            !file.exists(),
            "a refused activation must not create or touch the config file"
        );
    }

    #[test]
    fn activate_without_a_choice_refuses_naming_both_flags() {
        let (_dir, file) = test_file("activate-nochoice");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        let error = execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::Settlement,
                endpoints: None,
                endpoints_default: false,
            },
            &ctx,
            &NoPrompt,
        )
        .expect_err("unsettled activation must refuse");
        let message = error.message();
        assert!(message.contains("--endpoints"), "{message}");
        assert!(message.contains("--endpoints-default"), "{message}");
        // Nothing was written.
        assert!(!file.exists() || std::fs::read_to_string(&file).expect("read").is_empty());
    }

    #[test]
    fn activate_with_both_choices_refuses() {
        let (_dir, file) = test_file("activate-both");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        let error = execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: Some("wss://searchers.example".to_string()),
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect_err("both choices must refuse");
        assert!(
            error.message().contains("exactly one"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn activate_refuses_off_allowlist_settlement_endpoints_at_write_time() {
        let (_dir, file) = test_file("activate-offallowlist");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        let error = execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::Settlement,
                endpoints: Some("https://rpc.mevblocker.io/fast".to_string()),
                endpoints_default: false,
            },
            &ctx,
            &NoPrompt,
        )
        .expect_err("off-allowlist endpoints must refuse at write time");
        assert!(
            error.message().contains("SETTLEMENT_DEFAULT_ENDPOINTS"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn reactivating_with_a_new_choice_overwrites_the_old() {
        let (_dir, file) = test_file("activate-rewrite");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: Some("wss://searchers.example".to_string()),
                endpoints_default: false,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("initial activate");
        // Flip to the default posture: the explicit key must drop away.
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("re-activation executes");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("config loads");
        assert!(loaded.config.strategy.mevblocker_backrun.active);
        assert_eq!(
            loaded
                .config
                .strategy
                .mevblocker_backrun
                .endpoints
                .as_deref(),
            Some(degenbot_config::DEFAULT_BACKRUN_STREAM_URL),
            "the default re-activation must restamp the pinned list"
        );
    }

    #[test]
    fn activate_reports_an_env_shadow_loudly() {
        let (_dir, file) = test_file("activate-shadowed");
        let env = MapEnv::new(BTreeMap::from([(
            "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_ACTIVE".to_string(),
            "false".to_string(),
        )]));
        let ctx = ctx_at(&env, &file);
        let report = execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::MevblockerBackrun,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate executes");
        let StrategyReport::Activated {
            outcome: MutationOutcome::Shadowed { env },
            ..
        } = report
        else {
            panic!("the shadow must reach the report");
        };
        assert_eq!(env, "DEGENBOT_STRATEGY_MEVBLOCKER_BACKRUN_ACTIVE");
    }

    /// A failure on the activation write restores the bytes the endpoints
    /// write replaced, so a refused command leaves the file byte-identical.
    #[test]
    fn a_failed_second_write_restores_the_original_config_bytes() {
        let (_dir, file) = test_file("activate-rollback");
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("test config directory");
        }
        let original = b"[strategy.mevblocker_backrun]\nactive = false\n";
        std::fs::write(&file, original).expect("seed config");
        let env = empty_env();
        let invalid_activation_key = SCHEMA
            .iter()
            .find(|key| key.toml_path == "session.chain_id")
            .expect("session.chain_id is declared");
        let error = write_activation_pair(
            &file,
            StrategyFacet::MevblockerBackrun.endpoints_key(),
            Some("wss://searchers.example"),
            invalid_activation_key,
            &env,
        )
        .expect_err("the invalid activation write must refuse");
        assert_ne!(error.message(), "");
        assert_eq!(
            std::fs::read(&file).expect("config readable"),
            original,
            "the rolled-back file keeps its pre-command bytes"
        );
    }

    #[test]
    fn deactivate_leaves_the_recorded_choice_alone() {
        let (_dir, file) = test_file("deactivate");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Activate {
                facet: StrategyFacet::Settlement,
                endpoints: None,
                endpoints_default: true,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("activate");
        execute(
            &StrategyCommand::Deactivate {
                facet: StrategyFacet::Settlement,
            },
            &ctx,
            &NoPrompt,
        )
        .expect("deactivate");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("config loads");
        assert!(!loaded.config.strategy.settlement.active);
        assert_eq!(
            loaded.config.strategy.settlement.endpoints.as_deref(),
            Some(
                degenbot_config::SETTLEMENT_DEFAULT_ENDPOINTS
                    .join(",")
                    .as_str()
            ),
            "deactivation keeps the recorded endpoint set for re-activation"
        );
    }

    // ── set / default / remove ──

    #[test]
    fn set_writes_a_typed_override_and_default_restores_it() {
        let (_dir, file) = test_file("set-default");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        execute(
            &StrategyCommand::Set {
                facet: StrategyFacet::MevblockerBackrun,
                key: "priority_fee_gwei".to_string(),
                value: "7".to_string(),
            },
            &ctx,
            &NoPrompt,
        )
        .expect("set executes");
        let loaded = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("config loads");
        assert_eq!(
            loaded.config.strategy.mevblocker_backrun.priority_fee_gwei,
            7
        );

        execute(
            &StrategyCommand::Default {
                facet: StrategyFacet::MevblockerBackrun,
                key: "priority_fee_gwei".to_string(),
            },
            &ctx,
            &NoPrompt,
        )
        .expect("default executes");
        let restored = BotConfigLoader::new()
            .with_config_path(&file)
            .without_env()
            .load()
            .expect("config loads");
        assert_eq!(
            restored
                .config
                .strategy
                .mevblocker_backrun
                .priority_fee_gwei,
            2
        );
    }

    #[test]
    fn set_refuses_unknown_and_activation_owned_keys() {
        let (_dir, file) = test_file("set-refuse");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        for (key, expectation) in [
            ("no_such_key", "declared"),
            ("log_stderr", "declared"),
            ("active", "activate verb"),
            ("endpoints", "activate verb"),
        ] {
            let error = execute(
                &StrategyCommand::Set {
                    facet: StrategyFacet::MevblockerBackrun,
                    key: key.to_string(),
                    value: "1".to_string(),
                },
                &ctx,
                &NoPrompt,
            )
            .expect_err("key must refuse");
            assert!(
                error.message().contains(expectation),
                "{key}: {}",
                error.message()
            );
        }
    }

    #[test]
    fn default_refuses_when_no_override_is_present() {
        let (_dir, file) = test_file("default-noop");
        let env = empty_env();
        let ctx = ctx_at(&env, &file);
        let error = execute(
            &StrategyCommand::Default {
                facet: StrategyFacet::MevblockerBackrun,
                key: "priority_fee_gwei".to_string(),
            },
            &ctx,
            &NoPrompt,
        )
        .expect_err("no-op default must refuse");
        assert!(
            error.message().contains("no file override"),
            "{}",
            error.message()
        );
    }

    /// A readiness refusal on an active facet is carried as its own summary so
    /// `show` names why the facet will not boot instead of reporting it UNSET.
    #[test]
    fn a_readiness_refusal_is_not_reported_as_unset() {
        let mut cfg = degenbot_config::schema::BotConfig::default();
        cfg.strategy.settlement.active = true;
        let readiness = Err(degenbot_config::StrategyReadinessError::UnsetEndpoints {
            facet: "settlement",
        });
        let summary = endpoint_summary(StrategyFacet::Settlement, &cfg, &readiness);
        match summary {
            EndpointSummary::Unresolved(reason) => {
                assert!(reason.contains("endpoint set is empty"), "{reason}");
            }
            other => panic!("expected Unresolved, got {other:?}"),
        }
    }
}
