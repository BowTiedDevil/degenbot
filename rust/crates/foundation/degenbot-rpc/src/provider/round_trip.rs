//! The process-wide HTTP JSON-RPC round-trip counter and the tower layer that
//! counts it: the production twin of the cassette gates' round-trip counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
use alloy::transports::TransportFut;

/// The process-wide HTTP JSON-RPC round-trip counter — the production twin of
/// the cassette gates' round-trip counters (ADR-068 D6): every request packet
/// the standard-constructor HTTP transport dispatches counts once (a batch
/// packet is ONE wire round trip; a transport-level retry re-enters `call`,
/// so each attempt counts, exactly as a replay-served request would).
///
/// PASSIVE: one `Relaxed` `fetch_add` per dispatch — the request stream, its
/// order, and its bytes are untouched, so the golden RPC gates cannot move.
///
/// SCOPE, stated rather than papered over: HTTP only. The WS/IPC
/// constructors (the bot's subscription surfaces) are not layered, and
/// cassette/offline providers never reach [`AlloyProvider::build_provider`].
/// Under the single-writer one-shot updater processes this telemetry targets
/// (the CLI / fleet updater runs), the counted transport IS the updater
/// run's; a mixed-traffic process attributes concurrent HTTP traffic to
/// whichever updater chunk boundary brackets it. Delta two reads around a
/// phase to scope it — the same protocol the replay transport's
/// `served_snapshot` prescribes.
static HTTP_RPC_ROUND_TRIPS: AtomicU64 = AtomicU64::new(0);

/// The process-wide HTTP JSON-RPC round-trip count so far.
#[must_use]
pub fn rpc_round_trips() -> u64 {
    HTTP_RPC_ROUND_TRIPS.load(Ordering::Relaxed)
}

/// The counting tower layer: one increment per dispatched request packet.
/// Attached in [`AlloyProvider::build_provider`] next to the `ThrottleLayer`
/// arm (tower-shaped exactly like it — a `Layer` over the transport service).
/// `None` counts into the process-global production counter; a private instance
/// counter lets a test observe its own delta without any other test's traffic.
#[derive(Debug, Clone, Default)]
pub(super) struct RoundTripCountLayer {
    counter: Option<Arc<AtomicU64>>,
}

impl RoundTripCountLayer {
    /// A layer owning a private counter (tests observe this instance's delta
    /// without attaching to the process-global counter).
    #[cfg(test)]
    fn instance() -> Self {
        Self {
            counter: Some(Arc::new(AtomicU64::new(0))),
        }
    }

    #[cfg(test)]
    fn count(&self) -> u64 {
        self.counter
            .as_ref()
            .map_or_else(rpc_round_trips, |counter| counter.load(Ordering::Relaxed))
    }
}

impl<S> tower::Layer<S> for RoundTripCountLayer {
    type Service = RoundTripCountService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RoundTripCountService {
            inner,
            counter: self.counter.clone(),
        }
    }
}

/// The counting service — counts, then delegates; the delegate future is
/// boxed straight through (no clone, no `poll_ready` dance beyond the inner's).
#[derive(Debug, Clone)]
pub(super) struct RoundTripCountService<S> {
    inner: S,
    counter: Option<Arc<AtomicU64>>,
}

impl<S> tower::Service<RequestPacket> for RoundTripCountService<S>
where
    S: tower::Service<
            RequestPacket,
            Response = ResponsePacket,
            Error = alloy::transports::TransportError,
        > + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = ResponsePacket;
    type Error = alloy::transports::TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        match &self.counter {
            Some(counter) => {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                HTTP_RPC_ROUND_TRIPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        Box::pin(self.inner.call(req))
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "test fixture serialization fails loudly"
)]
mod round_trip_layer_tests {
    use super::*;
    use tower::Layer as _;
    use tower::Service as _;

    /// A pending-forever inner: the test only asserts the COUNT, never a
    /// response — the layer's contract is count-then-delegate.
    struct PendingInner;

    impl tower::Service<RequestPacket> for PendingInner {
        type Response = ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: RequestPacket) -> Self::Future {
            Box::pin(std::future::pending())
        }
    }

    /// One dispatched packet = exactly one counted round trip.
    #[test]
    fn counting_layer_counts_then_delegates() {
        let request = alloy::rpc::json_rpc::Request::<()>::new(
            "eth_blockNumber",
            alloy::rpc::json_rpc::Id::Number(1),
            (),
        )
        .serialize()
        .expect("request serializes");
        let layer = RoundTripCountLayer::instance();
        let mut service = layer.clone().layer(PendingInner);
        let before = layer.count();
        let _future = service.call(RequestPacket::from(request));
        assert_eq!(
            layer.count(),
            before + 1,
            "one dispatched packet = one counted round trip"
        );
    }
}
