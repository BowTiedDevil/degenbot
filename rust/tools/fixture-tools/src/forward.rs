//! The forward-catch-up seam the Aave fixture recorders drive (ADR-111
//! D2/D4/D7).
//!
//! A converted recorder runs the SUPPORTED entry point
//! ([`degenbot_aave::updater::run_aave_sync`]) over the recording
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

use std::sync::Arc;

use alloy::rpc::json_rpc::{Request, RequestPacket, ResponsePacket, SerializedRequest};
use alloy::transports::{BoxTransport, TransportError, TransportFut};
use degenbot_core::canonical_head::ChainAnchor;
use degenbot_rpc::block_target::DEFAULT_REORG_HORIZON;
use degenbot_rpc::chain_evidence::resolve_anchor_at_for_chain;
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

/// The staged historical tip a [`PriorTipState`] serves `eth_call` reads from,
/// or `None` while the live chain is the only state the run may consult.
#[derive(Clone, Debug)]
pub struct PriorTipStage(Arc<std::sync::Mutex<Option<u64>>>);

impl PriorTipStage {
    /// Stage the inherited tip: `eth_call` reads at or below it are answered
    /// from the history transport, and every later read from the live chain.
    ///
    /// A caller sets this before a run and never mid-run: the staging names the
    /// tip that run INHERITED (ADR-111 D13/Q16), which is a fact of the run, not
    /// of an individual request.
    ///
    /// # Errors
    ///
    /// The staging lock's poison, when a prior stager panicked while holding it.
    pub fn stage(&self, through: Option<u64>) -> Result<(), String> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| "the prior-tip staging lock is poisoned".to_string())?;
        *slot = through;
        Ok(())
    }

    fn through(&self) -> Option<u64> {
        self.0.lock().ok().and_then(|slot| *slot)
    }
}

/// A transport decorator that answers the `eth_call` reads a run issues at a
/// block it INHERITED from a second transport holding the state as of that
/// block, forwarding every other request to the live chain (ADR-111 D13/Q16).
///
/// The first-run pass over inherited data reads committed maps at the inherited
/// tip — the last block a previous run committed — while the same run's
/// per-commit gate reads at the chunk end it is about to write. A real archive
/// node answers both from history; a fixture chain that serves only its CURRENT
/// frame state cannot, so the history is staged beside it as a second
/// deterministic replay of the same frames. The decorator sits INSIDE the
/// recording transport, so the ledger records the answer the run received —
/// exactly what a real chain would have said at that tip.
#[derive(Clone, Debug)]
pub struct PriorTipState {
    live: BoxTransport,
    history: BoxTransport,
    stage: PriorTipStage,
}

impl PriorTipState {
    /// Decorate `live` with `history`, returning the transport for the recorder
    /// and the [stage](PriorTipStage) the generator sets before each run.
    #[must_use]
    pub fn new(live: BoxTransport, history: BoxTransport) -> (Self, PriorTipStage) {
        let stage = PriorTipStage(Arc::new(std::sync::Mutex::new(None)));
        (
            Self {
                live,
                history,
                stage: stage.clone(),
            },
            stage,
        )
    }

    /// Box the decorator for a [`degenbot_rpc::cassette::RecordingTransport`].
    #[must_use]
    pub fn boxed(self) -> BoxTransport {
        BoxTransport::new(self)
    }

    fn forward(&self, req: RequestPacket) -> TransportFut<'static> {
        let mut live = self.live.clone();
        let mut history = self.history.clone();
        let through = self.stage.through();
        Box::pin(async move {
            match req {
                RequestPacket::Single(single) => {
                    let target = if historical_eth_call(&single, through) {
                        &mut history
                    } else {
                        &mut live
                    };
                    tower::Service::call(target, RequestPacket::Single(single)).await
                }
                RequestPacket::Batch(batch) => {
                    let mut out = Vec::with_capacity(batch.len());
                    for single in batch {
                        let target = if historical_eth_call(&single, through) {
                            &mut history
                        } else {
                            &mut live
                        };
                        match tower::Service::call(target, RequestPacket::Single(single)).await? {
                            ResponsePacket::Single(response) => out.push(response),
                            ResponsePacket::Batch(mut answered) => out.append(&mut answered),
                        }
                    }
                    Ok(ResponsePacket::Batch(out))
                }
            }
        })
    }
}

impl tower::Service<RequestPacket> for PriorTipState {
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

/// Whether `req` is an `eth_call` naming a block at or below the staged
/// inherited tip.
///
/// A request whose block id is absent, tagged, or not a quantity is NOT
/// historical: it rides the live chain, which is the answer it would get today.
fn historical_eth_call(req: &SerializedRequest, through: Option<u64>) -> bool {
    let Some(through) = through else {
        return false;
    };
    if req.method() != "eth_call" {
        return false;
    }
    let Some(params) = req
        .params()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok())
    else {
        return false;
    };
    let Some(hex) = params.get(1).and_then(Value::as_str).and_then(|id| {
        id.strip_prefix("0x")
            .filter(|hex| !hex.is_empty())
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
    }) else {
        return false;
    };
    hex <= through
}

/// The exact anchor at `height` on the recording node — the identity a seeded
/// `Forward` cursor claim states, and the one the recorded run proves.
///
/// # Errors
///
/// The node's refusal to resolve the height, as its own message.
pub async fn forward_cursor_anchor(
    provider: &AlloyProvider,
    chain_id: u64,
    height: u64,
) -> Result<ChainAnchor, String> {
    resolve_anchor_at_for_chain(provider, chain_id, height)
        .await
        .map_err(|e| format!("cursor anchor {height}: {e}"))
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

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use alloy::rpc::json_rpc::Id;

    fn request(method: &'static str, block: Option<&str>) -> SerializedRequest {
        let call: Value = serde_json::json!({
            "to": "0x0000000000000000000000000000000000000001",
            "data": "0x"
        });
        let params = match block {
            Some(block) => serde_json::json!([call, block]),
            None => serde_json::json!([call]),
        };
        SerializedRequest::try_from(Request::new(method, Id::Number(1), params)).unwrap()
    }

    /// Only a call at or below the staged tip is answered from the history
    /// transport; everything later rides the live chain.
    #[test]
    fn only_calls_at_or_below_the_staged_tip_are_historical() {
        let staged = Some(1_001);
        assert!(historical_eth_call(
            &request("eth_call", Some("0x3e9")),
            staged
        ));
        assert!(historical_eth_call(
            &request("eth_call", Some("0x0")),
            staged
        ));
        assert!(
            !historical_eth_call(&request("eth_call", Some("0x3ea")), staged),
            "a call past the staged tip is the live chain's"
        );
    }

    /// Nothing is historical while no tip is staged, and no other method is
    /// ever redirected — the decorator can only ever answer for the pass.
    #[test]
    fn an_unstaged_tip_or_a_non_call_rides_the_live_chain() {
        assert!(!historical_eth_call(
            &request("eth_call", Some("0x1")),
            None
        ));
        assert!(!historical_eth_call(
            &request("eth_getLogs", Some("0x1")),
            Some(10)
        ));
        assert!(
            !historical_eth_call(&request("eth_call", Some("latest")), Some(10)),
            "a tag is not a height: it keeps its live meaning"
        );
        assert!(
            !historical_eth_call(&request("eth_call", None), Some(10)),
            "a call naming no block rides the live chain"
        );
    }
}
