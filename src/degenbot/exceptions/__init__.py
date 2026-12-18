"""Exception classes for degenbot.

``degenbot.exceptions`` is the single documented import home for every
FFI-raised exception. The FFI-raised types (the ``PoolRegistrationError``
fairly, the verifier errors) are **direct aliases**
of the ``degenbot._ffi`` pyclasses — never Python subclasses: Rust raises
the pyclass instances, so ``except`` / ``isinstance`` matching requires the
exact same class object. The identity contract is pinned by
``tests/ffi/test_companion_alias_identity.py``.

Build refusals additionally cross as typed data on the raised instance:
``kind`` is a :class:`BuildFailureKind` member (the closed build-failure arm
vocabulary) and ``detail`` the refusal's structured source rendering — both
stamped by the PyO3 adapter, never re-derived from the message.
"""

from degenbot._ffi import (
    AnvilChildExitError,
    AnvilSpawnError,
    AnvilSpawnTimeoutError,
    # The typed fleet boot refusal — the library never
    # aborts the host process on the boot-refusal arm; the binary maps
    # this exception to its loud named fail-fast exit.
    BootRefused,
    BuildFailureKind,
    DynamicFeePoolRejectedError,
    HighFeePoolRejectedError,
    HookedPoolRejectedError,
    PathRegistryFullError,
    PoolAlreadyRegisteredError,
    PoolBuildDecodeError,
    PoolBuildRpcError,
    PoolRegistrationError,
    SpecViolationError,
    SwapMathOverflowError,
    SwapNotComputableError,
    TickMapIntakeInconsistentError,
    UnsupportedCapabilityKind,
    UnsupportedPathCapabilityError,
    UnsupportedPoolFamilyError,
)
from degenbot.exceptions.arbitrage import (
    ArbCalculationError,
    ArbitrageError,
    DirectionResolutionError,
    DuplicatePoolError,
    HopCountExceededError,
    HopCountInsufficientError,
    IncompatiblePoolInvariant,
    InsufficientLiquidityError,
    InvalidForwardAmount,
    InvalidSwapPathError,
    LiquidityUnmeasuredError,
    NoLiquidity,
    NoSolverSolution,
    OptimizationError,
    PathRejectedError,
    RateOfExchangeBelowMinimum,
    TokenDenylistedError,
    Unprofitable,
)
from degenbot.exceptions.base import DegenbotError, DegenbotTypeError, DegenbotValueError
from degenbot.exceptions.infrastructure import (
    AnvilError,
    BackupExists,
    Erc20TokenError,
    NoPriceOracle,
)
from degenbot.exceptions.pool import (
    AddressMismatch,
    BrokenPool,
    CurveError,
    EVMRevertError,
    ExternalUpdateError,
    HookedPoolResult,
    IncompleteSwap,
    InvalidSwapInputAmount,
    InvalidUint256,
    LateUpdateError,
    LiquidityMapWordMissing,
    LiquidityPoolError,
    MissingCurveData,
    MissingLiquidityData,
    NoPoolStateAvailable,
    PossibleInaccurateResult,
    StaleRateResult,
    UnknownPool,
    UnknownPoolId,
)
from degenbot.exceptions.rpc import (
    ContractLogicError,
    RpcError,
    TransactionNotFound,
)
from degenbot.exceptions.verification import (
    VerificationMismatchError,
    VerificationRpcError,
)

__all__ = (
    "AddressMismatch",
    "AnvilChildExitError",
    "AnvilError",
    "AnvilSpawnError",
    "AnvilSpawnTimeoutError",
    "ArbCalculationError",
    "ArbitrageError",
    "BackupExists",
    "BootRefused",
    "BrokenPool",
    "BuildFailureKind",
    "ContractLogicError",
    "CurveError",
    "DegenbotError",
    "DegenbotTypeError",
    "DegenbotValueError",
    "DirectionResolutionError",
    "DuplicatePoolError",
    "DynamicFeePoolRejectedError",
    "EVMRevertError",
    "Erc20TokenError",
    "ExternalUpdateError",
    "HighFeePoolRejectedError",
    "HookedPoolRejectedError",
    "HookedPoolResult",
    "HopCountExceededError",
    "HopCountInsufficientError",
    "IncompatiblePoolInvariant",
    "IncompleteSwap",
    "InsufficientLiquidityError",
    "InvalidForwardAmount",
    "InvalidSwapInputAmount",
    "InvalidSwapPathError",
    "InvalidUint256",
    "LateUpdateError",
    "LiquidityMapWordMissing",
    "LiquidityPoolError",
    "LiquidityUnmeasuredError",
    "MissingCurveData",
    "MissingLiquidityData",
    "NoLiquidity",
    "NoPoolStateAvailable",
    "NoPriceOracle",
    "NoSolverSolution",
    "OptimizationError",
    "PathRegistryFullError",
    "PathRejectedError",
    "PoolAlreadyRegisteredError",
    "PoolBuildDecodeError",
    "PoolBuildRpcError",
    "PoolRegistrationError",
    "PossibleInaccurateResult",
    "RateOfExchangeBelowMinimum",
    "RpcError",
    "SpecViolationError",
    "StaleRateResult",
    "SwapMathOverflowError",
    "SwapNotComputableError",
    "TickMapIntakeInconsistentError",
    "TokenDenylistedError",
    "TransactionNotFound",
    "UnknownPool",
    "UnknownPoolId",
    "Unprofitable",
    "UnsupportedCapabilityKind",
    "UnsupportedPathCapabilityError",
    "UnsupportedPoolFamilyError",
    "VerificationMismatchError",
    "VerificationRpcError",
)
