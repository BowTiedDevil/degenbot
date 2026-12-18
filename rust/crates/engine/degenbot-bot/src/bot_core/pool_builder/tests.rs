//! Choreography decode unit tests.
//!
//! The V2/V3/V4 + ERC-20 + tick reads (plus the construction-policy wrappers
//! that compose them) moved core-side into this module. These tests drive each
//! read through a
//! `FakeRpc` (a [`crate::bot_core::construction_io::RpcConstruction`] double)
//! that returns pre-encoded response bytes per calldata selector, asserting the
//! decode — the coverage that previously lived in
//! `tests/builders/test_pybot_io.py` as Python fake-provider tests (removed
//! together with the Python-provider seam).

#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use hashbrown::HashMap;

use alloy::dyn_abi::{DynSolType, DynSolValue};
use alloy::primitives::{aliases::U112, aliases::U128, Address, Bytes, FixedBytes, I256, U256};
use alloy::sol_types::SolCall;
use async_trait::async_trait;
use degenbot_core::errors::ProviderError;
use degenbot_core::fee::{fee_ratio, fee_spec_retained};
use degenbot_pools::SpecRefusal;
use degenbot_rpc::abi::{self, ContractRead, Slot0Prefix, TickLiquidity, V2Reserves, V4Slot0};
use degenbot_rpc::multicall3::{AGGREGATE3_SELECTOR, MULTICALL3_ADDRESS};

use super::{builder, curve_choreography, pool_identity};
use crate::bot_core::construction_io::{
    ConstructionIo, NoDb, PacedRead, RpcConstruction, TickFetchPace,
};
use degenbot_pools::{DVariant, LendingRateStyle, SwapStyle};

const TO: Address = alloy::primitives::address!("0x1111111111111111111111111111111111111111");
const SV: Address = alloy::primitives::address!("0x2222222222222222222222222222222222222222");
const POOL_ID: [u8; 32] = [0xab; 32];

/// ABI-encode a single return value → return bytes (inherent
/// `DynSolValue::abi_encode`, the same independent encoder path the crate's
/// `degenbot-rpc::abi` decoder-oracle tests use).
#[expect(clippy::needless_pass_by_value)] // test helper takes owned DynSolValue for inline call sites
fn enc(v: DynSolValue) -> Vec<u8> {
    v.abi_encode()
}

/// ABI word with an address right-aligned in its low 20 bytes.
fn addr_word(a: Address) -> Vec<u8> {
    let mut v = vec![0u8; 12];
    v.extend_from_slice(a.as_slice());
    v
}

/// A top-level `string` return encodes as `[offset=0x20][len][data(32-padded)]`
/// (the canonical single-value ABI return, matching `DynSolType::String
/// .abi_decode`).
fn str_ret(s: &str) -> Vec<u8> {
    let n = s.len();
    let mut v = U256::from(32u64).to_be_bytes::<32>().to_vec(); // offset -> data
    v.extend_from_slice(&U256::from(n).to_be_bytes::<32>()); // length
    v.extend_from_slice(s.as_bytes());
    v.resize(v.len() + ((32 - n % 32) % 32), 0u8);
    v
}

struct FakeRpc {
    /// The chain head this double reports. A no-block construction resolves it
    /// once and stamps every read (and the registration) with it.
    head: u64,
    responses: HashMap<[u8; 4], Vec<u8>>,
    // Parameterized calls (e.g. `coins(uint256)` keyed by index) need the full
    // calldata, not just the selector; checked first, falls back to the
    // selector-keyed map.
    responses_full: HashMap<Vec<u8>, Vec<u8>>,
    // Per-`(target, selector)` responses: the Balancer membership walk sends
    // identical calldata to many candidate factories, and a test scripts which
    // candidate owns the pool.
    responses_by_target: HashMap<(Address, [u8; 4]), Vec<u8>>,
    // Code returned by `get_code` (non-empty for the ERC-20 “contract present”
    // guard; empty by default so pool-family probes treat it as no-code).
    code: Bytes,
    // Selector-keyed hard provider failures (transport/timeout), distinct from
    // the no-response revert: checked before `responses`.
    errors: HashMap<[u8; 4], ProviderError>,
    // Yield to the executor before answering a call: the admission-race test
    // needs two concurrent constructions interleaved between their
    // get-or-register pre-checks and the one registration.
    yielding: bool,
    // Every `(target, calldata)` this double answered, in call order: the
    // batch-shape tests read the wire shape back from here.
    calls: std::sync::Mutex<Vec<(Address, Vec<u8>)>>,
    // The block every `call` asked at, shared so a test can read it after the
    // double moved into the `ConstructionIo`: the resolved-block seam.
    blocks: std::sync::Arc<std::sync::Mutex<Vec<Option<u64>>>>,
    // The block every `get_block_timestamp` asked at, shared the same way.
    timestamps: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    // The timestamp `get_block_timestamp` answers. `None` (the default) is a
    // block the double cannot resolve.
    block_timestamp: Option<u64>,
}

impl FakeRpc {
    fn new() -> Self {
        Self {
            head: 0,
            responses: HashMap::new(),
            responses_full: HashMap::new(),
            responses_by_target: HashMap::new(),
            code: Bytes::new(),
            errors: HashMap::new(),
            yielding: false,
            calls: std::sync::Mutex::new(Vec::new()),
            blocks: std::sync::Arc::default(),
            timestamps: std::sync::Arc::default(),
            block_timestamp: None,
        }
    }
    fn set(&mut self, sel: [u8; 4], bytes: Vec<u8>) {
        self.responses.insert(sel, bytes);
    }
    fn set_full(&mut self, data: Vec<u8>, bytes: Vec<u8>) {
        self.responses_full.insert(data, bytes);
    }

    fn set_for(&mut self, target: Address, sel: [u8; 4], bytes: Vec<u8>) {
        self.responses_by_target.insert((target, sel), bytes);
    }
    fn set_code(&mut self, code: Bytes) {
        self.code = code;
    }

    fn set_error(&mut self, sel: [u8; 4], error: ProviderError) {
        self.errors.insert(sel, error);
    }

    fn set_yielding(&mut self) {
        self.yielding = true;
    }

    /// Script the timestamp `get_block_timestamp` answers; the default answers
    /// `None` (a block the double cannot resolve).
    fn set_block_timestamp(&mut self, timestamp: Option<u64>) {
        self.block_timestamp = timestamp;
    }

    /// Every `(target, calldata)` answered so far, in call order.
    fn calls(&self) -> Vec<(Address, Vec<u8>)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl RpcConstruction for FakeRpc {
    async fn get_block_number(&self) -> Result<u64, ProviderError> {
        Ok(self.head)
    }
    async fn get_block(
        &self,
        _b: u64,
    ) -> Result<Option<degenbot_rpc::provider::EthBlock>, ProviderError> {
        Ok(None)
    }
    async fn get_block_timestamp(&self, b: u64) -> Result<Option<u64>, ProviderError> {
        self.timestamps.lock().unwrap().push(b);
        Ok(self.block_timestamp)
    }
    async fn get_code(&self, _a: Address, _b: Option<u64>) -> Result<Bytes, ProviderError> {
        Ok(self.code.clone())
    }
    async fn get_balance(&self, _a: Address, _b: Option<u64>) -> Result<U256, ProviderError> {
        Ok(U256::ZERO)
    }
    async fn call(
        &self,
        to: Address,
        data: Bytes,
        block: Option<u64>,
    ) -> Result<Bytes, ProviderError> {
        self.calls.lock().unwrap().push((to, data.to_vec()));
        self.blocks.lock().unwrap().push(block);
        if self.yielding {
            tokio::task::yield_now().await;
        }
        // A configured hard failure wins over any response: this models an
        // RPC/transport fault, not an EVM revert.
        if let Some(e) = self.errors.get(&data[..4]) {
            return Err(e.clone());
        }
        // A per-target answer wins (identical calldata, different candidates);
        // then the full-calldata match (parameterized calls); otherwise the
        // 4-byte selector.
        if let Some(b) = self
            .responses_by_target
            .get(&(to, data[..4].try_into().unwrap()))
        {
            return Ok(b.clone().into());
        }
        if let Some(b) = self.responses_full.get(data.as_ref()) {
            return Ok(b.clone().into());
        }
        match self.responses.get(&data[..4]) {
            Some(b) => Ok(b.clone().into()),
            None => Err(ProviderError::ExecutionReverted {
                code: -32000,
                message: "no fake response".into(),
            }),
        }
    }
}

fn io_with(fake: FakeRpc) -> ConstructionIo {
    ConstructionIo::new(std::sync::Arc::new(NoDb), std::sync::Arc::new(fake))
}

fn slot0_ret(sqrt: U256, tick: i32) -> Vec<u8> {
    enc(DynSolValue::Tuple(vec![
        DynSolValue::Uint(sqrt, 160),
        DynSolValue::Int(I256::try_from(i128::from(tick)).unwrap(), 24),
        DynSolValue::Uint(U256::ZERO, 16),
        DynSolValue::Uint(U256::ZERO, 16),
        DynSolValue::Uint(U256::ZERO, 16),
        DynSolValue::Uint(U256::ZERO, 8),
        DynSolValue::Bool(false),
    ]))
}

#[tokio::test]
async fn fetch_factory_address_decodes() {
    let mut f = FakeRpc::new();
    let factory: Address =
        alloy::primitives::address!("0x66f9664f97f2b50f62d13ea064982f936de76657");
    f.set(abi::selector(b"factory()"), addr_word(factory));
    let io = io_with(f);
    let got = abi::fetch_address_returning(&io, b"factory()", &TO, None)
        .await
        .unwrap();
    assert_eq!(got, factory);
}

#[tokio::test]
async fn build_erc20_metadata_resolves_on_chain_with_no_db() {
    // with NoDb the DB row is absent (all fields missing), so
    // build_erc20_metadata guards `get_code` then resolves all three on-chain
    // via the lower-spelling read; no write-back (no DB row).
    let mut f = FakeRpc::new();
    f.set_code(Bytes::from_static(&[0x60, 0x80]));
    f.set(abi::selector(b"name()"), str_ret("Wrapped Ether"));
    f.set(abi::selector(b"symbol()"), str_ret("WETH"));
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    let io = io_with(f);
    let resolved = builder::build_erc20_metadata(&io, 1, TO, None)
        .await
        .unwrap();
    assert_eq!(resolved.name.as_deref(), Some("Wrapped Ether"));
    assert_eq!(resolved.symbol.as_deref(), Some("WETH"));
    assert_eq!(resolved.decimals, Some(18));
}

#[tokio::test]
async fn build_erc20_metadata_errors_on_empty_code() {
    // No contract deployed at the address → `get_code` is empty → the guard
    // raises `Decoding`, mirroring the Python "No contract deployed" error.
    let io = io_with(FakeRpc::new()); // code defaults to empty
    let err = builder::build_erc20_metadata(&io, 1, TO, None)
        .await
        .unwrap_err();
    match err {
        builder::PoolBuilderError::Decoding { message } => {
            assert_eq!(message, "No contract deployed at this address");
        }
        other => panic!("expected Decoding, got {other:?}"),
    }
}

#[tokio::test]
async fn unanswered_metadata_reads_are_typed_absence_not_sentinels() {
    // A present contract whose name()/symbol()/decimals() all revert answered
    // NOTHING: every field comes back absent, never a fabricated placeholder.
    // The registry triple is refused outright — the fabricated decimals this
    // replaced (18) is the scale factor a pool's amounts are converted with,
    // not a display string.
    let mut f = FakeRpc::new();
    f.set_code(Bytes::from_static(&[0x60, 0x80]));
    // No name()/symbol()/decimals() responses -> every eth_call reverts.
    let io = io_with(f);
    let resolved = builder::build_erc20_metadata(&io, 1, TO, None)
        .await
        .unwrap();
    assert_eq!(
        resolved.name, None,
        "a failed name read is absent, not \"Unknown Token\""
    );
    assert_eq!(
        resolved.symbol, None,
        "a failed symbol read is absent, not \"UNKNOWN\""
    );
    assert_eq!(
        resolved.decimals, None,
        "a failed decimals read is absent, not 18"
    );
    assert_eq!(
        resolved.registry_triple(),
        None,
        "no registry triple is produced without the read decimals"
    );
}

#[tokio::test]
async fn build_erc20_metadata_uses_db_row_and_skips_on_chain() {
    // A DB-backed ConstructionIo whose row already has all three fields must
    // return them without any on-chain read. The FakeDb below returns a fully
    // populated row for the address; no RPC responses are configured, so any
    // on-chain read would revert.
    let io = ConstructionIo::new(
        std::sync::Arc::new(FakeDb {
            address: TO,
            blank_row: false,
            refuse_write_back: false,
        }),
        std::sync::Arc::new(FakeRpc::new()),
    );
    let resolved = builder::build_erc20_metadata(&io, 1, TO, None)
        .await
        .unwrap();
    assert_eq!(resolved.name.as_deref(), Some("Wrapped Ether"));
    assert_eq!(resolved.symbol.as_deref(), Some("WETH"));
    assert_eq!(resolved.decimals, Some(18));
}

/// One `aggregate3` return carrying per-sub-call `(success, returnData)` items.
fn aggregate3_ret(items: &[(bool, Vec<u8>)]) -> Vec<u8> {
    let tuples: Vec<DynSolValue> = items
        .iter()
        .map(|(success, data)| {
            DynSolValue::Tuple(vec![
                DynSolValue::Bool(*success),
                DynSolValue::Bytes(data.clone()),
            ])
        })
        .collect();
    DynSolValue::Array(tuples).abi_encode()
}

/// The `(target, sub_calldata)` pairs one `aggregate3` request carries.
fn decode_batch_calls(data: &[u8]) -> Vec<(Address, Vec<u8>)> {
    let ty: DynSolType = "(address,bool,bytes)[]".parse().unwrap();
    let decoded = ty.abi_decode(&data[4..]).unwrap();
    let DynSolValue::Array(items) = decoded else {
        panic!("aggregate3 params decode to an array");
    };
    items
        .into_iter()
        .map(|item| {
            let DynSolValue::Tuple(fields) = item else {
                panic!("each aggregate3 item is a tuple");
            };
            let (DynSolValue::Address(target), DynSolValue::Bytes(sub)) = (&fields[0], &fields[2])
            else {
                panic!("aggregate3 items carry (address,bool,bytes)");
            };
            (*target, sub.clone())
        })
        .collect()
}

/// The batch call shape over the one per-token core: a DB-complete token is
/// excluded from the network set, the network-missing tokens' eager reads
/// ride exactly ONE `aggregate3`, and a token whose eager sub-calls cannot
/// answer falls to the per-token alternate-prototype fallback — every
/// token's result in input order, no all-or-nothing collapse.
#[tokio::test]
async fn build_erc20_metadata_batch_is_one_aggregate3_over_the_network_missing_set() {
    let mut f = FakeRpc::new();
    f.set_code(Bytes::from_static(&[0x60, 0x80]));
    let db_complete: Address =
        alloy::primitives::address!("0xaac0000000000000000000000000000000000031");
    let network: Address =
        alloy::primitives::address!("0xaac0000000000000000000000000000000000032");
    let fallback_only: Address =
        alloy::primitives::address!("0xaac0000000000000000000000000000000000033");

    // ONE eager `aggregate3` for the two network-missing tokens, in input
    // order (three lower-spelling sub-calls each): `network` answers whole,
    // `fallback_only` fails every sub-call.
    f.set(
        AGGREGATE3_SELECTOR,
        aggregate3_ret(&[
            (true, str_ret("Beta")),
            (true, str_ret("BETA")),
            (true, enc(DynSolValue::Uint(U256::from(6u64), 256))),
            (false, Vec::new()),
            (false, Vec::new()),
            (false, Vec::new()),
        ]),
    );
    // The fallback leg's alternate spellings, per field.
    f.set(abi::selector(b"NAME()"), str_ret("Gamma"));
    f.set(abi::selector(b"SYMBOL()"), str_ret("GAMMA"));
    f.set(
        abi::selector(b"DECIMALS()"),
        enc(DynSolValue::Uint(U256::from(7u64), 256)),
    );

    let fake = std::sync::Arc::new(f);
    let rpc: std::sync::Arc<dyn RpcConstruction> = fake.clone();
    let io = ConstructionIo::new(
        std::sync::Arc::new(FakeDb {
            address: db_complete,
            blank_row: false,
            refuse_write_back: false,
        }),
        rpc,
    );

    let out =
        builder::build_erc20_metadata_batch(&io, 1, &[db_complete, network, fallback_only], None)
            .await;

    // In input order: the DB row, the batched read, the per-token fallback.
    assert_eq!(
        out[0].as_ref().unwrap(),
        &builder::ResolvedMetadata::from(("Wrapped Ether".to_owned(), "WETH".to_owned(), 18))
    );
    assert_eq!(
        out[1].as_ref().unwrap(),
        &builder::ResolvedMetadata::from(("Beta".to_owned(), "BETA".to_owned(), 6))
    );
    assert_eq!(
        out[2].as_ref().unwrap(),
        &builder::ResolvedMetadata::from(("Gamma".to_owned(), "GAMMA".to_owned(), 7))
    );

    // ONE aggregate3, covering exactly the network-missing set.
    let calls = fake.calls();
    let batches: Vec<&Vec<u8>> = calls
        .iter()
        .filter(|(to, data)| {
            *to == MULTICALL3_ADDRESS && data.len() >= 4 && data[..4] == AGGREGATE3_SELECTOR
        })
        .map(|(_, data)| data)
        .collect();
    assert_eq!(
        batches.len(),
        1,
        "the network set rides exactly ONE aggregate3"
    );
    let subs = decode_batch_calls(batches[0]);
    assert_eq!(
        subs.len(),
        6,
        "three eager spellings per network-missing token"
    );
    assert!(subs
        .iter()
        .all(|(target, _)| *target == network || *target == fallback_only));
    assert!(
        subs.iter().all(|(target, _)| *target != db_complete),
        "a DB-complete row is excluded from the network set"
    );

    // Outside the batch, only the fallback spellings were read — and only for
    // the token whose eager leg failed.
    let direct: Vec<(Address, [u8; 4])> = calls
        .iter()
        .filter(|(to, _)| *to != MULTICALL3_ADDRESS)
        .map(|(to, data)| (*to, data[..4].try_into().unwrap()))
        .collect();
    assert_eq!(
        direct,
        vec![
            (fallback_only, abi::selector(b"name()")),
            (fallback_only, abi::selector(b"NAME()")),
            (fallback_only, abi::selector(b"symbol()")),
            (fallback_only, abi::selector(b"SYMBOL()")),
            (fallback_only, abi::selector(b"decimals()")),
            (fallback_only, abi::selector(b"DECIMALS()")),
        ]
    );
}

/// A `DbConstruction` double returning a fully-populated `Erc20TokenRow` for a
/// single address (used to prove `build_erc20_metadata` prefers the DB row).
struct FakeDb {
    address: Address,
    /// Serve a row whose `name`/`symbol`/`decimals` are all `None` — a blank DB
    /// row, the shape that enters the metadata write-back.
    blank_row: bool,
    /// Refuse every metadata write-back with a DB error.
    refuse_write_back: bool,
}

#[async_trait]
impl crate::bot_core::construction_io::DbConstruction for FakeDb {
    async fn fetch_erc20_token(
        &self,
        _chain_id: i64,
        address: Address,
    ) -> Result<Option<degenbot_db::rows::Erc20TokenRow>, degenbot_db::error::DbError> {
        if address == self.address {
            Ok(Some(degenbot_db::rows::Erc20TokenRow {
                id: 1,
                chain: 1,
                address: self.address,
                name: (!self.blank_row).then(|| "Wrapped Ether".to_string()),
                symbol: (!self.blank_row).then(|| "WETH".to_string()),
                decimals: (!self.blank_row).then_some(18),
            }))
        } else {
            Ok(None)
        }
    }
    async fn fetch_pool_row(
        &self,
        _chain_id: i64,
        _address: Address,
    ) -> Result<Option<degenbot_db::rows::LiquidityPoolRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_pool_kind(
        &self,
        _kind: &str,
        _pool_id: degenbot_db::PoolRowId,
    ) -> Result<Option<degenbot_db::rows::PoolKindRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_token_by_id(
        &self,
        _token_id: i64,
    ) -> Result<Option<degenbot_db::rows::Erc20TokenRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_exchange(
        &self,
        _exchange_id: i64,
    ) -> Result<Option<degenbot_db::rows::ExchangeRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_liquidity_positions(
        &self,
        _pool_id: i64,
    ) -> Result<Vec<degenbot_db::rows::LiquidityPositionRow>, degenbot_db::error::DbError> {
        Ok(Vec::new())
    }
    async fn fetch_pool_manager(
        &self,
        _chain_id: i64,
        _address: Address,
    ) -> Result<Option<degenbot_db::rows::PoolManagerRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_v4_pool_by_pool_hash(
        &self,
        _pool_hash_hex: &str,
    ) -> Result<Option<degenbot_db::rows::V4PoolRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_managed_liquidity_positions(
        &self,
        _managed_pool_id: i64,
    ) -> Result<Vec<degenbot_db::rows::ManagedPoolLiquidityPositionRow>, degenbot_db::error::DbError>
    {
        Ok(Vec::new())
    }
    async fn update_erc20_token_metadata(
        &self,
        _chain_id: i64,
        _address: &str,
        _name: Option<&str>,
        _symbol: Option<&str>,
        _decimals: Option<i64>,
    ) -> Result<(), degenbot_db::error::DbError> {
        if self.refuse_write_back {
            return Err(degenbot_db::error::DbError::MissingRow(
                "erc20_tokens: write refused".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A blank DB row forces the write-back; when the DB REFUSES it, the refusal
/// must land on a named counter instead of disappearing behind a discarded
/// result. The resolved triple is still returned — the write-back is
/// persistence, not construction — so the counter is the only evidence the
/// caller could not otherwise see.
#[tokio::test]
async fn a_refused_metadata_write_back_is_counted_not_swallowed() {
    let mut f = FakeRpc::new();
    f.set_code(Bytes::from_static(&[0x60, 0x80]));
    f.set(abi::selector(b"name()"), str_ret("Wrapped Ether"));
    f.set(abi::selector(b"symbol()"), str_ret("WETH"));
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );

    // Control: the same blank-row resolution whose write-back SUCCEEDS leaves
    // the refusal counter untouched — the counter tracks the refusal, not the
    // write-back path.
    let accepted = ConstructionIo::new(
        std::sync::Arc::new(FakeDb {
            address: TO,
            blank_row: true,
            refuse_write_back: false,
        }),
        std::sync::Arc::new(f),
    );
    let before = builder::metadata_write_back_refusals();
    let resolved = builder::build_erc20_metadata(&accepted, 1, TO, None)
        .await
        .unwrap();
    assert_eq!(resolved.decimals, Some(18));
    assert_eq!(
        builder::metadata_write_back_refusals(),
        before,
        "an accepted write-back is not a refusal"
    );

    // The refusal: same resolution, DB write-back refused.
    let mut f = FakeRpc::new();
    f.set_code(Bytes::from_static(&[0x60, 0x80]));
    f.set(abi::selector(b"name()"), str_ret("Wrapped Ether"));
    f.set(abi::selector(b"symbol()"), str_ret("WETH"));
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    let refused = ConstructionIo::new(
        std::sync::Arc::new(FakeDb {
            address: TO,
            blank_row: true,
            refuse_write_back: true,
        }),
        std::sync::Arc::new(f),
    );
    let resolved = builder::build_erc20_metadata(&refused, 1, TO, None)
        .await
        .unwrap();
    assert_eq!(
        resolved.name.as_deref(),
        Some("Wrapped Ether"),
        "a refused write-back does not fail the resolution"
    );
    assert_eq!(
        builder::metadata_write_back_refusals(),
        before + 1,
        "a refused write-back is counted by name, not swallowed"
    );
}

#[tokio::test]
async fn fetch_v2_immutable_data_decodes() {
    let mut f = FakeRpc::new();
    let tok0: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000001");
    let tok1: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000002");
    f.set(abi::selector(b"factory()"), addr_word(tok0));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    let io = io_with(f);
    let d = builder::fetch_v2_immutable_data(&io, &TO, None, None)
        .await
        .unwrap();
    assert_eq!(d.token0, tok0);
    assert_eq!(d.token1, tok1);
}

#[tokio::test]
async fn fetch_v2_reserves_decodes_two_uint256() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000_000u64), 256),
            DynSolValue::Uint(U256::from(2_000_000u64), 256),
            // `getReserves()` returns a 3-tuple (reserve0, reserve1,
            // blockTimestampLast); the decoder expects all three fields.
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    let io = io_with(f);
    let (r0, r1) = V2Reserves::read(&io, TO, None)
        .await
        .map(|r| (r.reserve0, r.reserve1))
        .unwrap();
    assert_eq!(r0, U256::from(1_000_000u64));
    assert_eq!(r1, U256::from(2_000_000u64));
}

#[tokio::test]
async fn fetch_v3_immutable_data_decodes_incl_negative_tick_spacing() {
    let mut f = FakeRpc::new();
    let tok0: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000001");
    let tok1: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000002");
    f.set(abi::selector(b"factory()"), addr_word(tok0));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(30), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(-10i128).unwrap(), 24)),
    );
    let io = io_with(f);
    let d = builder::fetch_v3_immutable_data(&io, &TO, None, None)
        .await
        .unwrap();
    assert_eq!(d.token0, tok0);
    assert_eq!(d.token1, tok1);
    assert_eq!(d.fee, 30);
    assert_eq!(d.tick_spacing, -10);
}

/// The V3 scalars are declared at their on-chain widths, so an out-of-width
/// answer refuses the read: a `tickSpacing()` word past `int24` is a decode
/// failure, never a spacing truncated — or zeroed — to fit.
#[tokio::test]
async fn fetch_v3_immutable_data_refuses_a_tick_spacing_wider_than_int24() {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(TO));
    f.set(abi::selector(b"token0()"), addr_word(TO));
    f.set(abi::selector(b"token1()"), addr_word(SV));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(30), 24)),
    );
    // One past `int24`'s positive bound, answered at full word width — the shape
    // a contract answering something other than a tick spacing produces.
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Uint(U256::from(1u8) << 24, 256)),
    );
    let io = io_with(f);

    let error = builder::fetch_v3_immutable_data(&io, &TO, None, None)
        .await
        .expect_err("an out-of-width tickSpacing is a decode refusal");

    assert!(
        matches!(error, ProviderError::DecodingError { .. }),
        "expected a decode refusal, got {error:?}"
    );
}

#[tokio::test]
async fn fetch_v3_slot0_liquidity_decodes() {
    let mut f = FakeRpc::new();
    let sqrt = U256::from(1u128 << 96);
    f.set(abi::selector(b"slot0()"), slot0_ret(sqrt, -123));
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(42), 128)),
    );
    let io = io_with(f);
    let slot0 = Slot0Prefix::read(&io, TO, None).await.unwrap();
    let liquidity = io
        .read(TO, abi::IUniswapV3Pool::liquidityCall {}, None)
        .await
        .unwrap();
    let (s, t, liq) = (slot0.sqrt_price_x96, slot0.tick, U256::from(liquidity));
    assert_eq!(s, sqrt);
    assert_eq!(t, I256::try_from(-123i128).unwrap());
    assert_eq!(liq, U256::from(42));
}

#[tokio::test]
async fn fetch_v4_slot0_liquidity_decodes() {
    let mut f = FakeRpc::new();
    let sqrt = U256::from(1u128 << 95);
    f.set(
        abi::selector(b"getSlot0(bytes32)"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(sqrt, 160),
            DynSolValue::Int(I256::try_from(7i128).unwrap(), 24),
            DynSolValue::Uint(U256::from(1), 24),
            DynSolValue::Uint(U256::from(2), 24),
        ])),
    );
    f.set(
        abi::selector(b"getLiquidity(bytes32)"),
        enc(DynSolValue::Uint(U256::from(99), 128)),
    );
    let io = io_with(f);
    let slot0 = V4Slot0::read(&io, SV, POOL_ID, None).await.unwrap();
    let liquidity = io
        .read(
            SV,
            abi::IUniswapV4StateView::getLiquidityCall {
                poolId: POOL_ID.into(),
            },
            None,
        )
        .await
        .unwrap();
    let (s, t, pf, lf, liq) = (
        slot0.sqrt_price_x96,
        slot0.tick,
        slot0.protocol_fee,
        slot0.lp_fee,
        U256::from(liquidity),
    );
    assert_eq!(s, sqrt);
    assert_eq!(t, I256::try_from(7i128).unwrap());
    assert_eq!(pf, U256::from(1));
    assert_eq!(lf, U256::from(2));
    assert_eq!(liq, U256::from(99));
}

#[tokio::test]
async fn fetch_tick_bitmap_decodes() {
    let mut f = FakeRpc::new();
    let bitmap = U256::from(0xFFu64) << 70;
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(bitmap, 256)),
    );
    let io = io_with(f);
    assert_eq!(
        PacedRead::new(&io)
            .read(
                TO,
                abi::IUniswapV3Pool::tickBitmapCall { wordPosition: 3 },
                None
            )
            .await
            .unwrap(),
        bitmap
    );
}

/// The tick-RPC pace is a property of the construction transport, not of a
/// fetcher's discipline: every tick read crosses `PacedRead`, and a non-tick
/// read does not inherit the interval. Paused clock: the gate reads the same
/// clock it sleeps, so both claims are the gate's own arithmetic — an unpaced
/// read spends nothing, and two tick reads sit exactly one interval apart.
#[tokio::test(start_paused = true)]
async fn the_tick_pace_bounds_tick_reads_only() {
    const TICK_PACE_MS: u64 = 40;
    let mut f = FakeRpc::new();
    let selector: [u8; 4] = abi::selector(b"tickBitmap(int16)");
    f.set(selector, enc(DynSolValue::Uint(U256::ZERO, 256)));
    let io = io_with(f).with_tick_fetch_pace(TickFetchPace::from_millis(TICK_PACE_MS));

    // Generic construction reads claim no tick-fetch slot.
    let unpaced = tokio::time::Instant::now();
    abi::ContractRead::call(&io, TO, Bytes::from(selector.to_vec()), None)
        .await
        .unwrap();
    abi::ContractRead::call(&io, TO, Bytes::from(selector.to_vec()), None)
        .await
        .unwrap();
    assert_eq!(
        unpaced.elapsed(),
        std::time::Duration::ZERO,
        "a non-tick read must not claim a tick-fetch slot"
    );

    // Two tick reads are one interval apart.
    let paced = tokio::time::Instant::now();
    PacedRead::new(&io)
        .read(
            TO,
            abi::IUniswapV3Pool::tickBitmapCall { wordPosition: 3 },
            None,
        )
        .await
        .unwrap();
    PacedRead::new(&io)
        .read(
            TO,
            abi::IUniswapV3Pool::tickBitmapCall { wordPosition: 3 },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        paced.elapsed(),
        std::time::Duration::from_millis(TICK_PACE_MS),
        "the second tick read waits exactly one paced interval for its reserved slot"
    );
}

#[tokio::test]
async fn fetch_tick_data_decodes() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"ticks(int24)"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(111), 128),
            DynSolValue::Int(I256::try_from(-25i128).unwrap(), 128),
        ])),
    );
    let io = io_with(f);
    let (gross, net) = TickLiquidity::read(&PacedRead::new(&io), TO, 120, None)
        .await
        .map(|l| (l.gross, l.net))
        .unwrap();
    assert_eq!(gross.to_string(), "111");
    assert_eq!(net, -25i128);
}

#[tokio::test]
async fn fetch_v4_tick_bitmap_decodes() {
    let mut f = FakeRpc::new();
    let bitmap = U256::from(0x7u64) << 3;
    f.set(
        abi::selector(b"getTickBitmap(bytes32,int16)"),
        enc(DynSolValue::Uint(bitmap, 256)),
    );
    let io = io_with(f);
    assert_eq!(
        PacedRead::new(&io)
            .read(
                SV,
                abi::IUniswapV4StateView::getTickBitmapCall {
                    poolId: POOL_ID.into(),
                    wordPosition: -4
                },
                None
            )
            .await
            .unwrap(),
        bitmap
    );
}

#[tokio::test]
async fn fetch_v4_tick_data_decodes() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getTickLiquidity(bytes32,int24)"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(7), 128),
            DynSolValue::Int(I256::try_from(3i128).unwrap(), 128),
        ])),
    );
    let io = io_with(f);
    let (gross, net) = TickLiquidity::read_v4(&PacedRead::new(&io), SV, POOL_ID, 5, None)
        .await
        .map(|l| (l.gross, l.net))
        .unwrap();
    assert_eq!(gross.to_string(), "7");
    assert_eq!(net, 3i128);
}

// ── PoolBuilder: probe → variant-resolution → build_v2  ──

#[tokio::test]
async fn probe_pool_type_dispatches() {
    // No responses → every probe reverts → unknown identity, never Curve.
    assert!(matches!(
        pool_identity::probe_pool_type(&io_with(FakeRpc::new()), TO, None).await,
        Err(builder::PoolBuilderError::UnknownPoolIdentity { address }) if address == TO
    ));

    // coins(0) answers with an address → Curve.
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(TO),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::Curve
    );

    // coins(0) answers with garbage → unknown identity, not Curve.
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        vec![0u8; 1],
    );
    assert!(matches!(
        pool_identity::probe_pool_type(&io_with(f), TO, None).await,
        Err(builder::PoolBuilderError::UnknownPoolIdentity { address }) if address == TO
    ));

    // slot0() present → V3.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::V3
    );

    // getReserves() present, no slot0 → V2.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::ZERO, 112),
            DynSolValue::Uint(U256::ZERO, 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::V2
    );

    // getPoolId() present, no getNormalizedWeights → BalancerStable.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), addr_word(TO));
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::BalancerStable
    );

    // getPoolId() + getNormalizedWeights() → BalancerWeighted.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), addr_word(TO));
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        enc(DynSolValue::FixedArray(vec![DynSolValue::Uint(
            U256::from(50),
            18,
        )])),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::BalancerWeighted
    );
}

#[tokio::test]
async fn probe_pool_type_curve_leg_decides_when_presence_arms_answer_empty() {
    // Mainnet Curve registry pool 39/49,
    // 0x80466c64868E1ab14a1Ddf27A676C3fcBE638Fe5, at the pinned registry
    // sweep block: a non-reverting fallback answers `slot0()` /
    // `getReserves()` / `getPoolId()` with empty returndata (the same artifact
    // an EOA's `eth_call` produces), while `coins(uint256)` answers with a
    // decodable address. Empty returndata declines every raw presence arm, so
    // the chain reaches the typed Curve leg and the pool is named by its coin
    // getter, never by the fallback artifact.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"slot0()"), vec![]);
    f.set(abi::selector(b"getReserves()"), vec![]);
    f.set(abi::selector(b"getPoolId()"), vec![]);
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(SV),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::Curve
    );
}

#[tokio::test]
async fn probe_pool_type_accepts_the_legacy_int128_curve_shape() {
    // A legacy Curve registry pool exposes only `coins(int128)` — the other
    // supported coin-getter shape (`curve_choreography::CurvePrototype`);
    // `coins(uint256)` reverts on it (mainnet Curve registry pool 4/49,
    // 0x79a8C46DeA5aDa233ABaFFD40F3A0A2B1e5A4F27 at block 26204126). The
    // legacy shape is positive Curve identity: it resolves as Curve, never
    // into the unknown-identity refusal that broke that pool's construction.
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurvePoolInt128::coinsCall { i: 0i128 }.abi_encode(),
        addr_word(SV),
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::Curve
    );

    // A garbage answer from the legacy getter is not identity either.
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurvePoolInt128::coinsCall { i: 0i128 }.abi_encode(),
        vec![0u8; 1],
    );
    assert!(matches!(
        pool_identity::probe_pool_type(&io_with(f), TO, None).await,
        Err(builder::PoolBuilderError::UnknownPoolIdentity { address }) if address == TO
    ));

    // A transport fault on the legacy leg is not absence: it propagates.
    let mut f = FakeRpc::new();
    f.set_error(
        abi::selector(b"coins(int128)"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    match pool_identity::probe_pool_type(&io_with(f), TO, None).await {
        Err(builder::PoolBuilderError::Rpc(ProviderError::ConnectionFailed { message })) => {
            assert_eq!(message, "rpc down");
        }
        other => panic!("expected ConnectionFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn probe_pool_type_propagates_transport_failure() {
    // A probe that fails with a transport/RPC error is NOT an absent selector:
    // it must surface, never degrade the pool to Curve.
    let mut f = FakeRpc::new();
    f.set_error(
        abi::selector(b"slot0()"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    match pool_identity::probe_pool_type(&io_with(f), TO, None).await {
        Err(builder::PoolBuilderError::Rpc(ProviderError::ConnectionFailed { message })) => {
            assert_eq!(message, "rpc down");
        }
        other => panic!("expected ConnectionFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn probe_pool_type_treats_empty_returndata_as_absence() {
    // The EOA / non-reverting-fallback artifact in full: every call "succeeds"
    // with empty returndata and neither coin getter answers with a decodable
    // address. Empty success is the absence of the selector, never its
    // presence — an address with no nonempty answer anywhere has no
    // recognized identity.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"slot0()"), vec![]);
    f.set(abi::selector(b"getReserves()"), vec![]);
    f.set(abi::selector(b"getPoolId()"), vec![]);
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        vec![],
    );
    f.set_full(
        abi::ICurvePoolInt128::coinsCall { i: 0i128 }.abi_encode(),
        vec![],
    );
    assert!(matches!(
        pool_identity::probe_pool_type(&io_with(f), TO, None).await,
        Err(builder::PoolBuilderError::UnknownPoolIdentity { address }) if address == TO
    ));
}

#[tokio::test]
async fn probe_pool_type_classifies_v3_without_consulting_curve() {
    // `slot0()` answering with returndata decides the family without a single
    // Curve round trip — the coin getters are wired to hard-fault here, so
    // any consultation of the Curve leg surfaces as an error instead of a
    // family. The raw presence arms must be able to decide alone: paying for
    // Curve reads on every V3/V2/Balancer build exposes those builds to
    // endpoint faults on reads that can add no evidence.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set_error(
        abi::selector(b"coins(uint256)"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    f.set_error(
        abi::selector(b"coins(int128)"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::V3
    );
}

#[tokio::test]
async fn probe_pool_type_classifies_v2_without_consulting_curve() {
    // The Camelot V2 shape: `getReserves()` answering with returndata decides
    // V2 with the Curve leg never consulted (coin getters hard-fault here).
    // A V2 build must neither pay for nor risk Curve probes.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::ZERO, 112),
            DynSolValue::Uint(U256::ZERO, 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set_error(
        abi::selector(b"coins(uint256)"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    f.set_error(
        abi::selector(b"coins(int128)"),
        ProviderError::ConnectionFailed {
            message: "rpc down".into(),
        },
    );
    assert_eq!(
        pool_identity::probe_pool_type(&io_with(f), TO, None)
            .await
            .unwrap(),
        pool_identity::PoolFamily::V2
    );
}

#[tokio::test]
async fn probe_pool_type_treats_an_empty_curve_answer_as_absence() {
    // A coin getter "answering" with nothing is absence — not a transport
    // fault, and not identity: the typed read cannot decode an empty return,
    // and an undecodable answer never names a family.
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        vec![],
    );
    assert!(matches!(
        pool_identity::probe_pool_type(&io_with(f), TO, None).await,
        Err(builder::PoolBuilderError::UnknownPoolIdentity { address }) if address == TO
    ));
}

#[tokio::test]
async fn resolve_v2_dex_matches_uniswap_factory_without_read() {
    use degenbot_uniswap::dex_identity::{self, DexVariant};
    let uniswap = dex_identity::UNISWAP_V2;
    let io = io_with(FakeRpc::new()); // empty → any read would revert
    let id = builder::resolve_v2_dex(&io, TO, uniswap.factory, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(id.variant, DexVariant::UniswapV2);
    assert_eq!(id.fee_token0, fee_spec_retained(997, 1000));
}

#[tokio::test]
async fn resolve_v2_dex_reads_stable_flag_for_camelot_factory() {
    use degenbot_uniswap::dex_identity::{self, DexVariant};
    // Camelot volatile+stable share a factory; the pool's `stableSwap()` read
    // disambiguates. Give the read `true` → CamelotV2Stable.
    let factory = dex_identity::CAMELOT_V2_STABLE.factory;
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"stableSwap()"), enc(DynSolValue::Bool(true)));
    let io = io_with(f);
    let id = builder::resolve_v2_dex(&io, TO, factory, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(id.variant, DexVariant::CamelotV2Stable);
}

#[tokio::test]
async fn fetch_camelot_state_decodes_all_four_probes() {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"stableSwap()"), enc(DynSolValue::Bool(true)));
    f.set(
        abi::selector(b"FEE_DENOMINATOR()"),
        enc(DynSolValue::Uint(U256::from(10_000u64), 256)),
    );
    f.set(
        abi::selector(b"token0FeePercent()"),
        enc(DynSolValue::Uint(U256::from(20u64), 16)),
    );
    f.set(
        abi::selector(b"token1FeePercent()"),
        enc(DynSolValue::Uint(U256::from(200u64), 16)),
    );
    let io = io_with(f);
    let s = builder::fetch_camelot_state(&io, &TO, None).await.unwrap();
    assert!(s.stable);
    assert_eq!(s.fee_denominator, U256::from(10_000u64));
    assert_eq!(s.token0_fee_percent, 20);
    assert_eq!(s.token1_fee_percent, 200);
}

/// A Camelot solidly-stable pool's fee is per-pool state, not a preset
/// constant: the build reads `token0FeePercent()` / `token1FeePercent()` over
/// the pool's own `FEE_DENOMINATOR()`.
///
/// The measured pool is the Arbitrum MIM/USDC stable pair (reserves and the
/// 0.04% fee as recorded on-chain: `getReserves()[2..4] = (40, 40)` over
/// `FEE_DENOMINATOR() = 100000`). Taking the `CAMELOT_V2_STABLE` preset's
/// `(0, denom)` "read the pool" marker instead would build a 100%-fee pool
/// that quotes zero for every input.
#[tokio::test]
async fn build_v2_reads_the_camelot_stable_fee_pair_from_the_pool() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity::{self, DexVariant};

    let mim: Address = alloy::primitives::address!("0xFEa7a6a0B346362BF88A9e4A88416B77a57D6c2A");
    let usdc: Address = alloy::primitives::address!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8");
    let measured: Address =
        alloy::primitives::address!("0x68A0859de50B4Dfc6EFEbE981cA906D38Cdb0D1F");
    let pool = compute_v2_address(
        dex_identity::CAMELOT_V2_STABLE.factory,
        mim,
        usdc,
        dex_identity::CAMELOT_V2_STABLE
            .init_hash
            .expect("the Camelot preset carries a measured CREATE2 init hash"),
    );
    assert_eq!(
        pool, measured,
        "the recorded MIM/USDC pool is the CREATE2 address of its pair"
    );

    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"factory()"),
        addr_word(dex_identity::CAMELOT_V2_STABLE.factory),
    );
    f.set(abi::selector(b"token0()"), addr_word(mim));
    f.set(abi::selector(b"token1()"), addr_word(usdc));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(234_608_881_288_298_988_978u128), 112),
            DynSolValue::Uint(U256::from(2_945_856u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(abi::selector(b"stableSwap()"), enc(DynSolValue::Bool(true)));
    f.set(
        abi::selector(b"FEE_DENOMINATOR()"),
        enc(DynSolValue::Uint(U256::from(100_000u64), 256)),
    );
    f.set(
        abi::selector(b"token0FeePercent()"),
        enc(DynSolValue::Uint(U256::from(40u64), 16)),
    );
    f.set(
        abi::selector(b"token1FeePercent()"),
        enc(DynSolValue::Uint(U256::from(40u64), 16)),
    );
    let io = io_with(f);

    let params = builder::build_v2(42_161, pool, &io, Some(477_785_000))
        .await
        .unwrap();
    assert_eq!(params.variant, DexVariant::CamelotV2Stable);
    assert!(params.stable_swap);
    // 0.04% fee = 40/100000 → retained gamma 99960/100000, both directions.
    assert_eq!(params.fee_token0, fee_ratio(99_960, 100_000));
    assert_eq!(params.fee_token1, fee_ratio(99_960, 100_000));

    // The registered identity carries the pool's own pair, not the marker's.
    let (identity, _state) =
        degenbot_pools::V2PoolState::from_params(&params, 8, (Some(18), Some(6)));
    assert_eq!(identity.fee_token0, fee_ratio(99_960, 100_000));
    assert_eq!(identity.fee_token1, fee_ratio(99_960, 100_000));
}

/// A stable fee configuration that retains nothing (a 100% fee, i.e. the
/// preset marker's own gamma) is refused BY ADDRESS rather than registered.
#[tokio::test]
async fn build_v2_refuses_a_camelot_stable_fee_that_retains_nothing() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity;

    let tok0: Address = alloy::primitives::address!("0xFEa7a6a0B346362BF88A9e4A88416B77a57D6c2A");
    let tok1: Address = alloy::primitives::address!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8");
    let pool = compute_v2_address(
        dex_identity::CAMELOT_V2_STABLE.factory,
        tok0,
        tok1,
        dex_identity::CAMELOT_V2_STABLE
            .init_hash
            .expect("the Camelot preset carries a measured CREATE2 init hash"),
    );

    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"factory()"),
        addr_word(dex_identity::CAMELOT_V2_STABLE.factory),
    );
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000u64), 112),
            DynSolValue::Uint(U256::from(2_000u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(abi::selector(b"stableSwap()"), enc(DynSolValue::Bool(true)));
    f.set(
        abi::selector(b"FEE_DENOMINATOR()"),
        enc(DynSolValue::Uint(U256::from(100_000u64), 256)),
    );
    // A 100% fee on token0: gamma = denom - percent = 0.
    f.set(
        abi::selector(b"token0FeePercent()"),
        enc(DynSolValue::Uint(U256::from(100_000u64), 16)),
    );
    f.set(
        abi::selector(b"token1FeePercent()"),
        enc(DynSolValue::Uint(U256::from(40u64), 16)),
    );
    let io = io_with(f);

    match builder::build_v2(42_161, pool, &io, Some(477_785_000)).await {
        Err(builder::PoolBuilderError::CamelotStableFee { address, detail }) => {
            assert_eq!(address, pool, "the refusal names the pool");
            assert!(
                detail.contains("100000"),
                "the refusal names the offending percent: {detail}"
            );
        }
        other => panic!("expected a CamelotStableFee refusal, got {other:?}"),
    }
}

/// A failed fee read surfaces as the provider error — the build never falls
/// back to the preset's gamma-0 pair.
#[tokio::test]
async fn build_v2_surfaces_a_failed_camelot_fee_read() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity;

    let tok0: Address = alloy::primitives::address!("0xFEa7a6a0B346362BF88A9e4A88416B77a57D6c2A");
    let tok1: Address = alloy::primitives::address!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8");
    let pool = compute_v2_address(
        dex_identity::CAMELOT_V2_STABLE.factory,
        tok0,
        tok1,
        dex_identity::CAMELOT_V2_STABLE
            .init_hash
            .expect("the Camelot preset carries a measured CREATE2 init hash"),
    );

    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"factory()"),
        addr_word(dex_identity::CAMELOT_V2_STABLE.factory),
    );
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000u64), 112),
            DynSolValue::Uint(U256::from(2_000u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(abi::selector(b"stableSwap()"), enc(DynSolValue::Bool(true)));
    f.set(
        abi::selector(b"FEE_DENOMINATOR()"),
        enc(DynSolValue::Uint(U256::from(100_000u64), 256)),
    );
    // The pool answers `token0FeePercent()` with a transport fault.
    f.set_error(
        abi::selector(b"token0FeePercent()"),
        ProviderError::Timeout {
            message: "fee read timed out".into(),
        },
    );
    f.set(
        abi::selector(b"token1FeePercent()"),
        enc(DynSolValue::Uint(U256::from(40u64), 16)),
    );
    let io = io_with(f);

    match builder::build_v2(42_161, pool, &io, Some(477_785_000)).await {
        Err(builder::PoolBuilderError::Rpc(ProviderError::Timeout { message })) => {
            assert_eq!(message, "fee read timed out");
        }
        other => panic!("expected the provider failure to surface, got {other:?}"),
    }
}

/// A volatile Camelot pool keeps the preset's deployment-constant fee and
/// issues no per-pool fee read at all.
#[tokio::test]
async fn build_v2_keeps_the_preset_pair_for_camelot_volatile() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity::{self, DexVariant};

    let tok0: Address = alloy::primitives::address!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1");
    let tok1: Address = alloy::primitives::address!("0xFF970A61A04b1cA14834A43f5dE4533eBDDB5CC8");
    let pool = compute_v2_address(
        dex_identity::CAMELOT_V2_VOLATILE.factory,
        tok0,
        tok1,
        dex_identity::CAMELOT_V2_VOLATILE
            .init_hash
            .expect("the Camelot preset carries a measured CREATE2 init hash"),
    );

    // No `FEE_DENOMINATOR()` / `token*FeePercent()` responses: a read of any
    // of them reverts, so the pair below can only come from the preset.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"factory()"),
        addr_word(dex_identity::CAMELOT_V2_VOLATILE.factory),
    );
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(41_955_211_741_551_457_825u128), 112),
            DynSolValue::Uint(U256::from(66_259_753_282u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(
        abi::selector(b"stableSwap()"),
        enc(DynSolValue::Bool(false)),
    );
    let io = io_with(f);

    let params = builder::build_v2(42_161, pool, &io, Some(477_785_000))
        .await
        .unwrap();
    assert_eq!(params.variant, DexVariant::CamelotV2Volatile);
    assert!(!params.stable_swap);
    // The preset -> params boundary converted the declared ratio.
    assert_eq!(
        Some(params.fee_token0),
        dex_identity::CAMELOT_V2_VOLATILE.fee_token0.ratio()
    );
    assert_eq!(
        Some(params.fee_token1),
        dex_identity::CAMELOT_V2_VOLATILE.fee_token1.ratio()
    );
}

#[tokio::test]
async fn build_v2_assembles_register_params_from_onchain() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity::{DexVariant, UNISWAP_V2};

    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool = compute_v2_address(
        UNISWAP_V2.factory,
        tok0,
        tok1,
        UNISWAP_V2
            .init_hash
            .expect("the Uniswap V2 preset carries a measured CREATE2 init hash"),
    );

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(UNISWAP_V2.factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(123_456_789u64), 112),
            DynSolValue::Uint(U256::from(987_654_321u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    let io = io_with(f);

    let params = builder::build_v2(1, pool, &io, Some(18_000_000))
        .await
        .unwrap();
    assert_eq!(params.address, pool);
    assert_eq!(params.factory, UNISWAP_V2.factory);
    assert_eq!(params.token0, tok0);
    assert_eq!(params.token1, tok1);
    assert_eq!(params.variant, DexVariant::UniswapV2);
    assert_eq!(params.fee_token0, fee_ratio(997, 1_000));
    assert_eq!(params.update_block, 18_000_000);
    assert!(!params.stable_swap);
    // Proxy preserves the resulting identity/state build.
    let (identity, state) = degenbot_pools::V2PoolState::from_params(&params, 8, (None, None));
    assert_eq!(identity.address, pool);
    assert_eq!(state.reserve0, U112::from(123_456_789u64));
}

/// A factory address the deployment table does not ship on the built chain has
/// no measured CREATE2 init hash: the build refuses rather than handing back
/// register params that carry the Uniswap mainnet default onto that chain.
#[tokio::test]
async fn build_v2_refuses_an_unmeasured_init_hash_off_mainnet() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity::UNISWAP_V2;

    // The Uniswap V2 factory address is shipped on mainnet and Base, never on
    // BSC — so `(56, factory)` is an unmeasured deployment identity.
    const BSC: u64 = 56;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool = compute_v2_address(
        UNISWAP_V2.factory,
        tok0,
        tok1,
        UNISWAP_V2
            .init_hash
            .expect("the Uniswap V2 preset carries a measured CREATE2 init hash"),
    );

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(UNISWAP_V2.factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000u64), 112),
            DynSolValue::Uint(U256::from(2_000u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    let io = io_with(f);

    match builder::build_v2(BSC, pool, &io, Some(18_000_000)).await {
        Err(builder::PoolBuilderError::Identity(divergence)) => match *divergence {
            crate::bot_core::pool_builder::parity::IdentityDivergence::Unverifiable(
                unverifiable,
            ) => {
                assert_eq!(unverifiable.chain_id, BSC);
                assert_eq!(unverifiable.factory, UNISWAP_V2.factory);
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        },
        other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
    }
}

/// The V3 twin: the same unmeasured `(56, factory)` refuses at the V3 build.
#[tokio::test]
async fn build_v3_refuses_an_unmeasured_init_hash_off_mainnet() {
    // The Uniswap V3 factory address, unshipped on BSC.
    const FACTORY: Address =
        alloy::primitives::address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
    const BSC: u64 = 56;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(FACTORY));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);

    match builder::build_v3(BSC, pool, None, &io, Some(9_000_000)).await {
        Err(builder::PoolBuilderError::Identity(divergence)) => match *divergence {
            crate::bot_core::pool_builder::parity::IdentityDivergence::Unverifiable(
                unverifiable,
            ) => {
                assert_eq!(unverifiable.chain_id, BSC);
                assert_eq!(unverifiable.factory, FACTORY);
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        },
        other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
    }
}

/// The chain-1 Aerodrome bypass at the BUILD door: an unshipped factory plus an
/// arbitrary pool address was constructed and registered as an assumed
/// identity. The clone families have no assumed derivation — no shipped row
/// names an implementation to clone, never mind an assumed one — so the build
/// refuses at the identity guard.
#[tokio::test]
async fn build_aerodrome_v2_refuses_an_unshipped_factory_on_mainnet() {
    let factory = Address::from([0xf1u8; 20]);
    let pool = Address::from([0xd1u8; 20]);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(T0));
    f.set(abi::selector(b"token1()"), addr_word(T1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000u64), 112),
            DynSolValue::Uint(U256::from(2_000u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(abi::selector(b"stable()"), enc(DynSolValue::Bool(false)));
    f.set(
        abi::selector(b"getFee(address,bool)"),
        enc(DynSolValue::Uint(U256::from(30u64), 256)),
    );
    // The pair's decimals ride the assembly AFTER the identity guard, so they
    // are answered here to keep a passing guard from stopping the test on an
    // unrelated missing mock.
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    let io = io_with(f);

    match builder::build_aerodrome_v2(1, pool, &io, Some(18_000_000)).await {
        Err(builder::PoolBuilderError::Identity(divergence)) => match *divergence {
            crate::bot_core::pool_builder::parity::IdentityDivergence::Unverifiable(
                unverifiable,
            ) => {
                assert_eq!(unverifiable.chain_id, 1);
                assert_eq!(unverifiable.factory, factory);
            }
            other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
        },
        other => panic!("expected the unverifiable-identity refusal, got {other:?}"),
    }
}

/// The V2-reserve refusal names its reason, and it enforces the on-chain
/// `uint112` bound.
///
/// The arm is a DEFENSIVE guard, not a reachable refusal: `V2Reserves::read`
/// validates its `uint112` words, so a pair answering an out-of-bound reserve
/// is a decode failure and never reaches the builder as a reserve. The name
/// still has to be right: it is what a caller renders when the guard fires.
#[test]
fn v2_reserve_refusal_names_its_reason() {
    assert!(
        degenbot_pools::narrow_v2_reserve(
            degenbot_pools::UINT112_MAX + U256::from(1u64),
            "reserve0",
        )
        .is_err(),
        "one past uint112(-1) is out of bounds"
    );
    assert_eq!(
        builder::PoolBuilderError::Spec(SpecRefusal::V2Reserve).to_string(),
        "out of spec (v2 reserve out of bounds)"
    );
}

#[tokio::test]
async fn build_v3_assembles_sparse_register_params_from_onchain() {
    use degenbot_pools::PoolTickCoverage;
    // Fake factory NOT in the JSON → CREATE2 verify is skipped (ad-hoc path).
    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    // tick=0, spacing=60 → word 0; zero bitmap → sparse, no per-tick reads.
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);

    let params = builder::build_v3(1, pool, None, &io, Some(9_000_000))
        .await
        .unwrap();
    assert_eq!(params.address, pool);
    assert_eq!(params.token0, tok0);
    assert_eq!(params.token1, tok1);
    assert_eq!(params.fee, 3000);
    assert_eq!(params.tick_spacing, 60);
    assert_eq!(params.factory, factory);
    assert_eq!(params.tick, 0);
    assert_eq!(params.update_block, 9_000_000);
    assert_eq!(params.tick_data_block, Some(9_000_000));
    assert_eq!(params.coverage, PoolTickCoverage::Sparse);
    assert!(params.tick_data.is_empty());
}

/// Malformed `tickBitmap` data refuses the V3 build: the registration
/// bootstrap propagates the provider's decode failure, so the pool is never
/// assembled as a `Sparse` map over a word the provider did not serve. The
/// genuinely empty word stays the successful `Sparse` seed (the sibling
/// on-chain assembly test above).
#[tokio::test]
async fn build_v3_refuses_malformed_tick_bitmap_instead_of_registering_sparse() {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(TO));
    f.set(abi::selector(b"token0()"), addr_word(TO));
    f.set(abi::selector(b"token1()"), addr_word(SV));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    // `tickBitmap(int16)` answers one `uint256` word; four bytes is not one.
    f.set(abi::selector(b"tickBitmap(int16)"), vec![0u8; 4]);
    let io = io_with(f);

    let error = builder::build_v3(1, TO, None, &io, Some(9_000_000))
        .await
        .expect_err("a malformed bitmap is a decode refusal, never an empty word");
    assert!(
        matches!(
            error,
            builder::PoolBuilderError::Rpc(ProviderError::DecodingError { .. })
        ),
        "expected the bitmap decode refusal, got {error:?}"
    );
}

/// A `slot0` tick word that is not a canonical `int24` refuses the build: the
/// pool is never registered with its tick map seeded at tick 0 instead.
#[tokio::test]
async fn build_v3_refuses_a_slot0_tick_outside_int24_instead_of_seeding_tick_zero() {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(TO));
    f.set(abi::selector(b"token0()"), addr_word(TO));
    f.set(abi::selector(b"token1()"), addr_word(SV));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    // `-123` at int24 is `0xffff85`; answered with its high bytes zero this word
    // is not sign-extended, so it is not the `int24` the getter declares.
    let mut answer = U256::from(1u128 << 96).to_be_bytes::<32>().to_vec();
    let mut tick_word = [0u8; 32];
    tick_word[29..32].copy_from_slice(&[0xff, 0xff, 0x85]);
    answer.extend_from_slice(&tick_word);
    f.set(abi::selector(b"slot0()"), answer);
    let io = io_with(f);

    let error = builder::build_v3(1, TO, None, &io, Some(9_000_000))
        .await
        .expect_err("an uncanonical slot0 tick is a decode refusal");

    assert!(
        matches!(
            error,
            builder::PoolBuilderError::Rpc(ProviderError::DecodingError { .. })
        ),
        "expected a decode refusal, got {error:?}"
    );
}

#[tokio::test]
async fn build_v4_assembles_sparse_register_params_from_onchain() {
    use degenbot_pools::PoolTickCoverage;
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];

    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getSlot0(bytes32)"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1u128 << 96), 160),
            DynSolValue::Int(I256::try_from(5i32).unwrap(), 24),
            DynSolValue::Uint(U256::from(300u32), 24), // protocol_fee
            DynSolValue::Uint(U256::from(50u32), 24),  // lp_fee
        ])),
    );
    f.set(
        abi::selector(b"getLiquidity(bytes32)"),
        enc(DynSolValue::Uint(U256::from(2_000_000_000u64), 128)),
    );
    // tick=5, spacing=1 -> word 0; zero bitmap -> sparse, no per-tick reads.
    f.set(
        abi::selector(b"getTickBitmap(bytes32,int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);

    let hook_addr = alloy::primitives::address!("0x99999999990a45c0ab9ec7e4b076dcfa05898f48");
    let result = builder::build_v4(
        builder::V4PoolBuildIdentity {
            pool_manager: pm,
            state_view: pm,
            pool_id: pid,
            currency0: TO,
            currency1: SV,
            fee: 500,
            tick_spacing: 1,
            hook_address: hook_addr,
        },
        None,
        &io,
        Some(11_000_000),
    )
    .await
    .unwrap();
    let params = &result.params;
    assert_eq!(params.pool_manager, pm);
    assert_eq!(params.pool_id, pid);
    assert_eq!(params.pool_key.currency0, TO);
    assert_eq!(params.pool_key.currency1, SV);
    assert_eq!(params.pool_key.fee, 500);
    assert_eq!(params.pool_key.tick_spacing, 1);
    // Regression (pool-ID mismatch incident): the registered pool key must
    // carry the REAL hook address, not Address::ZERO — the Python companion
    // re-derives pool_id = keccak(pool_key) from this identity.
    assert_eq!(params.pool_key.hooks, hook_addr);
    // The mask is not carried: the key's hook address holds it and the ONE
    // derivation decodes it (low 16 bits, big-endian).
    assert_eq!(builder::derive_hook_flags(params.pool_key.hooks), 0x8f48);
    assert_eq!(params.protocol_fee, 300);
    assert_eq!(params.tick, 5);
    assert_eq!(params.coverage, PoolTickCoverage::Sparse);
    assert!(params.tick_data.is_empty());
    // lp_fee is no longer discarded - returned from the SAME
    // head-stamped slot0 read as protocol_fee (mock slot0 has lp_fee=50).
    assert_eq!(result.lp_fee, 50);
}

/// V4 twin of the malformed-bitmap V3 build refusal: `getTickBitmap` return
/// data that does not decode refuses the build instead of seeding an empty
/// `Sparse` word.
#[tokio::test]
async fn build_v4_refuses_malformed_tick_bitmap_instead_of_registering_sparse() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];

    let mut f = v4_door_fake();
    // `getTickBitmap(bytes32,int16)` answers one `uint256` word; four bytes is
    // not one.
    f.set(abi::selector(b"getTickBitmap(bytes32,int16)"), vec![0u8; 4]);
    let io = io_with(f);

    let error = builder::build_v4(
        builder::V4PoolBuildIdentity {
            pool_manager: pm,
            state_view: pm,
            pool_id: pid,
            currency0: TO,
            currency1: SV,
            fee: 500,
            tick_spacing: 1,
            hook_address: Address::ZERO,
        },
        None,
        &io,
        Some(11_000_000),
    )
    .await
    .expect_err("a malformed bitmap is a decode refusal, never an empty word");
    assert!(
        matches!(
            error,
            builder::PoolBuilderError::Rpc(ProviderError::DecodingError { .. })
        ),
        "expected the bitmap decode refusal, got {error:?}"
    );
}

/// A `TickMapDb` fake returning a canned `LiquidityMap` (V3 + V4 both query it).
struct FakeTickMapDb(degenbot_db::snapshot::LiquidityMap, Option<i64>);

impl degenbot_db::snapshot::TickMapDb for FakeTickMapDb {
    fn fetch_liquidity_map(
        &self,
        _address: Address,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(Some(self.0.clone()))
    }
    fn fetch_liquidity_map_v4(
        &self,
        _pool_manager: Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<degenbot_db::snapshot::LiquidityMap>, degenbot_db::error::DbError> {
        Ok(Some(self.0.clone()))
    }
    fn fetch_newest_update_block(
        &self,
        _chain: i64,
        _family: degenbot_db::read::ExchangeFamily,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(None)
    }
    fn fetch_liquidity_update_block(
        &self,
        _address: Address,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(self.1)
    }
    fn fetch_liquidity_update_block_v4(
        &self,
        _pool_manager: Address,
        _pool_id_hash: alloy::primitives::B256,
    ) -> Result<Option<i64>, degenbot_db::error::DbError> {
        Ok(self.1)
    }
}

/// A DB hit gives a TRACKED pool: the builder favors the `TickMapDb` full tick
/// map (Tracked → feeds the verify lifecycle) over the chain-arm single-word
/// bootstrap, and ADMITS it only after the chain-truth intake gate reads the
/// pool's word 0 from chain and finds it agrees with the DB rows.
#[tokio::test]
async fn build_v3_db_hit_yields_tracked() {
    use degenbot_db::snapshot::{LiquidityAtTick, LiquidityMap};
    use degenbot_pools::PoolTickCoverage;
    use hashbrown::HashMap;

    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    // The chain-truth intake gate reads the pool's word 0 from chain: bit 1
    // (tick 60 at spacing 60) must match the DB row below.
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::from(1u64) << 1, 256)),
    );
    let io = io_with(f);

    let db = FakeTickMapDb(
        LiquidityMap {
            tick_data: HashMap::from([(
                60,
                LiquidityAtTick {
                    liquidity_gross: U256::from(100u64),
                    liquidity_net: 100i128,
                },
            )]),
        },
        None,
    );

    let params = builder::build_v3(1, pool, Some(&db), &io, Some(9_000_000))
        .await
        .unwrap();
    assert_eq!(params.coverage, PoolTickCoverage::Tracked);
    assert_eq!(params.tick_data.len(), 1);
    assert_eq!(params.tick_data[&60].liquidity_gross, U128::from(100u64));
    assert_eq!(params.tick_data[&60].liquidity_net, 100i128);
}

/// a DB-seeded (`Tracked`) pool's LIQUIDITY clock
/// (`tick_data_block`) must be the DB `liquidity_update_block`, NOT the
/// caller-supplied head price clock. Stamping
/// `tick_data_block = update_block = head` is the failure this pins: the
/// seed/post-drain verify compares stale DB seed data against on-chain at head
/// and fabricates a mismatch (regression 8c50e0cd).
#[tokio::test]
async fn build_v3_db_hit_stamps_tick_data_block_at_db_liquidity_update_block() {
    use degenbot_db::snapshot::{LiquidityAtTick, LiquidityMap};
    use degenbot_pools::PoolTickCoverage;
    use hashbrown::HashMap;

    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 128)),
    );
    // The chain-truth intake gate reads word 0 from chain: bit 1 (tick 60 at
    // spacing 60) must match the DB row below.
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::from(1u64) << 1, 256)),
    );
    let io = io_with(f);

    // DB-seeded pool whose liquidity map is exact at block 123.
    let db = FakeTickMapDb(
        LiquidityMap {
            tick_data: HashMap::from([(
                60,
                LiquidityAtTick {
                    liquidity_gross: U256::from(100u64),
                    liquidity_net: 100i128,
                },
            )]),
        },
        Some(123),
    );

    // Caller-supplied build block (the live head price clock) = 9_000_000.
    let params = builder::build_v3(1, pool, Some(&db), &io, Some(9_000_000))
        .await
        .unwrap();
    assert_eq!(params.coverage, PoolTickCoverage::Tracked);
    assert_eq!(
        params.tick_data_block,
        Some(123),
        "DB-seeded pool's liquidity clock must be the DB liquidity_update_block, not the head"
    );
    assert_eq!(
        params.update_block, 9_000_000,
        "the PRICE clock stays at the fresh head read (two-stamp rule)"
    );
}

// --- Balancer choreography + builder decode tests -------------------

fn pool_id_ret(pool_id: &[u8; 32]) -> Vec<u8> {
    enc(DynSolValue::FixedBytes(FixedBytes::from(*pool_id), 32))
}

fn pool_tokens_ret(tokens: &[Address], balances: &[U256]) -> Vec<u8> {
    // getPoolTokens returns (address[], uint256[], uint256). Manual ABI encode:
    // head = 3 words (offset to address[], offset to uint256[], lastChangeBlock),
    // tail = the two dynamic arrays. Deterministic — bypasses the DynSolValue
    // tuple inference so the decode is exercised against a fixed layout.
    let n = tokens.len() as u64;
    let addr_offset = 96u64; // 3-word head
    let uint_offset = 96 + 32 + n * 32; // after the address[] tail
    let mut out = Vec::new();
    out.extend_from_slice(&U256::from(addr_offset).to_be_bytes::<32>());
    out.extend_from_slice(&U256::from(uint_offset).to_be_bytes::<32>());
    out.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // lastChangeBlock
    out.extend_from_slice(&U256::from(n).to_be_bytes::<32>());
    for a in tokens {
        let mut w = vec![0u8; 12];
        w.extend_from_slice(a.as_slice());
        out.extend_from_slice(&w);
    }
    out.extend_from_slice(&U256::from(n).to_be_bytes::<32>());
    for b in balances {
        out.extend_from_slice(&b.to_be_bytes::<32>());
    }
    out
}

fn u256_array_ret(vals: &[u64]) -> Vec<u8> {
    enc(DynSolValue::Array(
        vals.iter()
            .map(|v| DynSolValue::Uint(U256::from(*v), 256))
            .collect::<Vec<_>>(),
    ))
}

const VAULT: Address = alloy::primitives::address!("0xba12222222228d8ba445958a75a0704d566bf2c8");
const T0: Address = alloy::primitives::address!("0x6b175474e89094c44da98b954eedeac495271d0f"); // DAI
const T1: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"); // USDC

#[tokio::test]
async fn fetch_balancer_weights_decodes_uint256_array() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64, 500_000_000_000_000_000u64]),
    );
    let io = io_with(f);
    let w = io
        .read(TO, abi::IBalancerPool::getNormalizedWeightsCall {}, None)
        .await
        .unwrap();
    assert_eq!(w.len(), 2);
    assert_eq!(w[0], U256::from(500_000_000_000_000_000u64));
    assert_eq!(w[1], U256::from(500_000_000_000_000_000u64));
}

#[tokio::test]
async fn probe_balancer_type_weights_first_then_stable() {
    // No responses → both probes revert → error.
    let io = io_with(FakeRpc::new());
    assert!(pool_identity::probe_balancer_type(&io, &TO, None)
        .await
        .is_err());

    // getNormalizedWeights responds → Weighted.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64]),
    );
    let io = io_with(f);
    assert_eq!(
        pool_identity::probe_balancer_type(&io, &TO, None)
            .await
            .unwrap(),
        pool_identity::BalancerFamily::Weighted
    );

    // Only getAmplificationParameter → Stable.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getAmplificationParameter()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(100u64), 256),
            DynSolValue::Bool(false),
            DynSolValue::Uint(U256::from(100u64), 256),
        ])),
    );
    let io = io_with(f);
    assert_eq!(
        pool_identity::probe_balancer_type(&io, &TO, None)
            .await
            .unwrap(),
        pool_identity::BalancerFamily::Stable
    );
}

/// Factory membership is the Balancer V2 ownership answer (no enumerable
/// registry, no `factory()` getter on a deployed pool): the candidate that
/// answers `true` owns the pool, an all-`false` / silent candidate set
/// (unregistered factory revision) reports no owner.
#[tokio::test]
async fn fetch_balancer_factory_reports_the_owning_candidate() {
    let sel: [u8; 4] = abi::selector(b"isPoolFromFactory(address)");

    // Every candidate reverts (no response configured) → no owner.
    let io = io_with(FakeRpc::new());
    assert_eq!(
        pool_identity::fetch_balancer_factory(&io, &TO, &[VAULT], None)
            .await
            .unwrap(),
        None
    );

    // `true` → the candidate owns the pool.
    let mut f = FakeRpc::new();
    f.set(sel, enc(DynSolValue::Bool(true)));
    let io = io_with(f);
    assert_eq!(
        pool_identity::fetch_balancer_factory(&io, &TO, &[VAULT], None)
            .await
            .unwrap(),
        Some(VAULT)
    );

    // `false` → not the owner.
    let mut f = FakeRpc::new();
    f.set(sel, enc(DynSolValue::Bool(false)));
    let io = io_with(f);
    assert_eq!(
        pool_identity::fetch_balancer_factory(&io, &TO, &[VAULT], None)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn build_balancer_weighted_assembles_params() {
    let mut f = FakeRpc::new();
    let pool_id = [0xcd; 32];
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id));
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(&[T0, T1], &[U256::from(1_000u64), U256::from(2_000u64)]),
    );
    f.set(
        abi::selector(b"getSwapFeePercentage()"),
        enc(DynSolValue::Uint(U256::from(5_000_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64, 500_000_000_000_000_000u64]),
    );
    // Token decimals: both 18 → scaling factor ONE (1e18) each. (The FakeRpc
    // keys responses by 4-byte selector only, so per-address decimals can't be
    // distinguished here — variance is covered by a dedicated scaling test.)
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    // get_code returns empty → PowVersion V1 (1).
    let io = io_with(f);
    let p = builder::build_balancer_weighted(VAULT, TO, &io, None)
        .await
        .unwrap();
    assert_eq!(p.pool_id, pool_id);
    assert_eq!(p.tokens, vec![T0, T1]);
    assert_eq!(p.vault, VAULT);
    assert_eq!(p.balances, vec![U256::from(1_000u64), U256::from(2_000u64)]);
    assert_eq!(p.pow_version, 1);
    assert_eq!(p.swap_fee, 5_000_000_000_000_000u128);
    assert_eq!(p.weights, vec![U256::from(500_000_000_000_000_000u64); 2]);
    let one = U256::from(1_000_000_000_000_000_000u128);
    assert_eq!(p.scaling_factors, vec![one, one]);
}

#[tokio::test]
async fn build_balancer_stable_assembles_params_with_rate_providers() {
    let mut f = FakeRpc::new();
    let pool_id = [0xef; 32];
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id));
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(&[T0, T1], &[U256::from(100u64), U256::from(200u64)]),
    );
    f.set(
        abi::selector(b"getSwapFeePercentage()"),
        enc(DynSolValue::Uint(U256::from(5_000_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"getAmplificationParameter()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(100u64), 256),
            DynSolValue::Bool(false),
            DynSolValue::Uint(U256::from(100u64), 256),
        ])),
    );
    // Both tokens 18 decimals; one rate provider returning 1.02e18.
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    f.set(
        abi::selector(b"getRateProviders()"),
        enc(DynSolValue::Array(vec![
            DynSolValue::Address(alloy::primitives::address!(
                "0x1111111111111111111111111111111111111111"
            )),
            DynSolValue::Address(Address::ZERO),
        ])),
    );
    f.set(
        abi::selector(b"getRate()"),
        enc(DynSolValue::Uint(
            U256::from(1_020_000_000_000_000_000u64),
            256,
        )),
    );
    let io = io_with(f);
    // No BPT among the Vault tokens → a non-composable stable pool → V2.
    let p = builder::build_balancer_stable(VAULT, TO, &io, None, None)
        .await
        .unwrap();
    assert_eq!(p.invariant_version, 2);
    assert_eq!(p.bpt_idx, None);
    let one = U256::from(1_000_000_000_000_000_000u128);
    // First token rate-multiplied: ONE*10^0 * 1.02e18 / 1e18 = 1.02e18.
    assert_eq!(
        p.scaling_factors[0],
        one * U256::from(102u128) / U256::from(100u128)
    );
    // Second token zero-sentinel provider → unscaled ONE.
    assert_eq!(p.scaling_factors[1], one);
}

/// `FakeRpc` responses for one `build_balancer_stable` pass. `tokens` is the
/// Vault token list; a `ComposableStablePool` lists *itself* in it.
fn balancer_stable_fakes(tokens: &[Address]) -> FakeRpc {
    let mut f = FakeRpc::new();
    let pool_id = [0xef; 32];
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id));
    let balances: Vec<U256> = (0..tokens.len()).map(|_| U256::from(100u64)).collect();
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(tokens, &balances),
    );
    f.set(
        abi::selector(b"getSwapFeePercentage()"),
        enc(DynSolValue::Uint(U256::from(5_000_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"getAmplificationParameter()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(100u64), 256),
            DynSolValue::Bool(false),
            DynSolValue::Uint(U256::from(100u64), 256),
        ])),
    );
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    // Every token carries the zero-address sentinel rate provider. Both stable
    // families answer `getRateProviders()` (measured on the mainnet
    // MetaStablePools), so its presence says nothing about the family.
    f.set(
        abi::selector(b"getRateProviders()"),
        enc(DynSolValue::Array(
            tokens
                .iter()
                .map(|_| DynSolValue::Address(Address::ZERO))
                .collect(),
        )),
    );
    f
}

/// A `ComposableStablePool` lists its own BPT among the Vault tokens
/// (`bpt_idx` = `Some`). Composable pools ship the monorepo `StableMath` —
/// always-roundDown `D_P` — so the shape resolves to `INVARIANT_V1`.
#[tokio::test]
async fn build_balancer_stable_derives_v1_for_a_composable_pool() {
    let io = io_with(balancer_stable_fakes(&[TO, T0, T1]));
    let p = builder::build_balancer_stable(VAULT, TO, &io, None, None)
        .await
        .unwrap();
    assert_eq!(p.bpt_idx, Some(0), "composable shape: the BPT is token 0");
    assert_eq!(p.invariant_version, 1);
}

/// A non-composable stable pool (`MetaStablePool` / the 2021 `StablePool`) carries
/// no BPT and ships the 2021 deployed `StableMath` — roundUp `P_D` — so the
/// shape resolves to `INVARIANT_V2`.
///
/// The wstETH/WETH `MetaStablePool`'s pool-id specialization is `0x0002`
/// (`TwoToken` — a token-count artifact of the Vault's `_getSpecialization`,
/// not a family signal), which is why the retired
/// specialization-derived rule got every `MetaStablePool` wrong.
#[tokio::test]
async fn build_balancer_stable_derives_v2_for_a_non_composable_pool() {
    let io = io_with(balancer_stable_fakes(&[T0, T1]));
    let p = builder::build_balancer_stable(VAULT, TO, &io, None, None)
        .await
        .unwrap();
    assert_eq!(p.bpt_idx, None);
    assert_eq!(p.invariant_version, 2);
}

/// An explicit override outranks the shape derivation in both directions.
#[tokio::test]
async fn build_balancer_stable_override_outranks_the_shape() {
    for (tokens, override_version) in [(&[TO, T0, T1][..], 2u8), (&[T0, T1][..], 1u8)] {
        let io = io_with(balancer_stable_fakes(tokens));
        let p = builder::build_balancer_stable(VAULT, TO, &io, None, Some(override_version))
            .await
            .unwrap();
        assert_eq!(p.invariant_version, override_version);
    }
}

/// A Balancer V2 pool whose own `getSwapEnabled()` answers `false` has swaps
/// disabled at the contract (`BAL#327`): it would register and then revert on
/// every swap simulation, so the arm refuses it by that flag — before any other
/// pool read (`FakeRpc` carries the flag and nothing else).
#[tokio::test]
async fn build_balancer_weighted_refuses_a_swaps_disabled_pool() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getSwapEnabled()"),
        enc(DynSolValue::Bool(false)),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_weighted(VAULT, TO, &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::BalancerBrokenPool
        ))
    ));
}

/// The same flag is refused on the stable arm: the verdict is a property of the
/// pool, not of the family the caller guessed.
#[tokio::test]
async fn build_balancer_stable_refuses_a_swaps_disabled_pool() {
    let mut f = balancer_stable_fakes(&[T0, T1]);
    f.set(
        abi::selector(b"getSwapEnabled()"),
        enc(DynSolValue::Bool(false)),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_stable(VAULT, TO, &io, Some(1), None).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::BalancerBrokenPool
        ))
    ));
}

/// A pool that answers the flag with `true` proceeds to its own reads: the probe
/// refuses only when the chain reports swaps off. The remaining reads carry no
/// canned answers here, so the build fails after the probe — the assertion is
/// that the flag raised no broken-pool verdict.
#[tokio::test]
async fn build_balancer_weighted_proceeds_when_the_pool_reports_swaps_enabled() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getSwapEnabled()"),
        enc(DynSolValue::Bool(true)),
    );
    let io = io_with(f);
    let failure = builder::build_balancer_weighted(VAULT, TO, &io, Some(1))
        .await
        .expect_err("an unanswered build cannot succeed");
    assert!(
        !matches!(
            failure,
            builder::PoolBuilderError::Spec(SpecRefusal::BalancerBrokenPool)
        ),
        "the enabled flag raised a broken-pool verdict: {failure:?}"
    );
}

/// Older vintages (`WeightedPool2Tokens`, `MetaStablePool`) do not expose
/// `getSwapEnabled()` at all: a getter that reverts says nothing about swaps, so
/// the pool keeps its `true` verdict and builds.
#[tokio::test]
async fn build_balancer_stable_proceeds_when_the_swap_flag_getter_reverts() {
    // `balancer_stable_fakes` scripts every read the arm issues except the flag,
    // which therefore reverts (the `FakeRpc` default).
    let io = io_with(balancer_stable_fakes(&[T0, T1]));
    builder::build_balancer_stable(VAULT, TO, &io, Some(1), None)
        .await
        .expect("a pool without the getter is not swaps-disabled");
}

/// A transport fault on the flag is not a fact about the pool: it surfaces as
/// the arm's `Rpc` error instead of a broken-pool verdict.
#[tokio::test]
async fn build_balancer_weighted_propagates_a_swap_flag_transport_fault() {
    let mut f = FakeRpc::new();
    f.set_error(
        abi::selector(b"getSwapEnabled()"),
        ProviderError::Timeout {
            message: "blip".to_owned(),
        },
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_weighted(VAULT, TO, &io, Some(1)).await,
        Err(builder::PoolBuilderError::Rpc(
            ProviderError::Timeout { .. }
        ))
    ));
}

/// A token whose `decimals()` answers nothing (no runtime code — self-destructed
/// after its pool was registered — or an empty return) cannot be scaled, so the
/// pool is refused by name instead of surfacing as an RPC decode failure.
#[tokio::test]
async fn build_balancer_weighted_refuses_a_pool_with_an_unreadable_coin() {
    let mut f = FakeRpc::new();
    let pool_id = [0xac; 32];
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id));
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(&[T0, T1], &[U256::from(1_000u64), U256::from(2_000u64)]),
    );
    f.set(
        abi::selector(b"getSwapFeePercentage()"),
        enc(DynSolValue::Uint(U256::from(5_000_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64, 500_000_000_000_000_000u64]),
    );
    // `decimals()` returns no data at all → the ABI word cannot decode.
    f.set(abi::selector(b"decimals()"), Vec::new());
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_weighted(VAULT, TO, &io, None).await,
        Err(builder::PoolBuilderError::Spec(SpecRefusal::NoCodeCoin))
    ));
}

/// A composable weighted pool (`ManagedPool`) lists its own BPT as a Vault
/// token while `getNormalizedWeights()` covers only the underlying tokens, so
/// the weight vector is one short of the token vector. The weighted state holds
/// one weight per token; the shape refuses by name here instead of panicking in
/// the registration arity check.
#[tokio::test]
async fn build_balancer_weighted_refuses_a_composable_weighted_pool() {
    let mut f = FakeRpc::new();
    let pool_id = [0xab; 32];
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id));
    // `TO` is Vault token 0 — the pool's own BPT — and the weights cover the
    // two underlying tokens only.
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(
            &[TO, T0, T1],
            &[U256::ZERO, U256::from(1_000u64), U256::from(2_000u64)],
        ),
    );
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64, 500_000_000_000_000_000u64]),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_weighted(VAULT, TO, &io, None).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::BalancerComposableWeighted
        ))
    ));
}

/// A rate provider that reverts (a nested pool killed or in recovery mode)
/// leaves the parent pool unable to price its own tokens: a pool fact, so the
/// stable arm refuses it by name rather than surfacing an RPC error.
/// A composed (BPT-bearing) stable pool whose `getRateProviders` reverts has
/// an unreadable rate-provider set and is refused by name, never silently
/// priced from `base_sf`.
#[tokio::test]
async fn build_balancer_stable_refuses_a_composable_pool_whose_rate_providers_revert() {
    let mut f = balancer_stable_fakes(&[TO, T0, T1]);
    f.responses.remove(&abi::selector(b"getRateProviders()"));
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_stable(VAULT, TO, &io, None, None).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::BalancerRateProviderUnreadable
        ))
    ));
}

/// A non-composable stable pool (no BPT in its token list) legitimately reverts
/// `getRateProviders` and stays a static-rate pool.
#[tokio::test]
async fn build_balancer_stable_keeps_a_static_rate_pool_when_rate_providers_revert() {
    let mut f = balancer_stable_fakes(&[T0, T1]);
    f.responses.remove(&abi::selector(b"getRateProviders()"));
    let io = io_with(f);
    let p = builder::build_balancer_stable(VAULT, TO, &io, None, None)
        .await
        .expect("a static-rate stable pool builds");
    assert_eq!(p.bpt_idx, None);
    assert_eq!(p.scaling_factors.len(), 2);
}

#[tokio::test]
async fn build_balancer_stable_refuses_a_pool_whose_rate_provider_reverts() {
    let mut f = balancer_stable_fakes(&[T0, T1]);
    // A live (non-sentinel) provider and no `getRate()` response → the read
    // reverts.
    f.set(
        abi::selector(b"getRateProviders()"),
        enc(DynSolValue::Array(vec![
            DynSolValue::Address(alloy::primitives::address!(
                "0x2222222222222222222222222222222222222222"
            )),
            DynSolValue::Address(Address::ZERO),
        ])),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_balancer_stable(VAULT, TO, &io, None, None).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::BalancerRateProviderUnreadable
        ))
    ));
}

// ---------------------------------------------------------------------------
// Curve detection choreography
// ---------------------------------------------------------------------------

/// ABI-encode a fixed `address[8]` return value.
fn addr8(v: [Address; 8]) -> Vec<u8> {
    enc(DynSolValue::FixedArray(
        v.iter().map(|a| DynSolValue::Address(*a)).collect(),
    ))
}

const REGISTRY: Address = alloy::primitives::address!("0x9999999999999999999999999999999999999999");
const REGISTRY2: Address =
    alloy::primitives::address!("0x8888888888888888888888888888888888888888");

#[tokio::test]
async fn discover_curve_coins_uint256_prototype_stops_at_zero() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000001");
    // Coin 0 populated; coin 1 is the zero address → discovery stops after 1.
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(Address::ZERO),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::discover_curve_coins(&io, TO, None).await;
    assert_eq!(r.token_addresses, vec![coin0]);
    assert_eq!(r.balances, vec![U256::from(1_000_000u64)]);
    assert_eq!(
        r.coin_prototype,
        Some(curve_choreography::CurvePrototype::Uint256)
    );
    assert_eq!(
        r.balance_prototype,
        Some(curve_choreography::CurvePrototype::Uint256)
    );
}

#[tokio::test]
async fn discover_curve_coins_detects_balance_prototype_independently_of_coin_prototype() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xccc0000000000000000000000000000000000001");
    let coin1: Address = alloy::primitives::address!("0xccc0000000000000000000000000000000000002");
    // Coins answer with the uint256 prototype...
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(2u64),
        }
        .abi_encode(),
        addr_word(Address::ZERO),
    );
    // ...while only the int128 balance getter answers.
    f.set_full(
        abi::ICurvePoolInt128::balancesCall { i: 0i128 }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(11u64), 256)),
    );
    f.set_full(
        abi::ICurvePoolInt128::balancesCall { i: 1i128 }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(22u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::discover_curve_coins(&io, TO, None).await;
    assert_eq!(r.token_addresses, vec![coin0, coin1]);
    assert_eq!(r.balances, vec![U256::from(11u64), U256::from(22u64)]);
    assert_eq!(
        r.coin_prototype,
        Some(curve_choreography::CurvePrototype::Uint256)
    );
    assert_eq!(
        r.balance_prototype,
        Some(curve_choreography::CurvePrototype::Int128),
        "the balance prototype is detected independently, never copied from the coin prototype"
    );
}

#[tokio::test]
async fn discover_curve_coins_falls_back_to_int128_prototype() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xbbb0000000000000000000000000000000000001");
    // No uint256 responses → that path reverts; int128 prototype is used.
    f.set_full(
        abi::ICurvePoolInt128::coinsCall { i: 0i128 }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePoolInt128::balancesCall { i: 0i128 }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(42u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::discover_curve_coins(&io, TO, None).await;
    assert_eq!(r.token_addresses, vec![coin0]);
    assert_eq!(r.balances, vec![U256::from(42u64)]);
    assert_eq!(
        r.coin_prototype,
        Some(curve_choreography::CurvePrototype::Int128)
    );
}

#[tokio::test]
async fn discover_curve_coins_empty_when_no_prototype_works() {
    // No coin responses at all → both prototypes revert → empty result.
    let io = io_with(FakeRpc::new());
    let r = curve_choreography::discover_curve_coins(&io, TO, None).await;
    assert_eq!(r.token_addresses, [] as [Address; 0]);
    assert_eq!(r.balances, [] as [U256; 0]);
    assert_eq!(r.coin_prototype, None);
}

#[tokio::test]
async fn fetch_curve_pool_params_decodes_a_fee_admin_fee() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(1000u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(500_000_000u64), 256)),
    );
    let io = io_with(f);
    let p = curve_choreography::fetch_curve_pool_params(&io, TO, None)
        .await
        .unwrap();
    assert_eq!(p.a_coefficient, 1000);
    assert_eq!(p.fee, 1_000_000);
    assert_eq!(p.admin_fee, 500_000_000);
}

#[tokio::test]
async fn fetch_curve_balances_loops_count_indices() {
    let mut f = FakeRpc::new();
    for (i, expected) in [(0u8, 111u64), (1, 222), (2, 333)] {
        f.set_full(
            abi::ICurvePool::balancesCall { i: U256::from(i) }.abi_encode(),
            enc(DynSolValue::Uint(U256::from(expected), 256)),
        );
    }
    let io = io_with(f);
    let b = curve_choreography::fetch_curve_balances(&io, TO, 3, None)
        .await
        .unwrap();
    assert_eq!(
        b,
        vec![U256::from(111u64), U256::from(222u64), U256::from(333u64)]
    );
}

#[tokio::test]
async fn fetch_curve_pool_params_propagates_missing_read() {
    // fee() not configured → whole fetch errors (required, not optional).
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(1000u64), 256)),
    );
    let io = io_with(f);
    assert!(curve_choreography::fetch_curve_pool_params(&io, TO, None)
        .await
        .is_err());
}

#[tokio::test]
async fn detect_curve_a_ramping_all_four_values() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"initial_A()"),
        enc(DynSolValue::Uint(U256::from(1_000u64), 256)),
    );
    f.set(
        abi::selector(b"initial_A_time()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"future_A()"),
        enc(DynSolValue::Uint(U256::from(5_000u64), 256)),
    );
    f.set(
        abi::selector(b"future_A_time()"),
        enc(DynSolValue::Uint(U256::from(200u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_a_ramping(&io, TO, None).await;
    assert!(r.has_ramping);
    assert_eq!(r.initial_a, Some(1_000));
    assert_eq!(r.initial_a_time, Some(100));
    assert_eq!(r.future_a, Some(5_000));
    assert_eq!(r.future_a_time, Some(200));
}

#[tokio::test]
async fn detect_curve_a_ramping_none_when_any_reverts() {
    // initial_A missing → whole detection treated as non-ramping.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"future_A()"),
        enc(DynSolValue::Uint(U256::from(5_000u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_a_ramping(&io, TO, None).await;
    assert!(!r.has_ramping);
    assert_eq!(r.initial_a, None);
}

#[tokio::test]
async fn detect_curve_crypto_params_populated_when_fee_gamma_positive() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"fee_gamma()"),
        enc(DynSolValue::Uint(
            U256::from(500_000_000_000_000_000u64),
            256,
        )),
    );
    f.set(
        abi::selector(b"mid_fee()"),
        enc(DynSolValue::Uint(U256::from(3_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"out_fee()"),
        enc(DynSolValue::Uint(U256::from(30_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"gamma()"),
        enc(DynSolValue::Uint(U256::from(145_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"offpeg_fee_multiplier()"),
        enc(DynSolValue::Uint(U256::from(200_000_000u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_crypto_params(&io, TO, None).await;
    assert!(r.is_crypto);
    assert_eq!(r.fee_gamma, Some(500_000_000_000_000_000));
    assert_eq!(r.mid_fee, Some(3_000_000));
    assert_eq!(r.out_fee, Some(30_000_000));
    assert_eq!(r.gamma, Some(145_000_000_000_000));
    assert_eq!(r.offpeg_fee_multiplier, Some(200_000_000));
}

#[tokio::test]
async fn detect_curve_crypto_params_not_crypto_when_fee_gamma_reverts() {
    // fee_gamma reverts → not crypto; offpeg still fetched.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"offpeg_fee_multiplier()"),
        enc(DynSolValue::Uint(U256::from(500_000_000u64), 256)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_crypto_params(&io, TO, None).await;
    assert!(!r.is_crypto);
    assert_eq!(r.fee_gamma, None);
    assert_eq!(r.offpeg_fee_multiplier, Some(500_000_000));
}

#[tokio::test]
async fn detect_curve_lending_ctoken_override_precision() {
    let mut f = FakeRpc::new();
    let ctoken: Address = alloy::primitives::address!("0xccc0000000000000000000000000000000000001");
    let underlying: Address =
        alloy::primitives::address!("0xddd0000000000000000000000000000000000001");
    // cToken probe on the token address.
    f.set(abi::selector(b"isCToken()"), enc(DynSolValue::Bool(true)));
    f.set(abi::selector(b"underlying()"), addr_word(underlying));
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(8u64), 256)),
    );
    let io = io_with(f);
    // token_decimals = [18] (passed by driver for the wrapped token).
    let r = curve_choreography::detect_curve_lending_tokens(&io, &[ctoken], &[18], None).await;
    assert_eq!(r.use_lending, vec![true]);
    // Underlying decimals = 8 → precision multiplier 10^(18-8) = 10^10.
    let pm = r.precision_multipliers.unwrap();
    assert_eq!(pm, vec![U256::from(10u64).pow(U256::from(10u64))]);
}

#[tokio::test]
async fn detect_curve_lending_ytoken_no_override() {
    let mut f = FakeRpc::new();
    let ytoken: Address = alloy::primitives::address!("0xeee0000000000000000000000000000000000001");
    let underlying: Address =
        alloy::primitives::address!("0xddd0000000000000000000000000000000000002");
    // isCToken reverts (no response) → falls through to token() probe.
    f.set(abi::selector(b"token()"), addr_word(underlying));
    let io = io_with(f);
    let r = curve_choreography::detect_curve_lending_tokens(&io, &[ytoken], &[18], None).await;
    assert_eq!(r.use_lending, vec![true]);
    // yToken: no override → default precision from token decimals (18) = 10^0.
    let pm = r.precision_multipliers.unwrap();
    assert_eq!(pm, vec![U256::from(1u64)]);
}

#[tokio::test]
async fn detect_curve_lending_no_lending_tokens() {
    // isCToken reverts and token() reverts → not lending, no multipliers.
    let coin: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000002");
    let io = io_with(FakeRpc::new());
    let r = curve_choreography::detect_curve_lending_tokens(&io, &[coin], &[18], None).await;
    assert_eq!(r.use_lending, vec![false]);
    assert_eq!(r.precision_multipliers, None);
}

#[tokio::test]
async fn find_curve_lp_token_returns_none_when_all_zero_or_revert() {
    let mut f = FakeRpc::new();
    // The fake resolves by full calldata (`get_lp_token(pool)` — identical for
    // every registry target) → zero on every registry → None.
    f.set_full(
        abi::ICurveRegistry::get_lp_tokenCall { pool: TO }.abi_encode(),
        addr_word(Address::ZERO),
    );
    let io = io_with(f);
    assert_eq!(
        curve_choreography::find_curve_lp_token(&io, TO, &[REGISTRY, REGISTRY2], None).await,
        None
    );
}

#[tokio::test]
async fn find_curve_lp_token_returns_first_nonzero() {
    let mut f = FakeRpc::new();
    let lp: Address = alloy::primitives::address!("0xfff0000000000000000000000000000000000002");
    // First registry returns the LP (non-zero) → Some, no second probe needed.
    f.set_full(
        abi::ICurveRegistry::get_lp_tokenCall { pool: TO }.abi_encode(),
        addr_word(lp),
    );
    let io = io_with(f);
    assert_eq!(
        curve_choreography::find_curve_lp_token(&io, TO, &[REGISTRY], None).await,
        Some(lp)
    );
}

#[tokio::test]
async fn detect_curve_metapool_resolves_base_and_underlying() {
    let mut f = FakeRpc::new();
    let base: Address = alloy::primitives::address!("0x0bb0000000000000000000000000000000000001");
    let u1: Address = alloy::primitives::address!("0x0111000000000000000000000000000000000001");
    let u2: Address = alloy::primitives::address!("0x0111000000000000000000000000000000000002");
    f.set_full(
        abi::ICurveRegistry::is_metaCall { pool: TO }.abi_encode(),
        enc(DynSolValue::Bool(true)),
    );
    f.set_full(
        abi::ICurveRegistry::get_underlying_coinsCall { pool: TO }.abi_encode(),
        addr8([
            u1,
            u2,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
        ]),
    );
    // base_pool() on the pool contract.
    f.set(abi::selector(b"base_pool()"), addr_word(base));
    let io = io_with(f);
    let r = curve_choreography::detect_curve_metapool(&io, TO, &[u1, u2], &[REGISTRY], None).await;
    assert!(r.is_meta);
    assert_eq!(r.base_pool_address, Some(base));
    assert_eq!(r.tokens_underlying, Some(vec![u1, u2]));
}

/// A confirmed metapool whose underlying-coins read fails stays positively
/// classified (`is_meta: true`), never downgraded to a plain pool.
#[tokio::test]
async fn detect_curve_metapool_keeps_positive_classification_when_underlying_fails() {
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurveRegistry::is_metaCall { pool: TO }.abi_encode(),
        enc(DynSolValue::Bool(true)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_metapool(&io, TO, &[], &[REGISTRY], None).await;
    assert!(r.is_meta, "the positive classification is kept");
    assert_eq!(r.tokens_underlying, None);
}

#[tokio::test]
async fn detect_curve_metapool_not_meta() {
    let mut f = FakeRpc::new();
    f.set_full(
        abi::ICurveRegistry::is_metaCall { pool: TO }.abi_encode(),
        enc(DynSolValue::Bool(false)),
    );
    let io = io_with(f);
    let r = curve_choreography::detect_curve_metapool(&io, TO, &[], &[REGISTRY], None).await;
    assert!(!r.is_meta);
    assert_eq!(r.base_pool_address, None);
}

#[tokio::test]
async fn detect_curve_metapool_3crv_base_fallback() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaaa0000000000000000000000000000000000001");
    // base_pool() reverts (no response), get_base_pool reverts (no response),
    // second coin == 3Crv LP → tripool fallback.
    f.set_full(
        abi::ICurveRegistry::is_metaCall { pool: TO }.abi_encode(),
        enc(DynSolValue::Bool(true)),
    );
    f.set_full(
        abi::ICurveRegistry::get_underlying_coinsCall { pool: TO }.abi_encode(),
        addr8([
            coin0,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
        ]),
    );
    let three_crv_lp: Address =
        alloy::primitives::address!("0x6c3F90f043a72FA612Cbac8115ee7e52bDE6E490");
    let tripool: Address =
        alloy::primitives::address!("0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7");
    let io = io_with(f);
    let r = curve_choreography::detect_curve_metapool(
        &io,
        TO,
        &[coin0, three_crv_lp],
        &[REGISTRY],
        None,
    )
    .await;
    assert!(r.is_meta);
    assert_eq!(r.base_pool_address, Some(tripool));
}

// ---------------------------------------------------------------------------
// Curve build assembly
// ---------------------------------------------------------------------------

/// A plain two-coin Curve pool: every read the Curve builder makes, answered.
fn plain_curve_rpc() -> (FakeRpc, Address, Address) {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000001");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000002");

    // Coins (uint256 prototype) + balances.
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    // coin index 2 reverts (no response) → discovery stops at 2 coins.
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );

    // Pool params.
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(2000u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(500_000_000u64), 256)),
    );

    // Both coins have 6 decimals → rate_multiplier 10^(36-6)=10^30.
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(6u64), 256)),
    );

    // The pool prices a swap: the quote probe needs an answer to stay buildable
    // (a funded pool that cannot quote is a broken deployment).
    f.set(
        abi::selector(b"get_dy(int128,int128,uint256)"),
        enc(DynSolValue::Uint(U256::from(1u64), 256)),
    );

    (f, coin0, coin1)
}

/// A no-block Curve construction resolves the head ONCE, every read names it
/// (the timestamp creation included), and the registration stamps it through
/// the write door — `At(head)`, never the raw `0` every reader treats as
/// never-advanced.
#[tokio::test]
async fn build_curve_pool_without_a_block_stamps_the_head_it_read_at() {
    let (mut f, _coin0, _coin1) = plain_curve_rpc();
    f.head = 777;
    let blocks = std::sync::Arc::clone(&f.blocks);
    let timestamps = std::sync::Arc::clone(&f.timestamps);
    let io = io_with(f);

    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, None)
        .await
        .expect("the no-block Curve build reads at head");

    assert_eq!(
        p.update_block, 777,
        "the stamp is the resolved head, not a raw 0"
    );
    assert_ne!(p.update_block, 0, "never the never-advanced sentinel");
    assert_eq!(
        *timestamps.lock().unwrap(),
        vec![777],
        "the timestamp creation reads at the resolved block too"
    );
    let asked = blocks.lock().unwrap();
    assert!(!asked.is_empty(), "the build made reads");
    assert!(
        asked.iter().all(|block| *block == Some(777)),
        "every Curve read names the resolved block: {asked:?}"
    );
}

#[tokio::test]
async fn build_curve_pool_assembles_plain_pool_params() {
    let (mut f, coin0, coin1) = plain_curve_rpc();
    f.set_block_timestamp(Some(1_690_000_000));
    let io = io_with(f);
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(123))
        .await
        .unwrap();

    assert_eq!(p.tokens, vec![coin0, coin1]);
    assert_eq!(p.a_coefficient, 2000);
    assert_eq!(p.a_precision, 100);
    assert_eq!(p.fee, 1_000_000);
    assert_eq!(p.admin_fee, 500_000_000);
    assert_eq!(
        p.balances,
        vec![U256::from(1_000_000u64), U256::from(2_000_000u64)]
    );
    assert_eq!(p.update_block, 123);

    // Rate/precision multipliers from 6-decimal coins (no lending overrides).
    let r30 = U256::from(10u64).pow(U256::from(30u64));
    let r12 = U256::from(10u64).pow(U256::from(12u64));
    assert_eq!(p.rate_multipliers, vec![r30, r30]);
    assert_eq!(p.precision_multipliers, vec![r12, r12]);

    // Strategy defaults (plain, unmapped address).
    assert_eq!(p.swap_style, SwapStyle::Standard);
    assert_eq!(p.lending_rate_style, LendingRateStyle::None);
    assert_eq!(p.d_variant, DVariant::Standard);

    // Plain pool: no base/underlying, no lp, no ramping, no crypto.
    assert_eq!(p.base_pool, None);
    assert_eq!(p.tokens_underlying, None);
    assert_eq!(p.lp_token, None);
    assert_eq!(p.fee_gamma, None);
    assert_eq!(p.create_timestamp, Some(1_690_000_000));

    // The Rust data provider is attached.
    assert!(p.data_provider.is_some());

    // use_lending all false for a plain pool.
    assert_eq!(p.use_lending, vec![false, false]);
}

/// A block whose timestamp the provider cannot answer stays ABSENT. The
/// `unwrap_or(0)` that stood here minted `Some(0)`: the unix epoch IS a
/// timestamp, so a missing read became a measurement the A-ramp interpolation
/// then computed a ramp position from.
#[tokio::test]
async fn a_missing_block_timestamp_stays_absent_never_some_zero() {
    let (f, _, _) = plain_curve_rpc();
    let io = io_with(f);
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(123))
        .await
        .unwrap();
    assert_eq!(
        p.create_timestamp, None,
        "a timestamp no read answered must not render as the unix epoch"
    );
}

/// `FakeRpc` answers for one two-coin Curve pool: coins, balances, the required
/// immutable params, and 18-decimal coins. The swap-quote answer is the caller's
/// to script — whether the pool can quote at all is what the capability verdict
/// turns on.
fn curve_pool_fakes(balances: [u64; 2]) -> FakeRpc {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000011");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000012");
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    // Coin index 2 reverts (no response) → discovery stops at two coins.
    for (index, balance) in balances.iter().enumerate() {
        f.set_full(
            abi::ICurvePool::balancesCall {
                i: U256::from(index as u64),
            }
            .abi_encode(),
            enc(DynSolValue::Uint(U256::from(*balance), 256)),
        );
    }
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18u64), 256)),
    );
    f
}

/// An `A()` of zero is the pool's own answer that its amplified invariant cannot
/// price anything: the build refuses a dead deployment by its read, not by a
/// remembered address.
#[tokio::test]
async fn build_curve_pool_refuses_a_zero_amplification_deployment() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveBrokenPool
        ))
    ));
}

/// A pool that still reports balances but answers no swap quote under either
/// `get_dy` prototype has no swap path (a wedged invariant cache, a
/// decommissioned deployment): every simulated swap against it would revert, so
/// the build refuses it by that behaviour — the class the family's address list
/// stood for.
#[tokio::test]
async fn build_curve_pool_refuses_a_funded_pool_that_cannot_quote() {
    let io = io_with(curve_pool_fakes([1_000_000, 2_000_000]));
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveBrokenPool
        ))
    ));
}

/// The quote verdict is about a funded pool: an empty pool has no swap to price,
/// so it stays buildable (liquidity is not the builder's gate).
#[tokio::test]
async fn build_curve_pool_keeps_an_unfunded_pool_that_cannot_quote() {
    let io = io_with(curve_pool_fakes([0, 0]));
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1))
        .await
        .expect("an unfunded pool builds");
    assert_eq!(p.balances, vec![U256::ZERO, U256::ZERO]);
}

/// A pool whose quoting entry point is the `uint256` prototype (the `int128` one
/// reverts) is healthy, not broken: the probes try both vintages.
#[tokio::test]
async fn build_curve_pool_accepts_a_quote_under_either_prototype() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    f.set(
        abi::selector(b"get_dy(uint256,uint256,uint256)"),
        enc(DynSolValue::Uint(U256::from(1u64), 256)),
    );
    let io = io_with(f);
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1))
        .await
        .expect("a quoting pool builds");
    assert_eq!(p.tokens.len(), 2);
}

/// A zero-decimal coin 0 makes `10**decimals` one wei, where the pools' own
/// rounded `get_dy` arithmetic can underflow on a WORKING pool. The probe's
/// minimum keeps the verdict about the swap path: the only recorded answer below
/// is for the floored amount, so a one-wei probe would revert and refuse.
#[tokio::test]
async fn build_curve_pool_probes_a_zero_decimal_coin_at_the_minimum_amount() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    // The recorded calldata IS the assertion — `dx` is the floored amount.
    f.set_full(
        abi::ICurvePoolInt128::get_dyCall {
            i: 0i128,
            j: 1i128,
            dx: U256::from(1_000u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(999u64), 256)),
    );

    let io = io_with(f);
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1))
        .await
        .expect("a zero-decimal pool that quotes builds");
    assert_eq!(p.tokens.len(), 2);
}

/// A transport fault on the SECOND prototype is still a fault: the first
/// prototype's revert must not be promoted into a broken-pool verdict before the
/// retry has had its say.
#[tokio::test]
async fn build_curve_pool_propagates_a_second_prototype_transport_fault() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    f.set_error(
        abi::selector(b"get_dy(uint256,uint256,uint256)"),
        ProviderError::Timeout {
            message: "blip".to_owned(),
        },
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Rpc(
            ProviderError::Timeout { .. }
        ))
    ));
}

/// A transport fault during the quote probe is not a fact about the pool: it
/// surfaces as the arm's `Rpc` error instead of a broken-pool verdict.
#[tokio::test]
async fn build_curve_pool_propagates_a_quote_probe_transport_fault() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    f.set_error(
        abi::selector(b"get_dy(int128,int128,uint256)"),
        ProviderError::Timeout {
            message: "blip".to_owned(),
        },
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Rpc(
            ProviderError::Timeout { .. }
        ))
    ));
}

#[tokio::test]
async fn build_curve_pool_rejects_fewer_than_two_coins() {
    // Only one coin discovered → Spec error (BrokenPool guard).
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000003");
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(Address::ZERO),
    );
    // Params must succeed (they're fetched before the min-tokens guard).
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveTooFewCoins
        ))
    ));
}

/// A required read that reverts (`A()`/`fee()`/`admin_fee()`/a coin's
/// `decimals()`) is the contract's own verdict that it does not implement
/// the interface — a broken pool, refused with `Spec`, not a transport `Rpc`.
#[tokio::test]
async fn build_curve_pool_rejects_a_pool_whose_required_getter_reverts() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000007");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000008");
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    // `fee()` reverts — a decommissioned pool.
    f.set_error(
        abi::selector(b"fee()"),
        ProviderError::ExecutionReverted {
            code: 3,
            message: "execution reverted".to_string(),
        },
    );

    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveRequiredReadReverted
        ))
    ));
}

/// A discovered coin with no runtime code (a junk `coins()` return, or a
/// token that self-destructed after its pool registered) cannot be built: its
/// ERC-20 reads will never succeed, so the build refuses with `Spec` rather
/// than dying on the decimals fetch. Deliberately a NON-sentinel address: the
/// all-Es coin of the old Vyper pools is the Curve spelling of the native
/// asset and translates to it instead (see
/// [`build_curve_pool_translates_the_all_es_coin_to_the_native_asset`]).
#[tokio::test]
async fn build_curve_pool_rejects_a_coin_with_no_code() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000006");
    let codeless: Address =
        alloy::primitives::address!("0xaac000000000000000000000000000000000dEaD");

    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(codeless),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    // The codeless coin's `decimals()` returns nothing (no runtime code).
    f.set(abi::selector(b"decimals()"), Vec::new());

    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(SpecRefusal::NoCodeCoin))
    ));
}

/// The all-Es coin of the old Vyper deployments is the Curve protocol's own
/// spelling of the native asset (ADR-097 D3): the build TRANSLATES it — the
/// intrinsic chain-facts decimals, no ERC-20 read for the coin — instead of
/// refusing it as a codeless coin. The canned `decimals()` answer below is 6
/// for every address that IS read, so a rate multiplier of 10^18 for the
/// all-Es coin proves its decimals came from the chain-facts manifest (18),
/// not from an ERC-20 call.
#[tokio::test]
async fn build_curve_pool_translates_the_all_es_coin_to_the_native_asset() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000021");
    let native_coin: Address =
        alloy::primitives::address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(native_coin),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    // The ERC-20 answer every READ coin gets: 6 decimals. The native coin
    // must not read it.
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(6u64), 256)),
    );

    // The pool prices a swap: the quote probe needs an answer to stay buildable
    // (a funded pool that cannot quote is a broken deployment).
    f.set(
        abi::selector(b"get_dy(int128,int128,uint256)"),
        enc(DynSolValue::Uint(U256::from(1u64), 256)),
    );

    let io = io_with(f);
    let p = builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(123))
        .await
        .unwrap();

    // The Curve wire view keeps the all-Es coin; the translation is not a
    // rewrite of the protocol's own record.
    assert_eq!(p.tokens, vec![coin0, native_coin]);
    // coin0 read `decimals()` = 6 -> rate 10^(36-6), precision 10^(18-6);
    // the native coin took the chain-facts 18 -> rate 10^(36-18), precision 1.
    let pow = |exp: u32| U256::from(10u64).pow(U256::from(exp));
    assert_eq!(p.rate_multipliers, vec![pow(30), pow(18)]);
    assert_eq!(p.precision_multipliers, vec![pow(12), U256::from(1u64)]);
}

/// A discovered coin whose `decimals()` reverts is the same class of refusal
/// as the no-code sentinel (a coin that cannot serve an ERC-20 read), but a
/// distinct reason: the contract answered, and refused.
#[tokio::test]
async fn build_curve_pool_rejects_a_coin_whose_decimals_read_reverts() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000011");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000012");

    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    f.set_error(
        abi::selector(b"decimals()"),
        ProviderError::ExecutionReverted {
            code: 3,
            message: "execution reverted".to_string(),
        },
    );

    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveCoinDecimalsReverted
        ))
    ));
}

/// A pool that answers `coins(1)` but reverts on `balances(1)` is
/// non-standard: discovery stops with more coins than balances, and the
/// registration layer asserts N-consistency. The build must refuse with the
/// same `Spec` taxonomy as the `BrokenPool` guard rather than assembling
/// params that panic downstream.
/// An unreadable coin answer truncates enumeration; the builder refuses the
/// partial set instead of registering a two-coin pool it never enumerated.
#[tokio::test]
async fn build_curve_pool_refuses_a_truncated_coin_discovery() {
    let mut f = curve_pool_fakes([1_000_000, 2_000_000]);
    // Coin index 2 answers an undecodable word instead of a clean revert: the
    // enumeration must flag truncation and the build must refuse.
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(2u64),
        }
        .abi_encode(),
        vec![0x11; 8],
    );
    let io = io_with(f);
    assert!(
        matches!(
            builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
            Err(builder::PoolBuilderError::Decoding { .. })
        ),
        "a truncated coin discovery must refuse the build"
    );
}

#[tokio::test]
async fn build_curve_pool_rejects_a_coin_whose_balance_read_fails() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000004");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000005");

    // Two coins, but only coin 0's balance answers; coin 1's balance read
    // reverts (no FakeRpc response).
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );

    // Params must succeed (they're fetched before the guards).
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(100u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(0u64), 256)),
    );
    let io = io_with(f);
    assert!(matches!(
        builder::build_curve_pool(1, TO, &[REGISTRY], &io, Some(1)).await,
        Err(builder::PoolBuilderError::Spec(
            SpecRefusal::CurveCoinsBalancesMismatch
        ))
    ));
}

/// The three ERC-20 token reads (`balanceOf`/`allowance`/`totalSupply`) decode
/// a `uint256` return losslessly through the core choreography (SUB-TASK: ERC-20
/// token-balance family). Selector-keyed [`FakeRpc`] responses.
#[tokio::test]
async fn fetch_token_balance_supply_allowance_decode_uint256() {
    // balanceOf(address) returns 1234... (a 64-bit value).
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"balanceOf(address)"),
        U256::from(1_000_000_000u64).to_be_bytes::<32>().to_vec(),
    );
    let io = io_with(f);
    let bal = io
        .read(TO, abi::IERC20::balanceOfCall { account: SV }, None)
        .await
        .expect("balanceOf decodes");
    assert_eq!(bal, U256::from(1_000_000_000u64));

    // totalSupply() returns a large value (must survive lossless: > u64 to
    // prove the u256 path).
    let total: U256 = (U256::from(1u64) << 100) | U256::from(0xDEAD_BEEFu64);
    let mut f2 = FakeRpc::new();
    f2.set(
        abi::selector(b"totalSupply()"),
        total.to_be_bytes::<32>().to_vec(),
    );
    let io2 = io_with(f2);
    let sup = io2
        .read(TO, abi::IERC20::totalSupplyCall {}, None)
        .await
        .expect("totalSupply decodes");
    assert_eq!(sup, total);

    // allowance(owner,spender) returns 4321.
    let mut f3 = FakeRpc::new();
    f3.set(
        abi::selector(b"allowance(address,address)"),
        U256::from(4_321u64).to_be_bytes::<32>().to_vec(),
    );
    let io3 = io_with(f3);
    let allowance = io3
        .read(
            TO,
            abi::IERC20::allowanceCall {
                owner: SV,
                spender: TO,
            },
            None,
        )
        .await
        .expect("allowance decodes");
    assert_eq!(allowance, U256::from(4_321u64));
}

#[tokio::test]
async fn fetch_erc20_uint_field_decodes_a_declared_word() {
    // decimals() dynamic-signature uint read (the name()/symbol() field
    // reads moved to `degenbot_rpc::erc20` with the metadata family).
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18u64), 256)),
    );
    let io = io_with(f);
    let d = abi::fetch_uint256_field(&io, b"decimals()", &TO, None)
        .await
        .unwrap();
    assert_eq!(d, U256::from(18u64));
}

#[tokio::test]
async fn resolve_v4_identity_orders_currencies_and_derives_hook_flags() {
    // the override (kwargs) path of the core identity resolver —
    // over a NoDb io it must order currency0/1 by ascending address, carry
    // fee/tick_spacing, and derive hook_flags from the hook address (low 16
    // bits).
    let first = alloy::primitives::address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let second = alloy::primitives::address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let io = io_with(FakeRpc::new());
    let overrides = builder::V4PoolBuildOverrides {
        // deliberately reversed — resolver must order currency0 < currency1.
        currency0: Some(second),
        currency1: Some(first),
        fee: Some(3000),
        tick_spacing: Some(60),
        hook_address: Some(SV),
        state_view: Some(SV),
    };
    let id = builder::resolve_v4_identity(1, TO, POOL_ID, &overrides, &io)
        .await
        .unwrap();
    assert_eq!(id.currency0, first);
    assert_eq!(id.currency1, second);
    assert_eq!(id.fee, 3000);
    assert_eq!(id.tick_spacing, 60);
    // The FULL hook address must survive identity resolution (the pool_id
    // round-trip + the ADR-037 hook guards read it) — not just its 16-bit
    // flag mask.
    assert_eq!(id.hook_address, SV);
    assert_eq!(
        builder::derive_hook_flags(id.hook_address),
        u16::from_be_bytes([SV[18], SV[19]])
    );
    assert_eq!(id.state_view, SV);
}

/// A DB read error during V4 identity resolution is a typed `PoolBuilderError::Db`,
/// never folded into "pool not in the database" and answered from overrides.
#[tokio::test]
async fn resolve_v4_identity_propagates_a_db_read_error() {
    let io = io_with_db(
        FakeRpc::new(),
        FakeIdentityDb {
            pool: None,
            exchange: None,
            fail: true,
        },
    );
    let overrides = builder::V4PoolBuildOverrides {
        currency0: Some(TO),
        currency1: Some(SV),
        fee: Some(500),
        tick_spacing: Some(10),
        hook_address: Some(SV),
        state_view: Some(SV),
    };
    let err = builder::resolve_v4_identity(1, TO, POOL_ID, &overrides, &io)
        .await
        .expect_err("a DB read error must not fall through to overrides");
    assert!(
        matches!(err, builder::PoolBuilderError::Db(_)),
        "expected the typed DB error, got {err:?}"
    );
}

#[tokio::test]
async fn resolve_v4_identity_empty_overrides_is_missing_identity() {
    // over a no-DB io with empty overrides the resolver must
    // degrade to the typed `MissingIdentity` error (never a panic).
    let io = io_with(FakeRpc::new());
    let overrides = builder::V4PoolBuildOverrides::default();
    let err = builder::resolve_v4_identity(1, TO, POOL_ID, &overrides, &io)
        .await
        .unwrap_err();
    assert!(
        matches!(err, builder::PoolBuilderError::MissingIdentity { .. }),
        "expected MissingIdentity, got {err:?}"
    );
}

/// An unrepresentable chain id is REFUSED, never narrowed to a key that reads as
/// a real chain. `i64::try_from(chain_id).unwrap_or(0)` asked the pool-manager
/// row for chain 0, so an id the DB key cannot hold issued a wrong-chain read
/// and could select a wrong-chain manager. Complete overrides do not cure it:
/// the identity would still be resolved under a chain no row can key.
#[tokio::test]
async fn an_unrepresentable_chain_id_is_refused_never_resolved_as_chain_0() {
    let io = io_with(FakeRpc::new());
    let overrides = builder::V4PoolBuildOverrides {
        currency0: Some(TO),
        currency1: Some(SV),
        fee: Some(500),
        tick_spacing: Some(10),
        hook_address: Some(SV),
        state_view: Some(SV),
    };
    let err = builder::resolve_v4_identity(u64::MAX, TO, POOL_ID, &overrides, &io)
        .await
        .expect_err("an unrepresentable chain id must not resolve");
    assert!(
        matches!(
            err,
            builder::PoolBuilderError::ChainIdUnrepresentable { chain_id } if chain_id == u64::MAX
        ),
        "expected ChainIdUnrepresentable, got {err:?}"
    );

    // The largest id the key holds still resolves: the refusal is about the key
    // width, not about large chain ids.
    let id = builder::resolve_v4_identity(i64::MAX as u64, TO, POOL_ID, &overrides, &io)
        .await
        .expect("the largest representable chain id resolves");
    assert_eq!(id.currency0, TO);
    assert_eq!(id.tick_spacing, 10);
}

// ── Construction through the door: route order + get-or-register + typed refusals ──
//
// Every observation below crosses the ONE door verb (`Bot::construct_pool`)
// over a family-tagged `PoolConstruction` request — the same value the route
// dispatches on, so the verdict fold is exercised wherever route behavior is.

use crate::bot_core::fixture_identity;
use crate::bot_core::pool_builder::construction_door::{ConstructionVerdict, PoolConstruction};
use crate::bot_core::pool_builder::route;
use crate::bot_core::Bot;
use degenbot_pools::{
    BuildFailure, RegisterRefusal, RegisterV4PoolParams, RegisteredPoolFamily, V4PoolKey,
    V4_DYNAMIC_FEE_FLAG,
};
use degenbot_substrate::state_lock::LockSite;
use degenbot_substrate::PoolRegistration;

/// The V3 construction fixture: the whole immutable batch a served rung reads
/// (fee 3000 / tick spacing 60 / one-word tick map), so a route test answers
/// from one set instead of hand-building a fake per case.
fn v3_route_fake(factory: Address, token0: Address, token1: Address) -> FakeRpc {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(token0));
    f.set(abi::selector(b"token1()"), addr_word(token1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    f
}

#[tokio::test]
async fn construction_door_v3_transient_rpc_failure_is_a_counted_skip() {
    // A transient RPC failure ENDS the route — it is a typed skip, never a
    // bare exception swallowed into the next rung (the retired driver chain's
    // bug re-ran a full build per surviving rung).
    let pool: Address = alloy::primitives::address!("0x2222222222222222222222222222222222222222");
    let mut f = FakeRpc::new();
    f.set_error(
        abi::selector(b"factory()"),
        ProviderError::ConnectionFailed {
            message: "blip".to_owned(),
        },
    );
    let io = io_with(f);
    let bot = Bot::new(1);

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;
    assert!(
        matches!(
            verdict,
            ConstructionVerdict::Refused {
                family: RegisteredPoolFamily::V3,
                refusal: route::ConstructionRefusal::Skipped(
                    crate::bot_core::registration_ledger::BuildFailure::Transient(_)
                ),
            }
        ),
        "transient RPC classifies as a counted skip, got {verdict:?}"
    );
}

#[tokio::test]
async fn construction_door_v3_unserved_factory_refuses_loud() {
    // ADR-055 D4: a factory no route rung serves is a family-level stable
    // refusal — the LOUD typed abort, never a silent skip.
    let factory: Address =
        alloy::primitives::address!("0x1111111111111111111111111111111111111111");
    let pool: Address = alloy::primitives::address!("0x2222222222222222222222222222222222222222");
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    let io = io_with(f);
    let bot = Bot::new(1);

    let served: Address = alloy::primitives::address!("0x9999999999999999999999999999999999999999");
    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute {
                factories: vec![served],
                generic: false,
            },
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;
    assert!(
        matches!(
            verdict,
            ConstructionVerdict::Refused {
                family: RegisteredPoolFamily::V3,
                refusal: route::ConstructionRefusal::UnsupportedFamily { .. },
            }
        ),
        "unserved factory is the loud-abort class, got {verdict:?}"
    );
}

/// A V2 construction fixture: the shipped mainnet row's own pair, so the
/// builder's identity guard MEASURES the declaration instead of refusing it.
fn v2_route_fake(factory: Address, token0: Address, token1: Address) -> FakeRpc {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(token0));
    f.set(abi::selector(b"token1()"), addr_word(token1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1_000u64), 112),
            DynSolValue::Uint(U256::from(2_000u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f
}

/// The standing the build's identity guard minted rides the construction
/// verdict: the documented mainnet default (an unshipped chain/factory pair)
/// answers ASSUMED, and a shipped row's measured derivation answers VERIFIED.
/// Neither collapses into the other, and neither is dropped at the door.
#[tokio::test]
async fn construction_door_carries_the_standing_the_build_guard_minted() {
    use crate::bot_core::pool_builder::parity::IdentityStanding;

    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool = fixture_identity::v2_pool(tok0, tok1);
    let io = io_with(v2_route_fake(fixture_identity::V2_FACTORY, tok0, tok1));
    let request = |address| PoolConstruction::V2 {
        address,
        factory: Some(fixture_identity::V2_FACTORY),
    };

    // Mainnet: the shipped Uniswap V2 row reproduces the pair.
    let mainnet = Bot::new(1);
    let built = mainnet
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            request(pool),
            &io,
            Some(18_000_000),
        )
        .await
        .into_result()
        .expect("a shipped row constructs and registers");
    assert_eq!(
        built.standing.map(IdentityStanding::as_str),
        Some("verified"),
        "a reproduced measured derivation answers VERIFIED"
    );

    // Get-or-register: the standing is a pure function of the declaration, so
    // the registry-GET half answers the SAME standing instead of nothing.
    let again = mainnet
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            request(pool),
            &io_with(FakeRpc::new()),
            Some(18_000_000),
        )
        .await
        .into_result()
        .expect("a registered pool answers from the registry");
    assert!(again.built.is_none(), "the GET half re-derives no identity");
    assert_eq!(
        again.standing, built.standing,
        "the GET half answers the standing the registration established"
    );

    // The offline placeholder: the same identity is ADMITTED with no
    // measurement behind it, and the door answers that honestly.
    let placeholder = Bot::new(0);
    let assumed = placeholder
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            request(pool),
            &io,
            Some(18_000_000),
        )
        .await
        .into_result()
        .expect("the placeholder admits the documented mainnet default");
    assert_eq!(
        assumed.standing.map(IdentityStanding::as_str),
        Some("assumed"),
        "an admitted mainnet default answers ASSUMED, never VERIFIED"
    );
}

#[tokio::test]
async fn construction_door_v3_matched_rung_builds_and_registers() {
    // The route walk answers a served factory with a CONSTRUCTED, REGISTERED
    // pool: one immutable batch, the seeded build, one registration.
    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let io = io_with(v3_route_fake(factory, tok0, tok1));
    let bot = Bot::new(1);

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;
    assert_eq!(verdict.family(), RegisteredPoolFamily::V3);
    let built = verdict
        .into_result()
        .expect("a served factory constructs and registers");
    let identity = built.built.expect("a fresh build carries its identity");
    assert_eq!(identity.address, pool);
    assert_eq!(identity.pair(), Some((tok0, tok1)));
    assert_eq!(identity.factory, Some(factory));
    // The variant echo is derived core-side from the built factory: the
    // shipped Uniswap V3 row's DEX name ("uniswap-v3" is the unknown-deployment
    // fallback).
    assert_eq!(identity.variant, "uniswap");
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .registered_pool_by_address(&pool),
        Some((built.pool_id, RegisteredPoolFamily::V3)),
        "the entry registers into session state"
    );
    // The construction seeded the reorg genesis anchor in the SAME write
    // region as the registration: one `before == after` delta at the
    // construction block, so a reorg restore targeting the registration seed
    // finds a known state boundary (an unseeded Sparse pool journals nothing).
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .pool_journal_len(built.pool_id),
        Some(1),
        "the genesis anchor is the journal's only delta"
    );
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .newest_journal_block(built.pool_id),
        Some(9_000_000),
        "the anchor lands at the construction block"
    );

    // Get-or-register: a second request answers from the registry with NO
    // I/O — an all-erroring transport still succeeds with the same pool id.
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io_down,
            Some(9_000_000),
        )
        .await
        .into_result()
        .expect("a registered pool answers from the registry");
    assert_eq!(again.pool_id, built.pool_id);
    assert!(again.built.is_none(), "the GET half re-derives no identity");
    // A reused registration is never re-seeded: the first registrant's anchor
    // is the pool's state boundary, and a second delta at the same block would
    // only lengthen the journal.
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .pool_journal_len(built.pool_id),
        Some(1),
        "the reuse path appends no second anchor"
    );
}

#[tokio::test]
async fn construction_door_v3_seeds_the_anchor_only_from_a_positive_block() {
    // The seed mirrors the driver's `block is not None and block > 0` gate: a
    // construction with no block (or at genesis) has nothing to anchor to, so
    // the journal stays empty instead of carrying a delta at a made-up block.
    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let io = io_with(v3_route_fake(factory, tok0, tok1));
    let bot = Bot::new(1);

    let pool = fixture_identity::v3_pool(tok0, tok1, 3_000);
    for (_pool, block) in [(pool, None), (pool, Some(0))] {
        let built = bot
            .construct_pool(
                &route::ConstructionRoute::generic_only(),
                PoolConstruction::V3 {
                    address: pool,
                    factory: None,
                    db: None,
                    fetcher: None,
                    slot_layout: None,
                },
                &io,
                block,
            )
            .await
            .into_result()
            .expect("a served factory constructs and registers without an anchor");
        assert_eq!(
            bot.state_arc()
                .read_at(LockSite::Core)
                .pool_journal_len(built.pool_id),
            Some(0),
            "block {block:?} seeds no anchor"
        );
    }
}

#[tokio::test]
async fn construction_identity_parity_guard_reads_registered_identity_and_refuses_a_wrong_echo() {
    // The core-side identity-parity guard against REAL registered state: build
    // + register a V3 pool, then read the registered identity back and prove
    // (a) the minted echo matches and (b) a wrong (swapped) echo is refused —
    // the address-keyed red path, exercised where the identity is minted.
    use crate::bot_core::pool_builder::parity;

    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);
    let bot = Bot::new(1);

    let built = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await
        .into_result()
        .expect("a served factory constructs and registers");

    let registered = parity::registered_address_identity(&bot, built.pool_id)
        .expect("the registered pool carries its identity");

    // Happy path: the minted echo equals the registered identity.
    let minted = parity::AddressIdentity {
        token0: tok0,
        token1: tok1,
        address: pool,
    };
    assert!(parity::verify_address_identity(minted, registered).is_ok());

    // Fault injection: a swapped minted identity must be refused LOUD.
    let wrong = parity::AddressIdentity {
        token0: tok1,
        token1: tok0,
        address: pool,
    };
    let err = parity::verify_address_identity(wrong, registered)
        .expect_err("a divergent minted identity is refused core-side");
    match err {
        parity::IdentityDivergence::MintedVsRegistered { address, .. } => {
            assert_eq!(address, pool);
        }
        other => panic!("a minted-vs-registered divergence: {other:?}"),
    }
}

// ── The construction door (ADR-078 D2 / ADR-085 D1): every family through the one request ──
//
// `Bot::construct_pool` hands its family-tagged `PoolConstruction` straight to
// `route::construct_pool` — route.rs keeps every piece of depth
// (get-or-register, identity resolution, the route walk, the race fold,
// refusal classification). Each family's request variant is exercised through
// the door on its own fixture: one request definition, one route arm.

#[test]
fn construction_door_requests_name_their_family() {
    assert_eq!(
        PoolConstruction::V2 {
            address: TO,
            factory: None
        }
        .family(),
        RegisteredPoolFamily::V2
    );
    assert_eq!(
        PoolConstruction::V3 {
            address: TO,
            factory: None,
            db: None,
            fetcher: None,
            slot_layout: None,
        }
        .family(),
        RegisteredPoolFamily::V3
    );
    assert_eq!(
        PoolConstruction::V4 {
            pool_manager: TO,
            pool_id: POOL_ID,
            overrides: builder::V4PoolBuildOverrides::default(),
            db: None,
        }
        .family(),
        RegisteredPoolFamily::V4
    );
}

#[tokio::test]
async fn construction_door_v2_constructs_registers_and_reuses() {
    use degenbot_uniswap::create2::compute_v2_address;
    use degenbot_uniswap::dex_identity::UNISWAP_V2;

    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool = compute_v2_address(
        UNISWAP_V2.factory,
        tok0,
        tok1,
        UNISWAP_V2
            .init_hash
            .expect("the Uniswap V2 preset carries a measured CREATE2 init hash"),
    );

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(UNISWAP_V2.factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(123_456_789u64), 112),
            DynSolValue::Uint(U256::from(987_654_321u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    let io = io_with(f);

    let plan = route::ConstructionRoute::generic_only();
    let bot = Bot::new(1);
    let door = bot
        .construct_pool(
            &plan,
            PoolConstruction::V2 {
                address: pool,
                factory: None,
            },
            &io,
            Some(18_000_000),
        )
        .await;

    assert_eq!(door.family(), RegisteredPoolFamily::V2);
    let built = door
        .clone()
        .into_result()
        .expect("a constructed V2 verdict carries its pool");
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .registered_pool_by_address(&pool),
        Some((built.pool_id, RegisteredPoolFamily::V2)),
        "the door registers into session state"
    );

    // Get-or-register through the door: the registry GET answers with NO I/O
    // (an all-erroring transport still succeeds with the same pool id).
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(
            &plan,
            PoolConstruction::V2 {
                address: pool,
                factory: None,
            },
            &io_down,
            Some(18_000_000),
        )
        .await;
    assert_eq!(again.pool_id(), door.pool_id());
    assert!(
        matches!(again, ConstructionVerdict::Constructed { pool, .. } if pool.built.is_none()),
        "the door's GET half re-derives no identity"
    );
}

/// The V4 door fixture: the `StateView` reads a served `(manager, id)` pair
/// builds through.
fn v4_door_fake() -> FakeRpc {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"getSlot0(bytes32)"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(1u128 << 96), 160),
            DynSolValue::Int(I256::try_from(5i32).unwrap(), 24),
            DynSolValue::Uint(U256::from(300u32), 24),
            DynSolValue::Uint(U256::from(50u32), 24),
        ])),
    );
    f.set(
        abi::selector(b"getLiquidity(bytes32)"),
        enc(DynSolValue::Uint(U256::from(2_000_000_000u64), 128)),
    );
    f.set(
        abi::selector(b"getTickBitmap(bytes32,int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    f
}

/// The caller-supplied V4 identity overrides filling every gap (the shape the
/// DB-resolution fallback leaves to the caller).
fn v4_full_overrides(pm: Address) -> builder::V4PoolBuildOverrides {
    builder::V4PoolBuildOverrides {
        currency0: Some(TO),
        currency1: Some(SV),
        fee: Some(500),
        tick_spacing: Some(1),
        hook_address: Some(Address::ZERO),
        state_view: Some(pm),
    }
}

#[tokio::test]
async fn construction_door_v4_constructs_registers_and_reuses() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];
    let io = io_with(v4_door_fake());

    let plan = route::ConstructionRoute::generic_only();
    let bot = Bot::new(1);
    let door = bot
        .construct_pool(
            &plan,
            PoolConstruction::V4 {
                pool_manager: pm,
                pool_id: pid,
                overrides: v4_full_overrides(pm),
                db: None,
            },
            &io,
            Some(11_000_000),
        )
        .await;

    assert_eq!(door.family(), RegisteredPoolFamily::V4);
    let built = door
        .clone()
        .into_result()
        .expect("a constructed V4 verdict carries its pool");
    let identity = built.built.expect("a fresh V4 build carries its identity");
    assert_eq!(identity.v4_pool_id, Some(pid));
    assert_eq!(identity.address, pm);
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .try_registered(pm, &pid)
            .map(|registered| registered.pool_id),
        Some(built.pool_id),
    );

    // The door's `(manager, pool_id)`-keyed get half answers the SAME typed
    // result as the fresh construction, with NO I/O: a repeated registered
    // build is idempotent in the core — the registered pool key IS the built
    // identity, so no caller synthesizes a builder result.
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(
            &plan,
            PoolConstruction::V4 {
                pool_manager: pm,
                pool_id: pid,
                overrides: v4_full_overrides(pm),
                db: None,
            },
            &io_down,
            Some(11_000_000),
        )
        .await;
    assert_eq!(
        again, door,
        "a registered build answers the fresh construction's exact result"
    );
}

/// The V4 door request the registered-pool cases share (the overrides are the
/// fresh path's; the get half answers before they are consulted).
fn v4_door_request(pm: Address, pid: [u8; 32]) -> PoolConstruction<'static> {
    PoolConstruction::V4 {
        pool_manager: pm,
        pool_id: pid,
        overrides: v4_full_overrides(pm),
        db: None,
    }
}

/// The V4 pool key fixture the registered-pool cases register under.
fn v4_door_key(fee: u32, hooks: Address) -> V4PoolKey {
    V4PoolKey {
        currency0: TO,
        currency1: SV,
        fee,
        tick_spacing: 1,
        hooks,
    }
}

/// A complete, truthful V4 registration fixture (no struct-default base).
fn v4_door_params(
    pool_manager: Address,
    pool_id: [u8; 32],
    key: V4PoolKey,
) -> RegisterV4PoolParams {
    RegisterV4PoolParams {
        pool_manager,
        pool_id,
        pool_key: key,
        state_view: Address::repeat_byte(0x77),
        protocol_fee: 0,
        sqrt_price_x96: U256::from(1u128) << 96,
        liquidity: 1_000_000,
        tick: 0,
        tick_data: HashMap::new(),
        update_block: 11_000_000,
        tick_data_block: None,
        coverage: degenbot_pools::PoolTickCoverage::Sparse,
        fetcher: None,
        known_bitmap_words: Vec::new(),
    }
}

/// F1 / ADR-037: a `DYNAMIC_FEE_FLAG`-keyed pool carrying a hook is ADMITTED,
/// so the get half answers it like any other registered pool — the same typed
/// result a fresh construction answers, with no I/O and no gate refusal.
#[tokio::test]
async fn construction_door_v4_answers_a_registered_dynamic_fee_hooked_pool() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0x81; 32];
    let hook: Address = alloy::primitives::address!("0x00000000000000000000000000000000000000c0");
    let bot = Bot::new(1);
    let pool_id = bot
        .register(PoolRegistration::V4(Box::new(v4_door_params(
            pm,
            pid,
            v4_door_key(V4_DYNAMIC_FEE_FLAG, hook),
        ))))
        .expect("a dynamic-fee hooked V4 pool registers (F1 / ADR-037)")
        .pool_id();

    // The identity a DYNAMIC-FEE pool has IS its key, and the key's fee is the
    // sentinel: the door compares the sentinel the registry holds, never a fee
    // the hook happens to charge right now (a static 500 is a fabricated
    // identity, not this pool's).
    let request = PoolConstruction::V4 {
        pool_manager: pm,
        pool_id: pid,
        overrides: builder::V4PoolBuildOverrides {
            fee: Some(V4_DYNAMIC_FEE_FLAG),
            ..v4_full_overrides(pm)
        },
        db: None,
    };
    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            request,
            &io_with(FakeRpc::new()),
            Some(11_000_000),
        )
        .await;

    let constructed = verdict
        .into_result()
        .expect("an admitted registered pool answers the get half");
    assert_eq!(constructed.pool_id, pool_id);
    let registered = super::parity::registered_v4_identity(&bot, pool_id)
        .expect("the registered V4 pool's key is its identity");
    assert_eq!(
        registered.fee, V4_DYNAMIC_FEE_FLAG,
        "a dynamic-fee key carries the 8388608 sentinel, never a fabricated fee"
    );
    assert_ne!(
        registered.fee, 500,
        "the hook's current fee is not the pool's identity"
    );
    assert_eq!(
        constructed.built,
        Some(route::BuiltIdentity {
            address: pm,
            tokens: vec![TO, SV],
            variant: String::new(),
            factory: None,
            v4_pool_id: Some(pid),
        }),
        "the get half answers the construction's own identity shape"
    );
}

/// A `DYNAMIC_FEE_FLAG`-keyed pool's identity carries the 8388608 sentinel — in
/// the registry of record AND in the door's own mint. A fabricated numeric fee
/// (the fixture's 500) describes a fixed-fee pool, so minting it for a
/// dynamic-fee key would compare two different identities and call them equal.
#[tokio::test]
async fn a_dynamic_fee_v4_pool_mints_the_sentinel_fee_not_a_fabricated_one() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0x91; 32];
    let hook: Address = alloy::primitives::address!("0x00000000000000000000000000000000000000c0");
    let bot = Bot::new(1);
    let pool_id = bot
        .register(PoolRegistration::V4(Box::new(v4_door_params(
            pm,
            pid,
            v4_door_key(V4_DYNAMIC_FEE_FLAG, hook),
        ))))
        .expect("a dynamic-fee hooked V4 pool registers (F1 / ADR-037)")
        .pool_id();

    let registered = super::parity::registered_v4_identity(&bot, pool_id)
        .expect("the registry of record states the key's four immutable fields");
    assert_eq!(
        registered.fee, V4_DYNAMIC_FEE_FLAG,
        "a dynamic-fee pool's identity carries the sentinel, never a fee read as if it were fixed"
    );

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V4 {
                pool_manager: pm,
                pool_id: pid,
                overrides: builder::V4PoolBuildOverrides {
                    fee: Some(V4_DYNAMIC_FEE_FLAG),
                    ..v4_full_overrides(pm)
                },
                db: None,
            },
            &io_with(FakeRpc::new()),
            Some(11_000_000),
        )
        .await;

    verdict
        .into_result()
        .expect("sentinel and sentinel agree: a dynamic-fee pool answers its own key");
}

/// a recorded immutable admission verdict refuses the get half with the
/// write door's OWN typed refusal, before any RPC — the pool can never
/// register, so a build would pay the full read cost to learn the same fact.
#[tokio::test]
async fn construction_door_v4_fee_refused_pool_keeps_its_typed_refusal_without_io() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0x82; 32];
    let bot = Bot::new(1);
    bot.register(PoolRegistration::V4(Box::new(v4_door_params(
        pm,
        pid,
        v4_door_key(320_000, Address::ZERO),
    ))))
    .expect_err("a fee above the encoder limit is admission-refused");

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            v4_door_request(pm, pid),
            &io_with(FakeRpc::new()),
            Some(11_000_000),
        )
        .await;

    assert_eq!(
        verdict.refusal(),
        Some(&route::ConstructionRefusal::Registration(
            RegisterRefusal::Admission {
                failure: BuildFailure::HighFee,
                hook_flags: None,
                fee: Some(320_000),
            }
        )),
        "the recorded verdict crosses as the write door's refusal, never a build"
    );
    assert!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .try_registered(pm, &pid)
            .is_none(),
        "a refused pool is never registered"
    );
}

/// A concurrent first build is registered ONCE and every caller receives the
/// same typed result: the loser's `AlreadyRegistered` is a race artifact that
/// folds to the winner's pool id.
#[tokio::test]
async fn construction_door_v4_concurrent_builds_answer_the_same_result() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];
    let mut fake = v4_door_fake();
    fake.set_yielding();
    let io = io_with(fake);
    let bot = Bot::new(1);
    let plan = route::ConstructionRoute::generic_only();
    let (first, second) = tokio::join!(
        bot.construct_pool(&plan, v4_door_request(pm, pid), &io, Some(11_000_000)),
        bot.construct_pool(&plan, v4_door_request(pm, pid), &io, Some(11_000_000)),
    );
    for verdict in [&first, &second] {
        assert!(
            matches!(
                verdict,
                ConstructionVerdict::Constructed {
                    family: RegisteredPoolFamily::V4,
                    ..
                }
            ),
            "the race fold is never a refusal, got {verdict:?}"
        );
    }
    assert_eq!(first, second, "both callers receive the same typed result");
    let registered = bot
        .state_arc()
        .read_at(LockSite::Core)
        .try_registered(pm, &pid)
        .expect("one registration");
    assert_eq!(Some(registered.pool_id), first.pool_id());
}

#[tokio::test]
async fn construction_door_v4_registers_the_state_view_and_tick_word_source() {
    // The door owns the StateView registration (the solver-state gate's
    // registry) and the sparse-backfill tick-word source — both
    // driver-side responsibilities under the retired verb.
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];
    let io = io_with(v4_door_fake());
    let bot = Bot::new(1);

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V4 {
                pool_manager: pm,
                pool_id: pid,
                overrides: v4_full_overrides(pm),
                db: None,
            },
            &io,
            Some(11_000_000),
        )
        .await;
    let pool_id = verdict.pool_id().expect("the V4 arm constructs");

    let session = bot.state_arc();
    let core = session.read_at(LockSite::Core);
    assert_eq!(
        core.state_view_for_pool(pool_id),
        Some(pm),
        "the door registers the StateView for the solver-state gate"
    );
    assert_eq!(
        core.pool_slice::<degenbot_pools::V4PoolIdentity>(pool_id)
            .expect("the registered V4 pool exposes its identity")
            .state_view,
        Some(pm),
        "the built registration params carry the roster StateView, never Address::ZERO"
    );
    let fetcher_attached = core
        .pool_slice::<degenbot_pools::V4PoolState>(pool_id)
        .is_some_and(|state| state.fetcher.is_some());
    assert!(fetcher_attached, "the door attaches the tick-word source");
}

/// The construction door refuses a V3 pool whose `tickBitmap` return data does
/// not decode, and leaves the registry EMPTY: a malformed word must never
/// become an empty `Sparse` map (the live-miss backfill refuses the same data).
#[tokio::test]
async fn construction_door_refuses_malformed_v3_tick_bitmap_without_registering() {
    let pool = TO;
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"token0()"), addr_word(TO));
    f.set(abi::selector(b"token1()"), addr_word(SV));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    f.set(abi::selector(b"tickBitmap(int16)"), vec![0u8; 4]);
    let io = io_with(f);
    let bot = Bot::new(1);

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: Some(TO),
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;

    assert!(
        !verdict.is_constructed(),
        "the malformed bitmap must refuse"
    );
    assert!(
        matches!(
            verdict.refusal(),
            Some(route::ConstructionRefusal::Skipped(BuildFailure::Rpc(message)))
                if message.contains("tickBitmap")
        ),
        "expected the bitmap decode refusal, got {:?}",
        verdict.refusal()
    );
    assert!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .registered_pool_by_address(&pool)
            .is_none(),
        "a malformed bitmap must never register a Sparse pool"
    );
}

/// The V4 twin: a malformed `getTickBitmap` refuses the construction door and
/// registers nothing.
#[tokio::test]
async fn construction_door_refuses_malformed_v4_tick_bitmap_without_registering() {
    let pm: Address = alloy::primitives::address!("0x3333333333333333333333333333333333333333");
    let pid: [u8; 32] = [0xcd; 32];

    let mut f = v4_door_fake();
    f.set(abi::selector(b"getTickBitmap(bytes32,int16)"), vec![0u8; 4]);
    let io = io_with(f);
    let bot = Bot::new(1);

    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V4 {
                pool_manager: pm,
                pool_id: pid,
                overrides: v4_full_overrides(pm),
                db: None,
            },
            &io,
            Some(11_000_000),
        )
        .await;

    assert!(
        !verdict.is_constructed(),
        "the malformed bitmap must refuse"
    );
    assert!(
        matches!(
            verdict.refusal(),
            Some(route::ConstructionRefusal::Skipped(BuildFailure::Rpc(message)))
                if message.contains("getTickBitmap")
        ),
        "expected the bitmap decode refusal, got {:?}",
        verdict.refusal()
    );
    assert!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .try_registered(pm, &pid)
            .is_none(),
        "a malformed bitmap must never register a Sparse pool"
    );
}

// --- The construction door's family arms (ADR-085 D1) ---

#[tokio::test]
async fn construction_door_curve_constructs_registers_and_reuses() {
    let mut f = FakeRpc::new();
    let coin0: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000001");
    let coin1: Address = alloy::primitives::address!("0xaac0000000000000000000000000000000000002");
    f.set_full(
        abi::ICurvePool::coinsCall { i: U256::ZERO }.abi_encode(),
        addr_word(coin0),
    );
    f.set_full(
        abi::ICurvePool::coinsCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        addr_word(coin1),
    );
    f.set_full(
        abi::ICurvePool::balancesCall { i: U256::ZERO }.abi_encode(),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set_full(
        abi::ICurvePool::balancesCall {
            i: U256::from(1u64),
        }
        .abi_encode(),
        enc(DynSolValue::Uint(U256::from(2_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"A()"),
        enc(DynSolValue::Uint(U256::from(2000u64), 256)),
    );
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(1_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"admin_fee()"),
        enc(DynSolValue::Uint(U256::from(500_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(6u64), 256)),
    );

    // The pool prices a swap: the quote probe needs an answer to stay buildable
    // (a funded pool that cannot quote is a broken deployment).
    f.set(
        abi::selector(b"get_dy(int128,int128,uint256)"),
        enc(DynSolValue::Uint(U256::from(1u64), 256)),
    );
    let io = io_with(f);
    let bot = Bot::new(1);
    let plan = route::ConstructionRoute::generic_only();
    let request = || PoolConstruction::Curve {
        address: TO,
        registries: vec![REGISTRY],
    };
    let first = bot
        .construct_pool(&plan, request(), &io, Some(123))
        .await
        .into_result()
        .expect("the curve arm constructs and registers");
    let built = first.built.expect("a fresh build carries its identity");
    assert_eq!(built.tokens, vec![coin0, coin1]);
    assert_eq!(built.pair(), Some((coin0, coin1)));
    assert_eq!(built.variant, "stableswap");
    // Get-or-register: the second attempt answers the winner's id with no
    // rebuild (`built: None`) — the door's contract, never the direct
    // entries' rebuild-then-refuse race.
    let second = bot
        .construct_pool(&plan, request(), &io, Some(123))
        .await
        .into_result()
        .expect("the door reuses the registered pool");
    assert_eq!(second.pool_id, first.pool_id);
    assert!(second.built.is_none());
}

// --- Every remaining family through the Construction door (ADR-085 D1) ---

#[tokio::test]
async fn construction_door_aerodrome_v2_constructs_registers_and_reuses() {
    // The fixture is the on-chain Base AERO/WETH volatile pair, so the
    // EIP-1167 CREATE2 verification must agree with the shipped deployment row.
    let factory: Address =
        alloy::primitives::address!("0x420DD381b31aEf6683db6B902084cB0FFECe40Da");
    let tok0: Address = alloy::primitives::address!("0x4200000000000000000000000000000000000006");
    let tok1: Address = alloy::primitives::address!("0x940181a94a35a4569e4529a3cdfb74e38fd98631");
    let pool: Address = alloy::primitives::address!("0x7f670f78B17dEC44d5Ef68a48740b6f8849cc2e6");

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"getReserves()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(123_456_789u64), 112),
            DynSolValue::Uint(U256::from(987_654_321u64), 112),
            DynSolValue::Uint(U256::ZERO, 32),
        ])),
    );
    f.set(abi::selector(b"stable()"), enc(DynSolValue::Bool(false)));
    f.set(
        abi::selector(b"getFee(address,bool)"),
        enc(DynSolValue::Uint(U256::from(30u64), 256)),
    );
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    let io = io_with(f);

    let plan = route::ConstructionRoute::generic_only();
    let bot = Bot::new(8453);
    let door = bot
        .construct_pool(
            &plan,
            PoolConstruction::AerodromeV2 {
                address: pool,
                factory: None,
            },
            &io,
            Some(123),
        )
        .await;

    assert_eq!(door.family(), RegisteredPoolFamily::AerodromeV2);
    let built = door
        .clone()
        .into_result()
        .expect("the Aerodrome arm constructs and registers");
    let identity = built.built.expect("a fresh build carries its identity");
    assert_eq!(identity.tokens, vec![tok0, tok1]);
    assert_eq!(identity.variant, "aerodrome");
    assert_eq!(identity.factory, Some(factory));
    assert_eq!(
        built
            .standing
            .map(crate::bot_core::pool_builder::parity::IdentityStanding::as_str),
        Some("verified"),
        "the shipped Base row MEASURED this clone identity"
    );
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .registered_pool_by_address(&pool),
        Some((built.pool_id, RegisteredPoolFamily::AerodromeV2)),
    );

    // Get-or-register: the second attempt answers the winner's id with no
    // rebuild (`built: None`).
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(
            &plan,
            PoolConstruction::AerodromeV2 {
                address: pool,
                factory: None,
            },
            &io_down,
            Some(123),
        )
        .await;
    assert_eq!(again.pool_id(), door.pool_id());
    let reused = again
        .into_result()
        .expect("the GET half answers the registered pool");
    assert!(
        reused.built.is_none(),
        "the GET half re-derives no identity"
    );
    assert_eq!(
        reused.standing, built.standing,
        "the GET half answers the standing the registration established"
    );
}

#[tokio::test]
async fn construction_door_balancer_weighted_constructs_registers_and_reuses() {
    let pool_id_bytes = [0xcd; 32];
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&pool_id_bytes));
    f.set(
        abi::selector(b"getPoolTokens(bytes32)"),
        pool_tokens_ret(&[T0, T1], &[U256::from(1_000u64), U256::from(2_000u64)]),
    );
    f.set(
        abi::selector(b"getSwapFeePercentage()"),
        enc(DynSolValue::Uint(U256::from(5_000_000_000_000_000u64), 256)),
    );
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64, 500_000_000_000_000_000u64]),
    );
    f.set(
        abi::selector(b"decimals()"),
        enc(DynSolValue::Uint(U256::from(18), 256)),
    );
    let io = io_with(f);

    let plan = route::ConstructionRoute::generic_only();
    let bot = Bot::new(1);
    let door = bot
        .construct_pool(
            &plan,
            PoolConstruction::BalancerWeighted {
                vault: VAULT,
                address: TO,
            },
            &io,
            Some(123),
        )
        .await;

    assert_eq!(door.family(), RegisteredPoolFamily::BalancerWeighted);
    let built = door
        .clone()
        .into_result()
        .expect("the weighted arm constructs and registers");
    let identity = built.built.expect("a fresh build carries its identity");
    assert_eq!(identity.tokens, vec![T0, T1]);
    assert_eq!(identity.variant, "balancer_weighted");
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .registered_pool_by_address(&TO),
        Some((built.pool_id, RegisteredPoolFamily::BalancerWeighted)),
    );

    // Get-or-register: the second attempt answers the winner's id with no
    // rebuild (`built: None`).
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(
            &plan,
            PoolConstruction::BalancerWeighted {
                vault: VAULT,
                address: TO,
            },
            &io_down,
            Some(123),
        )
        .await;
    assert_eq!(again.pool_id(), door.pool_id());
    assert!(
        matches!(again, ConstructionVerdict::Constructed { pool, .. } if pool.built.is_none()),
        "the door's GET half re-derives no identity"
    );
}

#[tokio::test]
async fn construction_door_balancer_stable_constructs_registers_and_reuses() {
    let io = io_with(balancer_stable_fakes(&[T0, T1]));
    let plan = route::ConstructionRoute::generic_only();
    let bot = Bot::new(1);
    let request = || PoolConstruction::BalancerStable {
        vault: VAULT,
        address: TO,
        invariant_version: Some(1),
    };
    let door = bot.construct_pool(&plan, request(), &io, Some(123)).await;

    assert_eq!(door.family(), RegisteredPoolFamily::BalancerStable);
    let built = door
        .clone()
        .into_result()
        .expect("the stable arm constructs and registers");
    let identity = built.built.expect("a fresh build carries its identity");
    assert_eq!(identity.tokens, vec![T0, T1]);
    assert_eq!(identity.variant, "balancer_stable");
    // The override rides the request variant and outranks the shape-derived
    // version (the shape here would derive V2).
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .pool_slice::<degenbot_pools::BalancerStablePoolIdentity>(built.pool_id)
            .map(|identity| identity.invariant_version),
        Some(1),
    );

    // Get-or-register: the second attempt answers the winner's id with no
    // rebuild (`built: None`).
    let io_down = io_with(FakeRpc::new());
    let again = bot
        .construct_pool(&plan, request(), &io_down, Some(123))
        .await;
    assert_eq!(again.pool_id(), door.pool_id());
    assert!(
        matches!(again, ConstructionVerdict::Constructed { pool, .. } if pool.built.is_none()),
        "the door's GET half re-derives no identity"
    );
}

/// A tick-word source stub answering nothing — the V3 family-inputs test only
/// asserts WHICH fetcher the door stored, never a fetch.
#[derive(Debug)]
struct NeverWordSource;

impl degenbot_pools::TickWordSource for NeverWordSource {
    fn fetch_tick_word(
        &self,
        _key: &degenbot_pools::TickWordKey,
        _word: i32,
        _block: u64,
    ) -> Result<Option<degenbot_pools::FetchedTickWord>, degenbot_pools::TickWordFetchError> {
        Err(degenbot_pools::TickWordFetchError::FetchFailed)
    }
}

#[tokio::test]
async fn construction_door_v3_rides_its_family_only_inputs() {
    // The V3 request variant carries the handles only the V3 arm reads: the
    // DB tick-map (a hit seeds `Tracked`), the caller's tick-word fetcher, and
    // the fork slot-layout override. All three must land on the registered
    // pool — no side request value survives the dispatch.
    use degenbot_db::snapshot::{LiquidityAtTick, LiquidityMap};

    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    f.set(abi::selector(b"token0()"), addr_word(tok0));
    f.set(abi::selector(b"token1()"), addr_word(tok1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    // The chain-truth intake gate reads word 0 from chain: bit 1 (tick 60 at
    // spacing 60) must agree with the DB row below.
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::from(1u64) << 1, 256)),
    );
    let io = io_with(f);

    let db = FakeTickMapDb(
        LiquidityMap {
            tick_data: HashMap::from([(
                60,
                LiquidityAtTick {
                    liquidity_gross: U256::from(100u64),
                    liquidity_net: 100i128,
                },
            )]),
        },
        None,
    );
    let fetcher: std::sync::Arc<dyn degenbot_pools::TickWordSource> =
        std::sync::Arc::new(NeverWordSource);

    let bot = Bot::new(1);
    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: None,
                db: Some(&db),
                fetcher: Some(std::sync::Arc::clone(&fetcher)),
                slot_layout: Some(degenbot_pools::ConcentratedLiquiditySlotLayout::PancakeV3),
            },
            &io,
            Some(9_000_000),
        )
        .await;
    let pool_id = verdict
        .pool_id()
        .expect("the V3 arm constructs with its family inputs");

    let session = bot.state_arc();
    let core = session.read_at(LockSite::Core);
    let state = core
        .pool_slice::<degenbot_pools::V3PoolState>(pool_id)
        .expect("the registered V3 pool carries its state");
    assert!(
        state.snapshot_seed.is_some(),
        "the DB hit seeds a Tracked pool"
    );
    assert_eq!(state.tick_data.len(), 1, "the DB rows seed the tick map");
    assert!(
        std::sync::Arc::ptr_eq(
            state.fetcher.as_ref().expect("the door stores a fetcher"),
            &fetcher
        ),
        "the caller's tick-word fetcher is the stored one"
    );
    assert_eq!(
        core.pool_slice::<degenbot_pools::V3PoolIdentity>(pool_id)
            .map(|identity| identity.slot_layout),
        Some(degenbot_pools::ConcentratedLiquiditySlotLayout::PancakeV3),
        "the slot-layout override lands on the registered identity"
    );
}

#[tokio::test]
async fn construction_door_folds_an_admission_race_to_the_winners_pool_id() {
    // Two concurrent constructions of one pool both pass the
    // get-or-register pre-check before either registers (the fake yields at
    // every call): the loser's write-door `AlreadyRegistered` is a race
    // artifact, so it folds to the winner's pool id — never a second pool,
    // never a refusal. Only the winner seeds the genesis anchor.
    let factory: Address = fixture_identity::V3_FACTORY;
    let tok0: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    let tok1: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let pool: Address = fixture_identity::v3_pool(tok0, tok1, 3_000);

    let mut f = v3_route_fake(factory, tok0, tok1);
    f.set_yielding();
    let io = io_with(f);
    let bot = Bot::new(1);
    let plan = route::ConstructionRoute::generic_only();
    let request = || PoolConstruction::V3 {
        address: pool,
        factory: None,
        db: None,
        fetcher: None,
        slot_layout: None,
    };
    let (first, second) = tokio::join!(
        bot.construct_pool(&plan, request(), &io, Some(9_000_000)),
        bot.construct_pool(&plan, request(), &io, Some(9_000_000)),
    );
    for verdict in [&first, &second] {
        assert!(
            matches!(
                verdict,
                ConstructionVerdict::Constructed {
                    family: RegisteredPoolFamily::V3,
                    ..
                }
            ),
            "the race fold is never a refusal, got {verdict:?}"
        );
    }
    assert_eq!(
        first.pool_id(),
        second.pool_id(),
        "the loser folds to the winner's pool id"
    );
    let winner = first.pool_id().expect("the winner carries its pool id");
    assert_eq!(
        bot.state_arc()
            .read_at(LockSite::Core)
            .pool_journal_len(winner),
        Some(1),
        "the loser's fold seeds no second anchor"
    );
}

// --- The Tick-word source (GLOSSARY): the live-miss backfill is core-owned ---

#[test]
fn an_unbound_word_source_reads_a_checked_empty_word() {
    // An all-zero bitmap is a KNOWN word with no ticks — per the trait
    // contract the source reports it as `Ok(None)` (a known-empty word the
    // caller records in `known_bitmap_words` and stops re-fetching), never
    // as a failure.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let io = io_with(f);
    let source = super::tick_source::attached(&io);
    let key = degenbot_pools::TickWordKey::V3 {
        address: TO,
        tick_spacing: 1,
    };
    let fetched = source
        .fetch_tick_word(&key, 0, 100)
        .expect("the source reads through the construction io seam");
    assert!(
        fetched.is_none(),
        "an all-zero bitmap is the documented known-empty verdict"
    );
}

#[test]
fn an_unbound_word_source_refuses_an_overrunning_word() {
    // The word -> tick mapping (`(word << 8) * spacing`) is checked before any
    // RPC: an overrunning word is a typed refusal, never a wrapped bogus tick.
    let io = io_with(FakeRpc::new());
    let source = super::tick_source::attached(&io);
    let key = degenbot_pools::TickWordKey::V3 {
        address: TO,
        tick_spacing: 1,
    };
    assert_eq!(
        source.fetch_tick_word(&key, i32::MAX, 1).unwrap_err(),
        degenbot_pools::TickWordFetchError::OutOfRange
    );
}

// ── Pool identity resolution: the ONE ladder both consumers resolve through ──
//
// The precedence (DB -> registered species/factory -> positive probes) and the
// positive-only discipline: every arm below is either a structured identity
// ([`pool_identity::ResolvedPoolIdentity`]) or a typed
// [`pool_identity::PoolIdentityError`] — never a family a failure fell into.

use crate::bot_core::pool_builder::pool_identity::{
    identity_for_kind, resolve_pool_identity, PoolIdentityError, PoolIdentityFamily,
};

/// A `DbConstruction` double whose pool/exchange rows — or its failure — a
/// test scripts. The DB precedence arm needs rows, not a chain.
struct FakeIdentityDb {
    pool: Option<degenbot_db::rows::LiquidityPoolRow>,
    exchange: Option<degenbot_db::rows::ExchangeRow>,
    fail: bool,
}

#[async_trait]
impl crate::bot_core::construction_io::DbConstruction for FakeIdentityDb {
    async fn fetch_erc20_token(
        &self,
        _chain_id: i64,
        _address: Address,
    ) -> Result<Option<degenbot_db::rows::Erc20TokenRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_pool_row(
        &self,
        _chain_id: i64,
        _address: Address,
    ) -> Result<Option<degenbot_db::rows::LiquidityPoolRow>, degenbot_db::error::DbError> {
        if self.fail {
            return Err(degenbot_db::error::DbError::LedgerArmed);
        }
        Ok(self.pool.clone())
    }
    async fn fetch_pool_kind(
        &self,
        _kind: &str,
        _pool_id: degenbot_db::PoolRowId,
    ) -> Result<Option<degenbot_db::rows::PoolKindRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_token_by_id(
        &self,
        _token_id: i64,
    ) -> Result<Option<degenbot_db::rows::Erc20TokenRow>, degenbot_db::error::DbError> {
        Ok(None)
    }
    async fn fetch_exchange(
        &self,
        _exchange_id: i64,
    ) -> Result<Option<degenbot_db::rows::ExchangeRow>, degenbot_db::error::DbError> {
        if self.fail {
            return Err(degenbot_db::error::DbError::LedgerArmed);
        }
        Ok(self.exchange.clone())
    }
    async fn fetch_liquidity_positions(
        &self,
        _pool_id: i64,
    ) -> Result<Vec<degenbot_db::rows::LiquidityPositionRow>, degenbot_db::error::DbError> {
        Ok(Vec::new())
    }
    async fn fetch_pool_manager(
        &self,
        _chain_id: i64,
        _address: Address,
    ) -> Result<Option<degenbot_db::rows::PoolManagerRow>, degenbot_db::error::DbError> {
        if self.fail {
            return Err(degenbot_db::error::DbError::LedgerArmed);
        }
        Ok(None)
    }
    async fn fetch_v4_pool_by_pool_hash(
        &self,
        _pool_hash_hex: &str,
    ) -> Result<Option<degenbot_db::rows::V4PoolRow>, degenbot_db::error::DbError> {
        if self.fail {
            return Err(degenbot_db::error::DbError::LedgerArmed);
        }
        Ok(None)
    }
    async fn fetch_managed_liquidity_positions(
        &self,
        _managed_pool_id: i64,
    ) -> Result<Vec<degenbot_db::rows::ManagedPoolLiquidityPositionRow>, degenbot_db::error::DbError>
    {
        Ok(Vec::new())
    }
    async fn update_erc20_token_metadata(
        &self,
        _chain_id: i64,
        _address: &str,
        _name: Option<&str>,
        _symbol: Option<&str>,
        _decimals: Option<i64>,
    ) -> Result<(), degenbot_db::error::DbError> {
        Ok(())
    }
}

fn identity_db(kind: &str, factory: Address) -> FakeIdentityDb {
    FakeIdentityDb {
        pool: Some(degenbot_db::rows::LiquidityPoolRow {
            id: 1,
            address: TO,
            chain: 1,
            kind: kind.to_owned(),
            token0_id: 1,
            token1_id: 2,
            exchange_id: 7,
        }),
        exchange: Some(degenbot_db::rows::ExchangeRow {
            id: 7,
            chain_id: 1,
            name: "test exchange".to_owned(),
            active: true,
            factory,
            deployer: None,
        }),
        fail: false,
    }
}

fn empty_identity_db() -> FakeIdentityDb {
    FakeIdentityDb {
        pool: None,
        exchange: None,
        fail: false,
    }
}

fn io_with_db(fake: FakeRpc, db: FakeIdentityDb) -> ConstructionIo {
    ConstructionIo::new(std::sync::Arc::new(db), std::sync::Arc::new(fake))
}

/// The shipped manifest's canonical factories (chain 1) — the registered
/// species arm's fixtures.
const UNISWAP_V2_FACTORY: Address =
    alloy::primitives::address!("0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const UNISWAP_V3_FACTORY: Address =
    alloy::primitives::address!("0x1F98431c8aD98523631AE4a59f267346ea31F984");
const SUSHISWAP_V3_FACTORY: Address =
    alloy::primitives::address!("0xbACEB8eC6b9355Dfc0269C18bac9d6E2Bdc29C4F");
const ADHOC_FACTORY: Address =
    alloy::primitives::address!("0x1234567890abcdef1234567890abcdef12345678");
const BALANCER_WEIGHTED_FACTORY: Address =
    alloy::primitives::address!("0x897888115Ada5773E02aA29F775430BFB5F34c51");
const BALANCER_STABLE_FACTORY: Address =
    alloy::primitives::address!("0xdba127fBc23fb20F5929C546af220A991b5C6e01");

fn factory_reads(calls: &[(Address, Vec<u8>)]) -> usize {
    calls
        .iter()
        .filter(|(_, data)| data[..4] == abi::selector(b"factory()"))
        .count()
}

#[tokio::test]
async fn identity_db_kind_is_the_precedence_arm_without_a_chain_read() {
    // A present DB row OWNS the answer: no `factory()` read, no probe.
    let io = io_with_db(
        FakeRpc::new(),
        identity_db("sushiswap_v3", SUSHISWAP_V3_FACTORY),
    );
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConcentratedLiquidity);
    assert_eq!(identity.variant.as_deref(), Some("sushiswap"));
    assert_eq!(identity.persisted_kind, "sushiswap_v3");
    assert_eq!(identity.species, Some("sushiswap_v3"));
    assert_eq!(identity.factory, Some(SUSHISWAP_V3_FACTORY));
}

#[tokio::test]
async fn identity_unknown_db_kind_refuses_never_falls_through() {
    // A present kind the grammar cannot name refuses — falling through to the
    // chain arms would silently re-classify the pool.
    let fake = FakeRpc::new();
    let io = io_with_db(fake, identity_db("nonexistent_kind", ADHOC_FACTORY));
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::UnknownDbKind { kind } if kind == "nonexistent_kind"),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_db_kind_contradicting_the_registered_factory_species_refuses() {
    // The persisted kind and the factory's registered species are two facts
    // about one pool: a family-level disagreement refuses, never a winner.
    let io = io_with_db(
        FakeRpc::new(),
        identity_db("uniswap_v2", UNISWAP_V3_FACTORY),
    );
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::Contradictory { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_db_read_failure_is_not_a_classification() {
    // A DB transport failure refuses: letting the chain arms answer would make
    // a transport failure the reason a family was chosen.
    let io = io_with_db(
        FakeRpc::new(),
        FakeIdentityDb {
            pool: None,
            exchange: None,
            fail: true,
        },
    );
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(matches!(err, PoolIdentityError::Db(_)), "got {err:?}");
}

#[tokio::test]
async fn identity_unrepresentable_chain_refuses_without_a_read() {
    // A chain id the pool-row key cannot hold has no row to ask for: the
    // ladder refuses instead of minting a sentinel key that reads as "no row"
    // and falling through to chain probing.
    let io = io_with_db(FakeRpc::new(), empty_identity_db());
    let err = resolve_pool_identity(u64::MAX, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::ChainIdUnrepresentable { chain_id } if *chain_id == u64::MAX),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_registered_species_answers_without_probes() {
    // The registered species/factory arm: `factory()` matched against the
    // species manifest is the identity — no probe runs.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(UNISWAP_V2_FACTORY));
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConstantProduct);
    assert_eq!(identity.variant, None);
    assert_eq!(identity.persisted_kind, "uniswap_v2");
    assert_eq!(identity.species, Some("uniswap_v2"));
    assert_eq!(identity.factory, Some(UNISWAP_V2_FACTORY));
}

#[tokio::test]
async fn identity_registered_deployment_row_answers_the_fork_variant() {
    // A shipped deployment row the manifest family shares but the fork spells
    // differently: the variant and the persisted kind come from the row.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(SUSHISWAP_V3_FACTORY));
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConcentratedLiquidity);
    assert_eq!(identity.variant.as_deref(), Some("sushiswap"));
    assert_eq!(identity.persisted_kind, "sushiswap_v3");
    assert_eq!(identity.factory, Some(SUSHISWAP_V3_FACTORY));
}

#[tokio::test]
async fn identity_unregistered_factory_probes_concentrated_liquidity() {
    // An unregistered factory defers to the positive probes; the factory
    // evidence rides the answer.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(ADHOC_FACTORY));
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConcentratedLiquidity);
    assert_eq!(identity.variant, None);
    assert_eq!(identity.persisted_kind, "uniswap_v3");
    assert_eq!(identity.factory, Some(ADHOC_FACTORY));
}

#[tokio::test]
async fn identity_unregistered_factory_probes_constant_product() {
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(ADHOC_FACTORY));
    f.set(abi::selector(b"getReserves()"), {
        let mut v = U256::from(1u64).to_be_bytes::<32>().to_vec();
        v.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>());
        v.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        v
    });
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConstantProduct);
    assert_eq!(identity.persisted_kind, "uniswap_v2");
    assert_eq!(identity.factory, Some(ADHOC_FACTORY));
}

#[tokio::test]
async fn identity_no_selector_answers_is_the_unknown_refusal() {
    // Nothing positive names the pool: the typed refusal, never a family.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(ADHOC_FACTORY));
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::UnknownIdentity { address } if *address == TO),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_transport_failure_propagates_never_classifies() {
    // A broken RPC must never read as "no factory" (which would let the
    // fall-through arms classify) or as "no selector answered".
    let mut f = FakeRpc::new();
    f.set_error(
        abi::selector(b"factory()"),
        ProviderError::ConnectionFailed {
            message: "blip".to_owned(),
        },
    );
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(matches!(err, PoolIdentityError::Io(_)), "got {err:?}");

    // And a probe transport failure is the same refusal class.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(ADHOC_FACTORY));
    f.set_error(
        abi::selector(b"slot0()"),
        ProviderError::ConnectionFailed {
            message: "blip".to_owned(),
        },
    );
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(matches!(err, PoolIdentityError::Io(_)), "got {err:?}");
}

#[tokio::test]
async fn identity_balancer_membership_resolves_the_owning_factory() {
    // A deployed Balancer pool has no `factory()`; `getPoolId()` + the
    // sub-family probe name it, and `isPoolFromFactory` ownership supplies the
    // factory evidence from the registered rows.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&POOL_ID));
    f.set(
        abi::selector(b"getNormalizedWeights()"),
        u256_array_ret(&[500_000_000_000_000_000u64]),
    );
    f.set_for(
        BALANCER_WEIGHTED_FACTORY,
        abi::selector(b"isPoolFromFactory(address)"),
        enc(DynSolValue::Bool(true)),
    );
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::Weighted);
    assert_eq!(identity.variant.as_deref(), Some("balancer_weighted"));
    assert_eq!(identity.persisted_kind, "balancer_weighted");
    assert_eq!(identity.factory, Some(BALANCER_WEIGHTED_FACTORY));
}

#[tokio::test]
async fn identity_balancer_stable_asks_only_stable_factory_rows() {
    // Only the stable factory rows are asked about a stable pool: the
    // membership walk's candidate set is the probed sub-family's registered
    // rows, nothing else.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&POOL_ID));
    f.set(
        abi::selector(b"getAmplificationParameter()"),
        enc(DynSolValue::Tuple(vec![
            DynSolValue::Uint(U256::from(100u64), 256),
            DynSolValue::Bool(false),
            DynSolValue::Uint(U256::from(100u64), 256),
        ])),
    );
    f.set_for(
        BALANCER_STABLE_FACTORY,
        abi::selector(b"isPoolFromFactory(address)"),
        enc(DynSolValue::Bool(true)),
    );
    let f = std::sync::Arc::new(f);
    let io = ConstructionIo::new(std::sync::Arc::new(empty_identity_db()), f.clone());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::Stableswap);
    assert_eq!(identity.variant.as_deref(), Some("balancer_stable"));
    assert_eq!(identity.factory, Some(BALANCER_STABLE_FACTORY));
    // Only the stable factory rows are asked: the probed sub-family's
    // registered rows are the whole candidate set.
    let asked: Vec<Address> = f
        .calls()
        .into_iter()
        .filter(|(_, data)| data[..4] == abi::selector(b"isPoolFromFactory(address)"))
        .map(|(target, _)| target)
        .collect();
    assert!(
        asked.contains(&BALANCER_STABLE_FACTORY),
        "the membership walk must reach the owning row, got {asked:?}"
    );
    assert!(
        asked.iter().all(|factory| {
            pool_identity::registered_identity(1, *factory)
                .is_some_and(|id| id.variant.as_deref() == Some("balancer_stable"))
        }),
        "a stable pool asks only stable factory rows, got {asked:?}"
    );
}

#[tokio::test]
async fn identity_balancer_without_a_family_probe_is_unmodeled_not_classified() {
    // `getPoolId()` answered, neither sub-family probe did: a positively
    // identified Balancer pool no construction arm models keeps its own name
    // and reaches no factory claim (no membership walk) — it is never routed
    // into another family's identity.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getPoolId()"), pool_id_ret(&POOL_ID));
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::Unmodeled);
    assert_eq!(identity.variant.as_deref(), Some("balancer_unmodeled"));
    assert_eq!(identity.persisted_kind, "balancer_unmodeled");
    assert_eq!(identity.factory, None);
}

#[tokio::test]
async fn identity_factory_less_curve_identity_is_positive() {
    // Discovery-only identity: no `factory()` getter, no DB row, no Balancer
    // membership — and a supported Curve coin getter answers. Positive Curve
    // identity, not a fallback.
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"coins(uint256)"),
        addr_word(alloy::primitives::address!(
            "0x6B175474E89094C44Da98b954EedeAC495271d0F"
        )),
    );
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::Stableswap);
    assert_eq!(identity.variant, None);
    assert_eq!(identity.persisted_kind, "stableswap");
    assert_eq!(identity.factory, None);
}

#[tokio::test]
async fn identity_curve_accepts_the_legacy_int128_coin_shape() {
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"coins(int128)"),
        addr_word(alloy::primitives::address!(
            "0x6B175474E89094C44Da98b954EedeAC495271d0F"
        )),
    );
    let io = io_with_db(f, empty_identity_db());
    let identity = resolve_pool_identity(1, TO, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::Stableswap);
    assert_eq!(identity.persisted_kind, "stableswap");
}

#[tokio::test]
async fn identity_factory_less_v2_v3_answers_are_unsupported() {
    // Every V2/V3-family deployment exposes `factory()`: a factory-less answer
    // naming one is not a pool identity at all — refused under its own name,
    // never classified (and never guessed as Curve).
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::Unsupported { .. }),
        "got {err:?}"
    );

    let mut f = FakeRpc::new();
    f.set(abi::selector(b"getReserves()"), {
        let mut v = U256::from(1u64).to_be_bytes::<32>().to_vec();
        v.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>());
        v.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        v
    });
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(&err, PoolIdentityError::Unsupported { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_empty_returndata_is_absence_not_an_identity() {
    // A successful EMPTY return is the artifact a non-reverting fallback or an
    // EOA produces — absence, never a family.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), Vec::new());
    f.set(abi::selector(b"slot0()"), Vec::new());
    f.set(abi::selector(b"getReserves()"), Vec::new());
    f.set(abi::selector(b"getPoolId()"), Vec::new());
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(err, PoolIdentityError::UnknownIdentity { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn identity_malformed_curve_answer_is_absence_not_curve() {
    // An undecodable `coins(0)` answer is not Curve — an unverified contract
    // is never silently classified as a stableswap.
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"coins(uint256)"), vec![0u8; 4]);
    f.set(abi::selector(b"coins(int128)"), vec![0u8; 4]);
    let io = io_with_db(f, empty_identity_db());
    let err = resolve_pool_identity(1, TO, &io).await.unwrap_err();
    assert!(
        matches!(err, PoolIdentityError::UnknownIdentity { .. }),
        "got {err:?}"
    );
}

#[test]
fn identity_kind_grammar_is_the_one_spelling_home() {
    // The exact inverse of the persisted-kind derivation: family + variant +
    // species for every spelling the engine models, `None` outside the
    // grammar (the loud unknown-kind boundary).
    let canonical = identity_for_kind("uniswap_v2").unwrap();
    assert_eq!(canonical.family, PoolIdentityFamily::ConstantProduct);
    assert_eq!(canonical.variant, None);
    assert_eq!(canonical.species, Some("uniswap_v2"));
    let fork = identity_for_kind("sushiswap_v3").unwrap();
    assert_eq!(fork.family, PoolIdentityFamily::ConcentratedLiquidity);
    assert_eq!(fork.variant.as_deref(), Some("sushiswap"));
    assert_eq!(fork.species, Some("sushiswap_v3"));
    let open_set = identity_for_kind("my_dex_v2").unwrap();
    assert_eq!(open_set.family, PoolIdentityFamily::ConstantProduct);
    assert_eq!(open_set.variant.as_deref(), Some("my_dex"));
    assert_eq!(
        open_set.species, None,
        "no manifest species for a third-party fork"
    );
    let curve = identity_for_kind("stableswap").unwrap();
    assert_eq!(curve.family, PoolIdentityFamily::Stableswap);
    assert_eq!(curve.variant, None);
    assert_eq!(curve.species, None, "the manifest carries no Curve species");
    for kind in ["balancer_weighted", "balancer_stable", "balancer_unmodeled"] {
        assert!(identity_for_kind(kind).is_some(), "{kind}");
    }
    for kind in ["nonexistent_kind", "", "_v2", "uniswap_v4"] {
        assert!(identity_for_kind(kind).is_none(), "{kind:?} must refuse");
    }
}

#[tokio::test]
async fn construction_consumes_the_resolved_factory_with_no_second_read() {
    // The resolve + construct flow reads `factory()` EXACTLY ONCE: the
    // identity module's read is the only one, and the construction route's
    // rung decision and the V3 build both consume the resolved identity
    // instead of issuing their own reads.
    let pool: Address = fixture_identity::v3_pool(T0, T1, 3_000);
    let mut f = FakeRpc::new();
    f.set(
        abi::selector(b"factory()"),
        addr_word(fixture_identity::V3_FACTORY),
    );
    f.set(abi::selector(b"token0()"), addr_word(T0));
    f.set(abi::selector(b"token1()"), addr_word(T1));
    f.set(
        abi::selector(b"fee()"),
        enc(DynSolValue::Uint(U256::from(3000u32), 24)),
    );
    f.set(
        abi::selector(b"tickSpacing()"),
        enc(DynSolValue::Int(I256::try_from(60i32).unwrap(), 24)),
    );
    f.set(
        abi::selector(b"slot0()"),
        slot0_ret(U256::from(1u128 << 96), 0),
    );
    f.set(
        abi::selector(b"liquidity()"),
        enc(DynSolValue::Uint(U256::from(1_000_000_000u64), 128)),
    );
    f.set(
        abi::selector(b"tickBitmap(int16)"),
        enc(DynSolValue::Uint(U256::ZERO, 256)),
    );
    let f = std::sync::Arc::new(f);
    let io = ConstructionIo::new(std::sync::Arc::new(empty_identity_db()), f.clone());

    let identity = resolve_pool_identity(1, pool, &io).await.unwrap();
    assert_eq!(identity.family, PoolIdentityFamily::ConcentratedLiquidity);
    assert_eq!(identity.factory, Some(fixture_identity::V3_FACTORY));

    let bot = Bot::new(1);
    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute::generic_only(),
            PoolConstruction::V3 {
                address: pool,
                factory: identity.factory,
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;
    assert!(
        matches!(verdict, ConstructionVerdict::Constructed { .. }),
        "got {verdict:?}"
    );
    assert_eq!(
        factory_reads(&f.calls()),
        1,
        "resolve + construct must read factory() exactly once: {:?}",
        f.calls()
    );
}

#[tokio::test]
async fn construction_refusal_taxonomy_is_unchanged_when_the_identity_is_fed() {
    // Consuming the resolved factory changes NO refusal class: a factory no
    // route rung serves is still the LOUD `UnsupportedFamily` abort (and the
    // decision costs zero reads — the identity already carries the fact).
    let factory: Address =
        alloy::primitives::address!("0x1111111111111111111111111111111111111111");
    let pool: Address = alloy::primitives::address!("0x2222222222222222222222222222222222222222");
    let mut f = FakeRpc::new();
    f.set(abi::selector(b"factory()"), addr_word(factory));
    let f = std::sync::Arc::new(f);
    let io = ConstructionIo::new(std::sync::Arc::new(empty_identity_db()), f.clone());
    let bot = Bot::new(1);

    let served: Address = alloy::primitives::address!("0x9999999999999999999999999999999999999999");
    let verdict = bot
        .construct_pool(
            &route::ConstructionRoute {
                factories: vec![served],
                generic: false,
            },
            PoolConstruction::V3 {
                address: pool,
                factory: Some(factory),
                db: None,
                fetcher: None,
                slot_layout: None,
            },
            &io,
            Some(9_000_000),
        )
        .await;
    assert!(
        matches!(
            verdict,
            ConstructionVerdict::Refused {
                family: RegisteredPoolFamily::V3,
                refusal: route::ConstructionRefusal::UnsupportedFamily { .. },
            }
        ),
        "got {verdict:?}"
    );
    assert_eq!(
        factory_reads(&f.calls()),
        0,
        "the fed identity is consumed, never re-read: {:?}",
        f.calls()
    );
}
