//! ADR-062 D1/D2/D4: one operator file, four layers, one endpoint list.
//!
//! nodes.endpoints is a declared typed key, so the file layer and the
//! `DEGENBOT_RPC_CHAINID_<id>` env family are the SAME code path, and every chain
//! keeps the layer that supplied its list.

use std::collections::BTreeMap;
use std::path::PathBuf;

use degenbot_config::{BotConfigLoader, LoadedConfig, MapEnv, Source};

fn temp_toml(name: &str, body: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "degenbot-config-node-layers-{}-{name}.toml",
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&path, body) {
        unreachable!("temp toml write failed: {e}");
    }
    path
}

fn cleanup(path: &PathBuf) {
    if std::fs::remove_file(path).is_err() {}
}

fn must_ok(from: &BotConfigLoader) -> LoadedConfig {
    match from.load() {
        Ok(loaded) => loaded,
        Err(e) => unreachable!("load must succeed, refused with: {e}"),
    }
}

fn must_problems(loader: &BotConfigLoader) -> Vec<String> {
    match loader.load() {
        Ok(_) => unreachable!("load constructed to fail"),
        Err(err) => err.problems,
    }
}

fn map_env(pairs: &[(&str, &str)]) -> Box<dyn degenbot_config::EnvVars> {
    Box::new(MapEnv::new(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect::<BTreeMap<_, _>>(),
    ))
}

fn entries(loaded: &LoadedConfig, chain: &str) -> Vec<String> {
    loaded
        .config
        .nodes
        .endpoints
        .as_ref()
        .and_then(|lists| lists.get(chain))
        .cloned()
        .unwrap_or_default()
}

#[test]
fn a_file_list_keeps_its_declaration_order_and_file_provenance() {
    let path = temp_toml(
        "file-list",
        concat!(
            "[nodes.endpoints]\n",
            "1 = [\"https://a.example/rpc\", \"wss://b.example/rpc\"]\n",
            "8453 = [\"ipc:///run/base.ipc\"]\n",
        ),
    );
    let loaded = must_ok(&BotConfigLoader::new().without_env().with_config_path(&path));
    cleanup(&path);

    assert_eq!(
        entries(&loaded, "1"),
        vec![
            "https://a.example/rpc".to_string(),
            "wss://b.example/rpc".to_string()
        ],
        "a TOML array is already ordered"
    );
    assert_eq!(
        entries(&loaded, "8453"),
        vec!["ipc:///run/base.ipc".to_string()]
    );
    assert_eq!(
        loaded.entry_source_of(degenbot_config::RPC_ENV_PREFIX, "1"),
        Some(Source::File)
    );
}

#[test]
fn an_env_list_replaces_one_chains_list_and_leaves_the_others() {
    let path = temp_toml(
        "env-replace",
        concat!(
            "[nodes.endpoints]\n",
            "1 = [\"https://file.example/rpc\"]\n",
            "8453 = [\"https://base.example/rpc\"]\n",
        ),
    );
    let loaded = must_ok(
        &BotConfigLoader::new()
            .with_env(map_env(&[(
                "DEGENBOT_RPC_CHAINID_1",
                "ws://env.example/rpc,https://env.example/rpc",
            )]))
            .with_config_path(&path),
    );
    cleanup(&path);

    assert_eq!(
        entries(&loaded, "1"),
        vec![
            "ws://env.example/rpc".to_string(),
            "https://env.example/rpc".to_string()
        ],
        "the env list replaces the chain's file list wholesale"
    );
    assert_eq!(
        entries(&loaded, "8453"),
        vec!["https://base.example/rpc".to_string()],
        "a chain the export does not name keeps its file entry"
    );
    assert_eq!(
        loaded.entry_source_of(degenbot_config::RPC_ENV_PREFIX, "1"),
        Some(Source::Env)
    );
    assert_eq!(
        loaded.entry_source_of(degenbot_config::RPC_ENV_PREFIX, "8453"),
        Some(Source::File)
    );
}

#[test]
fn a_blank_env_list_supplies_nothing() {
    let path = temp_toml(
        "env-blank",
        "[nodes.endpoints]\n1 = [\"https://file.example/rpc\"]\n",
    );
    let loaded = must_ok(
        &BotConfigLoader::new()
            .with_env(map_env(&[("DEGENBOT_RPC_CHAINID_1", "")]))
            .with_config_path(&path),
    );
    cleanup(&path);

    assert_eq!(
        entries(&loaded, "1"),
        vec!["https://file.example/rpc".to_string()]
    );
    assert_eq!(
        loaded.entry_source_of(degenbot_config::RPC_ENV_PREFIX, "1"),
        Some(Source::File),
        "a blank export is 'this layer supplied nothing', not an empty list"
    );
}

#[test]
fn an_env_name_that_is_not_a_chain_id_is_refused() {
    let path = temp_toml("env-bad-suffix", "");
    let problems = must_problems(
        &BotConfigLoader::new()
            .with_env(map_env(&[("DEGENBOT_RPC_CHAINID_mainnet", "https://x")]))
            .with_config_path(&path),
    );
    cleanup(&path);

    assert!(
        problems
            .iter()
            .any(|p| p.contains("DEGENBOT_RPC_CHAINID_mainnet")),
        "the refusal names the offending variable: {problems:?}"
    );
}

#[test]
fn the_retired_transport_families_are_refused_by_name() {
    let path = temp_toml("retired-family", "");
    let problems = must_problems(
        &BotConfigLoader::new()
            .with_env(map_env(&[("DEGENBOT_RPC_HTTP_CHAINID_1", "https://x")]))
            .with_config_path(&path),
    );
    cleanup(&path);

    let problem = problems
        .iter()
        .find(|p| p.contains("DEGENBOT_RPC_HTTP_CHAINID_1"))
        .unwrap_or_else(|| unreachable!("the retired family must be named: {problems:?}"));
    assert!(problem.contains("retired"), "{problem}");
    assert!(
        problem.contains("DEGENBOT_RPC_CHAINID_"),
        "the refusal names the replacement: {problem}"
    );
}

#[test]
fn a_list_keyed_by_a_non_chain_id_is_refused() {
    let path = temp_toml(
        "file-bad-key",
        "[nodes.endpoints]\nmainnet = [\"https://x.example\"]\n",
    );
    let problems = must_problems(&BotConfigLoader::new().without_env().with_config_path(&path));
    cleanup(&path);

    assert!(
        problems
            .iter()
            .any(|p| p.contains("which is not a chain id")),
        "the table key must be a chain id: {problems:?}"
    );
}

#[test]
fn a_repeated_entry_is_refused_by_position() {
    let path = temp_toml(
        "file-repeat",
        concat!(
            "[nodes.endpoints]\n",
            "1 = [\"https://a.example/rpc\", \"https://a.example/rpc\"]\n",
        ),
    );
    let problems = must_problems(&BotConfigLoader::new().without_env().with_config_path(&path));
    cleanup(&path);

    assert!(
        problems
            .iter()
            .any(|p| p.contains("entry 2") && p.contains("repeats")),
        "order is the priority, so a repeated endpoint is a mistake: {problems:?}"
    );
}

#[test]
fn a_file_list_entry_must_be_an_array_of_strings() {
    let path = temp_toml(
        "file-not-array",
        "[nodes.endpoints]\n1 = \"https://a.example/rpc,https://b.example/rpc\"\n",
    );
    let problems = must_problems(&BotConfigLoader::new().without_env().with_config_path(&path));
    cleanup(&path);

    assert!(
        problems
            .iter()
            .any(|p| p.contains("an array of endpoint strings")),
        "the file layer takes an array; the comma form is the env layer's: {problems:?}"
    );
}
