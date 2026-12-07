//! The solve tree's runtime refinement stances are operator inputs, not
//! literals pinned in code: each names one `solve.*` schema key, so the
//! production stance can move without a rebuild.

use std::path::PathBuf;

use degenbot_config::{BotConfigLoader, MapEnv, Source};

fn temp_toml(name: &str, body: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "degenbot-config-solve-stances-{}-{name}.toml",
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&path, body) {
        unreachable!("temp toml write failed: {e}");
    }
    path
}

fn map_env(pairs: &[(&str, &str)]) -> Box<dyn degenbot_config::EnvVars> {
    Box::new(MapEnv::new(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    ))
}

fn must_ok(loader: &BotConfigLoader) -> degenbot_config::LoadedConfig {
    match loader.load() {
        Ok(catalog) => catalog,
        Err(e) => unreachable!("load constructed to succeed: {e}"),
    }
}

const STANCES: [(&str, &str); 3] = [
    (
        "walk_refine_model_anchor",
        "DEGENBOT_WALK_REFINE_MODEL_ANCHOR",
    ),
    (
        "walk_tangent_sample_by_mass",
        "DEGENBOT_WALK_TANGENT_SAMPLE_BY_MASS",
    ),
    (
        "walk_envelope_pruned_refine",
        "DEGENBOT_WALK_ENVELOPE_PRUNED_REFINE",
    ),
];

#[test]
fn solve_refinement_stances_come_from_config() {
    let path = temp_toml(
        "file",
        "[solve]\nwalk_refine_model_anchor = true\nwalk_tangent_sample_by_mass = true\nwalk_envelope_pruned_refine = false\n",
    );
    let loaded = must_ok(&BotConfigLoader::new().without_env().with_config_path(&path));
    assert!(loaded.config.solve.walk_refine_model_anchor);
    assert!(loaded.config.solve.walk_tangent_sample_by_mass);
    assert!(!loaded.config.solve.walk_envelope_pruned_refine);
    for (key, env) in STANCES {
        assert_eq!(
            loaded.source_of(env),
            Some(Source::File),
            "solve.{key} is a file key"
        );
    }
    if std::fs::remove_file(&path).is_err() {}
}

#[test]
fn solve_refinement_stances_default_to_the_measured_production_stance() {
    let loaded = must_ok(&BotConfigLoader::new().without_env());
    assert!(
        !loaded.config.solve.walk_refine_model_anchor,
        "model-anchor refinement is opt-in"
    );
    assert!(
        !loaded.config.solve.walk_tangent_sample_by_mass,
        "mass-weighted sampling is opt-in"
    );
    assert!(
        loaded.config.solve.walk_envelope_pruned_refine,
        "envelope pruning is the production stance"
    );
    for (key, env) in STANCES {
        assert_eq!(
            loaded.source_of(env),
            Some(Source::Default),
            "solve.{key} declares a default"
        );
    }
}

#[test]
fn solve_refinement_stances_read_the_env_layer() {
    let loaded = must_ok(&BotConfigLoader::new().with_env(map_env(&[
        ("DEGENBOT_WALK_REFINE_MODEL_ANCHOR", "1"),
        ("DEGENBOT_WALK_ENVELOPE_PRUNED_REFINE", "off"),
    ])));
    assert!(loaded.config.solve.walk_refine_model_anchor);
    assert!(!loaded.config.solve.walk_envelope_pruned_refine);
    assert_eq!(
        loaded.source_of("DEGENBOT_WALK_REFINE_MODEL_ANCHOR"),
        Some(Source::Env)
    );
}

#[test]
fn every_solve_runtime_stance_is_a_schema_key() {
    for (key, env) in STANCES {
        let toml_path = format!("solve.{key}");
        let found: Vec<_> = degenbot_config::SCHEMA
            .iter()
            .filter(|k| k.toml_path == toml_path)
            .collect();
        assert!(
            !found.is_empty(),
            "solve runtime stance {toml_path} is not a schema key"
        );
        assert_eq!(found[0].env, env, "{toml_path} env name");
    }
}
