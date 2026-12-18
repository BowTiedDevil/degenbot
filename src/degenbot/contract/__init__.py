"""Smart contract interface with automatic ABI encoding/decoding.

This module provides a high-level contract interface using the Rust-based
Alloy provider for automatic ABI encoding and decoding of function calls.

Example:
    >>> from degenbot.contract import Contract, get_function_selector
    >>> from degenbot import Bot
    >>>
    >>> bot = Bot(chain_id=1)
    >>>
    >>> # Create contract instance
    >>> token = Contract(
    ...     address="0xA0b86a33E6441e3D4e4b8b8b8b8b8b8b8b8b8b8b8",
    ...     provider=bot.get_provider(),
    ... )
    >>>
    >>> # Call functions with automatic encoding/decoding
    >>> balance = token.call("balanceOf(address)", ["0x1234..."])
    >>> name, symbol, decimals = [
    ...     r[0]
    ...     for r in token.batch_call([
    ...         ("name()", []),
    ...         ("symbol()", []),
    ...         ("decimals()", []),
    ...     ])
    ... ]

"""

from __future__ import annotations

from typing import TYPE_CHECKING

# Address derivation — the keccak/create2 math lives in the Rust core
# (ADR-013: `_ffi` only in the `__init__.py` barrier; leaf modules import
# from this stable home).
from degenbot._ffi import create2_address as _rs_create2_address
from degenbot._ffi.contract import Contract as _Contract
from degenbot._ffi.contract import decode_return_data as _decode_return_data
from degenbot._ffi.contract import encode_function_call as _encode_function_call
from degenbot._ffi.contract import get_function_selector as _get_function_selector

if TYPE_CHECKING:
    from collections.abc import Sequence

    from degenbot.provider import AlloyProvider
    from degenbot.types.chain import ChecksummedAddress as Address


class Contract:
    """High-level contract interface with automatic ABI encoding/decoding.

    Provides a Pythonic interface for calling smart contract functions with
    automatic ABI encoding of arguments and decoding of return values.

    Args:
        address: Contract address
        provider: AlloyProvider instance (optional, will use default if not provided)

    Example:
        >>> from degenbot.contract import Contract
        >>> from degenbot import Bot
        >>>
        >>> bot = Bot(chain_id=1)
        >>>
        >>> # Create contract for an ERC20 token
        >>> token = Contract(
        ...     address="0xA0b86a33E6441e3D4e4b8b8b8b8b8b8b8b8b8b8",
        ...     provider=bot.get_provider(),
        ... )
        >>>
        >>> # Call balanceOf function
        >>> balance = token.call(
        ...     "balanceOf(address)",
        ...     ["0x742d35Cc6634C0532925a3b8D4C9db96590d6B75"],
        ... )
        >>> print(f"Balance: {balance[0]}")
        Balance: 1000000000000000000
        >>>
        >>> # Batch multiple calls for efficiency
        >>> name, symbol, decimals = [
        ...     r[0]
        ...     for r in token.batch_call([
        ...         ("name()", []),
        ...         ("symbol()", []),
        ...         ("decimals()", []),
        ...     ])
        ... ]

    """

    def __init__(
        self,
        address: Address,
        provider: AlloyProvider | None = None,
        provider_url: str | None = None,
    ) -> None:
        """Create a new contract instance.

        Args:
            address: Contract address
            provider: AlloyProvider instance (optional, for future use)
            provider_url: RPC provider URL (optional, defaults to http://localhost:8545)

        """
        self._address = address
        self._provider = provider
        # Extract provider URL from provider if available, otherwise use provider_url
        url: str | None = provider_url
        if provider is not None and hasattr(provider, "rpc_url"):
            url = str(provider.rpc_url)
        # Async providers expose get_chain_id, not chain_id property
        elif provider is not None and hasattr(provider, "get_chain_id"):
            # Rust AsyncAlloyProvider — url must come from somewhere else.
            # If the caller provides a provider_url that will be used.
            pass
        self._contract = _Contract(address, url)

    @property
    def address(self) -> Address:
        """The contract address."""
        return self._address

    def call(
        self,
        function_signature: str,
        args: Sequence[str] | None = None,
        block_number: int | str | None = None,
    ) -> list[str]:
        """Execute a contract call with automatic encoding/decoding.

        Args:
            function_signature: Function signature like "balanceOf(address)" or
                "transfer(address,uint256) returns (bool)"
            args: Function arguments as strings (optional)
            block_number: Block to query (default: latest)
                Can be "latest", "pending", "safe", "finalized", or block number

        Returns:
            List of decoded return values as strings

        Example:
            >>> # Simple call without arguments
            >>> name = contract.call("name()")
            >>>
            >>> # Call with arguments
            >>> balance = contract.call(
            ...     "balanceOf(address)",
            ...     ["0x742d35Cc6634C0532925a3b8D4C9db96590d6B75"],
            ... )
            >>>
            >>> # Call with multiple return values
            >>> results = contract.call("getReserves() returns (uint112,uint112,uint32)")
            >>> reserve0, reserve1, blockTimestampLast = results

        """
        if args is None:
            args = []

        # Only an explicit block number crosses this seam: the provider ladder
        # owns block tags (`types.rpc_types.BlockTag`), so anything else is
        # refused loudly instead of being resolved to "latest" here.
        block_num: int | None = None
        if isinstance(block_number, int):
            block_num = block_number
        elif block_number is not None and block_number != "latest":
            msg = f"Block tag '{block_number}' not yet implemented. Use int or 'latest'."
            raise NotImplementedError(msg)

        return list(self._contract.call(function_signature, list(args), block_num))

    def batch_call(
        self,
        calls: Sequence[tuple[str, Sequence[str] | None]],
        block_number: int | str | None = None,
    ) -> list[list[str]]:
        """Call each function sequentially and return the results in order.

        Args:
            calls: List of (function_signature, args) tuples
            block_number: Block to query (default: latest)

        Returns:
            List of results in the same order as `calls`, where each result is a
            list of decoded return values

        Example:
            >>> # Fetch several token properties in order
            >>> results = contract.batch_call([
            ...     ("name()", []),
            ...     ("symbol()", []),
            ...     ("decimals()", []),
            ...     ("totalSupply()", []),
            ... ])
            >>> name, symbol, decimals, total_supply = [r[0] for r in results]

        """
        results = []
        for func_sig, args in calls:
            result = self.call(func_sig, args, block_number)
            results.append(result)
        return results

    @staticmethod
    def encode_function_call(
        function_signature: str,
        args: Sequence[str] | None = None,
    ) -> bytes:
        """Encode a function call without executing it.

        Useful for manual transaction building or debugging.

        Args:
            function_signature: Function signature
            args: Function arguments

        Returns:
            Encoded calldata as bytes

        Example:
            >>> calldata = contract.encode_function_call(
            ...     "transfer(address,uint256)",
            ...     ["0x742d35Cc6634C0532925a3b8D4C9db96590d6B75", "1000000000000000000"],
            ... )
            >>> print(f"0x{calldata.hex()}")
            0xa9059cbb...

        """
        if args is None:
            args = []
        return _encode_function_call(function_signature, list(args))

    @staticmethod
    def get_function_selector(function_signature: str) -> bytes:
        r"""Get the 4-byte function selector for a signature.

        Args:
            function_signature: Function signature like "transfer(address,uint256)"

        Returns:
            The 4-byte selector as ``bytes``

        Example:
            >>> Contract.get_function_selector("transfer(address,uint256)")
            b'\xa9\x05\x9c\xbb'
            >>> Contract.get_function_selector("balanceOf(address)")
            b'p\xa0\x821'

        """
        return _get_function_selector(function_signature)

    @staticmethod
    def decode_return_data(data: bytes, output_types: Sequence[str]) -> list[str]:
        """Decode return data based on expected output types.

        Args:
            data: Raw return data from eth_call
            output_types: List of output type strings like ["uint256", "address"]

        Returns:
            List of decoded values as strings

        Example:
            >>> decoded = Contract.decode_return_data(
            ...     data=b"...",
            ...     output_types=["uint256", "address"],
            ... )
            >>> balance, owner = decoded

        """
        return _decode_return_data(data, list(output_types))


def get_function_selector(function_signature: str) -> bytes:
    r"""Get the 4-byte function selector for a signature.

    Args:
        function_signature: Function signature like "transfer(address,uint256)"

    Returns:
        The 4-byte selector as ``bytes``

    Example:
        >>> get_function_selector("transfer(address,uint256)")
        b'\xa9\x05\x9c\xbb'

    """
    return _get_function_selector(function_signature)


def encode_function_call(function_signature: str, args: Sequence[str] | None = None) -> bytes:
    """Encode a function call without executing it.

    Args:
        function_signature: Function signature
        args: Function arguments

    Returns:
        Encoded calldata as bytes

    """
    if args is None:
        args = []
    return _encode_function_call(function_signature, list(args))


def decode_return_data(data: bytes, output_types: Sequence[str]) -> list[str]:
    """Decode return data based on expected output types.

    Args:
        data: Raw return data from eth_call
        output_types: List of output type strings like ["uint256", "address"]

    Returns:
        List of decoded values as strings

    """
    return _decode_return_data(data, list(output_types))


__all__ = [
    "Contract",
    "_rs_create2_address",
    "decode_return_data",
    "encode_function_call",
    "get_function_selector",
]
