//! Aave price-oracle reader.
//!
//! Reads `getAssetPrice(address) returns (uint256)` from a deployed Aave oracle
//! — one typed `eth_call` per asset through
//! [`degenbot_rpc::contract::Contract::call_typed`]. The `eth_call` primitive is
//! already Rust-owned, so this crate owns only the *mechanism*.
//!
//! # Decode contract
//!
//! The returned `uint256` word is the oracle's answer verbatim: canonical ABI
//! decode, returned unscaled — the oracle already reports in its base
//! currency's decimals, so unit conversion is the caller's concern. Pinned
//! against recorded return bytes.

use crate::decode::as_uint;
use crate::error::{PriceError, PriceResult};
use alloy::primitives::{Address, U256};
use degenbot_core::op_warn;
use degenbot_rpc::contract::Contract;
use degenbot_rpc::provider::AlloyProvider;
use std::collections::HashMap;
use std::sync::Arc;

/// `getAssetPrice(address)` → `uint256`.
const GET_ASSET_PRICE_SIG: &str = "getAssetPrice(address) returns (uint256)";

/// One asset a batch read left unpriceable, with the fault the oracle
/// answered for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedAsset {
    /// The asset the oracle did not price.
    pub asset: Address,
    /// The oracle's own fault for that asset.
    pub fault: String,
}

/// A batch price read's answer: the prices the oracle gave, and the assets it
/// left unpriceable — named, never dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OraclePriceBatch {
    prices: HashMap<Address, U256>,
    unpriced: Vec<UnpricedAsset>,
}

impl OraclePriceBatch {
    /// The prices the oracle answered, keyed by asset.
    #[must_use]
    pub const fn prices(&self) -> &HashMap<Address, U256> {
        &self.prices
    }

    /// The assets the oracle left unpriceable, with their faults.
    #[must_use]
    pub fn unpriced(&self) -> &[UnpricedAsset] {
        &self.unpriced
    }

    /// The complete price map, or a refusal naming every asset the oracle left
    /// out.
    ///
    /// A valuation reading a partial batch would value the missing leg at
    /// nothing — which reports a liquidatable account as safe. So the partial
    /// batch cannot be consumed as if it were whole.
    ///
    /// # Errors
    ///
    /// [`PriceError::Unpriced`] naming the assets this batch could not price.
    pub fn complete(self) -> PriceResult<HashMap<Address, U256>> {
        if self.unpriced.is_empty() {
            Ok(self.prices)
        } else {
            Err(PriceError::Unpriced {
                assets: self.unpriced.into_iter().map(|entry| entry.asset).collect(),
            })
        }
    }
}

/// A typed Aave price-oracle reader.
///
/// Constructed with the oracle contract address + the shared RPC provider; the
/// caller resolves *which* oracle address applies (e.g. from the Aave
/// reserve-config DB path) — this crate CONSUMES the resolved `Address`.
#[derive(Clone)]
pub struct AavePriceOracle {
    contract: Contract,
}

impl std::fmt::Debug for AavePriceOracle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AavePriceOracle")
            .field("address", &self.contract.address())
            .finish_non_exhaustive()
    }
}

impl AavePriceOracle {
    /// Create a new reader for the Aave price oracle at `oracle_address`.
    ///
    /// # Errors
    ///
    /// [`PriceError::Address`] if the address is malformed.
    pub fn new(oracle_address: &str, provider: Arc<AlloyProvider>) -> PriceResult<Self> {
        let contract = Contract::new(oracle_address, provider)?;
        Ok(Self { contract })
    }

    /// The oracle contract address (checksummed via `Contract`).
    #[must_use]
    pub fn address(&self) -> Address {
        self.contract.address()
    }

    /// Call `getAssetPrice(asset)` and return the `uint256` price.
    ///
    /// # Errors
    ///
    /// [`PriceError`] on RPC failure (including contract reverts) or an
    /// unexpected return shape.
    pub async fn get_asset_price(
        &self,
        asset: Address,
        block_number: Option<u64>,
    ) -> PriceResult<U256> {
        let args = [asset.to_checksum(None)];
        let values = self
            .contract
            .call_typed(GET_ASSET_PRICE_SIG, &args, block_number)
            .await?;
        let Some(value) = values.first() else {
            return Err(PriceError::Decode(
                "getAssetPrice() returned no value".to_string(),
            ));
        };
        as_uint(value)
    }

    /// Fetch a batch of prices, keeping every refusal on the record.
    ///
    /// The answer is the prices the oracle gave *and* every asset it left
    /// unpriceable, each with the fault it answered — a partial batch is a
    /// stated fact, never a shorter map that reads as a complete one. Once a
    /// valuation is reading prices, an asset the batch could not price must
    /// reach the caller: [`OraclePriceBatch::complete`] refuses such a batch
    /// naming those assets, so no consumer can value a leg it never priced.
    ///
    /// Fetches are sequential — one `eth_call` per asset, no fan-out;
    /// concurrency is a consumer-tier concern. The per-call
    /// [`get_asset_price`](Self::get_asset_price) is the strict single-asset
    /// door.
    pub async fn fetch_prices(
        &self,
        assets: &[Address],
        block_number: Option<u64>,
    ) -> OraclePriceBatch {
        let mut prices: HashMap<Address, U256> = HashMap::with_capacity(assets.len());
        let mut unpriced: Vec<UnpricedAsset> = Vec::new();
        for asset in assets {
            match self.get_asset_price(*asset, block_number).await {
                Ok(price) => {
                    prices.insert(*asset, price);
                }
                Err(fault) => {
                    op_warn!(domain = aave, asset = %asset.to_checksum(None),
                        %fault,
                        "Aave oracle: failed to fetch price"
                    );
                    unpriced.push(UnpricedAsset {
                        asset: *asset,
                        fault: fault.to_string(),
                    });
                }
            }
        }
        OraclePriceBatch { prices, unpriced }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use degenbot_abi::abi_types::type_::{AbiType, BitWidth};
    use degenbot_abi::abi_types::value::AbiValue;
    use degenbot_abi::encoder::encode_for_types;

    // Pinned reference: Aave V3 `AavePriceOracle` on Ethereum mainnet.
    // The tests drive the real reader through `OfflineProvider` with recorded
    // canonical ABI return bytes; live-node parity is covered by the crate's
    // integration tests.
    const PINNED_AAVE_V3_ORACLE: &str = "0x54586bE62E3143580F063f948614F4f9F3D2C2D8";

    #[tokio::test]
    async fn get_asset_price_decodes_the_recorded_return_and_refuses_malformed_bytes() {
        use degenbot_rpc::offline::{OfflineProvider, RecordedBlock};
        use std::collections::{BTreeMap, HashMap};
        use std::sync::Arc;

        const BLOCK: u64 = 21_000_000;
        let asset = Address::repeat_byte(0x42);
        let price = U256::from(184_500_000_000u64);
        let types = [AbiType::Uint(BitWidth::BITS_256)];
        let encoded = encode_for_types(&types, &[AbiValue::Uint(price, BitWidth::BITS_256)])
            .expect("encode getAssetPrice return");
        let mut calldata = alloy::primitives::keccak256("getAssetPrice(address)").0[0..4].to_vec();
        calldata.extend_from_slice(&[0u8; 12]);
        calldata.extend_from_slice(asset.as_slice());
        let key = format!(
            "{}:0x{}",
            PINNED_AAVE_V3_ORACLE.to_lowercase(),
            alloy::hex::encode(&calldata)
        );

        let provider_for = |result_hex: String| {
            let calls = HashMap::from([(key.clone(), Some(result_hex))]);
            let blocks = BTreeMap::from([(
                BLOCK,
                RecordedBlock {
                    timestamp: 17_000_000_000,
                    calls,
                    ..RecordedBlock::default()
                },
            )]);
            let recorded = serde_json::json!({ "chain_id": 1, "blocks": blocks }).to_string();
            OfflineProvider::from_json_str(&recorded)
                .expect("recorded chain data parses")
                .as_alloy_provider()
        };

        let oracle = AavePriceOracle::new(
            PINNED_AAVE_V3_ORACLE,
            Arc::new(provider_for(alloy::hex::encode(&encoded))),
        )
        .expect("oracle address parses");
        assert_eq!(
            oracle
                .get_asset_price(asset, Some(BLOCK))
                .await
                .expect("the recorded return decodes"),
            price
        );

        let malformed = AavePriceOracle::new(
            PINNED_AAVE_V3_ORACLE,
            Arc::new(provider_for(alloy::hex::encode([0u8; 16]))),
        )
        .expect("oracle address parses");
        let error = malformed
            .get_asset_price(asset, Some(BLOCK))
            .await
            .expect_err("a 16-byte return cannot decode as a uint256");
        assert!(
            matches!(error, PriceError::Provider(_) | PriceError::Decode(_)),
            "malformed return is a decode refusal, got {error:?}"
        );
    }
}
