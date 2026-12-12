//! Verified, externally discovered pool-registry checkpoints.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use alloy::primitives::{Address, B256};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveredPool {
    pub address: Address,
    pub created_block: u64,
}

#[derive(Debug)]
pub struct DiscoveredPoolSet {
    pub target_block: u64,
    pub target_hash: B256,
    pub pools: Vec<DiscoveredPool>,
}

#[derive(Debug, Default)]
pub struct DiscoveredPoolSets {
    sets: HashMap<Address, DiscoveredPoolSet>,
}

impl DiscoveredPoolSets {
    #[must_use]
    pub fn from_set(factory: Address, set: DiscoveredPoolSet) -> Self {
        let mut sets = HashMap::new();
        sets.insert(factory, set);
        Self { sets }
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
        if manifest.schema_version != 1 {
            return Err(RegistryError::Shape(format!(
                "unsupported registry schema {}",
                manifest.schema_version
            )));
        }
        let factory = address(&manifest.factory, "factory")?;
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
        let pools = rows.pools;
        let mut sets = HashMap::new();
        sets.insert(
            factory,
            DiscoveredPoolSet {
                target_block: manifest.target_block,
                target_hash,
                pools,
            },
        );
        Ok(Self { sets })
    }

    #[must_use]
    pub fn for_factory(&self, factory: Address) -> Option<&DiscoveredPoolSet> {
        self.sets.get(&factory)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

struct LoadedRows {
    pools: Vec<DiscoveredPool>,
    events: usize,
    unique: usize,
    sha256: String,
}

fn read_registry_rows(
    mut reader: BufReader<File>,
    manifest: &RawManifest,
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
        let row: RawPoolCreated = serde_json::from_str(&line)?;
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
        if row.created_block < manifest.deployment_block
            || row.created_block > manifest.target_block
        {
            return Err(RegistryError::Shape(format!(
                "pool {pool} creation block {} is outside {}..={}",
                row.created_block, manifest.deployment_block, manifest.target_block
            )));
        }
        if previous_created.is_some_and(|previous| row.created_block < previous) {
            return Err(RegistryError::Shape(
                "registry creation blocks are not ordered".to_string(),
            ));
        }
        previous_created = Some(row.created_block);
        let _ = hash(&row.created_block_hash, "createdBlockHash")?;
        let _ = hash(&row.created_tx, "createdTx")?;
        if !unique.insert(pool) {
            return Err(RegistryError::Shape(format!(
                "duplicate PoolCreated row for {pool}"
            )));
        }
        pools.push(DiscoveredPool {
            address: pool,
            created_block: row.created_block,
        });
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
struct RawManifest {
    schema_version: u64,
    factory: String,
    deployment_block: u64,
    target_block: u64,
    target_block_hash: String,
    event_count: usize,
    unique_pool_count: usize,
    registry_path: PathBuf,
    registry_sha256: String,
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
