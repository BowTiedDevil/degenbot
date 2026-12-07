"""Relay-posture holder for the settlement submission seam.

The posture decides *where* signed bytes are broadcast: the resolved
``strategy.settlement.endpoints`` of the typed config (explicit set, or the
pinned revert-protecting default set) — owned by the Rust readiness
resolution, never by driver-side env reads. A live runner that booted past
the readiness gate always carries a non-empty posture here.

Nonce issuance is *not* here. The process-wide Rust ``NonceAuthority`` is
the one issuer for every signing path; the settlement seam seeds it from the
submission-time chain read before stamping.
"""

from __future__ import annotations

from typing import Never


class RelayPostureRefused(RuntimeError):
    """A retired relay-posture verb was called.

    The retired name stays reachable only so a caller still spelling it meets a
    typed refusal naming the replacement, rather than a different answer under
    the same name.
    """


class RelayPostureUnsettled(RuntimeError):
    """The relay posture was constructed without settled settlement endpoints.

    A live runner that boots past the readiness gate always carries non-empty
    endpoints, so reaching this constructor means a gate was bypassed; the
    session must abort rather than degrade a broadcast to the public mempool.
    """

    def __init__(self) -> None:
        super().__init__(
            "RelayPosture requires settled settlement endpoints; the boot gate "
            "should have refused a live session before reaching this constructor"
        )


class RelayPosture:
    """The session's relay posture.

        Constructed once per session from the resolved settlement endpoints;
    an
        empty list is impossible past the boot gate (a live runner without
        settled endpoints refuses to start rather than degrade to the public
        mempool). This is a posture holder only; the nonce itself is issued by
        the Rust authority at sign time.
    """

    def __init__(self, relay_urls: list[str] | tuple[str, ...]) -> None:
        self._relay_urls = list(relay_urls)
        if not self._relay_urls:
            raise RelayPostureUnsettled

    @property
    def relay_urls(self) -> list[str]:
        """The posture-defining relay URLs (a defensive copy)."""
        return list(self._relay_urls)

    @property
    def enabled(self) -> bool:
        """True iff relay-postured."""
        return bool(self._relay_urls)

    @staticmethod
    def reserve_base(*_args: object, **_kwargs: object) -> Never:
        """Retired verb: the relay posture reserves no nonce.

        Nonce issuance belongs to the process-wide Rust ``NonceAuthority``, which
        the settlement seam seeds from the submission-time chain read and leases
        per transaction. A Python-side reservation would hand the caller a nonce
        the authority never issued, so the name survives only to refuse.

        Raises:
            RelayPostureRefused: On every call.

        """
        msg = (
            "RelayPosture.reserve_base is retired: nonce issuance belongs to the "
            "Rust NonceAuthority (seeded from the submission-time chain read). No "
            "nonce is reserved and none is returned."
        )
        raise RelayPostureRefused(msg)
