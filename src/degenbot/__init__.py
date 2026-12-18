"""degenbot: Ethereum DEX helper library."""

# FIRST import (ADR-043 §6): `logging` attaches the console handler that owns
# this process's console. The Rust side emits boot-time records during the
# explicit driver boot (`degenbot._ffi.driver_boot()`, triggered by Bot
# construction), and the Rust→Python bridge forwards them to the `degenbot`
# logger — so the handler must already exist or those early records hit
# stdlib `lastResort` (WARNING+, no handler) and are dropped.
from .logging import logger

# isort: split

from .abi import (
    AbiDecodeError,
    AbiEncodeError,
)
from .abi import decode as abi_decode
from .abi import decode_single as abi_decode_single
from .abi import encode as abi_encode
from .bot import Bot
from .checksum_cache import get_checksum_address
from .discovery import PoolRef
from .runtime_status import runtime_status
from .version import __version__

# isort: split

from . import (
    camelot as camelot,
)
from .aerodrome import (
    AerodromeV2Pool,
    AerodromeV2PoolState,
    AerodromeV3Pool,
    AerodromeV3PoolState,
)
from .chainlink import ChainlinkPriceContract
from .curve import (
    CurveStableswapPool,
    CurveStableswapPoolSimulationResult,
    CurveStableswapPoolState,
)
from .erc20 import Erc20Token, NativeToken
from .fork import AnvilFork
from .pancakeswap import PancakeswapV3Pool
from .registry import (
    ManagedPoolRegistry,
    PoolRegistry,
    PoolTypeRegistry,
    TokenRegistry,
    pool_type_registry,
)

# The pool-type registry loads the shipped deployments JSON itself, lazily on
# first use (single source of DEX deployment data — ADR-005), so the
# population is owned by the registry rather than by this import order.
from .uniswap import (
    UniswapV2Pool,
    UniswapV2PoolExternalUpdate,
    UniswapV2PoolSimulationResult,
    UniswapV2PoolState,
    UniswapV3LiquiditySnapshot,
    UniswapV3Pool,
    UniswapV3PoolExternalUpdate,
    UniswapV3PoolSimulationResult,
    UniswapV3PoolState,
    UniswapV4LiquiditySnapshot,
    UniswapV4Pool,
    UniswapV4PoolExternalUpdate,
    UniswapV4PoolState,
)

__all__ = (
    "AbiDecodeError",
    "AbiEncodeError",
    "AerodromeV2Pool",
    "AerodromeV2PoolState",
    "AerodromeV3Pool",
    "AerodromeV3PoolState",
    "AnvilFork",
    "Bot",
    "ChainlinkPriceContract",
    "CurveStableswapPool",
    "CurveStableswapPoolSimulationResult",
    "CurveStableswapPoolState",
    "Erc20Token",
    "ManagedPoolRegistry",
    "NativeToken",
    "PancakeswapV3Pool",
    "PoolRef",
    "PoolRegistry",
    "PoolTypeRegistry",
    "TokenRegistry",
    "UniswapV2Pool",
    "UniswapV2PoolExternalUpdate",
    "UniswapV2PoolSimulationResult",
    "UniswapV2PoolState",
    "UniswapV3LiquiditySnapshot",
    "UniswapV3Pool",
    "UniswapV3PoolExternalUpdate",
    "UniswapV3PoolSimulationResult",
    "UniswapV3PoolState",
    "UniswapV4LiquiditySnapshot",
    "UniswapV4Pool",
    "UniswapV4PoolExternalUpdate",
    "UniswapV4PoolState",
    "__version__",
    "abi_decode",
    "abi_decode_single",
    "abi_encode",
    "get_checksum_address",
    "logger",
    "pool_type_registry",
    "runtime_status",
)
