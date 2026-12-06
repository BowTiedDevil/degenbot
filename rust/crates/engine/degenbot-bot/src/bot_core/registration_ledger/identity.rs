use degenbot_pathfinding::PoolKind;

/// The identity a pool memo keys on — known BEFORE any build.
///
/// A contract-address family keys on its address; a V4 pool on its on-chain
/// pool id, both of which the discovery edge carries pre-build, so a refused
/// pool is recognizable without an RPC. Distinct from `PoolLookup`, which names
/// a *registered* pool and addresses V4 by `(pool_manager, pool_id)`: the
/// manager is not known until the build resolves it.
///
/// The wire form (`p:0x…` / `v4id:0x…`, lowercase hex) is `Display`/`FromStr`-
/// symmetric, so the Python shell can carry the key as text without owning the
/// format — the shape of the key is decided here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PreBuildIdentity {
    /// A contract-address family (V2, V3, Aerodrome, Curve, Balancer).
    Address(alloy::primitives::Address),
    /// A V4 pool, by its on-chain id.
    V4(degenbot_decoders::v4_swap_decoder::V4PoolId),
}

impl PreBuildIdentity {
    /// The identity a discovered hop's negative memos key on — known BEFORE any
    /// build.
    ///
    /// V2/V3 key off the pool address; V4 off the on-chain pool id, which the
    /// discovery edge carries pre-build, so a refused pool is recognizable
    /// without an RPC. `None` means the hop carries no identity and is
    /// therefore not memoizable.
    #[must_use]
    pub fn pool_memo_key(
        kind: PoolKind,
        address: Option<&str>,
        pool_hash: Option<&str>,
    ) -> Option<Self> {
        match kind {
            PoolKind::V4 => pool_hash.and_then(|hash| {
                let bytes = Self::parse_hex(hash, 32)?;
                Some(Self::V4(<[u8; 32]>::try_from(bytes.as_slice()).ok()?))
            }),
            _ => address.and_then(|address| {
                let bytes = Self::parse_hex(address, 20)?;
                Some(Self::Address(alloy::primitives::Address::from(
                    <[u8; 20]>::try_from(bytes.as_slice()).ok()?,
                )))
            }),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    /// Decode a hex identity field of an exact byte width.
    fn parse_hex(text: &str, width: usize) -> Option<Vec<u8>> {
        let hex = text.trim();
        let hex = hex.strip_prefix("0x").unwrap_or(hex);
        let bytes = alloy::hex::decode(hex).ok()?;
        (bytes.len() == width).then_some(bytes)
    }
}

impl std::fmt::Display for PreBuildIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Address(address) => write!(f, "p:0x{}", Self::hex(address.as_slice())),
            Self::V4(pool_id) => write!(f, "v4id:0x{}", Self::hex(pool_id)),
        }
    }
}

impl PreBuildIdentity {
    /// The wire form as a memo key, or `None` when `text` is not one.
    ///
    /// The claim-window and Python doors carry keys as text; this is where that
    /// text becomes the typed key, once.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        text.parse().ok()
    }
}

impl std::str::FromStr for PreBuildIdentity {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (kind, hex) = text
            .split_once(':')
            .ok_or_else(|| format!("memo key {text:?} has no kind prefix"))?;
        match kind {
            "p" => Self::parse_hex(hex, 20)
                .and_then(|bytes| <[u8; 20]>::try_from(bytes.as_slice()).ok())
                .map(|bytes| Self::Address(alloy::primitives::Address::from(bytes)))
                .ok_or_else(|| format!("memo key {text:?} is not a 20-byte address")),
            "v4id" => Self::parse_hex(hex, 32)
                .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
                .map(Self::V4)
                .ok_or_else(|| format!("memo key {text:?} is not a 32-byte pool id")),
            other => Err(format!("memo key {text:?} names an unknown kind {other:?}")),
        }
    }
}
