"""A boot's log records belong to the boot that produced them.

The Rust `tracing` subscriber forwards to Python `logging` through the queue
drainer in `rust/crates/shells/degenbot-python/src/python_log_layer.rs`: a record
is pushed on the emitting thread and written by the drainer thread on its own
schedule, so the write resolves `sys.stdout` at *write* time. A record a boot
emits can therefore be written tens of milliseconds after the boot returned --
and, under GIL starvation, after the boot's *test* finished, landing in whatever
capture is current then. That is how a `WARN [driver_boot] chain binding
unverified this boot ...` line from an earlier test's engine boot prefixed the
pure-stdout contract of
`tests/test_feature_lane_inventory.py::test_the_generated_filter_excludes_the_live_probe_and_the_abort_repro`
(carded VTGI4B).

The contract this file pins: a record emitted inside a boot is written into the
stream that was current when the boot ran, never into a stream installed later.
The repro models the bridge's delivery latency by parking the console writer
(`_ConsolePipeline`'s stopped arm, the same barrier `pytest_sessionfinish` uses),
so the write cannot happen inside the boot unless the bridge delivers the boot's
records before the boot returns.
"""

from __future__ import annotations

import sys
import time


class _Recorder:
    """A `sys.stdout` stand-in that keeps every chunk written to it."""

    def __init__(self) -> None:
        self.chunks: list[str] = []

    @property
    def text(self) -> str:
        return "".join(self.chunks)

    def write(self, chunk: str) -> int:
        self.chunks.append(chunk)
        return len(chunk)

    def flush(self) -> None:
        pass

    @property
    def closed(self) -> bool:
        return False


def test_a_boot_writes_its_records_into_the_boot_capture_not_a_later_one() -> None:
    """A boot's records are written while the boot runs, never into a later capture.

    Two captures are modelled in-process: the boot capture (current while the
    engine boots) and a later capture (installed once the boot has returned, as
    the next test's capture is). The boot's own record must be in the first and
    absent from the second.

    The console writer is parked for the boot, so a bridge that only forwards a
    boot record *after* the boot returns cannot write it inside the boot capture
    -- the write is forced to happen wherever the bridge delivers it. The sleep
    after the boot is a scheduling allowance, not an assertion: it is four times
    the drainer's 50 ms flush interval, so a bridge with no boot scope has
    certainly handed the record to the Python side by then.
    """
    import degenbot.logging as dl
    from degenbot.bot import driver_boot
    from tests.helpers.seam import ArbitrageEngine
    from tests.helpers.seam import Bot as CoreBot

    # The bridge and the ambient runtime install once per process; the engine
    # boot below is what this test scopes.
    driver_boot()

    boot_capture = _Recorder()
    later_capture = _Recorder()
    real_stdout = sys.stdout

    # Park the console writer: records queue, nothing is written. The engine boot
    # dials `tests/ambient_config.toml`'s dead endpoint, so the boot always emits
    # its "chain binding unverified" WARN.
    dl._console_pipeline.stop()  # the arming seam pytest_sessionfinish owns
    try:
        sys.stdout = boot_capture
        ArbitrageEngine(py_bot=CoreBot(1))
        sys.stdout = real_stdout
        # A bridge with no boot scope hands the record over on this side of the
        # boot boundary; give it the drainer's own flush interval to do so.
        time.sleep(0.2)
        # The next test's capture begins here.
        dl._console_pipeline.start()
        sys.stdout = later_capture
        dl.flush_console_log()
        sys.stdout = real_stdout
    finally:
        sys.stdout = real_stdout
        dl.flush_console_log()

    assert "chain binding unverified" in boot_capture.text, (
        "the engine boot's WARN never reached the capture that was current while "
        f"the boot ran; the whole boot capture is {boot_capture.text!r}"
    )
    assert "chain binding unverified" not in later_capture.text, (
        "a finished boot's WARN was written into a capture installed after it "
        f"returned: {later_capture.text!r}"
    )
