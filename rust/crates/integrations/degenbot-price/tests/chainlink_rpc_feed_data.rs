//! Integration coverage: a *successful* RPC answering malformed feed data must
//! surface a typed error, never a valid zero price.
//!
//! The provider is the offline recorded-chain transport — every `eth_call`
//! returns canonical ABI bytes, exactly as a node answers a call that did not
//! revert. Nothing in these cases fails at the transport: only the data is
//! wrong. That makes the reader's own refusal the sole thing under test, over
//! the whole custody chain (`decimals()` + `latestRoundData()` decode → decimal
//! correction → `PriceResult`).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test assertions fail loudly"
)]

use alloy::primitives::{Address, I256, U256};
use degenbot_abi::abi_types::type_::{AbiType, BitWidth};
use degenbot_abi::abi_types::value::AbiValue;
use degenbot_abi::encoder::encode_for_types;
use degenbot_price::{ChainlinkPriceFeed, FeedDataReason, PriceError};
use degenbot_rpc::offline::{OfflineProvider, RecordedBlock};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The aggregator under test: the deployed Chainlink ETH/USD proxy.
const FEED: &str = "0x5f4eC3Df9cbd43714FE2740f5e3616155c5b8419";

/// `decimals()` calldata.
const DECIMALS_CALLDATA: &str = "0x313ce567";

/// `latestRoundData()` calldata.
const LATEST_ROUND_DATA_CALLDATA: &str = "0xfeaf968c";

const RECORDED_TIMESTAMP: u64 = 17_000_000_000;

// One recorded block per data shape: same aggregator, same answering node, and
// only the returned answer (or `decimals`) differing.
const BLOCK_PRICEABLE: u64 = 21_000_000;
const BLOCK_ZERO: u64 = 21_000_001;
const BLOCK_NEGATIVE: u64 = 21_000_002;
const BLOCK_DECIMALS_OVERFLOW: u64 = 21_000_003;
const BLOCK_STALE: u64 = 21_000_004;
const BLOCK_CARRIED_OVER: u64 = 21_000_005;

const ROUND_TYPES: [AbiType; 5] = [
    AbiType::Uint(BitWidth::BITS_80),
    AbiType::Int(BitWidth::BITS_256),
    AbiType::Uint(BitWidth::BITS_256),
    AbiType::Uint(BitWidth::BITS_256),
    AbiType::Uint(BitWidth::BITS_80),
];

/// One `latestRoundData()` tuple, with the timing fields named so a case can
/// pin a stale or carried-over round.
struct RoundFixture {
    round_id: u128,
    answer: I256,
    started_at: u64,
    updated_at: u64,
    answered_in_round: u128,
}

impl RoundFixture {
    fn fresh(answer: I256) -> Self {
        Self {
            round_id: 1,
            answer,
            started_at: RECORDED_TIMESTAMP,
            updated_at: RECORDED_TIMESTAMP,
            answered_in_round: 1,
        }
    }
}

/// The canonical ABI return bytes of `latestRoundData()` for `round`.
fn latest_round_data_return(round: &RoundFixture) -> String {
    let values = [
        AbiValue::Uint(U256::from(round.round_id), BitWidth::BITS_80),
        AbiValue::Int(round.answer, BitWidth::BITS_256),
        AbiValue::Uint(U256::from(round.started_at), BitWidth::BITS_256),
        AbiValue::Uint(U256::from(round.updated_at), BitWidth::BITS_256),
        AbiValue::Uint(U256::from(round.answered_in_round), BitWidth::BITS_80),
    ];
    alloy::hex::encode(encode_for_types(&ROUND_TYPES, &values).expect("encode latestRoundData"))
}

/// The canonical ABI return word of `decimals()`.
fn decimals_return(decimals: u8) -> String {
    let values = [AbiValue::Uint(U256::from(decimals), BitWidth::BITS_8)];
    alloy::hex::encode(
        encode_for_types(&[AbiType::Uint(BitWidth::BITS_8)], &values).expect("encode decimals"),
    )
}

/// A recorded block answering the reader's two calls for `FEED`.
fn recorded_block(round: &RoundFixture, decimals: u8, timestamp: u64) -> RecordedBlock {
    let to = FEED.to_lowercase();
    let calls = HashMap::from([
        (
            format!("{to}:{DECIMALS_CALLDATA}"),
            Some(decimals_return(decimals)),
        ),
        (
            format!("{to}:{LATEST_ROUND_DATA_CALLDATA}"),
            Some(latest_round_data_return(round)),
        ),
    ]);
    RecordedBlock {
        timestamp,
        calls,
        ..RecordedBlock::default()
    }
}

/// The reader over an offline node that answers `block` at `timestamp` with
/// `round` and `decimals`.
fn feed_answering_at(
    block: u64,
    round: &RoundFixture,
    decimals: u8,
    timestamp: u64,
) -> ChainlinkPriceFeed {
    let blocks = BTreeMap::from([(block, recorded_block(round, decimals, timestamp))]);
    let recorded = serde_json::json!({ "chain_id": 1, "blocks": blocks }).to_string();
    let provider = OfflineProvider::from_json_str(&recorded)
        .expect("recorded chain data parses")
        .as_alloy_provider();
    ChainlinkPriceFeed::new(FEED, Arc::new(provider), Some(1)).expect("feed address parses")
}

/// The reader over an offline node that answers `block` with a fresh round
/// carrying `answer`/`decimals`.
fn feed_answering(block: u64, answer: I256, decimals: u8) -> ChainlinkPriceFeed {
    feed_answering_at(
        block,
        &RoundFixture::fresh(answer),
        decimals,
        RECORDED_TIMESTAMP,
    )
}

fn feed_address() -> Address {
    FEED.parse().expect("pinned feed address parses")
}

/// A round whose `answeredInRound` precedes its `roundId` carries an answer
/// from an earlier round; it must not be returned as the current price even
/// when its `updated_at` matches the block.
#[tokio::test]
async fn rpc_success_with_carried_over_round_is_refused() {
    let answer = I256::try_from(372_038_000_000i64).unwrap();
    let pinned_round_id = 1_105_516_854_423_834_546_834_523u128;
    let round = RoundFixture {
        round_id: pinned_round_id + 1,
        answered_in_round: pinned_round_id,
        ..RoundFixture::fresh(answer)
    };
    let feed = feed_answering_at(BLOCK_CARRIED_OVER, &round, 8, RECORDED_TIMESTAMP);

    let err = feed
        .price(Some(BLOCK_CARRIED_OVER))
        .await
        .expect_err("a carried-over round is not a current price");

    let message = err.to_string();
    assert!(
        message.contains("carried-over"),
        "a carried-over round must be refused as carried-over, got: {message}"
    );
    assert!(
        message.contains(&format!("{}", feed_address())),
        "feed context: {message}"
    );
}

/// A round updated hours before the queried block is stale: its answer was
/// last confirmed long before the state the caller asked about, so it is not
/// the current price.
#[tokio::test]
async fn rpc_success_with_stale_round_is_refused() {
    let answer = I256::try_from(372_038_000_000i64).unwrap();
    let round = RoundFixture {
        updated_at: RECORDED_TIMESTAMP,
        ..RoundFixture::fresh(answer)
    };
    let block_timestamp = RECORDED_TIMESTAMP + 7_200;
    let feed = feed_answering_at(BLOCK_STALE, &round, 8, block_timestamp);

    let err = feed
        .price(Some(BLOCK_STALE))
        .await
        .expect_err("a stale round is not a current price");

    let message = err.to_string();
    assert!(
        message.contains("stale"),
        "a stale round must be refused as stale, got: {message}"
    );
    assert!(
        message.contains(&format!("{}", feed_address())),
        "feed context: {message}"
    );
}

/// `validate` answers from its arguments alone, so a companion projecting the
/// fractional float can refuse malformed data without a second read. Its
/// rejection is the reading path's own, context included.
#[test]
fn validate_reports_malformed_feed_data_without_a_call() {
    let priceable = I256::try_from(372_038_000_000i64).unwrap();
    let feed = feed_answering(BLOCK_PRICEABLE, priceable, 8);

    assert!(feed.validate(I256::ZERO, 8).is_ok());
    assert!(feed.validate(priceable, 8).is_ok());

    let err = feed
        .validate(I256::MINUS_ONE, 8)
        .expect_err("a negative answer is not priceable");
    assert!(
        matches!(
            err,
            PriceError::FeedData {
                feed: got_feed,
                answer,
                decimals: 8,
                reason: FeedDataReason::NegativeAnswer,
            } if got_feed == feed_address() && answer == I256::MINUS_ONE
        ),
        "validate must reject a negative answer as FeedData{{NegativeAnswer}}, got {err:?}"
    );

    let err = feed
        .validate(priceable, 40)
        .expect_err("40 decimals is not priceable");
    assert!(
        matches!(
            err,
            PriceError::FeedData {
                feed: got_feed,
                decimals: 40,
                reason: FeedDataReason::DecimalsOverflow,
                ..
            } if got_feed == feed_address()
        ),
        "validate must reject an unscalable decimals as FeedData{{DecimalsOverflow}}, got {err:?}"
    );
}

#[tokio::test]
async fn rpc_success_with_priceable_data_keeps_whole_unit_truncation() {
    // $3720.38 at 8 decimals: the fractional part is dropped, as before.
    let feed = feed_answering(
        BLOCK_PRICEABLE,
        I256::try_from(372_038_000_000i64).unwrap(),
        8,
    );

    assert_eq!(
        feed.price(Some(BLOCK_PRICEABLE))
            .await
            .expect("a priceable answer is not an error"),
        U256::from(3720u64)
    );
}

#[tokio::test]
async fn rpc_success_with_zero_answer_is_a_zero_price() {
    let feed = feed_answering(BLOCK_ZERO, I256::ZERO, 8);

    assert_eq!(
        feed.price(Some(BLOCK_ZERO))
            .await
            .expect("a zero answer is data, not malformed data"),
        U256::ZERO
    );
}

#[tokio::test]
async fn rpc_success_with_negative_answer_is_not_a_zero_price() {
    // -1 at 8 decimals divides to zero, so a post-division clamp reports this
    // broken answer as a valid $0 price. It must be an error carrying the feed,
    // the answer, and the decimals.
    let feed = feed_answering(BLOCK_NEGATIVE, I256::MINUS_ONE, 8);

    let err = feed
        .price(Some(BLOCK_NEGATIVE))
        .await
        .expect_err("a negative answer has no price");

    assert!(
        matches!(
            err,
            PriceError::FeedData {
                feed: got_feed,
                answer,
                decimals: 8,
                reason: FeedDataReason::NegativeAnswer,
            } if got_feed == feed_address() && answer == I256::MINUS_ONE
        ),
        "a negative answer must surface as FeedData{{NegativeAnswer}} for the feed, got {err:?}"
    );

    let message = err.to_string();
    assert!(
        message.contains(&format!("{}", feed_address())),
        "feed context: {message}"
    );
    assert!(message.contains("-1"), "answer context: {message}");
    assert!(
        message.contains("decimals 8"),
        "decimals context: {message}"
    );
}

#[tokio::test]
async fn rpc_success_with_overflowing_decimals_is_not_a_price() {
    // 40 decimals cannot be scaled: `10**40` overflows the exponent range, so
    // a priceable-looking answer is still unrepresentable.
    let feed = feed_answering(
        BLOCK_DECIMALS_OVERFLOW,
        I256::try_from(372_038_000_000i64).unwrap(),
        40,
    );

    let err = feed
        .price(Some(BLOCK_DECIMALS_OVERFLOW))
        .await
        .expect_err("40 decimals has no representable price");

    assert!(
        matches!(
            err,
            PriceError::FeedData {
                feed: got_feed,
                decimals: 40,
                reason: FeedDataReason::DecimalsOverflow,
                ..
            } if got_feed == feed_address()
        ),
        "an overflowing scale must surface as FeedData{{DecimalsOverflow}}, got {err:?}"
    );
}
