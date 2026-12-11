//! Bake and verify a designated build's deployed runtime (ADR-118 D4).
//!
//! The deployed executor's code is its compiler runtime with the seven
//! immutable words appended at the offsets the designated build's layout
//! declares: the owner, the four constructor addresses, and the two V4
//! `CurrencyDelta` slots the constructor derives from the executor's own
//! address. Reconstructing that byte string from the designated build and the
//! deployment's parameter tuple -- and comparing it against the code the chain
//! actually holds -- is what makes "this address runs the certified build with
//! THESE parameters" a checkable claim instead of a hope.
//!
//! The designated build is embedded at compile time from the designator
//! (`build.rs`), so a designation switch re-embeds and there is no second copy
//! of the artifact paths to drift.

use alloy::primitives::{keccak256, Address, B256};
use serde_json::Value;
use thiserror::Error;

include!(concat!(env!("OUT_DIR"), "/designated_build.rs"));

/// The constructor addresses a deployment bakes into its runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConstructorSet {
    pub weth: Address,
    pub pool_manager: Address,
    pub usdc: Address,
    pub usdt: Address,
}

/// The complete parameter tuple a deployment's runtime carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BakeSpec {
    pub executor_address: Address,
    pub owner: Address,
    pub constructor_set: ConstructorSet,
}

/// The designated build could not be baked.
#[derive(Debug, Error)]
pub enum BakeError {
    #[error(
        "the designated build's immutable layout names {name}, which the bake does not provide"
    )]
    UnknownImmutable { name: String },
    #[error("the designated build's immutable layout is malformed: {0}")]
    Layout(String),
    #[error("the designated build's runtime artifact is not valid hex: {0}")]
    Hex(String),
}

/// The chain-held code is not the designated bake for this tuple.
#[derive(Debug, Error)]
pub enum RuntimeVerificationError {
    #[error("the address holds no code")]
    NoCode,
    #[error("the deployed runtime is {actual} bytes; the designated build bakes to {expected}")]
    LengthMismatch { expected: usize, actual: usize },
    #[error("the deployed runtime differs from the designated bake at byte {offset} ({region})")]
    RegionMismatch { offset: usize, region: String },
    #[error(transparent)]
    Bake(#[from] BakeError),
}

struct LayoutEntry {
    name: String,
    offset: usize,
    length: usize,
}

fn address_word(address: Address) -> B256 {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    B256::from(word)
}

/// The V4 `CurrencyDelta` slot: `keccak256(padded20(target) || padded20(currency))`,
/// exactly as the executor's constructor computes it.
#[must_use]
pub fn delta_slot(target: Address, currency: Address) -> B256 {
    let mut packed = [0u8; 64];
    packed[..32].copy_from_slice(address_word(target).as_slice());
    packed[32..].copy_from_slice(address_word(currency).as_slice());
    keccak256(packed)
}

fn hex_bytes(hex: &str) -> Result<Vec<u8>, BakeError> {
    let body = hex.trim().strip_prefix("0x").unwrap_or(hex.trim());
    if !body.len().is_multiple_of(2) {
        return Err(BakeError::Hex("odd digit count".to_owned()));
    }
    (0..body.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&body[i..i + 2], 16)
                .map_err(|_| BakeError::Hex(format!("non-hex digits at offset {i}")))
        })
        .collect()
}

fn layout_entries() -> Result<Vec<LayoutEntry>, BakeError> {
    let document: Value = serde_json::from_str(DESIGNATED_IMMUTABLES_JSON)
        .map_err(|error| BakeError::Layout(error.to_string()))?;
    let table = document
        .as_object()
        .ok_or_else(|| BakeError::Layout("layout is not an object".to_owned()))?;
    let mut entries = Vec::with_capacity(table.len());
    for (name, entry) in table {
        let offset = entry["offset"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| BakeError::Layout(format!("{name} has no usable offset")))?;
        let length = entry["length"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| BakeError::Layout(format!("{name} has no usable length")))?;
        entries.push(LayoutEntry {
            name: name.clone(),
            offset,
            length,
        });
    }
    entries.sort_by_key(|entry| entry.offset);
    Ok(entries)
}

fn immutable_word(name: &str, spec: &BakeSpec) -> Result<B256, BakeError> {
    let constructor = &spec.constructor_set;
    match name {
        "OWNER_ADDR" => Ok(address_word(spec.owner)),
        "WETH_ADDR" => Ok(address_word(constructor.weth)),
        "POOL_MANAGER_ADDR" => Ok(address_word(constructor.pool_manager)),
        "USDC_ADDR" => Ok(address_word(constructor.usdc)),
        "USDT_ADDR" => Ok(address_word(constructor.usdt)),
        "WETH_DELTA_SLOT" => Ok(delta_slot(spec.executor_address, constructor.weth)),
        "NATIVE_DELTA_SLOT" => Ok(delta_slot(spec.executor_address, Address::ZERO)),
        other => Err(BakeError::UnknownImmutable {
            name: other.to_owned(),
        }),
    }
}

/// The deployed runtime the designated build bakes to for `spec`: the
/// compiler runtime followed by the immutable tail at the layout's offsets.
///
/// # Errors
///
/// [`BakeError`] when the designated artifacts cannot be read or their layout
/// names an immutable this bake does not know.
pub fn expected_runtime(spec: &BakeSpec) -> Result<Vec<u8>, BakeError> {
    let mut deployed = hex_bytes(DESIGNATED_RUNTIME_HEX)?;
    let entries = layout_entries()?;
    let tail_length = entries
        .iter()
        .map(|entry| entry.offset + entry.length)
        .max()
        .ok_or_else(|| BakeError::Layout("layout declares no immutables".to_owned()))?;
    let mut tail = vec![0u8; tail_length];
    for entry in &entries {
        let word = immutable_word(&entry.name, spec)?;
        let word = word.as_slice();
        tail[entry.offset..entry.offset + entry.length].copy_from_slice(&word[32 - entry.length..]);
    }
    deployed.extend_from_slice(&tail);
    Ok(deployed)
}

/// Verify the code the chain holds at a deployment's executor address is the
/// designated build baked for `spec`.
///
/// # Errors
///
/// [`RuntimeVerificationError`] for absent code, a length difference, or the
/// first differing byte (named by region: the code, or the immutable window
/// that owns the offset).
pub fn verify_deployed_runtime(
    deployed: &[u8],
    spec: &BakeSpec,
) -> Result<(), RuntimeVerificationError> {
    if deployed.is_empty() {
        return Err(RuntimeVerificationError::NoCode);
    }
    let expected = expected_runtime(spec)?;
    if expected.len() != deployed.len() {
        return Err(RuntimeVerificationError::LengthMismatch {
            expected: expected.len(),
            actual: deployed.len(),
        });
    }
    if let Some(offset) = expected
        .iter()
        .zip(deployed)
        .position(|(left, right)| left != right)
    {
        let entries = layout_entries()?;
        // The layout's offsets are tail-relative; the mismatch offset ranges
        // over the whole deployed byte string, so shift before naming the
        // window that owns it.
        let tail_length = entries
            .iter()
            .map(|entry| entry.offset + entry.length)
            .max()
            .unwrap_or(0);
        let runtime_len = expected.len() - tail_length;
        let region = if offset < runtime_len {
            "code region"
        } else {
            let tail_offset = offset - runtime_len;
            entries
                .iter()
                .find(|entry| {
                    tail_offset >= entry.offset && tail_offset < entry.offset + entry.length
                })
                .map_or("immutable tail", |entry| entry.name.as_str())
        };
        return Err(RuntimeVerificationError::RegionMismatch {
            offset,
            region: region.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests unwrap the happy path and assert every refusal path"
)]
mod tests {
    use super::*;

    fn spec() -> BakeSpec {
        BakeSpec {
            executor_address: Address::repeat_byte(0x11),
            owner: Address::repeat_byte(0x22),
            constructor_set: ConstructorSet {
                weth: Address::repeat_byte(0x33),
                pool_manager: Address::repeat_byte(0x44),
                usdc: Address::repeat_byte(0x55),
                usdt: Address::repeat_byte(0x66),
            },
        }
    }

    #[test]
    fn words_follow_the_contract_formula() {
        let deployment = spec();
        assert_eq!(
            delta_slot(deployment.executor_address, deployment.constructor_set.weth),
            keccak256(
                [
                    address_word(deployment.executor_address).as_slice(),
                    address_word(deployment.constructor_set.weth).as_slice(),
                ]
                .concat()
            ),
            "delta slot is keccak256(padded20(self), padded20(currency))"
        );
        assert_eq!(
            immutable_word("WETH_DELTA_SLOT", &deployment).unwrap(),
            delta_slot(deployment.executor_address, deployment.constructor_set.weth)
        );
        assert_eq!(
            immutable_word("NATIVE_DELTA_SLOT", &deployment).unwrap(),
            delta_slot(deployment.executor_address, Address::ZERO)
        );
    }

    #[test]
    fn expected_runtime_is_runtime_plus_the_layout_tail() {
        let deployment = spec();
        let deployed = expected_runtime(&deployment).unwrap();
        let runtime = hex_bytes(DESIGNATED_RUNTIME_HEX).unwrap();
        let entries = layout_entries().unwrap();
        assert_eq!(
            entries.len(),
            7,
            "the designated build carries seven immutables"
        );
        assert_eq!(&deployed[..runtime.len()], runtime.as_slice());

        for entry in &entries {
            let word = immutable_word(&entry.name, &deployment).unwrap();
            assert_eq!(
                &deployed
                    [runtime.len() + entry.offset..runtime.len() + entry.offset + entry.length],
                &word.as_slice()[32 - entry.length..],
                "{} window",
                entry.name
            );
        }
    }

    #[test]
    fn verify_accepts_the_correct_bake() {
        let deployment = spec();
        let deployed = expected_runtime(&deployment).unwrap();
        assert!(verify_deployed_runtime(&deployed, &deployment).is_ok());
    }

    #[test]
    fn verify_refuses_a_wrong_owner_window() {
        let deployment = spec();
        let impostor = BakeSpec {
            owner: Address::repeat_byte(0x77),
            ..deployment
        };
        let wrong = expected_runtime(&impostor).unwrap();
        let error =
            verify_deployed_runtime(&wrong, &deployment).expect_err("the impostor bake is refused");
        match error {
            RuntimeVerificationError::RegionMismatch { region, .. } => {
                assert_eq!(region, "OWNER_ADDR");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn verify_refuses_swapped_constructor_addresses() {
        let deployment = spec();
        let swapped = BakeSpec {
            constructor_set: ConstructorSet {
                usdc: deployment.constructor_set.usdt,
                usdt: deployment.constructor_set.usdc,
                ..deployment.constructor_set
            },
            ..deployment
        };
        let error = verify_deployed_runtime(&expected_runtime(&swapped).unwrap(), &deployment)
            .expect_err("swapped constructor windows are refused");
        match error {
            RuntimeVerificationError::RegionMismatch { region, .. } => {
                assert!(
                    region == "USDC_ADDR" || region == "USDT_ADDR",
                    "got {region}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn verify_refuses_a_runtime_baked_for_another_executor() {
        let deployment = spec();
        let elsewhere = BakeSpec {
            executor_address: Address::repeat_byte(0x99),
            ..deployment
        };
        let error = verify_deployed_runtime(&expected_runtime(&elsewhere).unwrap(), &deployment)
            .expect_err("another executor's bake is refused");
        match error {
            RuntimeVerificationError::RegionMismatch { region, .. } => {
                assert!(
                    region == "WETH_DELTA_SLOT" || region == "NATIVE_DELTA_SLOT",
                    "got {region}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn verify_refuses_truncated_and_extended_code() {
        let deployment = spec();
        let mut deployed = expected_runtime(&deployment).unwrap();
        deployed.pop();
        assert!(matches!(
            verify_deployed_runtime(&deployed, &deployment),
            Err(RuntimeVerificationError::LengthMismatch { .. })
        ));
        let mut deployed = expected_runtime(&deployment).unwrap();
        deployed.push(0);
        assert!(matches!(
            verify_deployed_runtime(&deployed, &deployment),
            Err(RuntimeVerificationError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn verify_refuses_an_address_holding_no_code() {
        assert!(matches!(
            verify_deployed_runtime(&[], &spec()),
            Err(RuntimeVerificationError::NoCode)
        ));
    }

    #[test]
    fn designated_artifacts_are_self_consistent() {
        assert!(DESIGNATED_BUILD_ID.starts_with(DESIGNATED_RELEASE_ID));
        assert!(DESIGNATED_BUILD_ID.ends_with(&DESIGNATED_TOOLCHAIN_SHA256[..16]));
        assert_eq!(DESIGNATED_TOOLCHAIN_SHA256.len(), 64);
        assert!(hex_bytes(DESIGNATED_RUNTIME_HEX).unwrap().len() > 1000);
        assert_eq!(layout_entries().unwrap().len(), 7);
    }
}
