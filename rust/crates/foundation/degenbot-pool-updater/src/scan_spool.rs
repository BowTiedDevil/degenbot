//! Per-scan ephemeral spool and streaming-window continuity checks (ADR-119
//! W7/W8).
//!
//! A coordinator scan window streams bounded RPC chunks into a `ScanSpool`
//! whose in-memory batch is fixed. Overflow records are appended to a
//! connection-local temporary directory outside the main schema; the directory
//! is removed on drop and stale directories for the same exchange are cleaned
//! when the next scan acquires its spool. The commit fold reads one touched
//! pool's records at a time, so a dense window never retains every pool's full
//! map or event batch in memory.
//!
//! [`WindowStream`] validates every subchunk's continuity envelope within one
//! commit window (ascending block range, parent-hash linkage, sorted logs and
//! the final through hash) before any spooled record may commit.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use alloy::primitives::{Address, B256, I256};
use degenbot_db::sync::BlockCoordinate;
use degenbot_math::concentrated_liquidity::liquidity_map::{
    ChainPosition, LiquidityDelta, MovementKind,
};
use degenbot_rpc::provider::{LogChunk, LogChunkBlockLink};

use crate::coordinator::AdapterError;

static SPOOL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Spool directories currently open in this process. Stale cleanup skips these
/// so another connection in the same process (tests run exchanges in parallel)
/// cannot delete a live scan's overflow while the single-writer fence excludes
/// concurrent producers for one exchange in production.
fn active_spool_dirs() -> &'static Mutex<BTreeSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Whether a spool directory entry belongs to another live process. A crashed
/// process's stale directory is removable; a live peer's active scan is not.
fn owned_by_live_other_process(name: &str) -> bool {
    let Some(rest) = name.split("-pid").nth(1) else {
        return false;
    };
    let Some(pid) = rest
        .split("-seq")
        .next()
        .and_then(|text| text.parse::<u32>().ok())
    else {
        return false;
    };
    if pid == std::process::id() {
        return false;
    }
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Default number of records kept in memory before the spool overflows to
/// temporary storage. Fixed for a scan; tests may lower it.
pub const DEFAULT_SPOOL_MEMORY_BUDGET: usize = 256;

/// The default temporary root for scan spools.
#[must_use]
pub fn spool_root() -> PathBuf {
    std::env::temp_dir().join("degenbot-scan-spool")
}

/// A directory entry name this scan's stale-cleanup recognizes. Exposed so
/// contract tests can plant a crashed scan's leftover directory.
#[must_use]
pub fn spool_entry_name(exchange_id: i64, tag: &str) -> String {
    format!("exchange-{exchange_id}-{tag}")
}

/// The identity a spooled record is grouped by.
///
/// Known pool subjects carry their database id; a creation candidate carries
/// the family identity the commit fold resolves to an id inside the transaction
/// (ADR-119 W8). No scan writes a main-DB row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpoolSubjectKey {
    Pool {
        id: i64,
    },
    ManagedPool {
        id: i64,
    },
    /// A V2/V3 `PairCreated`/`PoolCreated` candidate, keyed by its family
    /// identity (checksummed pool address).
    V2V3Candidate {
        identity: String,
    },
    /// A V4 `Initialize` candidate, keyed by its pool hash (canonical lowercase
    /// `B256` text).
    V4Candidate {
        pool_hash: String,
    },
}

impl SpoolSubjectKey {
    /// The known database subject for a spool key, when it names one.
    #[must_use]
    pub const fn known_subject(&self) -> Option<degenbot_db::sync::PoolSubject> {
        match self {
            Self::Pool { id } => Some(degenbot_db::sync::PoolSubject::Pool { id: *id }),
            Self::ManagedPool { id } => {
                Some(degenbot_db::sync::PoolSubject::ManagedPool { id: *id })
            }
            Self::V2V3Candidate { .. } | Self::V4Candidate { .. } => None,
        }
    }

    /// Build a known-subject key.
    #[must_use]
    pub const fn from_subject(subject: degenbot_db::sync::PoolSubject) -> Self {
        match subject {
            degenbot_db::sync::PoolSubject::Pool { id } => Self::Pool { id },
            degenbot_db::sync::PoolSubject::ManagedPool { id } => Self::ManagedPool { id },
        }
    }
}

/// One streaming-API chunk's continuity envelope, retained in the spool as
/// commit-window ancestry evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinuityEnvelope {
    pub from_block: u64,
    pub to_block: u64,
    pub chain_id: u64,
    pub first_block_number: u64,
    pub first_block_hash: B256,
    pub first_parent_hash: B256,
    pub last_block_number: u64,
    pub last_block_hash: B256,
    pub last_parent_hash: B256,
}

impl ContinuityEnvelope {
    fn from_chunk(chunk: &LogChunk) -> Self {
        let first: &LogChunkBlockLink = chunk.first_block();
        let last: &LogChunkBlockLink = chunk.last_block();
        Self {
            from_block: chunk.from_block(),
            to_block: chunk.to_block(),
            chain_id: first.chain_id(),
            first_block_number: first.block_number(),
            first_block_hash: first.block_hash(),
            first_parent_hash: first.parent_hash(),
            last_block_number: last.block_number(),
            last_block_hash: last.block_hash(),
            last_parent_hash: last.parent_hash(),
        }
    }
}

/// Validate the ordered chunk stream of one commit window.
pub struct WindowStream {
    from_block: u64,
    through: BlockCoordinate,
    previous_boundary: Option<BlockCoordinate>,
    next_from: u64,
    last: Option<LogChunkBlockLink>,
    chunks: usize,
    logs_seen: usize,
    continuity: Vec<ContinuityEnvelope>,
}

impl WindowStream {
    /// A validator for the explicit range `from_block..=through.block_number()`.
    #[must_use]
    pub const fn new(
        from_block: u64,
        through: BlockCoordinate,
        previous_boundary: Option<BlockCoordinate>,
    ) -> Self {
        Self {
            from_block,
            through,
            previous_boundary,
            next_from: from_block,
            last: None,
            chunks: 0,
            logs_seen: 0,
            continuity: Vec::new(),
        }
    }

    /// Accept one streamed chunk, verifying its order, per-chunk log sorting,
    /// and parent linkage to the preceding chunk and previous committed
    /// boundary. Returns the chunk's continuity envelope for the spool.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] for an out-of-order/overlapping chunk, an unsorted log
    /// chunk, or a broken ancestry link (a mid-window reorg/orphan subchunk).
    pub fn accept_chunk(&mut self, chunk: &LogChunk) -> Result<ContinuityEnvelope, AdapterError> {
        if chunk.from_block() != self.next_from {
            return Err(AdapterError::Other(format!(
                "streamed chunk starts at block {} but the window expects {}; refusing the uncommitted window",
                chunk.from_block(),
                self.next_from
            )));
        }
        if chunk.to_block() < chunk.from_block() || chunk.to_block() > self.through.block_number() {
            return Err(AdapterError::Other(format!(
                "streamed chunk {}..={} escapes the commit window through {}",
                chunk.from_block(),
                chunk.to_block(),
                self.through.block_number()
            )));
        }
        let mut previous_key: Option<(u64, u64)> = None;
        for log in chunk.logs() {
            let Some(block) = log.block_number else {
                return Err(AdapterError::Other(format!(
                    "streamed log in {}..={} states no block number",
                    chunk.from_block(),
                    chunk.to_block()
                )));
            };
            let Some(index) = log.log_index else {
                return Err(AdapterError::Other(format!(
                    "streamed log in {}..={} states no log index",
                    chunk.from_block(),
                    chunk.to_block()
                )));
            };
            let key = (block, index);
            if previous_key.is_some_and(|previous| key < previous) {
                return Err(AdapterError::Other(format!(
                    "streamed chunk {}..={} is not sorted by (block_number, log_index)",
                    chunk.from_block(),
                    chunk.to_block()
                )));
            }
            previous_key = Some(key);
        }
        if let Some(last) = self.last {
            chunk
                .first_block()
                .links_from(&last)
                .map_err(|error| {
                    AdapterError::Other(format!(
                        "streamed chunk ancestry broke at block {}: {error}; refusing the uncommitted window",
                        chunk.first_block().block_number()
                    ))
                })?;
        } else if let Some(previous) = self.previous_boundary {
            if chunk.from_block() == previous.block_number().saturating_add(1)
                && chunk.first_block().parent_hash() != previous.block_hash()
            {
                return Err(AdapterError::Other(format!(
                    "the first streamed block {} names parent {}, but the previous committed boundary {} hashes to {}; refusing the uncommitted window",
                    chunk.first_block().block_number(),
                    chunk.first_block().parent_hash(),
                    previous.block_number(),
                    previous.block_hash()
                )));
            }
        }
        let envelope = ContinuityEnvelope::from_chunk(chunk);
        self.next_from = chunk.to_block().saturating_add(1);
        self.last = Some(*chunk.last_block());
        self.chunks += 1;
        self.logs_seen += chunk.logs().len();
        self.continuity.push(envelope);
        Ok(envelope)
    }

    /// Verify the stream covered the whole requested window and its final
    /// boundary names the verified `through` coordinate.
    ///
    /// # Errors
    ///
    /// [`AdapterError`] when the stream ended before `through`, carried a
    /// different final hash, or delivered no chunk for a non-empty range.
    pub fn finish(&self) -> Result<(), AdapterError> {
        let through_block = self.through.block_number();
        if self.from_block > through_block {
            return Ok(());
        }
        if self.chunks == 0 {
            return Err(AdapterError::Other(format!(
                "the log stream delivered no chunk for {from}..={through_block}",
                from = self.from_block
            )));
        }
        if self.next_from != through_block.saturating_add(1) {
            return Err(AdapterError::Other(format!(
                "the log stream ended at block {} instead of the commit window through {through_block}",
                self.next_from.saturating_sub(1)
            )));
        }
        let last = self.last.ok_or_else(|| {
            AdapterError::Other(String::from("the log stream ended without a boundary link"))
        })?;
        if last.block_number() != through_block {
            return Err(AdapterError::Other(format!(
                "the stream's final boundary is block {}, not the commit window through {through_block}",
                last.block_number()
            )));
        }
        Ok(())
    }

    /// Chunks accepted in this window.
    #[must_use]
    pub const fn chunks(&self) -> usize {
        self.chunks
    }

    /// Logs seen across accepted chunks.
    #[must_use]
    pub const fn logs_seen(&self) -> usize {
        self.logs_seen
    }

    /// Continuity envelopes accepted in this window.
    #[must_use]
    pub fn continuity(&self) -> &[ContinuityEnvelope] {
        &self.continuity
    }

    /// Begin from the previous accepted link instead of a fresh stream (the
    /// stream runs one topic group at a time and each group has its own chain
    /// start but shares the window's ancestry evidence).
    pub fn adopt_continuity(&mut self, envelopes: &[ContinuityEnvelope]) {
        self.continuity.extend_from_slice(envelopes);
    }
}

/// A payload that can round-trip through a spilled scan spool record.
pub trait ScanSpoolCodec: Sized {
    /// Encode into a fresh byte buffer.
    fn encode(&self) -> Vec<u8>;
    /// Decode from the exact bytes `encode` produced.
    ///
    /// # Errors
    ///
    /// A message when the bytes are malformed.
    fn decode(bytes: &[u8]) -> Result<Self, String>;
}

/// Byte writer for spool codecs.
#[derive(Debug, Default)]
pub struct SpoolEncoder {
    bytes: Vec<u8>,
}

impl SpoolEncoder {
    /// A fresh encoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one byte.
    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    /// Append a boolean.
    pub fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    /// Append a little-endian u64.
    pub fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Append a little-endian i64.
    pub fn i64(&mut self, value: i64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Append a little-endian i32.
    pub fn i32(&mut self, value: i32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Append a length-prefixed UTF-8 string.
    pub fn str(&mut self, value: &str) {
        let bytes = value.as_bytes();
        self.usize(bytes.len());
        self.bytes.extend_from_slice(bytes);
    }

    /// Append a length-prefixed byte string.
    pub fn bytes(&mut self, value: &[u8]) {
        self.usize(value.len());
        self.bytes.extend_from_slice(value);
    }

    /// Append a length as u32.
    pub fn usize(&mut self, value: usize) {
        let narrowed = u32::try_from(value).unwrap_or(u32::MAX);
        self.bytes.extend_from_slice(&narrowed.to_le_bytes());
    }

    /// Append an address as 20 bytes.
    pub fn address(&mut self, value: Address) {
        self.bytes.extend_from_slice(value.as_slice());
    }

    /// Append a 32-byte word.
    pub fn b256(&mut self, value: B256) {
        self.bytes.extend_from_slice(value.as_slice());
    }

    /// Append a signed 256-bit integer as 32 big-endian bytes.
    pub fn i256(&mut self, value: I256) {
        self.bytes.extend_from_slice(&value.to_be_bytes::<32>());
    }

    /// Finish the encoded buffer.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

/// Byte reader for spool codecs.
pub struct SpoolDecoder<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

#[expect(clippy::missing_errors_doc)]
impl<'a> SpoolDecoder<'a> {
    /// A decoder over `bytes`.
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let end = self
            .cursor
            .checked_add(count)
            .ok_or_else(|| String::from("spool record length overflow"))?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or_else(|| String::from("spool record is truncated"))?;
        self.cursor = end;
        Ok(slice)
    }

    /// Read one byte.
    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    /// Read a boolean.
    pub fn bool(&mut self) -> Result<bool, String> {
        Ok(self.u8()? != 0)
    }

    /// Read a little-endian u64.
    pub fn u64(&mut self) -> Result<u64, String> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| String::from("bad u64 in spool record"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// Read a little-endian i64.
    pub fn i64(&mut self) -> Result<i64, String> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| String::from("bad i64 in spool record"))?;
        Ok(i64::from_le_bytes(bytes))
    }

    /// Read a little-endian i32.
    pub fn i32(&mut self) -> Result<i32, String> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| String::from("bad i32 in spool record"))?;
        Ok(i32::from_le_bytes(bytes))
    }

    /// Read a length-prefixed UTF-8 string.
    pub fn str(&mut self) -> Result<String, String> {
        let length = self.usize()?;
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| format!("bad utf8 in spool: {error}"))
    }

    /// Read a length-prefixed byte string.
    pub fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let length = self.usize()?;
        Ok(self.take(length)?.to_vec())
    }

    /// Read a u32-as-usize length.
    pub fn usize(&mut self) -> Result<usize, String> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| String::from("bad length in spool record"))?;
        usize::try_from(u32::from_le_bytes(bytes))
            .map_err(|_| String::from("spool length exceeds address space"))
    }

    /// Read an address.
    pub fn address(&mut self) -> Result<Address, String> {
        let bytes = self.take(20)?;
        Ok(Address::from_slice(bytes))
    }

    /// Read a 32-byte word.
    pub fn b256(&mut self) -> Result<B256, String> {
        let bytes = self.take(32)?;
        Ok(B256::from_slice(bytes))
    }

    /// Read a signed 256-bit integer.
    pub fn i256(&mut self) -> Result<I256, String> {
        let bytes: [u8; 32] = self
            .take(32)?
            .try_into()
            .map_err(|_| String::from("bad i256 in spool record"))?;
        Ok(I256::from_be_bytes::<32>(bytes))
    }

    /// Assert all bytes were consumed.
    pub fn finish(&self) -> Result<(), String> {
        if self.cursor == self.bytes.len() {
            Ok(())
        } else {
            Err(format!(
                "spool record has {} trailing bytes",
                self.bytes.len() - self.cursor
            ))
        }
    }
}

/// Encode one canonical liquidity delta into a spool payload.
pub fn encode_liquidity_delta(encoder: &mut SpoolEncoder, delta: &LiquidityDelta) {
    encoder.u64(delta.position.block());
    match delta.position.log_index() {
        Some(index) => {
            encoder.bool(true);
            encoder.u64(index);
        }
        None => encoder.bool(false),
    }
    encoder.u8(match delta.kind {
        MovementKind::Swap => 0,
        MovementKind::Mint => 1,
        MovementKind::Burn => 2,
    });
    encoder.i32(delta.tick_lower);
    encoder.i32(delta.tick_upper);
    encoder.i256(delta.liquidity_delta);
}

/// Decode one canonical liquidity delta from a spool payload.
///
/// # Errors
///
/// A message when the encoded bytes are malformed.
pub fn decode_liquidity_delta(decoder: &mut SpoolDecoder<'_>) -> Result<LiquidityDelta, String> {
    let block = decoder.u64()?;
    let position = if decoder.bool()? {
        ChainPosition::at_log(block, decoder.u64()?)
    } else {
        ChainPosition::at_block(block)
    };
    let kind = match decoder.u8()? {
        0 => MovementKind::Swap,
        1 => MovementKind::Mint,
        2 => MovementKind::Burn,
        other => return Err(format!("unknown movement kind {other} in spool")),
    };
    let tick_lower = decoder.i32()?;
    let tick_upper = decoder.i32()?;
    let liquidity_delta = decoder.i256()?;
    Ok(LiquidityDelta {
        position,
        kind,
        tick_lower,
        tick_upper,
        liquidity_delta,
    })
}

/// One spooled scan event: compact decoded payload plus the position and
/// grouping key the fold needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolRecord<E> {
    pub subject: SpoolSubjectKey,
    pub block_number: u64,
    pub log_index: u64,
    pub is_discovery: bool,
    pub payload: E,
}

/// The per-scan ephemeral spool.
pub struct ScanSpool<E> {
    exchange_id: i64,
    dir: PathBuf,
    memory_budget: usize,
    memory: BTreeMap<SpoolSubjectKey, Vec<SpoolRecord<E>>>,
    memory_records: usize,
    peak_memory_records: usize,
    overflowed: bool,
    subject_order: BTreeMap<SpoolSubjectKey, (u64, u64)>,
    subject_files: BTreeMap<SpoolSubjectKey, PathBuf>,
    continuity: Vec<ContinuityEnvelope>,
    total_records: usize,
    chunk_count: usize,
    logs_seen: usize,
}

impl<E> ScanSpool<E> {
    /// Acquire a fresh spool for `exchange_id`, cleaning stale spool
    /// directories a crashed earlier scan for the same exchange left behind.
    #[must_use]
    pub fn acquire(exchange_id: i64) -> Self {
        Self::acquire_with_budget(exchange_id, DEFAULT_SPOOL_MEMORY_BUDGET)
    }

    /// Acquire a spool with an explicit in-memory record budget (tests lower
    /// this to force overflow).
    #[must_use]
    pub fn acquire_with_budget(exchange_id: i64, memory_budget: usize) -> Self {
        let root = spool_root();
        let prefix = format!("exchange-{exchange_id}-");
        let sequence = SPOOL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!(
            "exchange-{exchange_id}-pid{}-seq{sequence}",
            std::process::id()
        ));
        let mut active = active_spool_dirs()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with(&prefix) {
                    continue;
                }
                let path = entry.path();
                if active.contains(&path) || path == dir || owned_by_live_other_process(&name) {
                    continue;
                }
                if path.is_dir() {
                    let _ = fs::remove_dir_all(path);
                } else {
                    let _ = fs::remove_file(path);
                }
            }
        }
        active.insert(dir.clone());
        drop(active);
        Self {
            exchange_id,
            dir,
            memory_budget,
            memory: BTreeMap::new(),
            memory_records: 0,
            peak_memory_records: 0,
            overflowed: false,
            subject_order: BTreeMap::new(),
            subject_files: BTreeMap::new(),
            continuity: Vec::new(),
            total_records: 0,
            chunk_count: 0,
            logs_seen: 0,
        }
    }

    /// The exchange this spool belongs to.
    #[must_use]
    pub const fn exchange_id(&self) -> i64 {
        self.exchange_id
    }

    /// The spool's temporary directory path.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// The configured fixed in-memory record budget.
    #[must_use]
    pub const fn memory_budget(&self) -> usize {
        self.memory_budget
    }

    /// Records currently held in memory.
    #[must_use]
    pub const fn in_memory_records(&self) -> usize {
        self.memory_records
    }

    /// Highest in-memory record count observed, bounded by the budget.
    #[must_use]
    pub const fn peak_memory_records(&self) -> usize {
        self.peak_memory_records
    }

    /// Whether records have overflowed to temporary storage.
    #[must_use]
    pub const fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Total records accepted.
    #[must_use]
    pub const fn record_count(&self) -> usize {
        self.total_records
    }

    /// Number of distinct subject keys touched.
    #[must_use]
    pub fn subject_count(&self) -> usize {
        self.subject_order.len()
    }

    /// Number of streamed chunks whose continuity envelope was recorded.
    #[must_use]
    pub const fn chunk_count(&self) -> usize {
        self.chunk_count
    }

    /// Number of raw logs seen by the scan that filled this spool.
    #[must_use]
    pub const fn logs_seen(&self) -> usize {
        self.logs_seen
    }

    /// Continuity envelopes recorded for this scan's commit window.
    #[must_use]
    pub fn continuity(&self) -> &[ContinuityEnvelope] {
        &self.continuity
    }

    /// Record one streamed chunk's continuity envelope in the spool.
    pub fn push_continuity(&mut self, envelope: ContinuityEnvelope, logs_seen: usize) {
        self.chunk_count += 1;
        self.logs_seen += logs_seen;
        self.continuity.push(envelope);
    }

    /// The touched subject keys ordered by their earliest spooled position.
    #[must_use]
    pub fn subjects_ordered(&self) -> Vec<SpoolSubjectKey> {
        let mut ordered: Vec<(SpoolSubjectKey, (u64, u64))> = self
            .subject_order
            .iter()
            .map(|(key, position)| (key.clone(), *position))
            .collect();
        ordered.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        ordered.into_iter().map(|(key, _)| key).collect()
    }
}

impl<E: ScanSpoolCodec> ScanSpool<E> {
    fn ensure_dir(&self) -> Result<(), String> {
        fs::create_dir_all(&self.dir)
            .map_err(|error| format!("creating scan spool directory failed: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    fn subject_file(&self, subject: &SpoolSubjectKey) -> PathBuf {
        let index = self
            .subject_files
            .keys()
            .position(|key| key == subject)
            .unwrap_or(self.subject_files.len());
        self.dir.join(format!("subject-{index}.spool"))
    }

    fn append_record(&mut self, record: &SpoolRecord<E>) -> Result<(), String> {
        self.ensure_dir()?;
        let path = if let Some(path) = self.subject_files.get(&record.subject) {
            path.clone()
        } else {
            let path = self.subject_file(&record.subject);
            self.subject_files
                .insert(record.subject.clone(), path.clone());
            path
        };
        let payload = record.payload.encode();
        let mut bytes = Vec::with_capacity(21 + payload.len());
        bytes.extend_from_slice(
            &u32::try_from(payload.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        bytes.extend_from_slice(&record.block_number.to_le_bytes());
        bytes.extend_from_slice(&record.log_index.to_le_bytes());
        bytes.push(u8::from(record.is_discovery));
        bytes.extend_from_slice(&payload);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("opening scan spool subject file failed: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        file.write_all(&bytes)
            .map_err(|error| format!("writing scan spool record failed: {error}"))
    }

    fn spill_memory(&mut self) -> Result<(), String> {
        let subjects: Vec<SpoolSubjectKey> = self.memory.keys().cloned().collect();
        for subject in subjects {
            if let Some(records) = self.memory.remove(&subject) {
                for record in &records {
                    self.append_record(record)?;
                }
            }
        }
        self.memory_records = 0;
        self.overflowed = true;
        Ok(())
    }

    /// Append one decoded event to the spool. The record is kept in the fixed
    /// in-memory batch until the budget is reached; the batch then spills to
    /// temporary storage and later records append there directly.
    ///
    /// # Errors
    ///
    /// A message when temporary-storage overflow fails.
    pub fn push(&mut self, record: SpoolRecord<E>) -> Result<(), String> {
        self.total_records += 1;
        self.subject_order
            .entry(record.subject.clone())
            .or_insert((record.block_number, record.log_index));
        if self.overflowed || self.memory_records >= self.memory_budget {
            if !self.overflowed {
                self.spill_memory()?;
            }
            self.append_record(&record)?;
            return Ok(());
        }
        self.memory
            .entry(record.subject.clone())
            .or_default()
            .push(record);
        self.memory_records += 1;
        self.peak_memory_records = self.peak_memory_records.max(self.memory_records);
        Ok(())
    }

    /// Take one touched subject's records in canonical order, reading and
    /// removing its spill file so the fold can discard the event run after
    /// committing that pool. Memory stays bounded by one pool's records.
    ///
    /// # Errors
    ///
    /// A message when a spill file cannot be read or decoded.
    pub fn take_subject_records(
        &mut self,
        subject: &SpoolSubjectKey,
    ) -> Result<Vec<SpoolRecord<E>>, String> {
        let mut records = self.memory.remove(subject).unwrap_or_default();
        if let Some(path) = self.subject_files.remove(subject) {
            let mut file = File::open(&path)
                .map_err(|error| format!("opening scan spool subject file failed: {error}"))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| format!("reading scan spool subject file failed: {error}"))?;
            let mut cursor = 0usize;
            while cursor < bytes.len() {
                let length_end = cursor
                    .checked_add(4)
                    .ok_or_else(|| String::from("spool offset overflow"))?;
                let length = u32::from_le_bytes(
                    bytes
                        .get(cursor..length_end)
                        .ok_or_else(|| String::from("spool record header truncated"))?
                        .try_into()
                        .map_err(|_| String::from("bad spool record length"))?,
                ) as usize;
                let header_end = length_end
                    .checked_add(16)
                    .ok_or_else(|| String::from("spool offset overflow"))?;
                let header = bytes
                    .get(length_end..header_end)
                    .ok_or_else(|| String::from("spool record header truncated"))?;
                let block_number = u64::from_le_bytes(
                    header[0..8]
                        .try_into()
                        .map_err(|_| String::from("bad spool block"))?,
                );
                let log_index = u64::from_le_bytes(
                    header[8..16]
                        .try_into()
                        .map_err(|_| String::from("bad spool log index"))?,
                );
                let discovery_end = header_end
                    .checked_add(1)
                    .ok_or_else(|| String::from("spool offset overflow"))?;
                let is_discovery = *bytes
                    .get(header_end)
                    .ok_or_else(|| String::from("spool record flags truncated"))?
                    != 0;
                let payload_end = discovery_end
                    .checked_add(length)
                    .ok_or_else(|| String::from("spool offset overflow"))?;
                let payload_bytes = bytes
                    .get(discovery_end..payload_end)
                    .ok_or_else(|| String::from("spool record payload truncated"))?;
                let payload = E::decode(payload_bytes)?;
                records.push(SpoolRecord {
                    subject: subject.clone(),
                    block_number,
                    log_index,
                    is_discovery,
                    payload,
                });
                cursor = payload_end;
            }
            let _ = fs::remove_file(path);
        }
        records.sort_by_key(|record| (record.block_number, record.log_index));
        Ok(records)
    }
}

impl<E> Drop for ScanSpool<E> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let Ok(mut guard) = active_spool_dirs().lock() {
            guard.remove(&self.dir);
        }
        // The shared root stays: removing it races another process's
        // `create_dir_all` under the same root and turns its scan into ENOENT.
        // Stale per-scan directories are swept by the next `acquire`.
    }
}

impl ScanSpoolCodec for () {
    fn encode(&self) -> Vec<u8> {
        Vec::new()
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            Ok(())
        } else {
            Err(String::from("unit spool payload must be empty"))
        }
    }
}

impl ScanSpoolCodec for u64 {
    fn encode(&self) -> Vec<u8> {
        self.to_le_bytes().to_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        let array: [u8; 8] = bytes
            .try_into()
            .map_err(|_| String::from("u64 spool payload must be 8 bytes"))?;
        Ok(Self::from_le_bytes(array))
    }
}
