//! The pending-tx feed pump: one reconnect loop for both pending-tx feeds.
//!
//! The `MEVBlocker` searcher feed and the chain-node txpool feed are one
//! pump: the deferred-start shell (`crate::feed_shell`), the telemetry
//! counters, the watchdog/reconnect loop, and the capped backoff curve that
//! resets once a session proves it can deliver events all live here once. The
//! only variance between the feeds is their wire protocol — the subscribe
//! method and what a notification frame means — and that variance is
//! [`FeedSession`].
//!
//! The reconnect curve is the workspace `RetryPolicy` curve
//! ([`degenbot_core::retry::RetryPolicy`]), consumed as a curve only: the
//! pump dials forever, so the policy's attempt bound is unused (the same
//! posture as `subscription`'s `newHeads` reconnect).

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Bytes, U256};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value as Json;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use degenbot_config::redact_uri;
use degenbot_core::retry::RetryPolicy;
use degenbot_core::{op_info, op_warn};
use degenbot_eventhub::{PendingTx, PendingTxPublisher};

/// The subscribe ack's request id, which the server mirrors.
pub(crate) const SUBSCRIBE_ID: u64 = 1;

/// The socket one feed session pumps: a WebSocket over the transport
/// `connect_async` established.
pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The pump's provisioning config: where to dial, the stall watchdog, and
/// the reconnect curve.
#[derive(Clone, Debug)]
pub(crate) struct PumpConfig {
    url: String,
    watchdog: Duration,
    reconnect: ReconnectBackoff,
}

impl PumpConfig {
    /// Provision a pump config over its dial target and its two backoff
    /// knobs: `initial_backoff` waits before the first redial, doubling per
    /// consecutive failure up to `max_backoff`.
    pub(crate) fn new(
        url: String,
        watchdog: Duration,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        Self {
            url,
            watchdog,
            reconnect: ReconnectBackoff::new(initial_backoff, max_backoff),
        }
    }
}

/// The pump's reconnect waits: the shared [`RetryPolicy`] curve plus the
/// pump's sequencing — one wait per dial attempt, and a delivering session
/// resets the sequence. The policy is consumed as a curve only (the pump
/// dials forever), so its attempt bound is unused.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReconnectBackoff {
    curve: RetryPolicy,
    attempt: u32,
}

impl ReconnectBackoff {
    /// The curve over two duration knobs: `initial` waits before the first
    /// redial, doubling per consecutive failure up to `cap`.
    pub(crate) fn new(initial: Duration, cap: Duration) -> Self {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        Self {
            curve: RetryPolicy::from_millis(u32::MAX, ms(initial), ms(cap), 0),
            attempt: 0,
        }
    }

    /// The wait before the next dial: the base delay for the first dial
    /// after a reset, doubling per consecutive failure up to the cap.
    pub(crate) fn next_wait(&mut self) -> Duration {
        self.attempt += 1;
        self.curve.capped_backoff(self.attempt)
    }

    /// A session that delivered events proved the transport: the next wait
    /// starts again at the base delay.
    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// The counters both feeds publish, over the ring's publishing end.
pub(crate) struct PumpShared {
    /// The publishing end of the feed's ring (the ring owns the capacity and
    /// the eviction counter the feed reports).
    source: PendingTxPublisher,
    connected: AtomicBool,
    accepted: AtomicU64,
    rejected_chain_id: AtomicU64,
    rejected_parse: AtomicU64,
    mine_misses: AtomicU64,
    reconnects: AtomicU64,
    invalid_url: AtomicU64,
    last_event_unix_ms: AtomicU64,
}

impl PumpShared {
    /// Mint the counters over a ring's publishing end. Nothing is dialed.
    pub(crate) fn new(source: PendingTxPublisher) -> Self {
        Self {
            source,
            connected: AtomicBool::new(false),
            accepted: AtomicU64::new(0),
            rejected_chain_id: AtomicU64::new(0),
            rejected_parse: AtomicU64::new(0),
            mine_misses: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            invalid_url: AtomicU64::new(0),
            last_event_unix_ms: AtomicU64::new(0),
        }
    }

    /// Publish a typed frame: count it, stamp it, and hand it to the ring.
    pub(crate) fn push(&self, ev: PendingTx) {
        self.accepted.fetch_add(1, Ordering::Relaxed);
        self.last_event_unix_ms
            .store(degenbot_core::time::unix_ms(), Ordering::Relaxed);
        self.source.push(ev);
    }

    /// Advance one classification counter.
    pub(crate) fn count(&self, which: Count) {
        let c = match which {
            Count::RejectedChainId => &self.rejected_chain_id,
            Count::RejectedParse => &self.rejected_parse,
            Count::MineMisses => &self.mine_misses,
            Count::Reconnects => &self.reconnects,
            Count::InvalidUrl => &self.invalid_url,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// One snapshot of every counter, which a feed's status maps from.
    pub(crate) fn counters(&self) -> PumpCounters {
        PumpCounters {
            connected: self.connected.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            dropped_ring: self.source.dropped(),
            rejected_chain_id: self.rejected_chain_id.load(Ordering::Relaxed),
            rejected_parse: self.rejected_parse.load(Ordering::Relaxed),
            mine_misses: self.mine_misses.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            invalid_url: self.invalid_url.load(Ordering::Relaxed),
            last_event_unix_ms: self.last_event_unix_ms.load(Ordering::Relaxed),
        }
    }
}

/// Which counter a wire classification advances.
#[derive(Clone, Copy)]
pub(crate) enum Count {
    RejectedChainId,
    RejectedParse,
    MineMisses,
    Reconnects,
    InvalidUrl,
}

/// One snapshot of the pump counters; the shared vocabulary both feeds'
/// public status structs map from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PumpCounters {
    pub(crate) connected: bool,
    pub(crate) accepted: u64,
    pub(crate) dropped_ring: u64,
    pub(crate) rejected_chain_id: u64,
    pub(crate) rejected_parse: u64,
    pub(crate) mine_misses: u64,
    pub(crate) reconnects: u64,
    pub(crate) invalid_url: u64,
    pub(crate) last_event_unix_ms: u64,
}

/// How a session ended: the host stopped it, the server closed it, the
/// watchdog reaped a frame-silent socket, or the subscribe handshake came back
/// without a subscription id.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SessionEnd {
    Stopped,
    Closed,
    Stall,
    /// The subscribe ack carried no subscription id — an error reply, or a
    /// result that is not a string — so no notification on this socket could
    /// ever be matched. The session ends so the reconnect loop re-dials.
    Handshake,
    /// The peer closed the socket and supplied its own close evidence, if
    /// any was present on the frame.
    PeerClose {
        code: Option<u16>,
        reason: Option<String>,
    },
}

impl SessionEnd {
    /// The disconnect event's classification plus whatever close evidence the
    /// peer supplied; the ends that carry no peer evidence report none.
    fn disconnect_evidence(&self) -> (&'static str, Option<u16>, Option<&str>) {
        match self {
            Self::Stall => ("stall", None, None),
            Self::Handshake => ("handshake", None, None),
            Self::PeerClose { code, reason } => ("peer close", *code, reason.as_deref()),
            Self::Stopped | Self::Closed => ("closed", None, None),
        }
    }
}

/// What a wire handler wants after one frame: keep reading, or close the
/// session (a reply it must send could not be written).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FrameVerdict {
    Continue,
    Closed,
}

/// One feed's wire protocol: the subscribe method it handshakes with and
/// what a notification frame means on it. The pump owns everything else —
/// the dial, the watchdog, the reconnect curve, the counters.
pub(crate) trait FeedSession: Send + 'static {
    /// The log label naming the feed (`"backrun feed"`, `"txpool feed"`).
    const LABEL: &'static str;
    /// The `eth_subscribe` method this feed handshakes with.
    const SUBSCRIBE_METHOD: &'static str;

    /// Handle one parsed JSON frame that is not the subscribe ack. `sub_id`
    /// is the subscription id the ack carried, once it has arrived; `ws` is
    /// the session's socket, for a wire that issues requests of its own.
    fn handle_frame(
        &mut self,
        ws: &mut WsStream,
        shared: &PumpShared,
        sub_id: Option<&str>,
        frame: Json,
    ) -> impl Future<Output = FrameVerdict> + Send;
}

/// The JSON hex-field parses the pending-tx wires share: `0x` optional,
/// radix 16, `None` on any shape or digit failure.
pub(crate) fn str_field<'a>(v: &'a Json, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Json::as_str)
}

/// [`str_field`]'s u64 read.
pub(crate) fn hex_u64(v: Option<&Json>) -> Option<u64> {
    let s = v?.as_str()?;
    u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()
}

/// [`str_field`]'s u128 read.
pub(crate) fn hex_u128(v: Option<&Json>) -> Option<u128> {
    let s = v?.as_str()?;
    u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok()
}

/// [`str_field`]'s `U256` read under this door's own dispatch — strip AT MOST
/// one LOWERCASE `0x`, then read the body as hex — with the digits/emptiness
/// rule owned by the family's one home
/// (`degenbot_core::hex_utils::parse_hex_digits`, no trim, no prefix handling).
///
/// Lowercase-only is the baseline shape: `"0X10"` was never a prefix here (it
/// failed the radix-16 read), and a doubled prefix fails the same way. `ruint`
/// reads `""` as ZERO and skips `_` separators, so `"_"` and `"0x_"` would
/// otherwise land as the quantity zero the wire never sent.
pub(crate) fn hex_u256(s: &str) -> Option<U256> {
    degenbot_core::hex_utils::parse_hex_digits::<U256>(s.strip_prefix("0x").unwrap_or(s)).ok()
}

/// The frame's signed wire bytes — `raw`, the feeds' own extension (a node's tx
/// object has no such field).
///
/// ONE rule governs the zero-byte spellings `""` and `"0x"`: they carry no wire
/// bytes, so they ARE the unsigned omission — the same fact as an absent `raw`
/// — and land as `None`. This is that rule's one home; the capture loader
/// (`degenbot_strategy::frame_pipeline::parse_frame_line`) drops a line that
/// spells one as a hand-authored guard, not as a second reading of the fact,
/// because a capture is written from these frames and the write half
/// (`frame_trace_payload`) spells the omission as absent — no producer ever
/// writes zero bytes there.
///
/// `Some(None)` is the omission, `Some(Some(bytes))` the wire bytes verbatim,
/// and `None` a present spelling that does not read, which the caller counts
/// and drops the frame for.
#[expect(
    clippy::option_option,
    reason = "the wire's three outcomes: None is a refused spelling, Some(None) the omission, Some(Some) the signed bytes"
)]
pub(crate) fn raw_wire_bytes(shared: &PumpShared, v: &Json) -> Option<Option<Bytes>> {
    match v.get("raw") {
        None | Some(Json::Null) => Some(None),
        Some(x) => {
            let Some(bytes) = x.as_str().and_then(|s| alloy::hex::decode(s).ok()) else {
                shared.count(Count::RejectedParse);
                return None;
            };
            Some(Some(Bytes::from(bytes)).filter(|bytes: &Bytes| !bytes.is_empty()))
        }
    }
}

/// The pump's reconnect loop: dial, run one session, wait the reconnect
/// curve, repeat — until the host stops it. A session that delivered events
/// resets the curve before the next wait.
pub(crate) async fn run_loop<S: FeedSession>(
    cfg: PumpConfig,
    shared: Arc<PumpShared>,
    mut wire: S,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut reconnect = cfg.reconnect;
    let redacted_url = redact_uri(&cfg.url);
    loop {
        if *stop_rx.borrow() {
            return;
        }
        shared.connected.store(false, Ordering::Relaxed);
        let request = match cfg.url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                op_warn!(domain = rpc, url = %redacted_url, e = %e, "{}: invalid url", S::LABEL);
                shared.count(Count::InvalidUrl);
                shared.connected.store(false, Ordering::Relaxed);
                return;
            }
        };
        let socket = match tokio::time::timeout(cfg.watchdog, connect_async(request)).await {
            Ok(Ok((ws, _resp))) => {
                op_info!(domain = rpc, url = %redacted_url, "{}: connected", S::LABEL);
                ws
            }
            Ok(Err(e)) => {
                shared.count(Count::Reconnects);
                op_warn!(domain = rpc, %e, "{}: connect failed", S::LABEL);
                tokio::time::sleep(reconnect.next_wait()).await;
                continue;
            }
            Err(_) => {
                shared.count(Count::Reconnects);
                op_warn!(domain = rpc, "{}: connect timeout", S::LABEL);
                tokio::time::sleep(reconnect.next_wait()).await;
                continue;
            }
        };
        let accepted_before = shared.accepted.load(Ordering::Relaxed);
        match run_session(socket, &shared, cfg.watchdog, &mut wire, &mut stop_rx).await {
            SessionEnd::Stopped => {
                op_info!(domain = rpc, url = %redacted_url, "{}: stopped", S::LABEL);
                return;
            }
            end @ (SessionEnd::Closed
            | SessionEnd::Stall
            | SessionEnd::Handshake
            | SessionEnd::PeerClose { .. }) => {
                let session_accepted = shared.accepted.load(Ordering::Relaxed) - accepted_before;
                if session_accepted > 0 {
                    reconnect.reset();
                }
                shared.connected.store(false, Ordering::Relaxed);
                shared.count(Count::Reconnects);
                let (reason, close_code, close_reason) = end.disconnect_evidence();
                op_info!(
                    domain = rpc,
                    url = %redacted_url,
                    reason,
                    close_code = ?close_code,
                    close_reason = ?close_reason,
                    session_accepted,
                    reconnects = shared.reconnects.load(Ordering::Relaxed),
                    "{}: disconnected", S::LABEL
                );
                tokio::time::sleep(reconnect.next_wait()).await;
            }
        }
    }
}

/// One connected session: the subscribe handshake, then frames until the
/// wire closes it, the server closes the socket, the watchdog reaps a
/// frame-silent socket, or the host stops the pump.
async fn run_session<S: FeedSession>(
    mut ws: WsStream,
    shared: &PumpShared,
    watchdog: Duration,
    wire: &mut S,
    stop_rx: &mut watch::Receiver<bool>,
) -> SessionEnd {
    let sub_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": SUBSCRIBE_ID,
        "method": "eth_subscribe",
        "params": [S::SUBSCRIBE_METHOD]
    });
    if let Err(e) = ws.send(Message::Text(sub_req.to_string().into())).await {
        op_warn!(domain = rpc, %e, "{}: subscribe send failed", S::LABEL);
        return SessionEnd::Closed;
    }
    let mut sub_id: Option<String> = None;
    shared.connected.store(true, Ordering::Relaxed);
    loop {
        let frame = tokio::select! {
            () = tokio::time::sleep(watchdog) => return SessionEnd::Stall,
            // Wildcard `_` is deliberate: `changed()` also yields `Err` on a dropped stop sender, and this arm must fire then too so a closed watch ends the session promptly instead of waiting out the watchdog.
            _ = stop_rx.changed() => {
                let _ = ws.send(Message::Close(None)).await;
                return SessionEnd::Stopped;
            }
            f = ws.next() => match f {
                None => return SessionEnd::Closed,
                Some(Err(e)) => {
                    op_warn!(domain = rpc, %e, "{}: stream error", S::LABEL);
                    return SessionEnd::Closed;
                }
                Some(Ok(m)) => m,
            },
        };
        match frame {
            Message::Text(t) => {
                let Ok(v): Result<Json, _> = serde_json::from_str(t.as_str()) else {
                    shared.count(Count::RejectedParse);
                    continue;
                };
                // Subscribe ack: mirror id, string result, no `method` field.
                if v.get("method").is_none()
                    && v.get("id").and_then(Json::as_u64) == Some(SUBSCRIBE_ID)
                {
                    // Error before result: a JSON-RPC error reply is never
                    // data, so a non-null `error` refuses the ack even when a
                    // string `result` rides along — reading that result first
                    // would install it as the subscription id and log
                    // "subscribed" on a handshake that failed. The
                    // error-first classifiers only see frames AFTER this arm,
                    // so the refusal happens here.
                    if v.get("error").is_some_and(|e| !e.is_null()) {
                        shared.count(Count::RejectedParse);
                        op_warn!(
                            domain = rpc,
                            error = ?v
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(Json::as_str),
                            "{}: subscribe ack carried an error reply",
                            S::LABEL
                        );
                        return SessionEnd::Handshake;
                    }
                    // An ack with no subscription id leaves every later
                    // notification unmatchable, and pumping on kept the watchdog
                    // fed: the socket neither reconnected nor subscribed while
                    // deliveries counted as parse rejects. The handshake failed,
                    // so the session ends and the reconnect loop re-dials.
                    let Some(id) = v.get("result").and_then(Json::as_str) else {
                        shared.count(Count::RejectedParse);
                        op_warn!(
                            domain = rpc,
                            error = ?v
                                .get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(Json::as_str),
                            result_present = v.get("result").is_some(),
                            "{}: subscribe ack carried no subscription id",
                            S::LABEL
                        );
                        return SessionEnd::Handshake;
                    };
                    sub_id = Some(id.to_string());
                    op_info!(domain = rpc, subscription = %id, "{}: subscribed", S::LABEL);
                    continue;
                }
                match wire
                    .handle_frame(&mut ws, shared, sub_id.as_deref(), v)
                    .await
                {
                    FrameVerdict::Continue => {}
                    FrameVerdict::Closed => return SessionEnd::Closed,
                }
            }
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Message::Close(frame) => {
                return SessionEnd::PeerClose {
                    code: frame.as_ref().map(|f| u16::from(f.code)),
                    reason: frame
                        .as_ref()
                        .map(|f| f.reason.as_str())
                        .filter(|r| !r.is_empty())
                        .map(str::to_owned),
                };
            }
            Message::Binary(_) => shared.count(Count::RejectedParse),
            Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Mutex;

    use tokio_tungstenite::accept_async;

    use degenbot_eventhub::detached_pending_ring;

    use super::*;

    /// The digit-free family at the shared `U256` feed door (`hex_u256`, read by
    /// the backrun, txpool and frame-quantity doors alike): ruint reads `""` as
    /// zero AND skips `_` separators, so both spellings must refuse rather than
    /// land as the quantity zero the wire never sent.
    #[test]
    fn the_hex_u256_door_refuses_digit_free_bodies_in_every_spelling() {
        for text in ["", "_", "__", "0x_", "0x__"] {
            assert!(
                super::hex_u256(text).is_none(),
                "feed quantity {text:?} must refuse a digit-free body"
            );
        }
        // The pinned readable cases.
        assert_eq!(super::hex_u256("0x7"), Some(U256::from(7u8)));
        assert_eq!(super::hex_u256("7"), Some(U256::from(7u8)));
        assert_eq!(super::hex_u256("1_0"), Some(U256::from(16u8)));
        // The baseline dispatch stripped ONE lowercase `0x` and read radix 16:
        // an uppercase prefix was never a prefix, so `"0X10"` refuses.
        assert!(
            super::hex_u256("0X10").is_none(),
            "an uppercase prefix was never the feed's hex arm"
        );
        assert!(
            super::hex_u256("0x0x10").is_none(),
            "a doubled prefix refuses"
        );
    }

    /// The pump's reconnect contract, as literals derived from the curve
    /// spec: the wait before each dial starts at the base delay and doubles
    /// per failed dial up to the cap, and a delivering session resets the
    /// sequence back to the base delay.
    #[test]
    fn reconnect_waits_double_and_cap_and_reset_on_delivery() {
        let mut reconnect =
            ReconnectBackoff::new(Duration::from_millis(20), Duration::from_millis(50));
        assert_eq!(reconnect.next_wait(), Duration::from_millis(20));
        assert_eq!(reconnect.next_wait(), Duration::from_millis(40));
        assert_eq!(reconnect.next_wait(), Duration::from_millis(50));
        assert_eq!(reconnect.next_wait(), Duration::from_millis(50));
        reconnect.reset();
        assert_eq!(reconnect.next_wait(), Duration::from_millis(20));
    }

    /// A wire that reads whatever it is handed and never ends the session.
    struct SilentWire;

    impl FeedSession for SilentWire {
        const LABEL: &'static str = "test feed";
        const SUBSCRIBE_METHOD: &'static str = "test_subscription";

        fn handle_frame(
            &mut self,
            _ws: &mut WsStream,
            _shared: &PumpShared,
            _sub_id: Option<&str>,
            _frame: Json,
        ) -> impl Future<Output = FrameVerdict> + Send {
            std::future::ready(FrameVerdict::Continue)
        }
    }

    /// Acceptance pin for the stop arm of the session frame `select!` (the
    /// `_ = stop_rx.changed()` arm just above). `watch::Receiver::changed()`
    /// resolves to `Err` when the stop sender is dropped WITHOUT a send; the
    /// wildcard binding makes the arm fire on that `Err` too, so a closed stop
    /// watch ends the session promptly as `SessionEnd::Stopped`. An
    /// `Ok(()) = stop_rx.changed()` binding leaves the arm disabled in that
    /// case and the session waits out the watchdog (returning `Stall` here).
    ///
    /// Shape: this drives the real `run_session` directly against a silent
    /// mock WS, because the public feed APIs cannot drop the sender without a
    /// send — both `stop()` and `Drop` call `stop_tx.send(true)`, an `Ok`
    /// change, never the sender-drop this arm exists to catch.
    #[tokio::test]
    async fn dropped_stop_sender_ends_the_session_as_stopped() {
        // Mock server: accept one connection and hold it open, relaying
        // nothing — so the ws.next() arm stays pending.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                if let Ok(mut ws) = accept_async(stream).await {
                    while let Some(Ok(_)) = ws.next().await {}
                }
            }
        });
        let ws_url = format!("ws://127.0.0.1:{}", addr.port());
        let request = ws_url.as_str().into_client_request().unwrap();
        let (ws, _resp) = connect_async(request).await.unwrap();

        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = PumpShared::new(source);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        // Sender dropped with no send: the receiver can only observe the
        // closed channel, so `changed()` resolves to `Err`.
        drop(stop_tx);

        let mut wire = SilentWire;
        let end = run_session(ws, &shared, Duration::from_secs(2), &mut wire, &mut stop_rx).await;
        assert_eq!(
            end,
            SessionEnd::Stopped,
            "a dropped stop sender must end the session as Stopped, not wait out the watchdog"
        );
    }

    #[tokio::test]
    async fn an_invalid_url_is_counted_in_the_status_and_ends_the_loop() {
        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = Arc::new(PumpShared::new(source));
        let cfg = PumpConfig::new(
            "not a websocket url".to_string(),
            Duration::from_secs(1),
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
        let (stop_tx, stop_rx) = watch::channel(false);

        run_loop(cfg, Arc::clone(&shared), SilentWire, stop_rx).await;

        let counters = shared.counters();
        assert_eq!(counters.invalid_url, 1);
        assert!(!counters.connected);
        assert_eq!(counters.accepted, 0);
        drop(stop_tx);
    }

    /// Diagnostic redaction pin: the invalid-URL warning routes the endpoint
    /// through `redact_uri`, so userinfo and credential query values never
    /// reach a rendered log line even when the dial target is malformed.
    #[tokio::test]
    async fn invalid_url_warning_redacts_endpoint_credentials() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let capture = degenbot_core::telemetry::test_support::Capture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = Arc::new(PumpShared::new(source));
        let cfg = PumpConfig::new(
            "user:secret@not a websocket url?api_key=abc".to_string(),
            Duration::from_secs(1),
            Duration::from_millis(10),
            Duration::from_millis(20),
        );
        let (stop_tx, stop_rx) = watch::channel(false);

        run_loop(cfg, Arc::clone(&shared), SilentWire, stop_rx).await;

        let events = capture.events();
        assert!(!events.is_empty(), "the invalid url warning was emitted");
        let text = events.join("\n");
        assert!(
            text.contains("not a websocket url?api_key=REDACTED"),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("abc"), "{text}");
        drop(stop_tx);
    }

    /// A client socket against a mock server that answers the subscribe request
    /// with `ack`; when `then` carries a frame the server relays it and closes,
    /// and otherwise it holds the socket open (an ack-driven end needs no close).
    async fn socket_answered_with(ack: String, then: Option<String>) -> WsStream {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                if let Ok(mut ws) = accept_async(stream).await {
                    let _ = ws.next().await;
                    let _ = ws.send(Message::Text(ack.into())).await;
                    if let Some(frame) = then {
                        let _ = ws.send(Message::Text(frame.into())).await;
                        let _ = ws.send(Message::Close(None)).await;
                    }
                    while let Some(Ok(_)) = ws.next().await {}
                }
            }
        });
        let ws_url = format!("ws://127.0.0.1:{}", addr.port());
        let request = ws_url.as_str().into_client_request().unwrap();
        let (ws, _resp) = connect_async(request).await.unwrap();
        ws
    }

    /// A wire that records the subscription id the pump hands it, and never
    /// ends the session.
    struct RecordingWire {
        seen: Arc<Mutex<Option<String>>>,
    }

    impl FeedSession for RecordingWire {
        const LABEL: &'static str = "recording feed";
        const SUBSCRIBE_METHOD: &'static str = "test_subscription";

        fn handle_frame(
            &mut self,
            _ws: &mut WsStream,
            _shared: &PumpShared,
            sub_id: Option<&str>,
            _frame: Json,
        ) -> impl Future<Output = FrameVerdict> + Send {
            *self.seen.lock().unwrap() = sub_id.map(str::to_owned);
            std::future::ready(FrameVerdict::Continue)
        }
    }

    /// The handshake contract: an ack that carries no subscription id — a
    /// JSON-RPC error reply here — must END the session so the reconnect loop
    /// re-dials and re-subscribes. Leaving `sub_id` at `None` and pumping on
    /// kept the socket alive behind a watchdog every frame resets, so the feed
    /// neither reconnected nor resubscribed while each delivery counted as a
    /// parse reject and nothing was accepted.
    #[tokio::test]
    async fn an_ack_without_a_subscription_id_ends_the_session() {
        let ack = serde_json::json!({
            "jsonrpc": "2.0",
            "id": SUBSCRIBE_ID,
            "error": { "code": -32601, "message": "the method does not exist" }
        })
        .to_string();
        let ws = socket_answered_with(ack, None).await;

        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = PumpShared::new(source);
        let (_stop_tx, mut stop_rx) = watch::channel(false);
        let mut wire = SilentWire;
        let end = run_session(ws, &shared, Duration::from_secs(2), &mut wire, &mut stop_rx).await;

        assert_eq!(
            end,
            SessionEnd::Handshake,
            "an ack with no subscription id must end the session, never leave it pumping unsubscribed"
        );
        assert_eq!(
            shared.counters().rejected_parse,
            1,
            "the refused ack is counted exactly once"
        );
    }

    /// The other side of the same arm: a string result IS the subscription id,
    /// and it reaches the wire so a notification can be matched against it.
    #[tokio::test]
    async fn a_string_ack_subscribes_and_hands_the_id_to_the_wire() {
        let ack = serde_json::json!({ "jsonrpc": "2.0", "id": SUBSCRIBE_ID, "result": "0xabc" })
            .to_string();
        let notice = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_subscription",
            "params": { "subscription": "0xabc", "result": {} }
        })
        .to_string();
        let ws = socket_answered_with(ack, Some(notice)).await;

        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = PumpShared::new(source);
        let (_stop_tx, mut stop_rx) = watch::channel(false);
        let seen = Arc::new(Mutex::new(None));
        let mut wire = RecordingWire {
            seen: Arc::clone(&seen),
        };
        let end = run_session(ws, &shared, Duration::from_secs(2), &mut wire, &mut stop_rx).await;

        assert!(
            matches!(end, SessionEnd::Closed | SessionEnd::PeerClose { .. }),
            "the mock holds the socket until the test drops it: {end:?}"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            Some("0xabc".to_string()),
            "the ack's string result is the subscription id the wire matches against"
        );
        assert_eq!(shared.counters().rejected_parse, 0);
    }

    /// Error-before-result in the ack arm: a JSON-RPC error reply is never
    /// data, so an error ack that ALSO carries a string `result` must be
    /// refused on the error before that result is read — otherwise the result
    /// installs as the subscription id and the feed logs "subscribed" while
    /// the handshake actually failed. The error-first classifiers only see
    /// frames AFTER this arm, so the refusal can only happen here.
    #[tokio::test]
    async fn an_error_ack_with_a_string_result_ends_the_session_without_installing_the_id() {
        let ack = serde_json::json!({
            "jsonrpc": "2.0",
            "id": SUBSCRIBE_ID,
            "error": { "code": -32601, "message": "the method does not exist" },
            "result": "0xabc"
        })
        .to_string();
        let ws = socket_answered_with(ack, None).await;

        let (source, _ring) = detached_pending_ring(NonZeroUsize::new(8).unwrap());
        let shared = PumpShared::new(source);
        let (_stop_tx, mut stop_rx) = watch::channel(false);
        let seen = Arc::new(Mutex::new(None));
        let mut wire = RecordingWire {
            seen: Arc::clone(&seen),
        };
        let end = run_session(ws, &shared, Duration::from_secs(2), &mut wire, &mut stop_rx).await;

        assert_eq!(
            end,
            SessionEnd::Handshake,
            "an error ack carrying a string result must end the session on the error, never install the result as the subscription id"
        );
        assert_eq!(
            shared.counters().rejected_parse,
            1,
            "the refused error ack is counted exactly once"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            None,
            "the error reply's result is never handed to the wire as a subscription id"
        );
    }
}
