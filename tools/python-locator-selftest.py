#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Selftest for focusforge._cli.find_cli() against a fake installed distribution."""
from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "python"))

from focusforge._cli import find_cli  # noqa: E402

NAME = "focusforge-cli.exe" if os.name == "nt" else "focusforge-cli"


def executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"#!/bin/sh\n")
    path.chmod(0o755)
    return path


class FindCli(unittest.TestCase):
    def setUp(self) -> None:
        # A fresh directory per case: importlib.metadata caches lookups by directory.
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.site = self.root / "site"
        self.site.mkdir()
        # Site packages are dropped so that a real install cannot answer.
        path = [str(self.site)] + [entry for entry in sys.path if "-packages" not in entry]
        for patch in (mock.patch.object(sys, "path", path), mock.patch.dict(os.environ)):
            patch.start()
            self.addCleanup(patch.stop)
        os.environ.pop("FOCUSFORGE_CLI", None)

    def install(self, *record: str) -> None:
        info = self.site / "focusforge-1.2.3.dist-info"
        info.mkdir()
        (info / "METADATA").write_text("Metadata-Version: 2.4\nName: focusforge\nVersion: 1.2.3\n")
        (info / "RECORD").write_text("".join(f"{entry},,\n" for entry in record))

    def refused(self, *needles: str) -> None:
        with self.assertRaises(FileNotFoundError) as caught:
            find_cli()
        for needle in ("FOCUSFORGE_CLI", *needles):
            self.assertIn(needle, str(caught.exception))

    def test_returns_the_recorded_binary(self) -> None:
        binary = executable(self.root / "bin" / NAME)
        self.install("focusforge/__init__.py", f"../bin/{NAME}")
        self.assertEqual(find_cli(), binary)
        os.environ["FOCUSFORGE_CLI"] = ""
        self.assertEqual(find_cli(), binary)

    def test_override_wins_over_the_record(self) -> None:
        executable(self.root / "bin" / NAME)
        self.install(f"../bin/{NAME}")
        override = executable(self.root / "elsewhere" / "my-cli")
        os.environ["FOCUSFORGE_CLI"] = str(override)
        self.assertEqual(find_cli(), override)

    def test_missing_override_is_not_replaced_by_the_record(self) -> None:
        executable(self.root / "bin" / NAME)
        self.install(f"../bin/{NAME}")
        missing = self.root / "nowhere" / NAME
        os.environ["FOCUSFORGE_CLI"] = str(missing)
        self.refused(str(missing))

    def test_record_without_the_binary(self) -> None:
        self.install("focusforge/__init__.py")
        self.refused()

    def test_recorded_binary_absent_from_disk(self) -> None:
        self.install(f"../bin/{NAME}")
        self.refused()

    def test_no_distribution(self) -> None:
        self.refused()

    def test_path_is_never_searched(self) -> None:
        decoy = executable(self.root / "decoy" / NAME)
        os.environ["PATH"] = str(decoy.parent)
        self.refused()
        self.install("focusforge/__init__.py")
        self.refused()


if __name__ == "__main__":
    unittest.main()
