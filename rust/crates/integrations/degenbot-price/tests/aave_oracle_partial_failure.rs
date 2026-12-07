//! A batch price read keeps every refusal on the record.
//!
//! The provider is the offline recorded-chain transport: one asset's
//! `getAssetPrice` is recorded as a canonical answer and the other's as a
//! revert, so the batch's own accounting is the only thing under test. A batch
//! that reported the refusal as "no entry" would let a valuation price the
//! missing leg at nothing — the exact reading that makes a liquidatable account
//! look safe.

#![expect(clippy::expect_used, reason = "test assertions fail loudly")]

use alloy::primitives::{keccak256, Address, U256};
use degenbot_abi::abi_types::type_::{AbiType, BitWidth};
use degenbot_abi::abi_types::value::AbiValue;
use degenbot_abi::encoder::encode_for_types;
use degenbot_price::{AavePriceOracle, PriceError};
use degenbot_rpc::offline::{OfflineProvider, RecordedBlock};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The pinned Aave V3 price oracle on Ethereum mainnet.
const ORACLE: &str = "0x54586bE62E3143580F063f948614F4f9F3D2C2D8";

const PRICED_ASSET: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";
const UNPRICED_ASSET: &str = "0x6B175474E89094C44Da98b954EedeAC495271d0F";

const BLOCK: u64 = 21_000_000;
const RECORDED_TIMESTAMP: u64 = 17_000_000_000;

/// A representative WETH price: 1 ETH ≈ $1845 in the oracle's 8-decimal USD
/// base unit.
const WETH_PRICE: u64 = 184_500_000_000;

fn asset(address: &str) -> Address {
    address.parse().expect("pinned asset address parses")
}

fn priced_asset() -> Address {
    asset(PRICED_ASSET)
}

fn unpriced_asset() -> Address {
    asset(UNPRICED_ASSET)
}

/// The `getAssetPrice(address)` calldata for `asset`, in the recorded-call key's
/// shape: selection word plus the ABI-padded address argument.
fn get_asset_price_calldata(asset: Address) -> String {
    let mut data = keccak256("getAssetPrice(address)").0[0..4].to_vec();
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(asset.as_slice());
    format!("0x{}", alloy::hex::encode(data))
}

/// The canonical ABI return word of a priceable answer.
fn price_return(price: u64) -> String {
    alloy::hex::encode(
        encode_for_types(
            &[AbiType::Uint(BitWidth::BITS_256)],
            &[AbiValue::Uint(U256::from(price), BitWidth::BITS_256)],
        )
        .expect("encode getAssetPrice return"),
    )
}

/// One recorded block in which the oracle prices one asset and reverts on the
/// other.
fn recorded_block() -> RecordedBlock {
    let to = ORACLE.to_lowercase();
    let calls = HashMap::from([
        (
            format!("{to}:{}", get_asset_price_calldata(priced_asset())),
            Some(price_return(WETH_PRICE)),
        ),
        (
            format!("{to}:{}", get_asset_price_calldata(unpriced_asset())),
            None,
        ),
    ]);
    RecordedBlock {
        timestamp: RECORDED_TIMESTAMP,
        calls,
        ..RecordedBlock::default()
    }
}

/// The reader over an offline node that answers `BLOCK` with the recorded
/// prices.
fn oracle() -> AavePriceOracle {
    let blocks = BTreeMap::from([(BLOCK, recorded_block())]);
    let recorded = serde_json::json!({ "chain_id": 1, "blocks": blocks }).to_string();
    let provider = OfflineProvider::from_json_str(&recorded)
        .expect("recorded chain data parses")
        .as_alloy_provider();
    AavePriceOracle::new(ORACLE, Arc::new(provider)).expect("oracle address parses")
}

/// The asset the oracle refused is named in the batch's answer, and the batch
/// cannot be consumed as a whole price map: a partial batch is a refusal, not a
/// shorter map in which the missing leg silently reads as worth nothing.
#[tokio::test]
async fn fetch_prices_partial_failure_is_not_a_silent_1() {
    let batch = oracle()
        .fetch_prices(&[priced_asset(), unpriced_asset()], Some(BLOCK))
        .await;

    assert_eq!(
        batch.prices().get(&priced_asset()),
        Some(&U256::from(WETH_PRICE)),
        "the asset the oracle answered keeps its answer"
    );
    assert_eq!(
        batch.prices().get(&unpriced_asset()),
        None,
        "a refused asset is never given a price"
    );
    assert_eq!(batch.prices().len(), 1);
    assert_eq!(batch.unpriced().len(), 1);
    assert_eq!(batch.unpriced()[0].asset, unpriced_asset());

    let refusal = batch
        .complete()
        .expect_err("a partial batch is not a whole one");
    assert!(
        matches!(&refusal, PriceError::Unpriced { assets } if assets.as_slice() == [unpriced_asset()]),
        "expected a refusal naming the unpriced asset, got {refusal:?}"
    );

    let whole = oracle().fetch_prices(&[priced_asset()], Some(BLOCK)).await;
    assert_eq!(
        whole.complete().expect("every asset answered"),
        HashMap::from([(priced_asset(), U256::from(WETH_PRICE))])
    );
}
