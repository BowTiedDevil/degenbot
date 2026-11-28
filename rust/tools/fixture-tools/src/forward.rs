//! The forward-backfill seam the Aave fixture recorders drive (ADR-111
//! D2/D4/D7).
//!
//! A converted recorder runs the SUPPORTED entry point
//! ([`degenbot_aave::updater::run_aave_backfill_on_db`]) over the recording
//! transport, exactly as the console's `aave update` arm does, so a committed
//! capture carries every chain fact that run reads:
//!
//! - the stored `Forward` claim's own header proof (the seeded cursor block),
//! - one exact anchor at each of the chunk boundaries,
//! - one run-scoped chain binding (`eth_chainId`),
//! - and the authoritative latest/finalized pair the numeric target is judged
//!   against after acquisition.
//!
//! The first three are facts about the window and are read at the heights the
//! run resolves. The ceiling pair is TAG reads, whose live answers move with the
//! node's head: a committed capture states the ceiling of the window it pins, so
//! [`pinned_block_tags`] serves `latest`/`finalized` as the REAL headers at the
//! window's own admissible ceiling ([`capture_ceiling`]): finalized AT the
//! window's end and latest one reorg horizon above it. Both heights are real
//! chain blocks fetched through the node, so the pair is deterministic across
//! passes, self-consistent, and admits every target at or below the window end —
//! the exact ceiling a resumable numeric run needs.

use alloy::rpc::json_rpc::{Request, RequestPacket, ResponsePacket, SerializedRequest};
use alloy::transports::{BoxTransport, TransportError, TransportFut};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::chain_evidence::resolve_anchor_at;
use degenbot_rpc::provider::AlloyProvider;
use serde_json::Value;

/// The authoritative latest/finalized pair a committed capture states: the
/// window's own end block is finalized, and the tip sits one reorg horizon
/// above it, so the ceiling `min(finalized, latest - horizon)` IS the window
/// end. A target at or below it is admissible; a target above it is refused
/// exactly as a live node would refuse it.
#[must_use]
pub const fn capture_ceiling(to_block: u64) -> (u64, u64) {
    (to_block, to_block.saturating_add(DEFAULT_REORG_HORIZON))
}

/// A transport decorator that serves the `latest`/`finalized` block tags as the
/// REAL header at a pinned height, forwarding every other request untouched.
///
/// It sits INSIDE the recording transport, so the ledger records the request the
/// run issued (the tag) and the node's answer at the pinned height: the capture
/// states a latest/finalized observation a replay can serve back verbatim.
#[derive(Clone, Debug)]
pub struct PinnedBlockTags {
    inner: BoxTransport,
    finalized: u64,
    latest: u64,
}

impl PinnedBlockTags {
    /// Decorate `inner` so the two ceiling tags resolve to `finalized` and
    /// `latest`.
    #[must_use]
    pub const fn new(inner: BoxTransport, finalized: u64, latest: u64) -> Self {
        Self {
            inner,
            finalized,
            latest,
        }
    }

    /// Box the decorator for a [`degenbot_rpc::cassette::RecordingTransport`].
    #[must_use]
    pub fn boxed(self) -> BoxTransport {
        BoxTransport::new(self)
    }

    /// The pinned height one request's block id names, when it is a ceiling tag.
    fn pinned_height(&self, req: &SerializedRequest) -> Option<u64> {
        if req.method() != "eth_getBlockByNumber" {
            return None;
        }
        let params: Vec<Value> = serde_json::from_str(req.params()?.get()).ok()?;
        match params.first()?.as_str()? {
            "finalized" => Some(self.finalized),
            "latest" => Some(self.latest),
            _ => None,
        }
    }

    /// The request with a ceiling tag replaced by its pinned height.
    fn rewritten(&self, req: SerializedRequest) -> SerializedRequest {
        let Some(height) = self.pinned_height(&req) else {
            return req;
        };
        let Some(params) = req
            .params()
            .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok())
        else {
            return req;
        };
        let mut pinned = params;
        pinned[0] = Value::String(format!("0x{height:x}"));
        let request = Request::new(req.method_clone(), req.id().clone(), pinned);
        SerializedRequest::try_from(request).unwrap_or(req)
    }

    fn rewrite_packet(&self, packet: RequestPacket) -> RequestPacket {
        match packet {
            RequestPacket::Single(req) => RequestPacket::Single(self.rewritten(req)),
            RequestPacket::Batch(batch) => {
                RequestPacket::Batch(batch.into_iter().map(|req| self.rewritten(req)).collect())
            }
        }
    }

    fn forward(&self, req: RequestPacket) -> TransportFut<'static> {
        let mut inner = self.inner.clone();
        let rewritten = self.rewrite_packet(req);
        Box::pin(async move {
            let response: ResponsePacket = tower::Service::call(&mut inner, rewritten).await?;
            Ok(response)
        })
    }
}

impl tower::Service<RequestPacket> for PinnedBlockTags {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        self.forward(req)
    }
}

/// The exact anchor at `height` on the recording node — the identity a seeded
/// `Forward` cursor claim states, and the one the recorded run proves.
///
/// # Errors
///
/// The node's refusal to resolve the height, as its own message.
pub async fn forward_cursor_anchor(
    provider: &AlloyProvider,
    height: u64,
) -> Result<ChainAnchor, String> {
    resolve_anchor_at(provider, height)
        .await
        .map_err(|e| format!("cursor anchor {height}: {e}"))
}

/// State one market's `Forward` cursor triple against the anchor hash the
/// capture records for `height` — the numeric claim, its hash, and the origin —
/// so the run starts at `height + 1` from a claim it can prove.
///
/// # Errors
///
/// When the market row cannot be updated (a missing row is the caller's own
/// seeding bug).
pub fn set_forward_cursor(
    conn: &rusqlite::Connection,
    market_id: i64,
    height: u64,
    hash: &str,
) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE aave_v3_markets SET last_update_block = ?1, last_update_block_hash = ?2, \
             cursor_origin = 'forward' WHERE id = ?3",
            rusqlite::params![
                i64::try_from(height).map_err(|e| e.to_string())?,
                hash,
                market_id
            ],
        )
        .map_err(|e| format!("forward cursor stamp: {e}"))?;
    if changed != 1 {
        return Err(format!(
            "market {market_id} took no forward cursor stamp ({changed} rows)"
        ));
    }
    Ok(())
}

/// A live boxed transport for `rpc_url` — the layer a
/// [`degenbot_rpc::cassette::RecordingTransport`] decorates.
///
/// The cassette recorder resolves its own endpoint from a URL and keeps the
/// decorated transport private, so a recorder that must decorate the LIVE side
/// (the [pinned ceiling tags](PinnedBlockTags)) resolves the endpoint here first
/// and hands the decorator to `RecordingTransport::new`. The scheme set is the
/// recorder's: HTTP, WS, and IPC.
///
/// # Errors
///
/// An unrecognized scheme, or a WS/IPC handshake failure.
pub async fn connect_transport(rpc_url: &str) -> Result<BoxTransport, String> {
    use alloy::pubsub::PubSubConnect as _;
    use alloy::transports::Transport as _;

    if rpc_url.starts_with("http://") || rpc_url.starts_with("https://") {
        let url = rpc_url
            .parse()
            .map_err(|e| format!("invalid RPC URL {rpc_url:?}: {e}"))?;
        return Ok(alloy::transports::http::Http::new(url).boxed());
    }
    if rpc_url.starts_with("ws://") || rpc_url.starts_with("wss://") {
        return alloy::transports::ws::WsConnect::new(rpc_url)
            .into_service()
            .await
            .map(alloy::transports::Transport::boxed)
            .map_err(|e| format!("ws connect {rpc_url:?}: {e}"));
    }
    if rpc_url.starts_with("ipc://") || rpc_url.starts_with('/') || rpc_url.starts_with("\\\\") {
        let path = rpc_url.strip_prefix("ipc://").unwrap_or(rpc_url);
        return alloy::transports::ipc::IpcConnect::new(path.to_string())
            .into_service()
            .await
            .map(alloy::transports::Transport::boxed)
            .map_err(|e| format!("ipc connect {rpc_url:?}: {e}"));
    }
    let scheme = rpc_url.split("://").next().unwrap_or(rpc_url);
    Err(format!(
        "unsupported transport scheme {scheme:?} for recording: {rpc_url:?}"
    ))
}
