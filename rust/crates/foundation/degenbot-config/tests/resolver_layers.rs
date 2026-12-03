//! ADR-062 D3: capability-scoped node resolution over the four layers.
//!
//! One operator file, one loader, one resolver: a chain's endpoints are the
//! ordered nodes.endpoints list, read through the explicit layer, the
//! `DEGENBOT_RPC_CHAINID_<id>` env name, and the file entry. The scope a
//! CONSUMER declares filters the list, and the explicit layer outranks it —
//! the two rules this file pins.
//!
//! No case here mutates the process environment: every load drives the
//! loader's injectable `MapEnv` seam and a temp file.

use std::collections::BTreeMap;
use std::path::PathBuf;

use degenbot_config::{
    resolve_node_request_uri, resolve_node_subscription_uri, resolve_node_uri, BotConfigLoader,
    LoadedConfig, MapEnv, NodeOverrides, NodeScope, NodeTransport, Source,
};

fn temp_toml(name: &str, body: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "degenbot-config-resolver-layers-{}-{name}.toml",
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&path, body) {
        unreachable!("temp toml write failed: {e}");
    }
    path
}

/// Load `body` as the file layer with `env` as the environment layer.
fn loaded(name: &str, body: &str, env: &[(&str, &str)]) -> LoadedConfig {
    let path = temp_toml(name, body);
    let overlay = MapEnv::new(
        env.iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect::<BTreeMap<_, _>>(),
    );
    let result = BotConfigLoader::new()
        .with_config_path(&path)
        .with_env(Box::new(overlay))
        .load();
    let _ = std::fs::remove_file(&path);
    match result {
        Ok(loaded) => loaded,
        Err(e) => unreachable!("load constructed to succeed, refused with: {e}"),
    }
}

fn message(
    result: Result<degenbot_config::Resolved<String>, degenbot_config::ConfigError>,
) -> String {
    result
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default()
}

#[test]
fn an_ordered_list_serves_the_first_entry_that_can_hold_the_scope() {
    let load = loaded(
        "list-scope",
        "[nodes.endpoints]\n1 = [\"https://a.example/rpc\", \"ws://b.example/rpc\"]\n",
        &[],
    );
    let none = NodeOverrides::new();

    let request = resolve_node_request_uri(&load, 1, &none).unwrap_or_else(|error| {
        unreachable!("the list leads with a request-capable entry: {error}")
    });
    assert_eq!(request.value, "https://a.example/rpc");
    assert_eq!(request.source, Source::File);

    let subscription = resolve_node_subscription_uri(&load, 1, &none)
        .unwrap_or_else(|error| unreachable!("the list carries a ws entry: {error}"));
    assert_eq!(
        subscription.value, "ws://b.example/rpc",
        "a subscription skips the HTTP entry rather than degrading to polling"
    );
}

#[test]
fn the_declaration_order_is_the_priority() {
    let load = loaded(
        "list-order",
        concat!(
            "[nodes.endpoints]\n",
            "1 = [\"ws://first.example/rpc\", \"https://second.example/rpc\"]\n",
        ),
        &[],
    );
    let none = NodeOverrides::new();
    let request = resolve_node_request_uri(&load, 1, &none)
        .unwrap_or_else(|error| unreachable!("both entries serve requests: {error}"));
    assert_eq!(request.value, "ws://first.example/rpc");
}

#[test]
fn an_env_list_replaces_the_file_list_wholesale() {
    let load = loaded(
        "list-env-replace",
        "[nodes.endpoints]\n1 = [\"https://file.example/rpc\"]\n",
        &[("DEGENBOT_RPC_CHAINID_1", "ws://env.example/rpc")],
    );
    let none = NodeOverrides::new();
    let resolved = resolve_node_request_uri(&load, 1, &none)
        .unwrap_or_else(|error| unreachable!("the env list supplies a request endpoint: {error}"));
    assert_eq!(resolved.value, "ws://env.example/rpc");
    assert_eq!(
        resolved.source,
        Source::Env,
        "the env list replaces the file list; it never merges with it"
    );
}

#[test]
fn an_explicit_transport_slot_outranks_the_list() {
    let load = loaded(
        "list-cli",
        "[nodes.endpoints]\n1 = [\"https://file.example/rpc\"]\n",
        &[],
    );
    let overrides =
        NodeOverrides::new().with_transport(NodeTransport::Http, "https://cli.example/rpc");
    let resolved = resolve_node_request_uri(&load, 1, &overrides).unwrap_or_else(|error| {
        unreachable!("the explicit slot supplies a request endpoint: {error}")
    });
    assert_eq!(resolved.value, "https://cli.example/rpc");
    assert_eq!(resolved.source, Source::Cli);
}

#[test]
fn a_list_with_no_subscription_entry_refuses_by_name() {
    let load = loaded(
        "list-http-only",
        "[nodes.endpoints]\n1 = [\"https://only.example/rpc\"]\n",
        &[],
    );
    let none = NodeOverrides::new();
    let text = message(resolve_node_subscription_uri(&load, 1, &none));
    assert!(
        text.contains("nodes.endpoints[1]"),
        "the refusal names the list: {text}"
    );
}

#[test]
fn an_absent_chain_refuses_naming_the_list_and_its_env_name() {
    let load = loaded("absent-chain", "", &[]);
    let none = NodeOverrides::new();
    let text = message(resolve_node_request_uri(&load, 8453, &none));
    assert!(text.contains("nodes.endpoints[8453]"), "{text}");
    assert!(
        text.contains("DEGENBOT_RPC_CHAINID_8453"),
        "the refusal names the export to set: {text}"
    );
}

#[test]
fn the_scope_wrappers_select_the_entries_their_scope_can_use() {
    let load = loaded(
        "list-wrappers",
        concat!(
            "[nodes.endpoints]\n",
            "1 = [\"https://http.example/rpc\", \"ipc:///run/node.ipc\"]\n",
        ),
        &[],
    );
    let none = NodeOverrides::new();
    assert_eq!(
        resolve_node_request_uri(&load, 1, &none).map(|r| r.value),
        Ok("https://http.example/rpc".to_string()),
        "a request consumer takes the first entry of any transport"
    );
    assert_eq!(
        resolve_node_subscription_uri(&load, 1, &none).map(|r| r.value),
        Ok("ipc:///run/node.ipc".to_string()),
        "a subscription skips http and takes the socket"
    );
    assert!(
        resolve_node_uri(&load, 1, NodeScope::Subscription, &none).is_ok(),
        "the scope-taking form agrees with the subscription wrapper"
    );
}
