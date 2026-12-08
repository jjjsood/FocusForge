# SPDX-License-Identifier: GPL-3.0-only
"""The stacking API on folder input."""

import json
import os
import shutil
import struct
import subprocess
import zlib
from pathlib import Path

import focusforge as ff
import numpy as np
import pytest
import tifffile
from conftest import MANTIS, REAL
from focusforge import _api
from focusforge._cli import find_cli


def snapshot(folder):
    return {
        str(path.relative_to(folder)): path.read_bytes()
        for path in sorted(folder.rglob("*"))
        if path.is_file()
    }


def two_stacks(tmp_path):
    parent = tmp_path / "batch"
    for name in ("first", "second"):
        shutil.copytree(MANTIS, parent / name)
    return parent


def broken_batch(tmp_path):
    """One good stack and one whose second frame has another size."""
    parent = tmp_path / "batch"
    shutil.copytree(MANTIS, parent / "good")
    shutil.copytree(MANTIS, parent / "bad")
    frame = parent / "bad" / "frames" / "01.tif"
    tifffile.imwrite(frame, np.zeros((32, 48, 3), np.uint16), photometric="rgb")
    return parent


def test_stack_mantis(mantis_copy):
    # auto_crop is on by default and trims this stack to 60 by 60.
    result = ff.stack(mantis_copy, algorithm="laplacian", auto_crop=False, **REAL)
    assert result.ok and result.error is None
    assert result.image.dtype == np.uint16 and result.image.shape == (64, 64, 3)
    assert result.zmap.dtype == np.uint16 and result.zmap.shape == (64, 64)
    assert ff.NO_SOURCE == 65535
    assert set(result.zmap.ravel().tolist()) <= {0, 1, 2, ff.NO_SOURCE}
    assert (result.project, result.image_path, result.zmap_path) == (None, None, None)


def decode_png(data):
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    chunks, offset = {}, 8
    while offset < len(data):
        (length,) = struct.unpack_from(">I", data, offset)
        kind = data[offset + 4 : offset + 8]
        body = data[offset + 8 : offset + 8 + length]
        (crc,) = struct.unpack_from(">I", data, offset + 8 + length)
        assert crc == zlib.crc32(kind + body)
        chunks[kind] = body
        offset += 12 + length
    assert b"IEND" in chunks
    width, height, depth, colour = struct.unpack_from(">IIBB", chunks[b"IHDR"])
    assert depth == 8
    channels = {0: 1, 2: 3}[colour]
    raw = np.frombuffer(zlib.decompress(chunks[b"IDAT"]), np.uint8)
    rows = raw.reshape(height, 1 + width * channels)
    assert not rows[:, 0].any(), "every row uses filter 0"
    return rows[:, 1:].reshape(height, width, channels)


@pytest.mark.parametrize(
    ("shape", "preview"),
    [((1000, 37, 3), (500, 19, 3)), ((3, 700), (2, 350, 1))],
    ids=["rgb", "grey"],
)
def test_repr_png(shape, preview):
    image = np.random.default_rng(1).integers(0, 65536, shape, np.uint16)
    pixels = decode_png(ff.StackResult("x", True, image=image)._repr_png_())
    assert pixels.shape == preview
    assert np.array_equal(pixels, (image[::2, ::2] >> 8).reshape(preview))


def test_repr_png_without_image():
    assert ff.StackResult("x", False, error="no")._repr_png_() is None


def test_input_untouched(mantis_copy, tmp_path):
    before = snapshot(mantis_copy)
    cache = Path(os.environ["FOCUSFORGE_CACHE_DIR"])
    assert not cache.exists()
    ff.stack(mantis_copy, **REAL)
    ff.stack_all(mantis_copy, **REAL)
    assert snapshot(mantis_copy) == before
    assert (cache / ".scratch").is_dir()
    assert list(Path.cwd().iterdir()) == []


def test_argv_mapping_flags(tmp_path):
    argv = _api._stack_argv(
        tmp_path / "in",
        tmp_path / "out",
        tmp_path / "run",
        algorithm=None,
        gpu=False,
        args=["--preset", "/p.toml"],
        params={"auto_crop": True, "align": False, "levels": 4, "sigma": 1.5},
    )
    assert argv[:4] == ["stack", str(tmp_path / "in"), "-o", str(tmp_path / "out")]
    assert "--algorithm" not in argv
    assert "--cpu" in argv
    sets = [argv[i + 1] for i, flag in enumerate(argv) if flag == "--set"]
    assert sets == ["auto-crop=true", "align=false", "levels=4", "sigma=1.5"]
    assert argv[-2:] == ["--preset", "/p.toml"]
    default = _api._stack_argv(tmp_path, tmp_path, tmp_path)
    assert default[default.index("--algorithm") + 1] == "laplacian"
    assert "--cpu" not in default and "--no-progress" not in default


@pytest.mark.parametrize("call", [ff.stack, ff.stack_all], ids=["stack", "stack_all"])
def test_argv_mapping_unknown_keyword(call, mantis_copy, tmp_path):
    projects = tmp_path / "projects"
    with pytest.raises(ff.FocusForgeError, match="bogus-key"):
        call(mantis_copy, project_dir=projects, bogus_key=1, **REAL)
    assert not (projects / "manifest.json").exists()


@pytest.mark.parametrize("call", [ff.stack, ff.stack_all], ids=["stack", "stack_all"])
def test_argv_mapping_refusal_after_an_earlier_run(call, mantis_copy, tmp_path):
    projects = tmp_path / "projects"
    ff.stack(mantis_copy, project_dir=projects, **REAL)
    with pytest.raises(ff.FocusForgeError, match="bogus-key"):
        call(mantis_copy, project_dir=projects, bogus_key=1, **REAL)


def test_project_dir_keeps_project(mantis_copy, tmp_path):
    projects = tmp_path / "new" / "projects"
    result = ff.stack(mantis_copy, project_dir=projects, **REAL)
    assert result.project == projects / "mantis.ffp"
    assert result.project.exists()


def test_project_dir_absent_leaves_nothing(mantis_copy):
    ff.stack(mantis_copy, **REAL)
    cache = Path(os.environ["FOCUSFORGE_CACHE_DIR"])
    assert list((cache / "tmp").iterdir()) == []
    assert list(cache.rglob("*.ffp")) == []


def test_project_dir_out_exports(mantis_copy):
    # Relative, so it names a folder under the caller's cwd, not the CLI's.
    result = ff.stack(mantis_copy, out="exports/new", **REAL)
    assert result.image_path == Path.cwd() / "exports" / "new" / "mantis.tif"
    assert result.zmap_path == Path.cwd() / "exports" / "new" / "mantis-zmap.tif"
    assert np.array_equal(tifffile.imread(result.image_path), result.image)
    assert np.array_equal(tifffile.imread(result.zmap_path), result.zmap)


def test_stack_all_partial_failure(tmp_path):
    results = ff.stack_all(broken_batch(tmp_path), **REAL)
    by_name = {result.identity: result for result in results}
    assert sorted(by_name) == ["bad", "good"]
    assert by_name["good"].ok and by_name["good"].image.shape == (60, 60, 3)
    bad = by_name["bad"]
    assert not bad.ok and bad.error
    assert bad.image is None and bad.zmap is None


def test_stack_all_failure_raises_in_stack(tmp_path):
    parent = broken_batch(tmp_path)
    (failed,) = ff.stack_all(parent / "bad", **REAL)
    with pytest.raises(ff.FocusForgeError) as caught:
        ff.stack(parent / "bad", **REAL)
    assert str(caught.value) == failed.error


def test_algorithms_match_cli():
    output = subprocess.run(
        [find_cli(), "algorithms", "--json"], capture_output=True, check=True
    ).stdout

    def parameter_ids(document):
        return {a["id"]: [p["id"] for p in a["params"]] for a in document["algorithms"]}

    listed = ff.algorithms()
    assert "laplacian" in parameter_ids(listed)
    assert parameter_ids(listed) == parameter_ids(json.loads(output))


def test_several_stacks_raises(tmp_path):
    with pytest.raises(ValueError, match="stack_all") as caught:
        ff.stack(two_stacks(tmp_path), **REAL)
    assert "first" in str(caught.value) and "second" in str(caught.value)
