"""Settlement-arbitrage runtime driver (``BotRunner``) companion package.

This is the Python-companion ``stays-python`` cockpit over the
Rust-owned engine: it owns config, discovery/registration, result consumption,
and dispatch orchestration — never pool/engine state (ADR-003: ``Bot`` is the
single Rust state owner; ADR-006: ``Bot`` is the per-chain orchestrator, this
package is its deployment cockpit).

The package presents one face: the driver cockpit. Public surface (what this
module re-exports):

- :class:`BotRunner` — the operator verbs over one session
  (``start / run / enqueue_path / trigger_discovery / shutdown``).
- :class:`Session` — the one owner of a pump session's coordination state, with
  its lifecycle FSM (:class:`SessionPhase`, and :class:`PhaseError` as the
  operator-facing refusal) and the test construction seam
  (:meth:`Session.for_test`).
- :class:`InjectedActors` / :class:`ResolvedSessionActors` — the optional
  construction inputs and the one resolved collaborator record a session
  carries (the gate they are converted through, :class:`SessionConstructionGate`,
  is imported by its own module path).
- :class:`ActivationGateRefused` — the activation gate's boot refusal.
- :class:`ArbitrageConfig` — the unified frozen config (``build``).
- The build family (``build_paths`` / ``ConstructionContext`` /
  ``BuildPathsOptions``) and the CLI arg parser (:mod:`degenbot.runner.cli`).
  The crawl itself is the ENGINE's, behind its crate-root door
  (``degenbot_bot::crawl``): this package resolves the configuration and renders
  the engine's fold.

Everything else — ``_consume`` / ``_dispatch`` / ``_render`` / ``identity`` and
the rest — is imported by its own module path; the root re-exports only the
surface above.
"""

from degenbot.runner._actors import ActivationGateRefused
from degenbot.runner._session_construction import InjectedActors, ResolvedSessionActors
from degenbot.runner._session_phase import PhaseError, SessionPhase
from degenbot.runner.bot_runner import BotRunner
from degenbot.runner.build_paths import (
    BuildPathsOptions,
    ConstructionContext,
    build_paths,
)
from degenbot.runner.config import ArbitrageConfig
from degenbot.runner.session import Session

__all__ = [
    "ActivationGateRefused",
    "ArbitrageConfig",
    "BotRunner",
    "BuildPathsOptions",
    "ConstructionContext",
    "InjectedActors",
    "PhaseError",
    "ResolvedSessionActors",
    "Session",
    "SessionPhase",
    "build_paths",
]
