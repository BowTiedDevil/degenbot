//! The shipped-row identities a fixture registration can verify.
//!
//! A registration's CREATE2 identity is checked against the shipped deployment
//! table, so a fixture that registers a `verifiable` pool must name a `(chain,
//! factory)` the table holds AND an address that row's derivation produces.
//! These are the two rows the fixtures use — Uniswap V2 and V3 on mainnet — with
//! their derivations, so a fixture never has to hand-spell a pool address the
//! table cannot reproduce.

use alloy::primitives::{address, Address, B256};

use degenbot_uniswap::create2::{
    compute_aerodrome_v2_address, compute_v2_address, compute_v3_address,
};
use degenbot_uniswap::deployments::{
    implementation_address, resolve_deployer, resolve_v2_init_hash, resolve_v3_init_hash,
    InitHashProvenance,
};

/// The chain the fixture rows are shipped on.
pub(crate) const CHAIN_ID: u64 = 1;

/// The shipped Uniswap V2 mainnet factory.
pub(crate) const V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");

/// The shipped Uniswap V3 mainnet factory.
pub(crate) const V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");

fn measured(provenance: InitHashProvenance) -> B256 {
    match provenance {
        InitHashProvenance::Record(init_hash) => init_hash,
        other => {
            unreachable!("a shipped Uniswap mainnet row carries a measured init hash: {other:?}")
        }
    }
}

/// Base mainnet, the chain the Aerodrome rows are shipped on.
pub(crate) const BASE_CHAIN_ID: u64 = 8453;

/// The shipped Aerodrome V2 Base factory.
pub(crate) const AERODROME_V2_FACTORY: Address =
    address!("420DD381b31aEf6683db6B902084cB0FFECe40Da");

/// The CREATE2 address of the V2 pool `(token0, token1)` at the shipped row.
pub(crate) fn v2_pool(token0: Address, token1: Address) -> Address {
    compute_v2_address(
        resolve_deployer(CHAIN_ID, V2_FACTORY),
        token0,
        token1,
        measured(resolve_v2_init_hash(CHAIN_ID, V2_FACTORY)),
    )
}

/// The EIP-1167 clone address of the Aerodrome V2 pool `(token0, token1, stable)`
/// at the shipped Base row.
pub(crate) fn aerodrome_v2_pool(token0: Address, token1: Address, stable: bool) -> Address {
    let Some(implementation) = implementation_address(BASE_CHAIN_ID, AERODROME_V2_FACTORY) else {
        unreachable!("the shipped Aerodrome V2 Base row names its clone implementation")
    };
    compute_aerodrome_v2_address(
        resolve_deployer(BASE_CHAIN_ID, AERODROME_V2_FACTORY),
        token0,
        token1,
        stable,
        implementation,
    )
}

/// The CREATE2 address of the V3 pool `(token0, token1, fee)` at the shipped
/// row.
pub(crate) fn v3_pool(token0: Address, token1: Address, fee: u32) -> Address {
    compute_v3_address(
        resolve_deployer(CHAIN_ID, V3_FACTORY),
        token0,
        token1,
        fee,
        measured(resolve_v3_init_hash(CHAIN_ID, V3_FACTORY)),
    )
}
