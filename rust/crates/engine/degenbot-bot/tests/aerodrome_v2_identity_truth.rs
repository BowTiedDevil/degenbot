#![expect(clippy::expect_used)]
//! AERODROME V2 IDENTITY TRUTH (INV 676HC6).
//!
//! The substrate probe
//! `pool_ingress::tests::probe_aerodrome_volatile_v2_admission_*` admits ONE
//! fixture — [`degenbot_substrate::planning::aerodrome_volatile_fixture::aerodrome_volatile`]
//! — and compares what the admission registered against that fixture.
//! `degenbot-substrate` cannot run the builder (this crate depends on it, not the
//! reverse), so this test closes the other side of the edge: it drives the REAL
//! `pool_builder::build_aerodrome_v2` over a mocked `ConstructionIo` built from
//! the SAME fixture and requires the returned registration params to carry the
//! fixture's own pool, token pair, factory, variant, `stable` flag, reserves,
//! fee and decimals.
//!
//! One direction fails here (a `pool_builder` identity drift), the other in the
//! substrate probe (a registration drift). Neither can pass unnoticed, and both
//! describe one pool.

use std::sync::Arc;

use alloy::primitives::{Address, Bytes, U256};
use async_trait::async_trait;
use degenbot_bot::bot_core::{build_aerodrome_v2, ConstructionIo, NoDb, RpcConstruction};
use degenbot_core::errors::ProviderError;
use degenbot_core::fee::V2Fee;
use degenbot_rpc::abi::selector;
use degenbot_rpc::provider::EthBlock;
use degenbot_substrate::planning::aerodrome_volatile_fixture::{self, AerodromeVolatileFixture};
use degenbot_uniswap::dex_identity::DexVariant;
use degenbot_uniswap::{create2, deployments};

/// A one-word ABI answer.
fn word(value: U256) -> Vec<u8> {
    value.to_be_bytes::<32>().to_vec()
}

/// A one-word ABI answer with `value` right-aligned in its low 20 bytes.
fn addr_word(value: Address) -> Vec<u8> {
    let mut out = vec![0u8; 12];
    out.extend_from_slice(value.as_slice());
    out
}

/// The construction transport for the shared fixture's pair: every read
/// `build_aerodrome_v2` issues, keyed by the contract it names.
struct FixtureRpc {
    fixture: AerodromeVolatileFixture,
}

impl FixtureRpc {
    fn answer(&self, to: Address, data: &Bytes) -> Vec<u8> {
        let fixture = self.fixture;
        let Some(asked) = data
            .get(..4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        else {
            return Vec::new();
        };
        if to == fixture.pool {
            if asked == selector(b"factory()") {
                return addr_word(fixture.factory);
            }
            if asked == selector(b"token0()") {
                return addr_word(fixture.token0);
            }
            if asked == selector(b"token1()") {
                return addr_word(fixture.token1);
            }
            // `getReserves() -> (uint112, uint112, uint32)`.
            if asked == selector(b"getReserves()") {
                let mut out = word(U256::from(fixture.reserve0));
                out.extend_from_slice(&word(U256::from(fixture.reserve1)));
                out.extend_from_slice(&word(U256::ZERO));
                return out;
            }
            // `stable() -> bool`.
            if asked == selector(b"stable()") {
                return word(U256::from(u8::from(fixture.stable)));
            }
            return Vec::new();
        }
        if to == fixture.factory && asked == selector(b"getFee(address,bool)") {
            return word(U256::from(fixture.fee_numerator));
        }
        if asked == selector(b"decimals()") {
            if to == fixture.token0 {
                return word(U256::from(fixture.token0_decimals));
            }
            if to == fixture.token1 {
                return word(U256::from(fixture.token1_decimals));
            }
        }
        Vec::new()
    }
}

#[async_trait]
impl RpcConstruction for FixtureRpc {
    async fn get_block_number(&self) -> Result<u64, ProviderError> {
        Ok(self.fixture.block)
    }

    async fn get_block(&self, _block: u64) -> Result<Option<EthBlock>, ProviderError> {
        Ok(None)
    }

    async fn get_block_timestamp(&self, _block: u64) -> Result<Option<u64>, ProviderError> {
        Ok(None)
    }

    async fn get_code(
        &self,
        _address: Address,
        _block: Option<u64>,
    ) -> Result<Bytes, ProviderError> {
        Ok(Bytes::new())
    }

    async fn get_balance(
        &self,
        _address: Address,
        _block: Option<u64>,
    ) -> Result<U256, ProviderError> {
        Ok(U256::ZERO)
    }

    async fn call(
        &self,
        to: Address,
        data: Bytes,
        _block: Option<u64>,
    ) -> Result<Bytes, ProviderError> {
        let answered = self.answer(to, &data);
        if answered.is_empty() {
            return Err(ProviderError::ExecutionReverted {
                code: -32000,
                message: format!("no fixture answer for {to} call"),
            });
        }
        Ok(answered.into())
    }
}

/// `pool_builder::build_aerodrome_v2` resolves the shared fixture's own
/// identity for the shared fixture's own pair.
#[tokio::test]
async fn build_aerodrome_v2_resolves_the_shared_aerodrome_volatile_fixture() {
    let fixture = aerodrome_volatile_fixture::aerodrome_volatile();

    // The fixture is a pair the shipped Base factory could deploy: its pool IS
    // the clone address for its own token pair. Asserted explicitly here AND in
    // the substrate probe, so the two sides of the probe edge describe one pool.
    assert_eq!(
        fixture.pool,
        aerodrome_volatile_fixture::POOL,
        "the fixture pool is the pinned clone address"
    );
    assert_eq!(
        fixture.token0,
        aerodrome_volatile_fixture::TOKEN0,
        "token0 is shared with the substrate probe"
    );
    assert_eq!(
        fixture.token1,
        aerodrome_volatile_fixture::TOKEN1,
        "token1 is shared with the substrate probe"
    );
    assert_eq!(
        fixture.factory,
        aerodrome_volatile_fixture::FACTORY,
        "the factory is the shipped Base Aerodrome PoolFactory"
    );
    assert_eq!(
        deployments::implementation_address(aerodrome_volatile_fixture::CHAIN_ID, fixture.factory),
        Some(aerodrome_volatile_fixture::IMPLEMENTATION),
        "the shipped row names the clone implementation the pool was derived with"
    );
    assert_eq!(
        create2::compute_aerodrome_v2_address(
            deployments::resolve_deployer(aerodrome_volatile_fixture::CHAIN_ID, fixture.factory),
            fixture.token0,
            fixture.token1,
            fixture.stable,
            aerodrome_volatile_fixture::IMPLEMENTATION,
        ),
        fixture.pool,
        "the fixture pool IS the clone address for its own token pair"
    );

    let io = ConstructionIo::new(Arc::new(NoDb), Arc::new(FixtureRpc { fixture }));
    let params = build_aerodrome_v2(
        aerodrome_volatile_fixture::CHAIN_ID,
        fixture.pool,
        &io,
        Some(fixture.block),
    )
    .await
    .expect("the shipped row reproduces its own clone address");

    assert_eq!(
        params.address, fixture.pool,
        "the builder registers the fixture's pool"
    );
    assert_eq!(params.token0, fixture.token0, "and the fixture's token0");
    assert_eq!(params.token1, fixture.token1, "and the fixture's token1");
    assert_eq!(params.factory, fixture.factory, "and the shipped factory");
    assert_eq!(
        params.variant, fixture.variant,
        "and the variant the pair's stable() flag selects"
    );
    assert_eq!(params.stable, fixture.stable, "and the pair's stable flag");
    assert_eq!(
        params.variant,
        DexVariant::AerodromeV2Volatile,
        "the fixture's pair is volatile"
    );
    assert_eq!(
        params.fee,
        V2Fee::new(fixture.fee_numerator, fixture.fee_denominator)
            .expect("the fixture's fee is a legal charged fraction"),
        "the builder carries the factory's getFee answer as the charged fraction"
    );
    assert_eq!(
        params.token0_decimals, fixture.token0_decimals,
        "and token0's decimals"
    );
    assert_eq!(
        params.token1_decimals, fixture.token1_decimals,
        "and token1's decimals"
    );
    assert_eq!(
        params.reserve0, fixture.reserve0,
        "and the reserves the mocked getReserves answered"
    );
    assert_eq!(params.reserve1, fixture.reserve1);
}
