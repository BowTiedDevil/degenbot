//! Answer the `aggregate3` requests a recorded cassette states but cannot
//! evidence.
//!
//! A committed envelope recorded with the pre-canonical selector whose answer is
//! the node's refusal states a canonical REQUEST (the sub-calls are right there
//! in its calldata) but carries no evidence for the canonical ANSWER once the
//! fallback's per-sub-call entries are only partly present. Those entries cannot
//! be migrated from evidence, so this binary answers exactly them against a live
//! node pinned at the envelope's own block and stores the node's answer
//! verbatim: the replacement is a NEW WIRE CAPTURE, never a derived, assembled,
//! or synthesized payload.
//!
//! Run from the repository root:
//!
//! ```text
//! cargo run --locked --manifest-path rust/Cargo.toml -p degenbot-fixture-tools \
//!     --bin record_refused_aggregate3 -- \
//!     --cassette tests/fixtures/cassettes/<name>.json.zst \
//!     --rpc http://host.containers.internal:8545/ [--block <h>] [--dry-run]
//! ```
//!
//! `--block` pins an UNPINNED envelope (a pinned one keeps its own recorded
//! `blockHash`/`requireCanonical` verbatim, so the answer is taken at the height
//! the cassette was recorded at). `--dry-run` prints the plan and writes nothing.
//!
//! ## Provenance
//!
//! Every replaced entry is enumerated on stdout — file, old digest, new digest,
//! sub-call count, and whether the node answered with a result or an error — and
//! belongs in the corpus note beside the fixtures
//! (`tests/fixtures/cassettes/MIGRATION.md`), which states the capture block.
//! The fixtures must never present a derived or assembled answer as a capture;
//! this binary exists so the remaining ones ARE captures.
//!
//! ## Retirement (ADR-087)
//!
//! The committed corpus carries no unmigratable legacy envelope any more, so
//! this binary has no work and retires with `migrate_aggregate3_cassettes`. Its
//! tripwire does not retire with it: the in-crate test
//! `cassette_migration::tests::no_committed_cassette_carries_a_legacy_aggregate3_envelope`
//! fails if a legacy envelope is recorded again, and this binary is what the
//! maintainer reaches for when one is.

#![expect(clippy::print_stdout, clippy::print_stderr)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use degenbot_rpc::cassette::{
    entry_digest, read_artifact, verify_cassette_bytes, write_artifact, Cassette, CassetteEntry,
    CassetteResponse,
};
use degenbot_rpc::cassette_migration::{canonical_requests, CanonicalRequest};
use serde_json::{json, Value};

/// The JSON-RPC envelope id this recorder sends. The answer's id is not part of
/// the ledger, so any fixed value is fine.
const RPC_ID: u32 = 1;

/// A node that does not answer within this window is treated as unavailable
/// rather than recorded.
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("record_refused_aggregate3: {message}");
            ExitCode::FAILURE
        }
    }
}

/// What to record: the cassette, the node, and the pin for unpinned envelopes.
struct Spec {
    cassettes: Vec<PathBuf>,
    rpc: String,
    block: Option<u64>,
    dry_run: bool,
}

fn run() -> Result<ExitCode, String> {
    let spec = parse_args()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("runtime: {error}"))?;
    let client = alloy::transports::http::reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let mut recorded = 0usize;
    for path in &spec.cassettes {
        recorded += runtime.block_on(record_one(&spec, &client, path))?;
    }
    println!(
        "{}: {recorded} entr{} {}",
        if spec.dry_run { "planned" } else { "recorded" },
        if recorded == 1 { "y" } else { "ies" },
        if spec.dry_run {
            "(dry run: nothing written)"
        } else {
            "replaced with wire captures"
        }
    );
    Ok(ExitCode::SUCCESS)
}

/// Record every unanswered legacy envelope of one cassette; returns how many
/// entries were (or, in a dry run, would be) replaced.
#[expect(
    clippy::too_many_lines,
    reason = "one cassette recorder keeps its read, replace, and verify path together"
)]
async fn record_one(
    spec: &Spec,
    client: &alloy::transports::http::reqwest::Client,
    path: &PathBuf,
) -> Result<usize, String> {
    let bytes = read_artifact(path).map_err(|error| format!("{}: {error}", path.display()))?;
    verify_cassette_bytes(&bytes).map_err(|error| {
        format!(
            "{}: fails the drift gate BEFORE recording ({error})",
            path.display()
        )
    })?;
    let mut cassette = Cassette::from_json_bytes(&bytes)
        .map_err(|error| format!("{}: not a v1 cassette: {error}", path.display()))?;
    let requests =
        canonical_requests(&cassette).map_err(|error| format!("{}: {error}", path.display()))?;
    if requests.is_empty() {
        println!("{}: no legacy envelope — nothing to record", path.display());
        return Ok(0);
    }

    let chain_id = probe_chain_id(client, &spec.rpc).await?;
    if chain_id != cassette.chain_id {
        return Err(format!(
            "{}: the node serves chain {chain_id}, the cassette records chain {}",
            path.display(),
            cassette.chain_id
        ));
    }

    let mut answers = Vec::with_capacity(requests.len());
    for request in &requests {
        let pin = match (&request.block_tag, spec.block) {
            (Some(tag), _) => tag.clone(),
            (None, Some(block)) => Value::String(format!("0x{block:x}")),
            (None, None) => {
                return Err(format!(
                    "{}: {} is unpinned; pass --block to pin its answer",
                    path.display(),
                    request.new_key
                ));
            }
        };
        let response = call_node(client, &spec.rpc, request, &pin).await?;
        println!(
            "{}: {} ({} sub-calls) pinned at {} -> {}",
            path.display(),
            request.old_key,
            request.sub_calls,
            pin,
            match &response {
                CassetteResponse::Success { .. } => "result",
                CassetteResponse::Failure { .. } => "error",
            }
        );
        answers.push(response);
    }
    if spec.dry_run {
        return Ok(requests.len());
    }

    let mut replaced = Vec::with_capacity(requests.len());
    for (request, response) in requests.iter().zip(answers) {
        let old = cassette.entries.remove(&request.old_key).ok_or_else(|| {
            format!(
                "{}: {} vanished mid-record",
                path.display(),
                request.old_key
            )
        })?;
        let new_digest = entry_digest(&response);
        println!(
            "{}:   digest {} -> {} ({} sub-calls)",
            path.display(),
            old.digest,
            new_digest,
            request.sub_calls
        );
        cassette.entries.insert(
            request.new_key.clone(),
            CassetteEntry {
                response,
                digest: new_digest,
            },
        );
        replaced.push(request.new_key.clone());
    }

    let canonical = cassette
        .canonical_bytes()
        .map_err(|error| format!("{}: re-serialization: {error}", path.display()))?;
    write_artifact(path, &canonical)
        .map_err(|error| format!("{}: write: {error}", path.display()))?;
    let written =
        read_artifact(path).map_err(|error| format!("{}: re-read: {error}", path.display()))?;
    verify_cassette_bytes(&written).map_err(|error| {
        format!(
            "{}: fails the drift gate AFTER recording ({error})",
            path.display()
        )
    })?;
    let after = Cassette::from_json_bytes(&written)
        .map_err(|error| format!("{}: re-parse: {error}", path.display()))?;
    let remaining =
        canonical_requests(&after).map_err(|error| format!("{}: {error}", path.display()))?;
    if !remaining.is_empty() {
        return Err(format!(
            "{}: {} legacy envelope(s) remain after recording",
            path.display(),
            remaining.len()
        ));
    }
    println!(
        "{}: recorded, re-verified, no legacy envelope remains",
        path.display()
    );
    Ok(replaced.len())
}

/// The chain the node serves, read once per cassette.
async fn probe_chain_id(
    client: &alloy::transports::http::reqwest::Client,
    rpc: &str,
) -> Result<u64, String> {
    let answer = post(client, rpc, "eth_chainId", json!([])).await?;
    let quantity = answer
        .get("result")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("eth_chainId answered {answer}"))?;
    u64::from_str_radix(quantity.trim_start_matches("0x"), 16)
        .map_err(|error| format!("eth_chainId {quantity}: {error}"))
}

/// One `eth_call` for a canonical request, answered with the node's own result
/// or error object.
async fn call_node(
    client: &alloy::transports::http::reqwest::Client,
    rpc: &str,
    request: &CanonicalRequest,
    pin: &Value,
) -> Result<CassetteResponse, String> {
    let call = json!({
        "data": format!("0x{}", alloy::hex::encode(&request.calldata)),
        "to": format!("0x{}", alloy::hex::encode(request.target.as_slice())),
    });
    let answer = post(client, rpc, "eth_call", json!([call, pin])).await?;
    let result = answer.get("result");
    let error = answer.get("error");
    match (result, error) {
        (Some(result), None) => Ok(CassetteResponse::Success {
            result: result.clone(),
        }),
        (None, Some(error)) => Ok(CassetteResponse::Failure {
            error: error.clone(),
        }),
        _ => Err(format!(
            "the node's answer carries neither exactly one of result/error: {answer}"
        )),
    }
}

/// POST one JSON-RPC call and return the whole envelope (so both `result` and
/// `error` stay available verbatim).
async fn post(
    client: &alloy::transports::http::reqwest::Client,
    rpc: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let body = json!({"jsonrpc": "2.0", "id": RPC_ID, "method": method, "params": params});
    let response = client
        .post(rpc)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("{method}: transport: {error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("{method}: body: {error}"))?;
    if !status.is_success() {
        return Err(format!(
            "{method}: HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(&text).map_err(|error| format!("{method}: envelope: {error}: {text}"))
}

fn parse_args() -> Result<Spec, String> {
    let mut cassettes = Vec::new();
    let mut rpc = None;
    let mut block = None;
    let mut dry_run = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cassette" => {
                cassettes.push(PathBuf::from(args.next().ok_or("--cassette needs a path")?));
            }
            "--rpc" => rpc = Some(args.next().ok_or("--rpc needs a URL")?),
            "--block" => {
                let value = args.next().ok_or("--block needs a height")?;
                block = Some(
                    value
                        .parse::<u64>()
                        .map_err(|error| format!("--block {value}: {error}"))?,
                );
            }
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if cassettes.is_empty() {
        return Err("pass at least one --cassette".to_string());
    }
    Ok(Spec {
        cassettes,
        rpc: rpc.ok_or("--rpc is required")?,
        block,
        dry_run,
    })
}
