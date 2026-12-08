# SPDX-License-Identifier: GPL-3.0-only
"""The example notebook runs against the package and leaves its inputs alone."""

import json
from pathlib import Path

import focusforge as ff
import numpy as np
from conftest import MANTIS
from test_stack import snapshot

NOTEBOOK = Path(__file__).resolve().parents[1] / "examples" / "focusforge.ipynb"


def test_notebook(monkeypatch):
    notebook = json.loads(NOTEBOOK.read_text(encoding="utf-8"))
    assert notebook["nbformat"] == 4
    cells = [cell for cell in notebook["cells"] if cell["cell_type"] == "code"]
    for cell in cells:
        assert cell["outputs"] == [] and cell["execution_count"] is None

    folders = (MANTIS, MANTIS.parent / "open-two-stacks", NOTEBOOK.parent)
    before = [snapshot(folder) for folder in folders]
    monkeypatch.chdir(NOTEBOOK.parent)
    shown = []
    # Jupyter provides display(); a plain interpreter does not.
    names = {"display": shown.append}
    for number, cell in enumerate(cells):
        exec(compile("".join(cell["source"]), f"code cell {number}", "exec"), names)

    result = names["result"]
    assert result.image.dtype == np.uint16 and result.image.shape == (64, 64, 3)
    assert result in shown
    assert np.array_equal(names["from_files"].image, result.image)
    assert np.array_equal(names["from_arrays"].image, result.image)

    assert [stack.ok for stack in names["batch"]] == [True, True]

    comparison = names["comparison"]
    [soft] = [a for a in ff.algorithms()["algorithms"] if a["id"] == "weighted-average"]
    [exponent] = [p for p in soft["params"] if p["id"] == "weight-exponent"]
    low, high = (f"weight-exponent={exponent['kind'][end]}" for end in ("min", "max"))
    assert {"laplacian", "weighted-average", "depth-map", low, high} <= set(comparison)
    assert {stack.image.shape for stack in comparison.values()} == {result.image.shape}
    assert not np.array_equal(comparison[low].image, comparison[high].image)

    assert names["counts"].sum() + names["no_source"] == 64 * 64

    assert [snapshot(folder) for folder in folders] == before
