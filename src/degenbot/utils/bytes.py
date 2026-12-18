"""Plain-bytes hex utilities.

Provides the conversion matrix for hex strings and ``bytes``-like values.
Golden-vector parity with the upstream semantics is pinned in
``tests/utils/test_bytes_utils.py``.
"""

import binascii

type BytesLikeSource = bytes | bytearray | memoryview | str | int

__all__ = [
    "to_0x_hex",
    "to_bytes",
]


def to_0x_hex(data: bytes | bytearray | str) -> str:
    """Return ``0x``-prefixed lowercase hex of *data* (degenbot semantics).

    ``bytes``/``bytearray`` are RAW
    data: re-encoded via ``.hex()`` (this is how degenbot has historically
    derived address, pool-id and tx-hash hex from raw ``bytes``). ``str`` is
    first decoded as hex via :func:`to_bytes` (upstream ``str.__str__``
    rule).

    Returns:
        The hex string with a ``0x`` prefix (``"0x"`` for empty input).

    """
    if isinstance(data, str):
        data = to_bytes(data)
    return "0x" + bytes(data).hex()


def to_bytes(data: BytesLikeSource) -> bytes:
    r"""Decode a value to ``bytes`` following the conversion matrix.

    Conversion matrix:

    - ``bytes`` -- returned as-is (no copy);
    - ``bytearray`` -- converted to ``bytes`` (copied);
    - ``memoryview`` -- converted (``.tobytes()``);
    - ``bool`` -- checked before ``int``: ``False`` -> ``b"\x00"``,
      ``True`` -> ``b"\x01"``;
    - ``int`` -- big-endian ``to_bytes((data.bit_length() + 7) // 8 or 1, "big")``
      (the ``or 1`` gives ``0`` its single zero byte; 256 uses 2 bytes);
    - ``str`` -- optional ``0x``/``0X`` prefix skipped, odd-length hex
      left-padded with ``0``, then ``binascii.unhexlify(s.encode("ascii"))``;
      ASCII non-hex chars raise ``binascii.Error`` (a ``ValueError`` subclass)
      and non-ASCII characters propagate the ``UnicodeEncodeError``;
    - any other input -- :class:`TypeError` (kept for values reaching this
      function through untyped / dynamic callers).

    Returns:
        The decoded ``bytes``.

    Raises:
        TypeError: If *data* is not one of the accepted container types.
        ValueError: If *data* is a negative ``int`` or a string containing
            non-hex characters (``binascii.Error``).

    """
    if isinstance(data, bytes):
        return data
    if isinstance(data, bytearray):
        return bytes(data)
    if isinstance(data, memoryview):
        return data.tobytes()
    if isinstance(data, bool):
        return data.to_bytes(1, "big")
    if isinstance(data, int):
        if data < 0:
            msg = f"Cannot convert negative integer {data} to bytes"
            raise ValueError(msg)
        return data.to_bytes((data.bit_length() + 7) // 8 or 1, "big")
    if isinstance(data, str):
        s = data
        if s[:2] in {"0x", "0X"}:
            s = s[2:]
        if len(s) % 2 != 0:
            s = "0" + s  # upstream left-pads odd-length hex
        # Upstream: ascii-encode first (non-ASCII -> UnicodeEncodeError),
        # then unhexlify (ASCII non-hex -> binascii.Error). Both propagate
        # natively.
        return binascii.unhexlify(s.encode("ascii"))
    msg = f"Cannot convert {data!r} of type {type(data)} to bytes"
    raise TypeError(msg)
