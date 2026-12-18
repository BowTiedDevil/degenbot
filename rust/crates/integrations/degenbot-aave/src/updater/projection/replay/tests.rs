#![expect(clippy::unwrap_used, clippy::panic)]

use alloy::primitives::{B256, I256, U256};
use degenbot_core::canonical_head::{ChainAnchor, LogRef, TxRef};
use degenbot_db::ScaledTokenPosition;

use super::*;
use crate::projection::{
    ContractRole, GenerationEntity, GenerationRef, PositionSubject, DELTA_ENCODING_VERSION,
};

fn anchor(number: u64) -> ChainAnchor {
    ChainAnchor::new(
        1,
        number,
        B256::from(U256::from(number)),
        B256::from(U256::from(number - 1)),
    )
    .unwrap()
}

fn source_at(block: u64, log_index: u64) -> LogRef {
    let tx = TxRef::new(anchor(block), B256::repeat_byte(0x33), 2).unwrap();
    LogRef::new(tx, log_index)
}

fn delta_at(
    log_index: u64,
    generation: Option<GenerationRef>,
    effect: DeltaEffect,
) -> CanonicalDelta {
    CanonicalDelta::new(source_at(100, log_index), generation, effect)
}

fn row(frame: ChainAnchor, encoding: &str) -> ContinuousDeltaRow<'_> {
    ContinuousDeltaRow {
        market_id: 1,
        frame,
        encoding_version: DELTA_ENCODING_VERSION,
        encoding,
    }
}

fn round_trips(delta: &CanonicalDelta) {
    let encoding = delta.encode();
    let decoded = CanonicalDelta::decode_continuous(&row(anchor(100), &encoding))
        .unwrap_or_else(|error| panic!("{encoding:?} decodes: {error}"));
    assert_eq!(&decoded, delta, "the decoded delta is the encoded one");
    assert_eq!(
        decoded.encode(),
        encoding,
        "the decoding re-encodes byte-for-byte"
    );
}

fn configuration(effect: ConfigurationEffect) -> CanonicalDelta {
    let source = source_at(100, 7);
    let generation = effect.generation(1, source).unwrap();
    delta_at(7, generation, DeltaEffect::Configuration(effect))
}

fn subject(position: ScaledTokenPosition, position_id: i64) -> PositionSubject {
    PositionSubject {
        position,
        position_id,
    }
}

#[test]
fn every_generation_bearing_and_generation_free_delta_round_trips() {
    round_trips(&delta_at(
        1,
        Some(GenerationRef::new(
            GenerationEntity::ScaledToken {
                asset_id: 2,
                position: ScaledTokenPosition::Collateral,
            },
            3,
        )),
        DeltaEffect::ScaledBalance {
            subject: subject(ScaledTokenPosition::Collateral, 9),
            balance_delta: I256::try_from(-5_i64).unwrap(),
            index: U256::from(7_u64),
        },
    ));
    round_trips(&delta_at(
        2,
        Some(GenerationRef::seed(GenerationEntity::DiscountToken {
            chain_id: 1,
        })),
        DeltaEffect::ScaledTransfer {
            from: subject(ScaledTokenPosition::Collateral, 9),
            to: Some(subject(ScaledTokenPosition::Collateral, 10)),
            scaled_amount: U256::from(11_u64),
            index: U256::from(12_u64),
        },
    ));
    round_trips(&delta_at(
        3,
        None,
        DeltaEffect::ScaledTransfer {
            from: subject(ScaledTokenPosition::Collateral, 9),
            to: None,
            scaled_amount: U256::from(11_u64),
            index: U256::from(12_u64),
        },
    ));
    round_trips(&delta_at(
        4,
        None,
        DeltaEffect::DebtPositionReset {
            position_id: 4,
            index: U256::from(8_u64),
        },
    ));
    round_trips(&delta_at(
        5,
        None,
        DeltaEffect::GhoRefreshDiscount { position_id: 4 },
    ));
    round_trips(&delta_at(
        6,
        None,
        DeltaEffect::StkAaveBalanceObserved {
            user_id: 3,
            balance: U256::from(20_u64),
        },
    ));
    round_trips(&delta_at(
        7,
        None,
        DeltaEffect::GhoDiscountRefreshed {
            user_id: 3,
            gho_discount: 500,
        },
    ));
}

#[test]
#[expect(clippy::too_many_lines)]
fn every_configuration_effect_round_trips_with_the_generation_it_activates() {
    let effects = vec![
        ConfigurationEffect::CollateralConfigurationChanged {
            asset_id: 1,
            config_bitmap: U256::from(9_u64),
        },
        ConfigurationEffect::EModeCategoryAdded {
            market_id: 1,
            category_id: 2,
            ltv: 3,
            liquidation_threshold: 4,
            liquidation_bonus: 5,
            price_source: Some("0xaaa".to_string()),
            label: "stablecoins".to_string(),
        },
        ConfigurationEffect::EModeAssetCategoryChanged {
            asset_id: 1,
            new_category_id: 2,
        },
        ConfigurationEffect::AssetCollateralInEModeChanged {
            asset_id: 1,
            category_id: 2,
            is_collateral: true,
        },
        ConfigurationEffect::ReserveUsedAsCollateral {
            user_id: 1,
            asset_id: 2,
            enabled: false,
        },
        ConfigurationEffect::UserEModeSet {
            user_id: 1,
            e_mode: 2,
        },
        ConfigurationEffect::PriceOracleUpdated {
            market_id: 1,
            new_oracle_address: "0xbbb".to_string(),
        },
        ConfigurationEffect::AssetSourceUpdated {
            asset_id: 1,
            source_address: "0xccc".to_string(),
        },
        ConfigurationEffect::ReserveDataUpdated {
            asset_id: 1,
            liquidity_rate: U256::from(1_u64),
            variable_borrow_rate: U256::from(2_u64),
            liquidity_index: U256::from(3_u64),
            variable_borrow_index: U256::from(4_u64),
            block_number: 100,
        },
        ConfigurationEffect::ReserveInitialized {
            market_id: 1,
            underlying_asset_id: 1,
            a_token_id: 2,
            a_token_revision: 3,
            v_token_id: 4,
            v_token_revision: 5,
            price_source: None,
            gho_link_token_id: Some(6),
        },
        ConfigurationEffect::GhoDiscountPercentUpdated {
            user_id: 1,
            new_discount_percent: 500,
        },
        ConfigurationEffect::GhoDiscountRateStrategyUpdated {
            gho_token_id: 1,
            new_strategy: None,
        },
        ConfigurationEffect::GhoDiscountTokenUpdated {
            gho_token_id: 1,
            new_discount_token: Some("0xddd".to_string()),
        },
        ConfigurationEffect::StkAaveTransfer {
            from_user_id: Some(1),
            to_user_id: None,
            amount: U256::from(10_u64),
        },
        ConfigurationEffect::RewardsClaimed {
            user_id: 1,
            reward_token_id: 2,
            claimer_id: 3,
            claimed_amount: U256::from(4_u64),
        },
        ConfigurationEffect::Upgraded {
            asset_id: 1,
            market_id: 1,
            is_a_token: false,
            new_revision: 4,
            deprecated_gho_token_id: Some(2),
        },
        ConfigurationEffect::ContractRevisionUpdated {
            market_id: 1,
            contract_name: "POOL".to_string(),
            new_revision: 2,
        },
        ConfigurationEffect::PoolDataProviderUpdated {
            market_id: 1,
            old_address: None,
            new_address: "0xeee".to_string(),
        },
        ConfigurationEffect::ContractInserted {
            market_id: 1,
            name: "PRICE_ORACLE".to_string(),
            address: "0xfff".to_string(),
            revision: Some(1),
        },
        ConfigurationEffect::ContractAddressChanged {
            market_id: 1,
            name: "POOL".to_string(),
            old_address: "0x111".to_string(),
            new_address: "0x222".to_string(),
        },
    ];
    for effect in effects {
        round_trips(&configuration(effect));
    }
    assert_eq!(
        configuration(ConfigurationEffect::ContractRevisionUpdated {
            market_id: 1,
            contract_name: "POOL".to_string(),
            new_revision: 2,
        })
        .generation()
        .map(|generation| generation.entity()),
        Some(GenerationEntity::Contract {
            market_id: 1,
            role: ContractRole::Pool,
        }),
        "the configuration family is exercised with its activated generation"
    );
}

#[test]
fn a_delta_naming_another_block_than_its_frame_is_refused() {
    let delta = delta_at(1, None, DeltaEffect::GhoRefreshDiscount { position_id: 1 });
    let encoding = delta.encode();
    let error = CanonicalDelta::decode_continuous(&row(anchor(101), &encoding)).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaSource { .. }),
        "{error:?}"
    );
}

#[test]
fn a_malformed_generation_is_refused() {
    let delta = delta_at(1, None, DeltaEffect::GhoRefreshDiscount { position_id: 1 });
    let encoding = delta.encode().replace("generation none", "generation wat");
    let error = CanonicalDelta::decode_continuous(&row(anchor(100), &encoding)).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaEncoding { .. }),
        "{error:?}"
    );
}

#[test]
fn a_generation_activated_outside_the_retained_frame_is_refused() {
    let other = source_at(99, 1);
    let delta = delta_at(
        1,
        Some(GenerationRef::activated_at(
            GenerationEntity::Contract {
                market_id: 1,
                role: ContractRole::Pool,
            },
            Some(2),
            other,
        )),
        DeltaEffect::Configuration(ConfigurationEffect::ContractRevisionUpdated {
            market_id: 1,
            contract_name: "POOL".to_string(),
            new_revision: 2,
        }),
    );
    let encoding = delta.encode();
    let error = CanonicalDelta::decode_continuous(&row(anchor(100), &encoding)).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaGeneration { .. }),
        "{error:?}"
    );
}

#[test]
fn a_foreign_market_or_version_is_refused() {
    let delta = configuration(ConfigurationEffect::ContractRevisionUpdated {
        market_id: 1,
        contract_name: "POOL".to_string(),
        new_revision: 2,
    });
    let encoding = delta.encode();
    let mut wrong_market = row(anchor(100), &encoding);
    wrong_market.market_id = 2;
    let error = CanonicalDelta::decode_continuous(&wrong_market).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaMarket { .. }),
        "{error:?}"
    );

    let mut wrong_version = row(anchor(100), &encoding);
    wrong_version.encoding_version = "aave.canonical-delta/v1";
    let error = CanonicalDelta::decode_continuous(&wrong_version).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaEncodingVersion { .. }),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("aave.canonical-delta/v1"),
        "the refusal names the retired vocabulary it will never replay: {error}"
    );
}

#[test]
fn a_market_less_effect_is_explicitly_not_applicable() {
    // A market-less effect states no market to verify; the classification is
    // explicit, not a catch-all fallthrough.
    assert_eq!(
        super::effect_market(&DeltaEffect::GhoRefreshDiscount { position_id: 1 }),
        super::EffectMarket::NotApplicable
    );
    assert!(super::require_market(&DeltaEffect::GhoRefreshDiscount { position_id: 1 }, 2).is_ok());
    assert_eq!(
        super::effect_market(&DeltaEffect::Configuration(
            ConfigurationEffect::ContractRevisionUpdated {
                market_id: 7,
                contract_name: "POOL".to_string(),
                new_revision: 2,
            }
        )),
        super::EffectMarket::Stated(7)
    );
}

#[test]
fn a_malformed_position_is_refused() {
    let delta = delta_at(1, None, DeltaEffect::GhoRefreshDiscount { position_id: 1 });
    let encoding = delta.encode().replacen("1/100/", "1/100/zz", 1);
    let error = CanonicalDelta::decode_continuous(&row(anchor(100), &encoding)).unwrap_err();
    assert!(
        matches!(error, ProjectionError::DeltaEncoding { .. }),
        "{error:?}"
    );
}
