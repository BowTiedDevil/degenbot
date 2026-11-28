//! Integration tests for block-target resolution (`block::resolve_block_target`).
//!
//! The stub answers `eth_getBlockByNumber` per requested tag and records every
//! requested tag, so the load-bearing claims are pinned against the wire: a bare
//! tag keeps its own identity and its own block, the default target reads the
//! finalized watermark and selects `min(finalized, latest - 64)`, and a numeric
//! target takes no chain read at all. The ceiling arms pin ADR-111 D2's operator
//! rules: a tag or offset above `min(finalized, latest - 64)` is refused with
//! both heights, bare `finalized` is the real finalized height and is refused
//! when finality is inside the horizon, and the refusal exits `EX_USAGE` 64. The
//! fault arms pin the two typed finality refusals: a provider that cannot answer
//! the tag is `FinalizedUnsupported`, a failed observation is
//! `FinalizedObservationFailed`, and neither falls back to `latest:-64`.

#![expect(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use degenbot_cli_core::block::{
    parse_to_block, resolve_block_target, BlockTag, BlockTargetError, BlockTargetRequest,
    TargetObservations, ToBlockSpec, DEFAULT_REORG_HORIZON,
};
use degenbot_cli_core::{CliError, ExitCode};

const LATEST: u64 = 20_000_000;
/// Finality behind the horizon: the finalized watermark is the allowed ceiling.
const SHALLOW_FINALIZED: u64 = LATEST - 100;
/// Finality inside the horizon: the horizon-bounded tip is the allowed ceiling.
const DEEP_FINALIZED: u64 = LATEST - 10;
const SAFE: u64 = LATEST - 10;
const PENDING: u64 = LATEST + 1;
const EARLIEST: u64 = 1;
/// An unparseable endpoint: building a transport for it fails, so a numeric
/// target that resolves anyway proves no transport was built.
const DROP_ENDPOINT: &str = "http://[::1";

/// The node faults the finalized observation arms inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// JSON-RPC -32602, the "this node does not know the tag" refusal.
    InvalidParams,
    /// JSON-RPC -32601: the method itself is unavailable.
    MethodNotFound,
    /// A server-side error whose message names the unknown tag.
    UnknownTagMessage,
    /// A well-formed response carrying a null block.
    NullResult,
    /// A transport-level failure (HTTP 500).
    ServerError,
    /// A response body that is not JSON (a decode failure).
    MalformedBody,
}

/// The stub's answers: the two head heights the default target reads, plus an
/// optional fault injected for the `finalized` tag.
#[derive(Debug, Clone, Copy)]
struct StubPlan {
    latest: u64,
    finalized: u64,
    fault: Option<Fault>,
}

impl StubPlan {
    const fn healthy(latest: u64, finalized: u64) -> Self {
        Self {
            latest,
            finalized,
            fault: None,
        }
    }

    const fn faulty(fault: Fault) -> Self {
        Self {
            latest: LATEST,
            finalized: SHALLOW_FINALIZED,
            fault: Some(fault),
        }
    }
}

/// A minimal one-request-per-connection JSON-RPC stub answering
/// `eth_getBlockByNumber`, recording every requested tag.
struct StubNode {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
}

impl StubNode {
    fn spawn(plan: StubPlan) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let logged = Arc::clone(&requests);
        let flag = Arc::clone(&shutdown);
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = answer(&mut stream, plan, &logged);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            requests,
            shutdown,
        }
    }

    fn requested_tags(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for StubNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

fn answer(
    stream: &mut TcpStream,
    plan: StubPlan,
    requests: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let body = read_request_body(stream)?;
    let request: serde_json::Value =
        serde_json::from_str(body.trim()).unwrap_or(serde_json::Value::Null);
    let id = request["id"].clone();
    if request["method"].as_str() != Some("eth_getBlockByNumber") {
        return write_json(
            stream,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }),
        );
    }
    let tag = request["params"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    requests.lock().unwrap().push(tag.clone());
    if tag == "finalized" {
        if let Some(fault) = plan.fault {
            return write_fault(stream, &id, fault);
        }
    }
    let number = match tag.as_str() {
        "latest" => plan.latest,
        "finalized" => plan.finalized,
        "safe" => SAFE,
        "pending" => PENDING,
        "earliest" => EARLIEST,
        other => u64::from_str_radix(other.trim_start_matches("0x"), 16).unwrap_or_default(),
    };
    write_json(
        stream,
        &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": block(number)}),
    )
}

fn write_fault(
    stream: &mut TcpStream,
    id: &serde_json::Value,
    fault: Fault,
) -> std::io::Result<()> {
    match fault {
        Fault::InvalidParams => write_json(
            stream,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32602,
                    "message": "invalid params: unknown block tag: finalized",
                },
            }),
        ),
        Fault::MethodNotFound => write_json(
            stream,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": "the method eth_getBlockByNumber does not exist/is not available",
                },
            }),
        ),
        Fault::UnknownTagMessage => write_json(
            stream,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32000, "message": "unknown block tag: finalized"},
            }),
        ),
        Fault::NullResult => write_json(
            stream,
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": null}),
        ),
        Fault::ServerError => write_raw(stream, 500, "upstream unavailable"),
        Fault::MalformedBody => write_raw(stream, 200, "not json"),
    }
}

fn read_request_body(stream: &mut TcpStream) -> std::io::Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(String::new());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf[header_end..]).into_owned())
}

/// A full block body: alloy's RPC header deserialization requires these fields
/// present.
fn block(number: u64) -> serde_json::Value {
    serde_json::json!({
        "number": format!("0x{number:x}"),
        "hash": format!("0x{}", "ab".repeat(32)),
        "parentHash": format!("0x{}", "cd".repeat(32)),
        "sha3Uncles": format!("0x{}", "11".repeat(32)),
        "miner": format!("0x{}", "ee".repeat(20)),
        "stateRoot": format!("0x{}", "22".repeat(32)),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": "0x64",
        "extraData": "0x",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "totalDifficulty": "0x1",
        "size": "0x20a",
    })
}

fn write_json(stream: &mut TcpStream, response: &serde_json::Value) -> std::io::Result<()> {
    write_raw(stream, 200, &response.to_string())
}

fn write_raw(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len(),
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

fn tag(raw: &str) -> BlockTargetRequest {
    BlockTargetRequest::parse(Some(raw)).expect("the target parses")
}

#[test]
fn every_bare_tag_keeps_its_own_parsed_identity() {
    assert_eq!(
        parse_to_block("latest").unwrap(),
        ToBlockSpec::Tag(BlockTag::Latest)
    );
    assert_eq!(
        parse_to_block("safe").unwrap(),
        ToBlockSpec::Tag(BlockTag::Safe)
    );
    assert_eq!(
        parse_to_block("finalized").unwrap(),
        ToBlockSpec::Tag(BlockTag::Finalized)
    );
    assert_eq!(
        parse_to_block("pending").unwrap(),
        ToBlockSpec::Tag(BlockTag::Pending)
    );
    assert_eq!(
        parse_to_block("earliest").unwrap(),
        ToBlockSpec::Tag(BlockTag::Earliest)
    );
    assert_eq!(parse_to_block("100").unwrap(), ToBlockSpec::Number(100));
    assert_eq!(
        parse_to_block("latest:-64").unwrap(),
        ToBlockSpec::TagOffset {
            tag: BlockTag::Latest,
            offset: -64
        }
    );
    assert_eq!(
        parse_to_block("safe:128").unwrap(),
        ToBlockSpec::TagOffset {
            tag: BlockTag::Safe,
            offset: 128
        }
    );
    assert_eq!(
        parse_to_block("latest: 5 ").unwrap(),
        ToBlockSpec::TagOffset {
            tag: BlockTag::Latest,
            offset: 5
        }
    );
}

#[test]
fn an_explicit_zero_offset_is_not_the_bare_tag() {
    assert_eq!(
        parse_to_block("latest:0").unwrap(),
        ToBlockSpec::TagOffset {
            tag: BlockTag::Latest,
            offset: 0
        }
    );
    assert_ne!(
        parse_to_block("latest:0").unwrap(),
        parse_to_block("latest").unwrap()
    );
    assert_ne!(
        parse_to_block("finalized:0").unwrap(),
        parse_to_block("finalized").unwrap()
    );
}

#[test]
fn malformed_identifiers_are_refused() {
    for raw in ["foo", "foo:1", "latest:x", "0x10", "-5", ":5"] {
        let err = parse_to_block(raw).unwrap_err();
        assert!(
            matches!(err, BlockTargetError::InvalidBlockTag(_)),
            "{raw} must be refused, got {err:?}"
        );
    }
    assert_eq!(
        parse_to_block("foo").unwrap_err(),
        BlockTargetError::InvalidBlockTag("foo".to_string())
    );
    assert_eq!(
        CliError::from(parse_to_block("foo").unwrap_err()).message(),
        "Invalid block tag: foo",
        "the console renders the same refusal it always has"
    );
}

#[test]
fn an_absent_to_block_is_its_own_request() {
    assert_eq!(
        BlockTargetRequest::parse(None).unwrap(),
        BlockTargetRequest::Default
    );
    assert_eq!(
        BlockTargetRequest::parse(Some("latest")).unwrap(),
        BlockTargetRequest::Explicit(ToBlockSpec::Tag(BlockTag::Latest))
    );
    assert_ne!(
        BlockTargetRequest::parse(None).unwrap(),
        BlockTargetRequest::parse(Some("latest")).unwrap(),
        "the default target is not the bare latest tag"
    );
}

#[test]
fn a_numeric_target_is_exact_and_takes_no_chain_read() {
    let node = StubNode::spawn(StubPlan::faulty(Fault::InvalidParams));
    let resolved = resolve_block_target(tag("123"), &node.url).unwrap();
    assert_eq!(resolved.block, 123);
    assert_eq!(
        resolved.observations, None,
        "a numeric target needs no chain observation"
    );
    assert!(
        node.requested_tags().is_empty(),
        "a numeric target must not reach the node, got {:?}",
        node.requested_tags()
    );
}

#[test]
fn a_numeric_target_never_builds_a_transport() {
    // An unusable endpoint is a run failure, not a resolution failure: a numeric
    // target is exact, so resolution must not construct a transport to learn it.
    let resolved = resolve_block_target(tag("100"), DROP_ENDPOINT).unwrap();
    assert_eq!(resolved.block, 100);
    assert_eq!(resolved.observations, None);
}

#[test]
fn the_default_target_is_the_lower_of_the_finalized_watermark_and_the_horizon_bound_tip() {
    let shallow_finality = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let resolved =
        resolve_block_target(BlockTargetRequest::Default, &shallow_finality.url).unwrap();
    assert_eq!(
        resolved.block, SHALLOW_FINALIZED,
        "the finalized watermark wins"
    );
    assert_eq!(
        resolved.observations,
        Some(TargetObservations {
            latest: LATEST,
            finalized: SHALLOW_FINALIZED
        })
    );
    assert_eq!(
        shallow_finality.requested_tags(),
        vec!["finalized".to_string(), "latest".to_string()],
        "the default target observes the finalized watermark and the tip"
    );

    let deep_finality = StubNode::spawn(StubPlan::healthy(LATEST, DEEP_FINALIZED));
    let resolved = resolve_block_target(BlockTargetRequest::Default, &deep_finality.url).unwrap();
    assert_eq!(
        resolved.block,
        LATEST - DEFAULT_REORG_HORIZON,
        "the horizon-bounded tip wins when finality is nearer the tip"
    );
}

#[test]
fn an_allowed_explicit_offset_is_never_rewritten_into_the_default() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let default = resolve_block_target(BlockTargetRequest::Default, &node.url).unwrap();
    let explicit = resolve_block_target(tag("finalized:-10"), &node.url).unwrap();
    assert_eq!(default.block, SHALLOW_FINALIZED);
    assert_eq!(explicit.block, SHALLOW_FINALIZED - 10);
    assert_ne!(
        default.block, explicit.block,
        "an explicit offset keeps its own arithmetic"
    );

    let tip = StubNode::spawn(StubPlan::healthy(LATEST, LATEST));
    let default = resolve_block_target(BlockTargetRequest::Default, &tip.url).unwrap();
    let explicit = resolve_block_target(tag("latest:-64"), &tip.url).unwrap();
    assert_eq!(
        explicit.block,
        LATEST - DEFAULT_REORG_HORIZON,
        "latest:-64 is allowed when finality is at the tip"
    );
    assert_eq!(explicit.block, default.block);
}

#[test]
fn bare_finalized_resolves_to_the_watermark_beside_the_head_observation() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let resolved = resolve_block_target(tag("finalized"), &node.url).unwrap();
    assert_eq!(resolved.block, SHALLOW_FINALIZED);
    assert_eq!(
        resolved.observations,
        Some(TargetObservations {
            latest: LATEST,
            finalized: SHALLOW_FINALIZED
        })
    );
    assert_eq!(
        node.requested_tags(),
        vec!["finalized".to_string(), "latest".to_string()],
        "the requested tag is observed first, then the tip"
    );
}

#[test]
fn a_bare_earliest_target_is_below_every_ceiling() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let resolved = resolve_block_target(tag("earliest"), &node.url).unwrap();
    assert_eq!(resolved.block, EARLIEST);
    assert_eq!(
        node.requested_tags(),
        vec![
            "earliest".to_string(),
            "latest".to_string(),
            "finalized".to_string()
        ],
        "a non-head tag is observed beside the head pair"
    );
}

fn assert_above_ceiling(err: &CliError, target: u64, ceiling: u64, case: &str) {
    assert!(
        matches!(
            err,
            CliError::TargetAboveAllowedCeiling {
                target: refused,
                ceiling: allowed,
            } if *refused == target && *allowed == ceiling
        ),
        "{case}: expected an above-ceiling refusal naming {target}/{ceiling}, got {err:?}"
    );
    let message = err.message();
    assert!(message.contains(&target.to_string()), "{case}: {message}");
    assert!(message.contains(&ceiling.to_string()), "{case}: {message}");
    assert!(
        message.contains("choose a finalized target"),
        "{case}: the refusal must direct the operator: {message}"
    );
}

#[test]
fn tags_above_the_finalized_ceiling_are_refused() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    for (raw, target) in [
        ("latest", LATEST),
        ("latest:0", LATEST),
        ("safe", SAFE),
        ("pending", PENDING),
    ] {
        let err = resolve_block_target(tag(raw), &node.url).unwrap_err();
        assert_above_ceiling(&err, target, SHALLOW_FINALIZED, raw);
    }
}

#[test]
fn bare_finalized_is_refused_inside_the_reorg_horizon() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, DEEP_FINALIZED));
    let err = resolve_block_target(tag("finalized"), &node.url).unwrap_err();
    assert_above_ceiling(
        &err,
        DEEP_FINALIZED,
        LATEST - DEFAULT_REORG_HORIZON,
        "finalized",
    );
}

#[test]
fn offsets_above_finality_are_refused() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    for (raw, target) in [
        ("finalized:1", SHALLOW_FINALIZED + 1),
        ("latest:-64", LATEST - DEFAULT_REORG_HORIZON),
        ("safe:128", SAFE + 128),
    ] {
        let err = resolve_block_target(tag(raw), &node.url).unwrap_err();
        assert_above_ceiling(&err, target, SHALLOW_FINALIZED, raw);
    }
}

#[test]
fn an_offset_against_a_non_head_tag_resolves_when_eligible() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let resolved = resolve_block_target(tag("finalized:-10"), &node.url).unwrap();
    assert_eq!(resolved.block, SHALLOW_FINALIZED - 10);
    let earliest = resolve_block_target(tag("earliest:5"), &node.url).unwrap();
    assert_eq!(earliest.block, EARLIEST + 5);
}

#[test]
fn out_of_range_tag_offsets_are_refused() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    // A chain height is far below `u64::MAX`, so an offset can only land out
    // of range on the negative side; the upper bound is the core unit test's
    // `apply_offset(u64::MAX, 1)` case.
    for raw in ["latest:-999999999", "earliest:-2"] {
        let err = resolve_block_target(tag(raw), &node.url).unwrap_err();
        assert!(
            matches!(err, CliError::BlockResolution(_)),
            "{raw} must be refused, got {err:?}"
        );
        assert!(
            err.message().contains("out of range"),
            "{raw}: {}",
            err.message()
        );
    }
}

#[test]
fn the_above_ceiling_refusal_is_the_operator_action_exit_code() {
    let node = StubNode::spawn(StubPlan::healthy(LATEST, SHALLOW_FINALIZED));
    let err = resolve_block_target(tag("latest"), &node.url).unwrap_err();
    let exit = ExitCode::from(&err);
    assert_eq!(exit, ExitCode::Usage);
    assert_eq!(
        exit.code(),
        64,
        "EX_USAGE: the operator must choose a target"
    );
    assert_ne!(
        exit,
        ExitCode::Failure,
        "an ineligible target is not a generic failure"
    );
}

fn assert_finalized_unsupported(err: &CliError, fault: Fault) {
    let message = err.message();
    assert!(
        matches!(err, CliError::FinalizedUnsupported(_)),
        "{fault:?} must be an unsupported-finalized refusal, got {err:?}"
    );
    assert!(
        message.contains("finalized"),
        "{fault:?}: the refusal must name the tag: {message}"
    );
}

fn assert_finalized_observation_failed(err: &CliError, fault: Fault) {
    let message = err.message();
    assert!(
        matches!(err, CliError::FinalizedObservationFailed(_)),
        "{fault:?} must be a failed finalized observation, got {err:?}"
    );
    assert!(
        message.contains("finalized"),
        "{fault:?}: the failure must name the tag: {message}"
    );
}

#[test]
fn finalized_tag_support_failures_are_typed_unsupported() {
    for fault in [
        Fault::InvalidParams,
        Fault::MethodNotFound,
        Fault::UnknownTagMessage,
    ] {
        let node = StubNode::spawn(StubPlan::faulty(fault));
        let err = resolve_block_target(tag("finalized"), &node.url).unwrap_err();
        assert_finalized_unsupported(&err, fault);
    }
}

#[test]
fn finalized_tag_observation_failures_are_typed() {
    for fault in [Fault::NullResult, Fault::ServerError, Fault::MalformedBody] {
        let node = StubNode::spawn(StubPlan::faulty(fault));
        let err = resolve_block_target(tag("finalized"), &node.url).unwrap_err();
        assert_finalized_observation_failed(&err, fault);
    }
}

#[test]
fn an_explicit_latest_target_is_refused_when_finalized_is_unsupported() {
    for fault in [
        Fault::InvalidParams,
        Fault::MethodNotFound,
        Fault::UnknownTagMessage,
    ] {
        for raw in ["latest", "latest:-64"] {
            let node = StubNode::spawn(StubPlan::faulty(fault));
            let err = resolve_block_target(tag(raw), &node.url).unwrap_err();
            assert_finalized_unsupported(&err, fault);
            assert_eq!(
                node.requested_tags(),
                vec!["latest".to_string(), "finalized".to_string()],
                "{raw}: the tip was observed, then finality refused it"
            );
        }
    }
}

#[test]
fn an_explicit_latest_target_is_refused_when_the_finalized_observation_fails() {
    for fault in [Fault::NullResult, Fault::ServerError, Fault::MalformedBody] {
        for raw in ["latest", "latest:-64"] {
            let node = StubNode::spawn(StubPlan::faulty(fault));
            let err = resolve_block_target(tag(raw), &node.url).unwrap_err();
            assert_finalized_observation_failed(&err, fault);
            assert_eq!(
                node.requested_tags(),
                vec!["latest".to_string(), "finalized".to_string()],
                "{raw}: the tip was observed, then the finalized observation failed"
            );
        }
    }
}

#[test]
fn the_default_target_never_falls_back_when_finalized_is_unavailable() {
    for fault in [
        Fault::InvalidParams,
        Fault::MethodNotFound,
        Fault::UnknownTagMessage,
    ] {
        let node = StubNode::spawn(StubPlan::faulty(fault));
        let err = resolve_block_target(BlockTargetRequest::Default, &node.url).unwrap_err();
        assert_finalized_unsupported(&err, fault);
    }
    for fault in [Fault::NullResult, Fault::ServerError, Fault::MalformedBody] {
        let node = StubNode::spawn(StubPlan::faulty(fault));
        let err = resolve_block_target(BlockTargetRequest::Default, &node.url).unwrap_err();
        assert_finalized_observation_failed(&err, fault);
    }
}
