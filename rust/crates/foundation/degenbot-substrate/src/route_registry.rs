//! Boot-time route registry: the Rust-owned pool world-view of one host
//! process, frozen at registration.
//!
//! A pending-transaction runtime otherwise rebuilds its connector world-view
//! per driver: a DB-index scan, a discovery graph over its edges, and a decoder
//! registration table. This module owns that snapshot ONCE at boot and hands it
//! out as a shared handle, so a strategy reads the same frozen pool set rather
//! than paying for a rebuild.
//!
//! Scope of "frozen": the POOL SET is fixed for the run (registration-time
//! snapshot; hot reload is out of scope). Live pool *state* — reserves,
//! liquidity, reorgs — remains the driver's runtime and is not represented
//! here.
//!
//! The connector index is address-keyed only for V2/V3 (`pools` table); V4 is a
//! `(pool_manager, pool_id)` identity with no single-address pool key, so
//! [`RouteRegistry::is_registered_pool`] answers for the address-keyed set and
//! explicitly excludes V4.

use alloy::primitives::Address;
use degenbot_pathfinding::PoolKind;

use crate::connector_index::V2ConnectorIndex;

use super::sim_anchor::SimAnchorOracle;

/// The pool families the host's Uniswap decoder table covers, mirrored from
/// [`LogDispatcher::with_uniswap_decoders`](crate::log_dispatcher::LogDispatcher::with_uniswap_decoders)
/// (V2 `Sync`; V3 canonical/Pancake `Swap` + `Mint`/`Burn`; V4 `Swap` +
/// `ModifyLiquidity`). Frozen at boot alongside the pool set; the
/// `decoder_table_matches_the_mirror` test dispatches a representative log
/// from each family through the live Uniswap decoder table so the mirror
/// cannot silently drift.
pub const DECODER_POOL_KINDS: [PoolKind; 3] = [PoolKind::V2, PoolKind::V3, PoolKind::V4];

/// The boot-time world-view a host builds once and shares by handle.
#[derive(Debug)]
pub struct RouteRegistry {
    index: V2ConnectorIndex,
}

impl RouteRegistry {
    /// Take ownership of the once-loaded connector index. Construction is the
    /// snapshot: no later call reloads it.
    #[must_use]
    pub fn new(index: V2ConnectorIndex) -> Self {
        Self { index }
    }

    /// The frozen connector index. Consumers that need edge lookups (not just
    /// membership) read it here.
    #[must_use]
    pub fn index(&self) -> &V2ConnectorIndex {
        &self.index
    }

    /// The member question: is `address` one of the pools in the frozen set?
    ///
    /// Address-keyed V2/V3 pools only — a V4 pool is identified by
    /// `(pool_manager, pool_id)`, not a pool address, and the boot index holds
    /// no V4 lane. Callers asking about a V4 manager address get `false` by
    /// design, not by omission.
    #[must_use]
    pub fn is_registered_pool(&self, address: &Address) -> bool {
        self.index.edge_by_address(*address).is_some()
            || self.index.v3_edge_by_address(*address).is_some()
    }

    /// Total address-keyed pools in the frozen set (V2 + V3).
    #[must_use]
    pub fn registered_pool_count(&self) -> usize {
        self.index.len() + self.index.v3_len()
    }

    /// Whether the host has a decoder for `kind` (see [`DECODER_POOL_KINDS`]).
    #[must_use]
    pub fn decodes_pool_kind(&self, kind: PoolKind) -> bool {
        DECODER_POOL_KINDS.contains(&kind)
    }

    /// The frozen decoder-family mirror.
    #[must_use]
    pub fn decoder_pool_kinds(&self) -> &'static [PoolKind] {
        &DECODER_POOL_KINDS
    }
}

impl SimAnchorOracle for RouteRegistry {
    /// The frozen index answers membership; the registry carries no engine
    /// state, so the divergence-probe default (`None`) applies.
    fn is_registered_pool(&self, address: &Address) -> bool {
        RouteRegistry::is_registered_pool(self, address)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::connector_index::V3Edge;
    use crate::log_dispatcher::LogDispatcher;
    use degenbot_core::fee::V2FeePair;

    fn v2_edge(pool_id: u64, address: Address) -> crate::connector_index::V2Edge {
        crate::connector_index::V2Edge {
            pool_id,
            token0_id: 10,
            token1_id: 20,
            address,
            fees: V2FeePair::from_discovered(Some(3), Some(3), Some(1_000)),
            variant: degenbot_uniswap::dex_identity::DexVariant::UniswapV2,
            factory: alloy::primitives::Address::ZERO,
            stable_swap: false,
        }
    }

    fn v3_edge(pool_id: u64, address: Address) -> V3Edge {
        V3Edge {
            pool_id,
            token0_id: 10,
            token1_id: 20,
            address,
            fee: 500,
            tick_spacing: 10,
            layout: degenbot_pools::ConcentratedLiquiditySlotLayout::UniswapV3,
        }
    }

    fn fixture() -> (RouteRegistry, Address, Address, Address) {
        let v2_addr = Address::new([0x11; 20]);
        let v3_addr = Address::new([0x22; 20]);
        let absent = Address::new([0x33; 20]);
        let mut index = V2ConnectorIndex::default();
        index.push_edge(v2_edge(1, v2_addr));
        index.push_v3_edge(v3_edge(2, v3_addr));
        (RouteRegistry::new(index), v2_addr, v3_addr, absent)
    }

    /// Membership is pinned by the fixture's explicit addresses, not by a
    /// second copy of the implementation's own expression.
    #[test]
    fn membership_matches_the_index_by_address_maps() {
        let (registry, v2_addr, v3_addr, absent) = fixture();
        assert!(registry.is_registered_pool(&v2_addr), "V2 fixture member");
        assert!(registry.is_registered_pool(&v3_addr), "V3 fixture member");
        assert!(!registry.is_registered_pool(&absent), "absent address");
        assert_eq!(registry.registered_pool_count(), 2);
    }

    /// Two consumers share one frozen registry value: the shared handle keeps
    /// both consumers on the same pool set and count (a rebuild would diverge
    /// once a fixture's index changes).
    #[test]
    fn shared_by_handle_not_rebuilt() {
        let (registry, v2_addr, v3_addr, absent) = fixture();
        let shared = Arc::new(registry);
        let first = Arc::clone(&shared);
        let second = Arc::clone(&shared);
        assert!(first.is_registered_pool(&v2_addr));
        assert!(first.is_registered_pool(&v3_addr));
        assert!(!first.is_registered_pool(&absent));
        assert!(!second.is_registered_pool(&absent));
        assert_eq!(
            first.registered_pool_count(),
            second.registered_pool_count()
        );
        assert_eq!(first.decoder_pool_kinds(), second.decoder_pool_kinds());
    }

    fn wrap_log(inner: alloy::primitives::Log) -> alloy::rpc::types::Log {
        alloy::rpc::types::Log {
            inner,
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        }
    }

    /// A minimal valid V2 `Sync` log.
    fn sync_log() -> alloy::rpc::types::Log {
        let mut data = vec![0u8; 64];
        data[..32].copy_from_slice(&alloy::primitives::U256::from(1u64).to_be_bytes::<32>());
        data[32..].copy_from_slice(&alloy::primitives::U256::from(2u64).to_be_bytes::<32>());
        wrap_log(alloy::primitives::Log::new_unchecked(
            Address::new([0x11; 20]),
            vec![degenbot_decoders::v2_sync_decoder::V2_SYNC_TOPIC],
            alloy::primitives::Bytes::from(data),
        ))
    }

    /// A minimal valid V3 `Swap` log.
    fn v3_swap_log() -> alloy::rpc::types::Log {
        let sp = alloy::primitives::U256::from(1u64) << 96u32;
        let mut data = Vec::with_capacity(160);
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(&sp.to_be_bytes::<32>());
        let mut liq_word = [0u8; 32];
        liq_word[16..32].copy_from_slice(&1_100_000u128.to_be_bytes());
        data.extend_from_slice(&liq_word);
        let mut tick_word = [0u8; 32];
        tick_word[28..32].copy_from_slice(&1i32.to_be_bytes());
        data.extend_from_slice(&tick_word);
        wrap_log(alloy::primitives::Log::new_unchecked(
            Address::new([0x22; 20]),
            vec![
                degenbot_decoders::v3_swap_decoder::V3_SWAP_TOPIC,
                alloy::primitives::B256::left_padding_from(&[0xaau8; 20]),
                alloy::primitives::B256::left_padding_from(&[0xbbu8; 20]),
            ],
            alloy::primitives::Bytes::from(data),
        ))
    }

    /// A minimal valid V4 `Swap` log.
    fn v4_swap_log() -> alloy::rpc::types::Log {
        let sp = alloy::primitives::U256::from(1u64) << 96u32;
        let mut data = Vec::with_capacity(192);
        for word in [
            alloy::primitives::U256::ZERO,
            alloy::primitives::U256::ZERO,
            sp,
            alloy::primitives::U256::from(1u64),
            alloy::primitives::U256::ZERO,
            alloy::primitives::U256::from(500u64),
        ] {
            data.extend_from_slice(&word.to_be_bytes::<32>());
        }
        wrap_log(alloy::primitives::Log::new_unchecked(
            Address::new([0x44; 20]),
            vec![
                degenbot_decoders::v4_swap_decoder::V4_SWAP_TOPIC,
                alloy::primitives::B256::repeat_byte(0x55),
                alloy::primitives::B256::left_padding_from(&[0xaau8; 20]),
            ],
            alloy::primitives::Bytes::from(data),
        ))
    }

    /// The decoder mirror is pinned through the live decoder table: a
    /// representative log from each mirrored family decodes to that family.
    #[test]
    #[expect(
        clippy::panic,
        reason = "the live Uniswap decoder table must decode a log from every mirrored family"
    )]
    fn decoder_table_matches_the_mirror() {
        let dispatcher = LogDispatcher::with_uniswap_decoders();
        let families: [(PoolKind, alloy::rpc::types::Log); 3] = [
            (PoolKind::V2, sync_log()),
            (PoolKind::V3, v3_swap_log()),
            (PoolKind::V4, v4_swap_log()),
        ];
        for (kind, log) in &families {
            let decoded = dispatcher.try_decode_log(log).unwrap_or_else(|| {
                panic!("the live Uniswap decoder table must decode a {kind:?} log")
            });
            let observed = match decoded {
                crate::log_dispatcher::DecodedPoolEvent::V2Sync { .. } => PoolKind::V2,
                crate::log_dispatcher::DecodedPoolEvent::V3Swap { .. }
                | crate::log_dispatcher::DecodedPoolEvent::V3Liquidity { .. } => PoolKind::V3,
                crate::log_dispatcher::DecodedPoolEvent::V4Swap { .. }
                | crate::log_dispatcher::DecodedPoolEvent::V4Liquidity { .. } => PoolKind::V4,
            };
            assert_eq!(observed, *kind, "decoded family mismatch for {kind:?}");
        }
        let (registry, ..) = fixture();
        for kind in registry.decoder_pool_kinds() {
            assert!(
                registry.decodes_pool_kind(*kind),
                "mirrored family {kind:?} must be decodable"
            );
        }
        assert_eq!(
            families
                .iter()
                .map(|(kind, _)| *kind)
                .collect::<Vec<_>>()
                .as_slice(),
            registry.decoder_pool_kinds(),
            "the live decoder table covers exactly the mirrored families"
        );
    }

    /// The index accessor preserves connector behavior (the ranking path is
    /// unchanged by the registry wrapper).
    #[tokio::test]
    async fn index_accessor_preserves_connector_lookup() {
        let (registry, v2_addr, _v3_addr, _absent) = fixture();
        let connectors = registry.index().connectors(20, 10, 0, 8).await;
        assert_eq!(connectors.len(), 1);
        assert_eq!(connectors[0].0.address, v2_addr);
    }
}
