# SPDX-License-Identifier: GPL-3.0-only
"""Shared fixtures: the mantis stack, an isolated cache and a stand-in CLI."""

import os
import shutil
import sys
from pathlib import Path

import pytest

MANTIS = Path(__file__).resolve().parents[2] / "fixtures" / "mantis-64"
REAL = {"align": False, "gpu": False}

_STANDIN = """#!{python}
import sys, time
from pathlib import Path

marker = Path({marker!r})
mode = {mode!r}
if mode == "fail":
    print("error: stand-in refusal", file=sys.stderr)
    sys.exit(2)
print("stand-in running", file=sys.stderr, flush=True)
if mode == "wait-cancel":
    cancel = Path(sys.argv[sys.argv.index("--cancel-file") + 1])
    deadline = time.monotonic() + 10
    while not cancel.exists():
        if time.monotonic() > deadline:
            sys.exit(1)
        time.sleep(0.02)
    time.sleep(0.3)
    marker.touch()
    sys.exit(130)
if mode == "relay":
    deadline = time.monotonic() + 10
    while not marker.exists():
        if time.monotonic() > deadline:
            sys.exit(1)
        time.sleep(0.02)
"""


@pytest.fixture(autouse=True)
def isolated_dirs(tmp_path, monkeypatch):
    """A cache directory that does not exist yet and a separate, empty cwd."""
    monkeypatch.setenv("FOCUSFORGE_CACHE_DIR", str(tmp_path / "cache"))
    (tmp_path / "cwd").mkdir()
    monkeypatch.chdir(tmp_path / "cwd")


@pytest.fixture
def mantis_copy(tmp_path):
    return Path(shutil.copytree(MANTIS, tmp_path / "mantis"))


@pytest.fixture
def standin(tmp_path, monkeypatch):
    """Point FOCUSFORGE_CLI at a script; returns the marker file it shares.

    ``wait-cancel`` exits 130 once the cancel file appears and leaves the
    marker; ``fail`` exits 2; ``relay`` exits 0 once the caller creates the
    marker, 1 after ten seconds without it.
    """
    if os.name == "nt":
        pytest.skip("the stand-in CLI is a shebang script")

    def install(mode):
        marker = tmp_path / "marker"
        script = tmp_path / "standin-cli"
        script.write_text(_STANDIN.format(python=sys.executable, marker=str(marker), mode=mode))
        script.chmod(0o755)
        monkeypatch.setenv("FOCUSFORGE_CLI", str(script))
        return marker

    return install
