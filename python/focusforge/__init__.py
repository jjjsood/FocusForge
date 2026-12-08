# SPDX-License-Identifier: GPL-3.0-only
"""Python package for the FocusForge focus stacker."""

from importlib.metadata import PackageNotFoundError, version

from ._api import FocusForgeError, StackResult, algorithms, stack, stack_all

__all__ = ["NO_SOURCE", "FocusForgeError", "StackResult", "algorithms", "stack", "stack_all"]

# The Z-Map value of a pixel no frame supplied.
NO_SOURCE = 65535

try:
    __version__ = version("focusforge")
except PackageNotFoundError:
    # A source checkout imported without installing.
    __version__ = "0+unknown"
