# SPDX-License-Identifier: GPL-3.0-only
"""Locates the focusforge-cli binary that belongs to this package."""

import os
from importlib.metadata import PackageNotFoundError, distribution
from pathlib import Path

_OVERRIDE = "FOCUSFORGE_CLI"


def find_cli() -> Path:
    """Return the path of focusforge-cli.

    ``FOCUSFORGE_CLI``, when set, names the binary. Otherwise it is the one in
    the installed-file record of the ``focusforge`` distribution. ``PATH`` is
    never searched, so a FocusForge installed elsewhere cannot answer.

    Raises:
        FileNotFoundError: the override or the recorded binary is not a file,
            or there is no record of one.
    """
    override = os.environ.get(_OVERRIDE)
    if override:
        if Path(override).is_file():
            return Path(override)
        raise FileNotFoundError(f"{_OVERRIDE} points to {override}, which is not a file")

    name = "focusforge-cli.exe" if os.name == "nt" else "focusforge-cli"
    try:
        files = distribution("focusforge").files or []
    except PackageNotFoundError:
        files = []
    entry = next((file for file in files if file.name == name), None)
    if entry and (binary := Path(entry.locate()).resolve()).is_file():
        return binary
    raise FileNotFoundError(
        f"the installed focusforge package has no {name}; "
        f"set {_OVERRIDE} to the path of a focusforge-cli binary"
    )
