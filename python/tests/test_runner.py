# SPDX-License-Identifier: GPL-3.0-only
"""How a CLI run is driven: interrupt, exit codes, stderr and progress."""

import io
import os
import signal
import subprocess
import sys
import threading
from pathlib import Path

import focusforge as ff
import pytest
from conftest import REAL
from focusforge import _api


def run_folders():
    return list((Path(os.environ["FOCUSFORGE_CACHE_DIR"]) / "tmp").glob("focusforge-*"))


def test_interrupt_cancels(standin, mantis_copy):
    marker = standin("wait-cancel")
    timer = threading.Timer(1.0, os.kill, (os.getpid(), signal.SIGINT))
    timer.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            ff.stack(mantis_copy)
    finally:
        timer.cancel()
    assert marker.exists(), "the CLI did not get to finish after the cancel file appeared"
    assert run_folders() == []


def test_interrupt_twice_kills(standin, mantis_copy, monkeypatch):
    # The relay stand-in never reads the cancel file.
    standin("relay")
    kills = []
    kill = subprocess.Popen.kill
    monkeypatch.setattr(subprocess.Popen, "kill", lambda self: (kills.append(self), kill(self)))
    timers = [threading.Timer(t, os.kill, (os.getpid(), signal.SIGINT)) for t in (1.0, 1.6)]
    for timer in timers:
        timer.start()
    try:
        with pytest.raises(KeyboardInterrupt):
            ff.stack(mantis_copy)
    finally:
        for timer in timers:
            timer.cancel()
    assert len(kills) == 1


def test_interrupt_exit_code_error(standin, mantis_copy):
    standin("fail")
    with pytest.raises(ff.FocusForgeError, match="error: stand-in refusal"):
        ff.stack(mantis_copy)
    assert run_folders() == []


def test_stderr_relay_is_live(standin, monkeypatch):
    marker = standin("relay")

    class Sink(io.StringIO):
        def write(self, text):
            if "stand-in running" in text:
                marker.touch()
            return super().write(text)

    sink = Sink()
    monkeypatch.setattr(sys, "stderr", sink)
    code, _, stderr_text = _api._run([])
    assert code == 0, "the line reached sys.stderr only after the run"
    assert "stand-in running" in sink.getvalue()
    assert "stand-in running" in stderr_text


def test_progress_callable(mantis_copy):
    records = []
    ff.stack(mantis_copy, progress=records.append, **REAL)
    assert records
    assert all({"stage", "done", "total"} <= record.keys() for record in records)


def test_progress_callable_error_propagates(mantis_copy):
    def broken(record):
        raise LookupError("broken callback")

    with pytest.raises(LookupError, match="broken callback"):
        ff.stack(mantis_copy, progress=broken, **REAL)
    assert run_folders() == []


def test_progress_true_relays_text(mantis_copy, capsys):
    ff.stack(mantis_copy, **REAL)
    assert "stack complete" in capsys.readouterr().err


def test_progress_false_passes_flag(mantis_copy, capsys):
    argv = _api._stack_argv(mantis_copy, mantis_copy, mantis_copy, progress=False)
    assert "--no-progress" in argv
    ff.stack(mantis_copy, progress=False, **REAL)
    assert "stack complete" not in capsys.readouterr().err
