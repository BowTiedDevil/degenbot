use degenbot_pathfinding::PoolKind;

/// The identity a pool memo keys on — known BEFORE any build.
///
/// A contract-address family keys on its address; a V4 pool on its complete
/// `(PoolManager, on-chain id)` pair (one `PoolManager` hosts many pools, so
/// the id alone is not an identity), both of which the discovery edge carries
/// pre-build, so a refused pool is recognizable without an RPC.
///
/// The wire form (`p:0x…` / `v4id:0x<manager>:0x<pool-id>`, lowercase hex)
/// is `Display`/`FromStr`-symmetric, so the Python shell can carry the key as
/// text without owning the format — the shape of the key is decided here. A
/// legacy `v4id` without its manager is refused rather than keyed by a
/// fabricated zero manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PreBuildIdentity {
    /// A contract-address family (V2, V3, Aerodrome, Curve, Balancer).
    Address(alloy::primitives::Address),
    /// A V4 pool, by its `(PoolManager, on-chain id)` pair.
    V4 {
        /// The canonical `PoolManager` hosting the pool.
        pool_manager: alloy::primitives::Address,
        /// The pool's on-chain id, unique only within its `PoolManager`.
        pool_id: degenbot_decoders::v4_swap_decoder::V4PoolId,
    },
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
        pool_manager: Option<&str>,
    ) -> Option<Self> {
        match kind {
            PoolKind::V4 => {
                let manager_bytes = Self::parse_hex(pool_manager?, 20)?;
                let pool_id_bytes = Self::parse_hex(pool_hash?, 32)?;
                Some(Self::V4 {
                    pool_manager: alloy::primitives::Address::from(
                        <[u8; 20]>::try_from(manager_bytes.as_slice()).ok()?,
                    ),
                    pool_id: <[u8; 32]>::try_from(pool_id_bytes.as_slice()).ok()?,
                })
            }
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
    ///
    /// `alloy::hex::decode` owns the prefix rule and strips exactly one
    /// `0x`/`0X`, counting a second as a non-hex body, so the text arrives
    /// unstripped.
    fn parse_hex(text: &str, width: usize) -> Option<Vec<u8>> {
        let bytes = alloy::hex::decode(text.trim()).ok()?;
        (bytes.len() == width).then_some(bytes)
    }
}

impl std::fmt::Display for PreBuildIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Address(address) => write!(f, "p:0x{}", Self::hex(address.as_slice())),
            Self::V4 {
                pool_manager,
                pool_id,
            } => write!(
                f,
                "v4id:0x{}:0x{}",
                Self::hex(pool_manager.as_slice()),
                Self::hex(pool_id)
            ),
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
            "v4id" => {
                let (manager_hex, id_hex) = hex.split_once(':').ok_or_else(|| {
                    format!("memo key {text:?} names no PoolManager for its V4 pool id")
                })?;
                let manager = Self::parse_hex(manager_hex, 20)
                    .and_then(|bytes| <[u8; 20]>::try_from(bytes.as_slice()).ok())
                    .map(alloy::primitives::Address::from)
                    .ok_or_else(|| format!("memo key {text:?} is not a 20-byte PoolManager"))?;
                let pool_id = Self::parse_hex(id_hex, 32)
                    .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
                    .ok_or_else(|| format!("memo key {text:?} is not a 32-byte pool id"))?;
                Ok(Self::V4 {
                    pool_manager: manager,
                    pool_id,
                })
            }
            other => Err(format!("memo key {text:?} names an unknown kind {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PreBuildIdentity;
    use degenbot_pathfinding::PoolKind;

    #[test]
    fn one_prefix_or_none_names_an_identity() {
        let address = "ab".repeat(20);
        let expected = PreBuildIdentity::Address(alloy::primitives::Address::from([0xab; 20]));
        assert_eq!(
            PreBuildIdentity::pool_memo_key(PoolKind::V3, Some(&address), None, None),
            Some(expected)
        );
        assert_eq!(
            PreBuildIdentity::pool_memo_key(
                PoolKind::V3,
                Some(&format!("0x{address}")),
                None,
                None
            ),
            Some(expected)
        );
        assert_eq!(
            PreBuildIdentity::pool_memo_key(
                PoolKind::V3,
                Some(&format!("0X{address}")),
                None,
                None
            ),
            Some(expected)
        );
    }

    #[test]
    fn a_second_prefix_is_not_an_identity() {
        let address = "ab".repeat(20);
        let hash = "cd".repeat(32);
        for spelling in ["0x0x", "0x0X", "0X0x", "0X0X"] {
            assert_eq!(
                PreBuildIdentity::pool_memo_key(
                    PoolKind::V3,
                    Some(&format!("{spelling}{address}")),
                    None,
                    None,
                ),
                None,
                "{spelling} address"
            );
            assert_eq!(
                PreBuildIdentity::pool_memo_key(
                    PoolKind::V4,
                    None,
                    Some(&format!("{spelling}{hash}")),
                    Some(&address),
                ),
                None,
                "{spelling} pool id"
            );
            assert_eq!(
                PreBuildIdentity::parse(&format!("p:{spelling}{address}")),
                None,
                "{spelling} memo key"
            );
        }
    }
}
