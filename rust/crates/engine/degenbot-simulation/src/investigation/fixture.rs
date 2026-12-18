//! Shared path-investigation **fixture schema** — one superset of the per-path
//! JSON capture format so a future investigation can load a captured
//! `path<N>_…_block<B>.json` with zero copy-paste.
//!
//! The fixture files produced by the `capture_path_fixture` tool
//! (`degenbot-fixture-tools`, rust/tools/fixture-tools) share a common
//! core (pool list, hop list, tick map, recorded solve) with small per-family
//! variation (a V4 pool adds `currency0/1`+`pool_id`; a V2 pool adds
//! `reserve0/1`). `Amount` accepts one JSON number or one decimal string and
//! refuses every other shape; fields the current schema does not require are
//! optional.

use hashbrown::HashMap;

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Deserializer};

/// A decimal amount that may appear as a JSON number or a decimal string
/// (different fixture authors used each). Parsed into `U256`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Amount(pub U256);

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            // serde_json (no arbitrary_precision) can't produce a `u128` from a
            // JSON number, only `u64` — so accept plain numbers as `u64` (fixture
            // plain-int amounts are wei-scale, < u64::MAX) and large values via
            // their string form.
            Num(u64),
            Str(String),
        }
        let u = match Raw::deserialize(d)? {
            Raw::Num(n) => U256::from(n),
            // The strict reader (`degenbot_core::hex_utils`) keeps the spellings
            // this door always read (a `0x`/`0X` prefix selects hex, otherwise
            // decimal) and refuses the empty body ruint reads as zero: `""`
            // would otherwise load as the amount zero the fixture never carried.
            Raw::Str(s) => degenbot_core::hex_utils::parse_prefixed_quantity::<U256>(&s)
                .map_err(serde::de::Error::custom)?,
        };
        Ok(Amount(u))
    }
}

impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::Amount;
    use alloy::primitives::U256;

    /// The empty-body family at the fixture amount door: ruint's `FromStr`
    /// strips the prefix and reads `""` as zero, so an amount field with no
    /// digits refuses to deserialize instead of loading as a zero amount.
    #[test]
    fn the_fixture_amount_door_refuses_empty_bodies_in_every_spelling() {
        for text in ["", "  ", "\t", "0x", "0X", "0x  ", " 0X "] {
            assert!(
                serde_json::from_value::<Amount>(serde_json::json!(text)).is_err(),
                "amount {text:?} must refuse an empty body"
            );
        }
        // The pinned readable cases: the decimal string the schema documents,
        // and a JSON number.
        let parsed: Amount = serde_json::from_value(serde_json::json!("123")).unwrap();
        assert_eq!(parsed.0, U256::from(123u64));
        let parsed: Amount = serde_json::from_value(serde_json::json!(42)).unwrap();
        assert_eq!(parsed.0, U256::from(42u64));

        // The domain is the old bare `s.parse::<U256>()` one — ruint's `FromStr`
        // (0x hex, 0o octal, 0b binary, else DECIMAL) with NO outer trim: a padded
        // spelling refused then and refuses now.
        for (text, expected) in [("0x10", 16u64), ("0o10", 8), ("0b10", 2), ("10", 10)] {
            let parsed: Amount =
                serde_json::from_value(serde_json::json!(text)).expect("a readable amount");
            assert_eq!(parsed.0, U256::from(expected), "{text:?}");
        }
        for text in [" 10", "10 ", " 0x10 "] {
            assert!(
                serde_json::from_value::<Amount>(serde_json::json!(text)).is_err(),
                "amount {text:?} must refuse a padded body"
            );
        }
    }
}

/// A single tick's gross/net liquidity, as captured by the fixture writers.
#[derive(Clone, Debug, Deserialize)]
pub struct TickJson {
    pub liquidity_net: String,
    pub liquidity_gross: String,
}

/// One pool in the captured path. All fields optional: a fixture only fills
/// what its family needs. Addresses are hex (alloy parses on deserialize).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PoolData {
    #[serde(default)]
    pub address: Option<Address>,
    #[serde(default)]
    pub token0: Option<Address>,
    #[serde(default)]
    pub token1: Option<Address>,
    #[serde(default)]
    pub pool_manager: Option<Address>,
    #[serde(default)]
    pub pool_id: Option<String>,
    #[serde(default)]
    pub currency0: Option<Address>,
    #[serde(default)]
    pub currency1: Option<Address>,
    /// `pool_key.hooks` — the REAL hook contract address from the DB row.
    /// Zero/absent for the common no-hook pools. Carried in full so the
    /// replayed identity round-trips `pool_id = keccak(abi.encode(pool_key))`
    /// (pool-ID mismatch regression).
    #[serde(default)]
    pub hooks: Option<Address>,
    #[serde(default)]
    pub tick_spacing: Option<i32>,
    #[serde(default)]
    pub fee_token0: Option<u32>,
    #[serde(default)]
    pub fee_currency0: Option<u32>,
    #[serde(default)]
    pub tick: Option<i32>,
    #[serde(default)]
    pub sqrt_price_x96: Option<Amount>,
    #[serde(default)]
    pub liquidity: Option<Amount>,
    #[serde(default)]
    pub protocol_fee: Option<u32>,
    #[serde(default)]
    pub liquidity_update_block: Option<u64>,
    #[serde(default)]
    pub reserve0: Option<Amount>,
    #[serde(default)]
    pub reserve1: Option<Amount>,
    /// V2 pair `getReserves` timestamp as the corpus records it under
    /// `block_number`.
    #[serde(default)]
    pub block_number: Option<u64>,
    /// V4 pool LP fee (hundredths of a bip, as captured).
    #[serde(default)]
    pub lp_fee: Option<u32>,
    #[serde(default)]
    pub fee_gamma: Option<u64>,
    #[serde(default)]
    pub fee_denom: Option<u64>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub tick_data: HashMap<String, TickJson>,
}

/// A single hop in the captured path: `pool` names a key in `PathFixture::pools`.
#[derive(Clone, Debug, Deserialize)]
pub struct PathHop {
    pub hop: usize,
    pub pool: String,
    pub zero_for_one: bool,
}

/// The captured solve/recorded probe for the failing path. All fields optional —
/// each `capture_*` script records a slightly different slice (a V4 middle-hop
/// records `v4_*`; a V2 middle-hop records `v2_*`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RecordedSolve {
    #[serde(default)]
    pub optimal_input: Option<Amount>,
    #[serde(default)]
    pub hop_outputs: Vec<Amount>,
    #[serde(default)]
    pub sim_bucket: Option<String>,
    #[serde(default)]
    pub v4_hop_index: Option<usize>,
    #[serde(default)]
    pub v4_zero_for_one: Option<bool>,
    #[serde(default)]
    pub v4_input: Option<Amount>,
    #[serde(default)]
    pub v4_predicted_output: Option<Amount>,
    /// Free-text on-chain outcome (e.g. `EMPTY-HALT`), not always an amount.
    #[serde(default)]
    pub v4_onchain: Option<String>,
    #[serde(default)]
    pub v2_hop_index: Option<usize>,
    #[serde(default)]
    pub v2_input: Option<Amount>,
    #[serde(default)]
    pub v2_predicted: Option<Amount>,
    #[serde(default)]
    pub v2_actual: Option<Amount>,
}

/// A loaded path-investigation fixture: the pool map, the hop list, and the
/// recorded solve that the investigation is reproducing.
#[derive(Clone, Debug, Deserialize)]
pub struct PathFixture {
    #[serde(default)]
    pub target_block: Option<u64>,
    #[serde(default)]
    pub pools: HashMap<String, PoolData>,
    #[serde(default)]
    pub path: Vec<PathHop>,
    #[serde(default)]
    pub recorded_solve: RecordedSolve,
}

impl PathFixture {
    /// Load + parse a captured-path fixture JSON (see `degenbot-fixture-tools`'
    /// `capture_path_fixture` binary).
    ///
    /// A pool entry with no `liquidity_update_block` of its own is stamped with
    /// the fixture's `target_block` — the block the capture read its states at —
    /// so registration never receives an absent measurement.
    ///
    /// # Errors
    ///
    /// Errors when the file is unreadable or its text is not valid fixture
    /// JSON.
    pub fn load(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let mut fixture: Self =
            serde_json::from_str(&text).map_err(|e| format!("parse {path}: {e}"))?;
        // A capture records ONE measurement block for the states it holds
        // (`target_block` — the file name's block, the height every pool was
        // read at). A pool entry without its own stamp inherits it: the stamp is
        // then the capture's own measurement, never an absent field that
        // registration would mint as block zero.
        if let Some(target_block) = fixture.target_block {
            for pool in fixture.pools.values_mut() {
                if pool.liquidity_update_block.is_none() {
                    pool.liquidity_update_block = Some(target_block);
                }
            }
        }
        Ok(fixture)
    }
}
