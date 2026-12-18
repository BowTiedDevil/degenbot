//! The driver's fetch/bootstrap stage: cold-boot resolution of the
//! `POOL`/`POOL_CONFIGURATOR` contract rows from the `ProxyCreated` events,
//! plus the per-run fetch-spec assembly (contract addresses, the
//! scaled-token set, the GHO discount token).

use std::collections::HashMap;

use alloy::primitives::Address;
use degenbot_db::aave::AaveGhoAsset;
use degenbot_db::{AaveUpdaterDb, DbError};
use degenbot_rpc::chain_evidence::{resolve_anchor_at_for_chain, BlockReads};
use degenbot_rpc::provider::{AlloyProvider, LogFetcher};

use crate::aave_fetch::LogIdentityRefusal;

use super::process::ChunkPreparation;
use super::RunError;
use crate::aave_fetch::AaveFetchSpec;
use crate::config_dispatch::{match_proxy_id, ProxyCreationResolution};

/// `POOL`/`POOL_CONFIGURATOR` rows that `build_fetch_spec` requires, the
/// bootstrap pass fetches `ProxyCreated` events from the `POOL_ADDRESS_PROVIDER`
/// over `[from_block, from_block + BOOTSTRAP_WINDOW]` + applies them
/// idempotently. Mainnet lands the bootstrap `ProxyCreated` events at
/// `from_block + 57/+60/+66` (blocks 16291127/16291130/16291136 — `from_block`
/// is the deploy + 1 = 16291071); the 2 000-block window gives ample margin.
/// Non-mainnet markets with a longer deploy→`ProxyCreated` gap may need a
/// larger window (a `BootstrapFailed` error surfaces the miss).
const BOOTSTRAP_WINDOW: u64 = 2_000;

/// Cold-boot the `POOL`/`POOL_CONFIGURATOR` contract rows. On a fresh
/// market, `activate` seeds only the `POOL_ADDRESS_PROVIDER`; `build_fetch_spec`
/// hard-errors without `POOL`/`POOL_CONFIGURATOR`. This pass fetches the
/// `ProxyCreated` events from the `POOL_ADDRESS_PROVIDER` address over the
/// bootstrap window `[from_block, from_block + BOOTSTRAP_WINDOW]`, decodes each
/// via [`match_proxy_id`] (which RPCs the `POOL_REVISION()`/`CONFIGURATOR_REVISION()`
/// on the implementation address), and interns the resolved rows in ONE
/// preparation window through
/// `AavePreparationTx::intern_contract_role` (idempotent — so the chunk loop's
/// later re-encounter of the same `ProxyCreated` events finds the rows instead
/// of duplicating them). The window opens after every resolution's RPC has
/// landed and closes before the completeness re-read, so no transaction spans a
/// chain read and a refusal rolls every bootstrap row back whole. No-op on a
/// warm boot (both rows already present): the first-pass bootstrap that seeds a
/// market's contracts before the chunk loop runs, and it opens no window at all.
///
/// # Errors
///
/// Returns [`RunError::NotBootstrapped`] if the `POOL_ADDRESS_PROVIDER` row is
/// missing (the caller must seed it via `activate`), or [`RunError::BootstrapFailed`]
/// if `POOL`/`POOL_CONFIGURATOR` remain missing after the fetch (e.g. the
/// bootstrap window was too small for a non-mainnet market). The market is the
/// writer's own, so the fence the window holds and the rows it interns cannot
/// name two different markets.
#[expect(clippy::result_large_err)]
pub(super) async fn bootstrap_pool_contracts<W: ChunkPreparation>(
    db: &AaveUpdaterDb<'_>,
    writer: &mut W,
    market_id: i64,
    chain: u64,
    provider: &AlloyProvider,
    fetcher: &LogFetcher,
    from_block: u64,
) -> Result<(), RunError> {
    // 1. Read the current contracts; skip if both bootstrap rows are present.
    let contracts = db.fetch_aave_contracts(market_id)?;
    let has_pool = contracts.iter().any(|c| c.name == "POOL");
    let has_configurator = contracts.iter().any(|c| c.name == "POOL_CONFIGURATOR");
    if has_pool && has_configurator {
        return Ok(()); // warm boot — nothing to do.
    }
    let address_provider = contracts
        .iter()
        .find(|c| c.name == "POOL_ADDRESS_PROVIDER")
        .ok_or(RunError::NotBootstrapped(market_id))?;
    let ap_address = address_provider.address;

    // 2. Fetch the PoolAddressProvider's events over the bootstrap window
    //    (async, no DB lock held across the `.await`). The fetch unions all
    //    address-provider topics; we filter to `ProxyCreated` below.
    let boot_end = from_block.saturating_add(BOOTSTRAP_WINDOW);
    let logs =
        crate::aave_fetch::fetch_address_provider_logs(fetcher, from_block, boot_end, ap_address)
            .await?;

    // 3. Decode + resolve each `ProxyCreated` (async RPC for the revision).
    //    `match_proxy_id` returns `None` for non-POOL/non-POOL_CONFIGURATOR ids
    //    (e.g. the `POOL_DATA_PROVIDER` proxy id) — those are skipped (the chunk
    //    loop's `PoolDataProviderUpdated`/`AddressSet` arms handle them). The
    //    revision read rides a bootstrap-local revision memo (the same
    //    `(implementation, selector, block)`-keyed cache the chunk dispatch
    //    uses — this pass is the pre-chunk phase, so it owns its own
    //    instance; the key's block lane keeps it correct regardless).
    let mut resolutions: Vec<ProxyCreationResolution> = Vec::new();
    let mut revision_memo = crate::config_dispatch::RevisionMemo::new();
    for log in &logs {
        let Some(degenbot_decoders::aave_event_decoder::DecodedAaveEvent::ProxyCreated(ev)) =
            degenbot_decoders::aave_event_decoder::decode_aave_log(log)
        else {
            continue;
        };
        let number = log.block_number.ok_or_else(|| {
            crate::config_dispatch::ConfigDispatchError::DecodeShape(
                "ProxyCreated log missing block number".to_string(),
            )
        })?;
        let anchor = resolve_anchor_at_for_chain(provider, chain, number).await?;
        if log.block_hash != Some(anchor.hash()) {
            return Err(RunError::LogIdentity(LogIdentityRefusal::AnchorMismatch {
                block_number: number,
                block_hash: log.block_hash.unwrap_or_default(),
                anchor_number: anchor.number(),
                anchor_hash: anchor.hash(),
            }));
        }
        if let Some(resolved) = match_proxy_id(
            &mut revision_memo,
            &BlockReads::at(provider, anchor),
            &ev.id,
            &ev.proxy_address,
            &ev.implementation_address,
        )
        .await?
        {
            resolutions.push(resolved);
        }
    }

    // 4. Intern the resolved rows idempotently in ONE preparation window (so a
    //    partial bootstrap either commits all or none). Every resolution has
    //    already paid its RPC, so the window is synchronous end to end and holds
    //    no transaction across a chain read.
    if !resolutions.is_empty() {
        writer
            .prepare(|preparation| {
                for resolution in &resolutions {
                    preparation.intern_contract_role(
                        market_id,
                        &resolution.name,
                        &resolution.address,
                        Some(resolution.revision),
                    )?;
                }
                Ok(())
            })
            .map_err(super::process::preparation_error)?;
    }

    // 5. Re-verify: if either bootstrap row is STILL missing, the window was
    //    too small (or the market isn't mainnet-shaped) → surface the miss.
    let contracts2 = db.fetch_aave_contracts(market_id)?;
    let have_pool = contracts2.iter().any(|c| c.name == "POOL");
    let have_cfg = contracts2.iter().any(|c| c.name == "POOL_CONFIGURATOR");
    if !have_pool || !have_cfg {
        return Err(RunError::BootstrapFailed(market_id));
    }
    Ok(())
}

/// Resolve the [`AaveFetchSpec`] for `market_id`: the `POOL`/
/// `POOL_CONFIGURATOR` / `POOL_ADDRESS_PROVIDER` / `PRICE_ORACLE` contract
/// addresses (from `aave_v3_contracts`), the chain's aToken+vToken addresses, + the GHO
/// asset's stkAAVE address — the contract resolution the bootstrap needs to
/// know which scaled tokens to track.
///
/// Returns `(spec, gho_asset)` — the `gho_asset` is the chain's GHO token row
/// (`None` for non-GHO markets); the orchestrator passes it to the discount
/// pre-pass + `OperationReducer::reduce_transaction`.
#[expect(clippy::result_large_err)]
pub(super) fn build_fetch_spec(
    db: &AaveUpdaterDb<'_>,
    market_id: i64,
    chain_id: i64,
) -> Result<(AaveFetchSpec, Option<AaveGhoAsset>), RunError> {
    let fetch_rows = db.fetch_aave_fetch_spec_rows(market_id, chain_id)?;
    // Index by contract-row name.
    let mut by_name: HashMap<&str, &degenbot_db::rows::AaveV3ContractRow> = HashMap::new();
    for c in fetch_rows.contracts() {
        by_name.insert(c.name.as_str(), c);
    }
    let pool = by_name.get("POOL").ok_or_else(|| {
        RunError::Db(DbError::MissingRow(
            "POOL contract row not found for market {market_id}".to_string(),
        ))
    })?;
    let configurator = by_name.get("POOL_CONFIGURATOR").ok_or_else(|| {
        RunError::Db(DbError::MissingRow(
            "POOL_CONFIGURATOR contract row not found".to_string(),
        ))
    })?;
    let address_provider = by_name.get("POOL_ADDRESS_PROVIDER").ok_or_else(|| {
        RunError::Db(DbError::MissingRow(
            "POOL_ADDRESS_PROVIDER contract row not found".to_string(),
        ))
    })?;
    let oracle_address = by_name.get("PRICE_ORACLE").map(|c| c.address);

    let scaled_token_addresses: Vec<Address> = fetch_rows.scaled_token_addresses().to_vec();

    // The GHO asset (chain-unique) + the stkAAVE address.
    let gho_asset = fetch_rows.gho_asset().cloned();
    let stk_aave_address = match gho_asset
        .as_ref()
        .and_then(|g| g.v_gho_discount_token.as_deref())
    {
        Some(stored) => Some(stored.parse::<Address>().map_err(|error| {
            RunError::Db(DbError::Decode(format!(
                "stored v_gho_discount_token {stored:?} is not an address: {error}"
            )))
        })?),
        None => None,
    };

    let spec = AaveFetchSpec {
        pool_address: pool.address,
        configurator_address: configurator.address,
        address_provider_address: address_provider.address,
        oracle_address,
        scaled_token_addresses,
        stk_aave_address,
    };
    Ok((spec, gho_asset))
}

/// Refresh the four endpoint addresses of `spec` (the `POOL`/
/// `POOL_CONFIGURATOR`/`POOL_ADDRESS_PROVIDER`/`PRICE_ORACLE` rows) from
/// the DB at the START of each chunk. Prior chunks' committed `AddressSet`
/// rotations and `PriceOracleUpdated` applies repoint those rows; the
/// frozen run-start snapshot (`build_fetch_spec`) would fetch every later
/// chunk from the previous endpoint generation. Only tracked rows present in
/// the DB update their field — `PRICE_ORACLE` may legitimately be absent
/// (pre-discovery).
///
/// # Errors
///
/// Propagates the substrate read failure.
#[expect(clippy::result_large_err)]
pub(super) fn refresh_chunk_fetch_spec(
    db: &AaveUpdaterDb<'_>,
    market_id: i64,
    spec: &mut AaveFetchSpec,
) -> Result<(), RunError> {
    for contract in db.fetch_aave_contracts(market_id)? {
        match contract.name.as_str() {
            "POOL" => spec.pool_address = contract.address,
            "POOL_CONFIGURATOR" => spec.configurator_address = contract.address,
            "POOL_ADDRESS_PROVIDER" => spec.address_provider_address = contract.address,
            "PRICE_ORACLE" => spec.oracle_address = Some(contract.address),
            _ => {}
        }
    }
    Ok(())
}
