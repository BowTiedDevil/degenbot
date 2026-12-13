//! Verified, externally discovered pool-registry checkpoints: schema-v1 V3
//! factory registries and schema-v2 V4 PoolManager registries.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use alloy::primitives::{Address, B256};
use degenbot_pools::{v4_pool_id, V4PoolKey, V4_DYNAMIC_FEE_FLAG};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveredPool {
    pub address: Address,
    pub created_block: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveredPoolIdentity {
    V3 {
        address: Address,
        created_block: u64,
    },
    V4 {
        manager: Address,
        pool_id: B256,
        key: V4PoolKey,
        created_block: u64,
    },
}

#[derive(Debug)]
pub struct DiscoveredPoolSet {
    pub target_block: u64,
    pub target_hash: B256,
    pub pools: Vec<DiscoveredPool>,
}

#[derive(Debug)]
pub struct DiscoveredIdentitySet {
    pub target_block: u64,
    pub target_hash: B256,
    pub pools: Vec<DiscoveredPoolIdentity>,
}

/// The replay window a validated manifest states for one manager/factory:
/// `coverage.fromBlock` when the manifest carries it, otherwise the
/// manifest's deployment block. A V4 archive replay derives both its deploy
/// and from blocks from `from_block`, so a replay run never asks the operator
/// for a second deployment input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveredReplayWindow {
    /// The manager deployment block the manifest states.
    pub deployment_block: u64,
    /// The first covered block (`coverage.fromBlock`, or the deployment block).
    pub from_block: u64,
}

#[derive(Debug, Default)]
pub struct DiscoveredPoolSets {
    sets: HashMap<Address, DiscoveredPoolSet>,
    identity_sets: HashMap<Address, Arc<DiscoveredIdentitySet>>,
    replay_windows: HashMap<Address, DiscoveredReplayWindow>,
}

impl DiscoveredPoolSets {
    #[must_use]
    pub fn from_set(factory: Address, set: DiscoveredPoolSet) -> Self {
        let identities = DiscoveredIdentitySet {
            target_block: set.target_block,
            target_hash: set.target_hash,
            pools: set
                .pools
                .iter()
                .map(|pool| DiscoveredPoolIdentity::V3 {
                    address: pool.address,
                    created_block: pool.created_block,
                })
                .collect(),
        };
        let mut sets = HashMap::new();
        sets.insert(factory, set);
        let mut identity_sets = HashMap::new();
        identity_sets.insert(factory, Arc::new(identities));
        Self {
            sets,
            identity_sets,
            replay_windows: HashMap::new(),
        }
    }

    /// Load one manifest and verify every row and the raw JSONL digest before
    /// exposing any discovered identity to a bootstrap.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal for malformed manifests or rows, duplicate pools,
    /// count mismatches, or an invalid registry digest.
    pub fn load_manifest(path: &Path) -> Result<Self, RegistryError> {
        Self::load_manifest_with_cancel(path, &AtomicBool::new(false))
    }

    /// Load a manifest while observing the run's cooperative cancellation flag
    /// at row boundaries. A cancelled load exposes no partial registry.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Cancelled`] when cancellation is observed, or the
    /// same validation failures as [`Self::load_manifest`].
    pub fn load_manifest_with_cancel(
        path: &Path,
        cancel: &AtomicBool,
    ) -> Result<Self, RegistryError> {
        if cancel.load(Ordering::Acquire) {
            return Err(RegistryError::Cancelled);
        }
        let manifest: RawManifest = serde_json::from_slice(&std::fs::read(path)?)?;
        let family = RegistryFamily::from_manifest(&manifest)?;
        let target_hash = hash(&manifest.target_block_hash, "targetBlockHash")?;
        let registry_path = if manifest.registry_path.is_absolute() {
            manifest.registry_path.clone()
        } else {
            path.parent()
                .unwrap_or_else(|| Path::new(""))
                .join(&manifest.registry_path)
        };
        let rows = read_registry_rows(
            BufReader::new(File::open(registry_path)?),
            &manifest,
            &family,
            cancel,
        )?;
        if !manifest.registry_sha256.eq_ignore_ascii_case(&rows.sha256) {
            return Err(RegistryError::Shape(format!(
                "registry SHA-256 mismatch: manifest {}, actual {}",
                manifest.registry_sha256, rows.sha256
            )));
        }
        if rows.events != manifest.event_count || rows.unique != manifest.unique_pool_count {
            return Err(RegistryError::Shape(format!(
                "registry count mismatch: manifest {}/{}, actual {}/{}",
                manifest.event_count, manifest.unique_pool_count, rows.events, rows.unique
            )));
        }
        let coverage_from = match &manifest.coverage {
            Some(coverage) => {
                if coverage.from_block > manifest.target_block {
                    return Err(RegistryError::Shape(format!(
                        "manifest coverage.fromBlock {} is after targetBlock {}",
                        coverage.from_block, manifest.target_block
                    )));
                }
                if let Some(to_block) = coverage.to_block {
                    if to_block != manifest.target_block {
                        return Err(RegistryError::Shape(format!(
                            "manifest coverage.toBlock {to_block} does not match targetBlock {}",
                            manifest.target_block
                        )));
                    }
                }
                coverage.from_block
            }
            None => manifest.deployment_block,
        };
        let mut sets = HashMap::new();
        let mut identity_sets = HashMap::new();
        let mut replay_windows = HashMap::new();
        match family {
            RegistryFamily::V3 { factory } => {
                let pools = rows
                    .pools
                    .iter()
                    .map(|identity| match identity {
                        DiscoveredPoolIdentity::V3 {
                            address,
                            created_block,
                        } => DiscoveredPool {
                            address: *address,
                            created_block: *created_block,
                        },
                        DiscoveredPoolIdentity::V4 { .. } => {
                            unreachable!("V3 manifest produced a V4 identity")
                        }
                    })
                    .collect();
                sets.insert(
                    factory,
                    DiscoveredPoolSet {
                        target_block: manifest.target_block,
                        target_hash,
                        pools,
                    },
                );
                identity_sets.insert(
                    factory,
                    Arc::new(DiscoveredIdentitySet {
                        target_block: manifest.target_block,
                        target_hash,
                        pools: rows.pools,
                    }),
                );
            }
            RegistryFamily::V4 { manager } => {
                identity_sets.insert(
                    manager,
                    Arc::new(DiscoveredIdentitySet {
                        target_block: manifest.target_block,
                        target_hash,
                        pools: rows.pools,
                    }),
                );
                replay_windows.insert(
                    manager,
                    DiscoveredReplayWindow {
                        deployment_block: manifest.deployment_block,
                        from_block: coverage_from,
                    },
                );
            }
        }
        Ok(Self {
            sets,
            identity_sets,
            replay_windows,
        })
    }

    #[must_use]
    pub fn for_factory(&self, factory: Address) -> Option<&DiscoveredPoolSet> {
        self.sets.get(&factory)
    }

    /// Return the closed V3/V4 identities keyed by factory or PoolManager.
    #[must_use]
    pub fn identities_for_factory(&self, factory: Address) -> Option<&DiscoveredIdentitySet> {
        self.identity_sets.get(&factory).map(Arc::as_ref)
    }

    /// Share one loaded set with the bootstrap without cloning its identity vector.
    #[must_use]
    pub(crate) fn shared_identities_for_factory(
        &self,
        factory: Address,
    ) -> Option<Arc<DiscoveredIdentitySet>> {
        self.identity_sets.get(&factory).cloned()
    }

    /// The validated replay window for one factory/PoolManager, when the
    /// manifest that loaded this set stated one (schema-v2 V4 manifests).
    #[must_use]
    pub fn replay_window_for_factory(&self, factory: Address) -> Option<DiscoveredReplayWindow> {
        self.replay_windows.get(&factory).copied()
    }

    /// Every manifest-stated replay window, keyed by PoolManager and sorted
    /// by address so a multi-manager refusal names a stable set.
    #[must_use]
    pub fn v4_replay_windows(&self) -> Vec<(Address, DiscoveredReplayWindow)> {
        let mut windows: Vec<(Address, DiscoveredReplayWindow)> = self
            .replay_windows
            .iter()
            .map(|(manager, window)| (*manager, *window))
            .collect();
        windows.sort_by_key(|(manager, _)| *manager);
        windows
    }

    /// Cheap replay-window compatibility sweep, run BEFORE any sidecar is
    /// opened or scanned: every V4 identity in the manager's set must have
    /// been created at or after the window's first block, identities must be
    /// unique, and tick spacing must be in the V4 domain. A registry that
    /// postdates a pool's creation would otherwise pay a full-history scan
    /// before the verifier's PoolBeforeWindow refusal.
    ///
    /// # Errors
    ///
    /// Returns RegistryError::Shape naming the first offending pool.
    pub fn validate_v4_replay_window(
        &self,
        manager: Address,
        window: DiscoveredReplayWindow,
    ) -> Result<(), RegistryError> {
        let identities = self.identity_sets.get(&manager).ok_or_else(|| {
            RegistryError::Shape(format!(
                "v4 replay window for PoolManager {manager} carries no identity set"
            ))
        })?;
        let mut seen_v4: HashSet<B256> = HashSet::new();
        let mut seen_v3: HashSet<Address> = HashSet::new();
        for identity in &identities.pools {
            match identity {
                DiscoveredPoolIdentity::V4 {
                    pool_id,
                    key,
                    created_block,
                    ..
                } => {
                    if *created_block < window.from_block {
                        return Err(RegistryError::Shape(format!(
                            "pool {pool_id} created at block {created_block} is before the v4 replay window from_block {}",
                            window.from_block
                        )));
                    }
                    if !(1..=32_767).contains(&key.tick_spacing) {
                        return Err(RegistryError::Shape(format!(
                            "pool {pool_id} has invalid V4 tick spacing {} for the replay window",
                            key.tick_spacing
                        )));
                    }
                    if !seen_v4.insert(*pool_id) {
                        return Err(RegistryError::Shape(format!(
                            "duplicate v4 pool identity {pool_id} in the replay registry set"
                        )));
                    }
                }
                DiscoveredPoolIdentity::V3 {
                    address,
                    created_block,
                } => {
                    if *created_block < window.from_block {
                        return Err(RegistryError::Shape(format!(
                            "pool {address} created at block {created_block} is before the v4 replay window from_block {}",
                            window.from_block
                        )));
                    }
                    if !seen_v3.insert(*address) {
                        return Err(RegistryError::Shape(format!(
                            "duplicate pool identity {address} in the replay registry set"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty() && self.identity_sets.is_empty()
    }
}

struct LoadedRows {
    pools: Vec<DiscoveredPoolIdentity>,
    events: usize,
    unique: usize,
    sha256: String,
}

enum RegistryFamily {
    V3 { factory: Address },
    V4 { manager: Address },
}

impl RegistryFamily {
    fn from_manifest(manifest: &RawManifest) -> Result<Self, RegistryError> {
        match manifest.schema_version {
            1 => {
                let factory = manifest.factory.as_deref().ok_or_else(|| {
                    RegistryError::Shape("schema 1 registry requires factory".to_string())
                })?;
                Ok(Self::V3 {
                    factory: address(factory, "factory")?,
                })
            }
            2 => {
                if manifest.family.as_deref() != Some("uniswap_v4") {
                    return Err(RegistryError::Shape(
                        "schema 2 registry requires family uniswap_v4".to_string(),
                    ));
                }
                let manager = manifest.manager.as_deref().ok_or_else(|| {
                    RegistryError::Shape("V4 registry requires manager".to_string())
                })?;
                Ok(Self::V4 {
                    manager: address(manager, "manager")?,
                })
            }
            version => Err(RegistryError::Shape(format!(
                "unsupported registry schema {version}"
            ))),
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
enum UniquePool {
    V3(Address),
    V4(Address, B256),
}

struct ParsedRow {
    identity: DiscoveredPoolIdentity,
    unique: UniquePool,
    created_block: u64,
    label: String,
}

fn read_registry_rows(
    mut reader: BufReader<File>,
    manifest: &RawManifest,
    family: &RegistryFamily,
    cancel: &AtomicBool,
) -> Result<LoadedRows, RegistryError> {
    let mut digest = Sha256::new();
    let mut pools = Vec::with_capacity(manifest.unique_pool_count);
    let mut unique = HashSet::with_capacity(manifest.unique_pool_count);
    let mut line = String::new();
    let mut previous_created = None;
    let mut events = 0usize;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(RegistryError::Cancelled);
        }
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        digest.update(line.as_bytes());
        let row = match family {
            RegistryFamily::V3 { .. } => parse_v3_row(&line)?,
            RegistryFamily::V4 { manager } => parse_v4_row(&line, *manager)?,
        };
        if row.created_block < manifest.deployment_block
            || row.created_block > manifest.target_block
        {
            return Err(RegistryError::Shape(format!(
                "pool {} creation block {} is outside {}..={}",
                row.label, row.created_block, manifest.deployment_block, manifest.target_block
            )));
        }
        if previous_created.is_some_and(|previous| row.created_block < previous) {
            return Err(RegistryError::Shape(
                "registry creation blocks are not ordered".to_string(),
            ));
        }
        previous_created = Some(row.created_block);
        if !unique.insert(row.unique) {
            let event = match family {
                RegistryFamily::V3 { .. } => "PoolCreated",
                RegistryFamily::V4 { .. } => "Initialize",
            };
            return Err(RegistryError::Shape(format!(
                "duplicate {event} row for {}",
                row.label
            )));
        }
        pools.push(row.identity);
        events = events
            .checked_add(1)
            .ok_or_else(|| RegistryError::Shape("registry event count overflow".to_string()))?;
    }
    Ok(LoadedRows {
        pools,
        events,
        unique: unique.len(),
        sha256: alloy::hex::encode(digest.finalize()),
    })
}

fn parse_v3_row(line: &str) -> Result<ParsedRow, RegistryError> {
    let row: RawPoolCreated = serde_json::from_str(line)?;
    let pool = address(&row.pool, "pool")?;
    let token0 = address(&row.token0, "token0")?;
    let token1 = address(&row.token1, "token1")?;
    if token0 >= token1 {
        return Err(RegistryError::Shape(format!(
            "pool {pool} has non-canonical token ordering"
        )));
    }
    if row.fee == 0 || row.tick_spacing <= 0 {
        return Err(RegistryError::Shape(format!(
            "pool {pool} has invalid fee {} or tick spacing {}",
            row.fee, row.tick_spacing
        )));
    }
    let _ = hash(&row.created_block_hash, "createdBlockHash")?;
    let _ = hash(&row.created_tx, "createdTx")?;
    Ok(ParsedRow {
        identity: DiscoveredPoolIdentity::V3 {
            address: pool,
            created_block: row.created_block,
        },
        unique: UniquePool::V3(pool),
        created_block: row.created_block,
        label: pool.to_string(),
    })
}

fn parse_v4_row(line: &str, manager: Address) -> Result<ParsedRow, RegistryError> {
    let row: RawV4Initialize = serde_json::from_str(line)?;
    let row_manager = address(&row.manager, "manager")?;
    if row_manager != manager {
        return Err(RegistryError::Shape(format!(
            "V4 row manager {row_manager} does not match manifest manager {manager}"
        )));
    }
    let pool_id = hash(&row.pool_id, "poolId")?;
    let currency0 = address(&row.currency0, "currency0")?;
    let currency1 = address(&row.currency1, "currency1")?;
    if currency0 >= currency1 {
        return Err(RegistryError::Shape(format!(
            "pool {pool_id} has non-canonical currency ordering"
        )));
    }
    if !(1..=32_767).contains(&row.tick_spacing) {
        return Err(RegistryError::Shape(format!(
            "pool {pool_id} has invalid V4 tick spacing {}",
            row.tick_spacing
        )));
    }
    if row.fee > 1_000_000 && row.fee != V4_DYNAMIC_FEE_FLAG {
        return Err(RegistryError::Shape(format!(
            "pool {pool_id} has invalid V4 fee {}",
            row.fee
        )));
    }
    let key = V4PoolKey {
        currency0,
        currency1,
        fee: row.fee,
        tick_spacing: row.tick_spacing,
        hooks: address(&row.hooks, "hooks")?,
    };
    let expected_pool_id = v4_pool_id(&key);
    if pool_id != expected_pool_id {
        return Err(RegistryError::Shape(format!(
            "pool {pool_id} does not match recomputed PoolKey id {expected_pool_id}"
        )));
    }
    let _ = hash(&row.created_block_hash, "createdBlockHash")?;
    let _ = hash(&row.created_tx, "createdTx")?;
    let _ = row.log_index;
    Ok(ParsedRow {
        identity: DiscoveredPoolIdentity::V4 {
            manager,
            pool_id,
            key,
            created_block: row.created_block,
        },
        unique: UniquePool::V4(manager, pool_id),
        created_block: row.created_block,
        label: pool_id.to_string(),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("registry load cancelled")]
    Cancelled,
    #[error("registry I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("registry JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("registry shape: {0}")]
    Shape(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCoverage {
    from_block: u64,
    to_block: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawManifest {
    schema_version: u64,
    factory: Option<String>,
    family: Option<String>,
    manager: Option<String>,
    deployment_block: u64,
    target_block: u64,
    target_block_hash: String,
    event_count: usize,
    unique_pool_count: usize,
    registry_path: PathBuf,
    registry_sha256: String,
    coverage: Option<RawCoverage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPoolCreated {
    pool: String,
    token0: String,
    token1: String,
    fee: u32,
    tick_spacing: i32,
    created_block: u64,
    created_block_hash: String,
    created_tx: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawV4Initialize {
    manager: String,
    pool_id: String,
    currency0: String,
    currency1: String,
    fee: u32,
    tick_spacing: i32,
    hooks: String,
    created_block: u64,
    created_block_hash: String,
    created_tx: String,
    log_index: u64,
}

fn address(value: &str, field: &str) -> Result<Address, RegistryError> {
    value
        .parse()
        .map_err(|_| RegistryError::Shape(format!("{field} is not an address: {value}")))
}

fn hash(value: &str, field: &str) -> Result<B256, RegistryError> {
    value
        .parse()
        .map_err(|_| RegistryError::Shape(format!("{field} is not a 32-byte hash: {value}")))
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    const FACTORY: Address = Address::repeat_byte(0x33);
    const TARGET_HASH: &str = "0x0505050505050505050505050505050505050505050505050505050505050505";
    const DIGEST: &str = "efc511ef17f4f28e2c136026428e03d0f9842ec4e52b649c4b80e52f280bee89";
    const ROWS: &str = concat!(
        "{\"pool\":\"0x1111111111111111111111111111111111111111\",\"token0\":\"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"token1\":\"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"fee\":500,\"tickSpacing\":10,\"createdBlock\":100,\"createdBlockHash\":\"0x0101010101010101010101010101010101010101010101010101010101010101\",\"createdTx\":\"0x0202020202020202020202020202020202020202020202020202020202020202\",\"logIndex\":0}\n",
        "{\"pool\":\"0x2222222222222222222222222222222222222222\",\"token0\":\"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"token1\":\"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"fee\":3000,\"tickSpacing\":60,\"createdBlock\":101,\"createdBlockHash\":\"0x0303030303030303030303030303030303030303030303030303030303030303\",\"createdTx\":\"0x0404040404040404040404040404040404040404040404040404040404040404\",\"logIndex\":0}\n"
    );

    fn manifest(registry: &Path) -> serde_json::Value {
        json!({
            "schemaVersion": 1,
            "factory": FACTORY.to_string(),
            "deploymentBlock": 1,
            "targetBlock": 101,
            "targetBlockHash": TARGET_HASH,
            "rangeCount": 1,
            "eventCount": 2,
            "uniquePoolCount": 2,
            "registryPath": registry,
            "registrySha256": DIGEST,
        })
    }

    const MANAGER: Address = Address::repeat_byte(0x44);

    fn v4_row(key: &V4PoolKey, created_block: u64, log_index: u64) -> serde_json::Value {
        json!({
            "manager": MANAGER.to_string(),
            "poolId": v4_pool_id(key).to_string(),
            "currency0": key.currency0.to_string(),
            "currency1": key.currency1.to_string(),
            "fee": key.fee,
            "tickSpacing": key.tick_spacing,
            "hooks": key.hooks.to_string(),
            "createdBlock": created_block,
            "createdBlockHash": B256::repeat_byte(0x11).to_string(),
            "createdTx": B256::repeat_byte(0x22).to_string(),
            "logIndex": log_index,
        })
    }

    fn encode_rows(rows: &[serde_json::Value]) -> String {
        rows.iter().fold(String::new(), |mut encoded, row| {
            encoded.push_str(&serde_json::to_string(row).expect("serialize registry row"));
            encoded.push('\n');
            encoded
        })
    }

    fn write_v4_fixture(
        dir: &Path,
        rows: &[serde_json::Value],
        adjust_manifest: impl FnOnce(&mut serde_json::Value),
    ) -> PathBuf {
        let encoded = encode_rows(rows);
        let registry = dir.join("v4-pools.jsonl");
        std::fs::write(&registry, &encoded).expect("write V4 registry rows");
        let mut manifest = json!({
            "schemaVersion": 2,
            "family": "uniswap_v4",
            "manager": MANAGER.to_string(),
            "deploymentBlock": 1,
            "targetBlock": 102,
            "targetBlockHash": TARGET_HASH,
            "rangeCount": 1,
            "eventCount": rows.len(),
            "uniquePoolCount": rows.len(),
            "registryPath": registry,
            "registrySha256": alloy::hex::encode(Sha256::digest(encoded.as_bytes())),
        });
        adjust_manifest(&mut manifest);
        let manifest_path = dir.join("v4-manifest.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_vec(&manifest).expect("serialize V4 manifest"),
        )
        .expect("write V4 manifest");
        manifest_path
    }

    #[test]
    fn v4_checkpoint_retains_native_dynamic_and_hooked_identities() {
        let native = V4PoolKey {
            currency0: Address::ZERO,
            currency1: Address::repeat_byte(0xbb),
            fee: 0,
            tick_spacing: 1,
            hooks: Address::ZERO,
        };
        let dynamic = V4PoolKey {
            currency0: Address::repeat_byte(0xaa),
            currency1: Address::repeat_byte(0xbb),
            fee: V4_DYNAMIC_FEE_FLAG,
            tick_spacing: 60,
            hooks: Address::ZERO,
        };
        let hooked = V4PoolKey {
            currency0: Address::repeat_byte(0xcc),
            currency1: Address::repeat_byte(0xdd),
            fee: 1_000_000,
            tick_spacing: 32_767,
            hooks: Address::repeat_byte(0x44),
        };
        let rows = vec![
            v4_row(&native, 100, 0),
            v4_row(&dynamic, 101, 1),
            v4_row(&hooked, 102, 2),
        ];
        let dir = tempfile::tempdir().expect("temporary V4 registry directory");
        let manifest = write_v4_fixture(dir.path(), &rows, |_| {});

        let sets = DiscoveredPoolSets::load_manifest(&manifest).expect("load V4 registry");
        assert!(sets.for_factory(MANAGER).is_none());
        let set = sets
            .identities_for_factory(MANAGER)
            .expect("manager-keyed V4 identities");
        assert_eq!(set.target_block, 102);
        assert_eq!(
            set.pools,
            vec![
                DiscoveredPoolIdentity::V4 {
                    manager: MANAGER,
                    pool_id: v4_pool_id(&native),
                    key: native,
                    created_block: 100,
                },
                DiscoveredPoolIdentity::V4 {
                    manager: MANAGER,
                    pool_id: v4_pool_id(&dynamic),
                    key: dynamic,
                    created_block: 101,
                },
                DiscoveredPoolIdentity::V4 {
                    manager: MANAGER,
                    pool_id: v4_pool_id(&hooked),
                    key: hooked,
                    created_block: 102,
                },
            ]
        );
    }

    #[test]
    fn v4_manifest_coverage_from_block_is_preserved_and_validated() {
        let dir = tempfile::tempdir().expect("temporary V4 coverage directory");
        let rows = vec![v4_row(&valid_v4_key(), 100, 0)];
        let manifest = write_v4_fixture(dir.path(), &rows, |manifest| {
            manifest["coverage"] = json!({"fromBlock": 42, "toBlock": 102});
        });
        let sets = DiscoveredPoolSets::load_manifest(&manifest).expect("load V4 registry");
        assert_eq!(
            sets.replay_window_for_factory(MANAGER),
            Some(DiscoveredReplayWindow {
                deployment_block: 1,
                from_block: 42,
            })
        );
        assert_eq!(
            sets.v4_replay_windows(),
            vec![(
                MANAGER,
                DiscoveredReplayWindow {
                    deployment_block: 1,
                    from_block: 42,
                }
            )]
        );
        // Without a coverage object the deployment block is the window start.
        let manifest = write_v4_fixture(dir.path(), &rows, |_| {});
        let sets = DiscoveredPoolSets::load_manifest(&manifest).expect("load V4 registry");
        assert_eq!(
            sets.replay_window_for_factory(MANAGER)
                .map(|window| window.from_block),
            Some(1)
        );
        assert_v4_rejected(
            rows.clone(),
            |manifest| manifest["coverage"] = json!({"fromBlock": 103}),
            "coverage.fromBlock",
        );
        assert_v4_rejected(
            rows,
            |manifest| manifest["coverage"] = json!({"fromBlock": 1, "toBlock": 101}),
            "coverage.toBlock",
        );
    }

    fn valid_v4_key() -> V4PoolKey {
        V4PoolKey {
            currency0: Address::repeat_byte(0xaa),
            currency1: Address::repeat_byte(0xbb),
            fee: 3_000,
            tick_spacing: 60,
            hooks: Address::ZERO,
        }
    }

    fn assert_v4_rejected(
        rows: Vec<serde_json::Value>,
        adjust_manifest: impl FnOnce(&mut serde_json::Value),
        expected: &str,
    ) {
        let dir = tempfile::tempdir().expect("temporary invalid V4 registry directory");
        let manifest = write_v4_fixture(dir.path(), &rows, adjust_manifest);
        let error = DiscoveredPoolSets::load_manifest(&manifest)
            .expect_err("invalid V4 registry must be rejected");
        let message = error.to_string();
        assert!(
            message.contains(expected),
            "expected error containing {expected:?}, got {message:?}"
        );
    }

    #[test]
    fn v4_rejects_malformed_pool_keys_and_rows() {
        let key = valid_v4_key();
        let cases = [
            (
                "currency0",
                json!(Address::repeat_byte(0xcc).to_string()),
                "non-canonical currency ordering",
            ),
            (
                "currency1",
                json!(Address::repeat_byte(0xaa).to_string()),
                "non-canonical currency ordering",
            ),
            ("tickSpacing", json!(0), "invalid V4 tick spacing"),
            ("tickSpacing", json!(32_768), "invalid V4 tick spacing"),
            ("fee", json!(1_000_001), "invalid V4 fee"),
            ("fee", json!(V4_DYNAMIC_FEE_FLAG + 1), "invalid V4 fee"),
            (
                "manager",
                json!(Address::repeat_byte(0x55).to_string()),
                "does not match manifest manager",
            ),
            ("hooks", json!("not-an-address"), "hooks is not an address"),
            (
                "createdBlockHash",
                json!("not-a-hash"),
                "createdBlockHash is not a 32-byte hash",
            ),
            (
                "createdTx",
                json!("not-a-hash"),
                "createdTx is not a 32-byte hash",
            ),
        ];
        for (field, value, expected) in cases {
            let mut row = v4_row(&key, 100, 0);
            row[field] = value;
            assert_v4_rejected(vec![row], |_| {}, expected);
        }

        let mut missing_log_index = v4_row(&key, 100, 0);
        missing_log_index
            .as_object_mut()
            .expect("V4 row object")
            .remove("logIndex");
        assert_v4_rejected(vec![missing_log_index], |_| {}, "missing field `logIndex`");
        assert_v4_rejected(vec![json!(42)], |_| {}, "invalid type");
    }

    #[test]
    fn v4_rejects_pool_id_hash_mismatch() {
        let mut row = v4_row(&valid_v4_key(), 100, 0);
        row["poolId"] = json!(B256::repeat_byte(0x99).to_string());
        assert_v4_rejected(vec![row], |_| {}, "does not match recomputed PoolKey id");
    }

    #[test]
    fn v4_rejects_duplicate_and_out_of_order_rows() {
        let key = valid_v4_key();
        let row = v4_row(&key, 100, 0);
        assert_v4_rejected(vec![row.clone(), row], |_| {}, "duplicate Initialize row");

        let other = V4PoolKey {
            fee: 500,
            ..valid_v4_key()
        };
        assert_v4_rejected(
            vec![v4_row(&key, 101, 0), v4_row(&other, 100, 1)],
            |_| {},
            "registry creation blocks are not ordered",
        );
        assert_v4_rejected(
            vec![v4_row(&key, 103, 0)],
            |_| {},
            "creation block 103 is outside 1..=102",
        );
    }

    #[test]
    fn v4_rejects_manifest_family_count_hash_and_digest_mismatches() {
        let row = v4_row(&valid_v4_key(), 100, 0);
        assert_v4_rejected(
            vec![row.clone()],
            |manifest| manifest["family"] = json!("uniswap_v3"),
            "requires family uniswap_v4",
        );
        assert_v4_rejected(
            vec![row.clone()],
            |manifest| manifest["eventCount"] = json!(2),
            "registry count mismatch",
        );
        assert_v4_rejected(
            vec![row.clone()],
            |manifest| manifest["uniquePoolCount"] = json!(2),
            "registry count mismatch",
        );
        assert_v4_rejected(
            vec![row.clone()],
            |manifest| manifest["targetBlockHash"] = json!("not-a-hash"),
            "targetBlockHash is not a 32-byte hash",
        );
        assert_v4_rejected(
            vec![row],
            |manifest| manifest["registrySha256"] = json!(B256::ZERO.to_string()),
            "registry SHA-256 mismatch",
        );
    }

    #[test]
    fn replay_window_sweep_refuses_pre_window_duplicate_and_bad_spacing_pools() {
        fn sets_with(pools: Vec<DiscoveredPoolIdentity>) -> DiscoveredPoolSets {
            let mut identity_sets = HashMap::new();
            identity_sets.insert(
                MANAGER,
                Arc::new(DiscoveredIdentitySet {
                    target_block: 200,
                    target_hash: B256::repeat_byte(0x05),
                    pools,
                }),
            );
            DiscoveredPoolSets {
                sets: HashMap::new(),
                identity_sets,
                replay_windows: HashMap::new(),
            }
        }
        let window = DiscoveredReplayWindow {
            deployment_block: 1,
            from_block: 100,
        };
        let key = valid_v4_key();
        let valid = DiscoveredPoolIdentity::V4 {
            manager: MANAGER,
            pool_id: v4_pool_id(&key),
            key: key.clone(),
            created_block: 100,
        };
        assert!(sets_with(vec![valid.clone()])
            .validate_v4_replay_window(MANAGER, window)
            .is_ok());
        let pre_window = DiscoveredPoolIdentity::V4 {
            manager: MANAGER,
            pool_id: v4_pool_id(&key),
            key: key.clone(),
            created_block: 99,
        };
        let err = sets_with(vec![pre_window])
            .validate_v4_replay_window(MANAGER, window)
            .expect_err("a pool created before the window refuses before any scan");
        assert!(
            err.to_string().contains("before the v4 replay window"),
            "{err}"
        );
        let err = sets_with(vec![valid.clone(), valid.clone()])
            .validate_v4_replay_window(MANAGER, window)
            .expect_err("a duplicate identity refuses before any scan");
        assert!(err.to_string().contains("duplicate"), "{err}");
        let bad_key = V4PoolKey {
            tick_spacing: 0,
            ..valid_v4_key()
        };
        let bad_spacing = DiscoveredPoolIdentity::V4 {
            manager: MANAGER,
            pool_id: v4_pool_id(&bad_key),
            key: bad_key,
            created_block: 100,
        };
        let err = sets_with(vec![bad_spacing])
            .validate_v4_replay_window(MANAGER, window)
            .expect_err("out-of-domain spacing refuses before any scan");
        assert!(err.to_string().contains("tick spacing"), "{err}");
    }

    #[test]
    fn v4_cancellation_exposes_no_partial_registry() {
        let dir = tempfile::tempdir().expect("temporary cancelled V4 registry directory");
        let manifest = write_v4_fixture(dir.path(), &[v4_row(&valid_v4_key(), 100, 0)], |_| {});
        let error =
            DiscoveredPoolSets::load_manifest_with_cancel(&manifest, &AtomicBool::new(true))
                .expect_err("cancelled V4 load");
        assert!(matches!(error, RegistryError::Cancelled));
    }

    #[test]
    fn a_complete_checkpoint_loads_verified_discovered_pools() {
        let dir = tempfile::tempdir().expect("temporary registry directory");
        let registry = dir.path().join("pools.jsonl");
        std::fs::write(&registry, ROWS).expect("write registry rows");
        let manifest_path = dir.path().join("manifest.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_vec(&manifest(&registry)).expect("serialize manifest"),
        )
        .expect("write manifest");

        let sets = DiscoveredPoolSets::load_manifest(&manifest_path).expect("load registry");
        let set = &sets.sets[&FACTORY];
        assert_eq!(set.target_block, 101);
        assert_eq!(
            set.target_hash,
            TARGET_HASH.parse::<B256>().expect("valid target hash")
        );
        assert_eq!(
            set.pools,
            vec![
                DiscoveredPool {
                    address: Address::repeat_byte(0x11),
                    created_block: 100
                },
                DiscoveredPool {
                    address: Address::repeat_byte(0x22),
                    created_block: 101
                },
            ]
        );
        assert_eq!(
            sets.identities_for_factory(FACTORY)
                .expect("V3 closed identity view")
                .pools,
            vec![
                DiscoveredPoolIdentity::V3 {
                    address: Address::repeat_byte(0x11),
                    created_block: 100,
                },
                DiscoveredPoolIdentity::V3 {
                    address: Address::repeat_byte(0x22),
                    created_block: 101,
                },
            ]
        );
    }

    #[test]
    fn cancellation_exposes_no_partial_registry() {
        let cancel = AtomicBool::new(true);
        let error = DiscoveredPoolSets::load_manifest_with_cancel(
            Path::new("not-read-after-cancellation.json"),
            &cancel,
        )
        .expect_err("a cancelled load stops before reading the manifest");
        assert!(matches!(error, RegistryError::Cancelled));
    }
}
