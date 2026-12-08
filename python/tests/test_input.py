# SPDX-License-Identifier: GPL-3.0-only
"""The stacking API on sequence input: arrays and lists of image files."""

import gc
import os
import shutil
import signal
import subprocess
import sys
import threading
import time
import warnings
import weakref
from pathlib import Path

import focusforge as ff
import numpy as np
import pytest
import tifffile
from conftest import MANTIS, REAL
from focusforge import _api, _input
from focusforge._cli import find_cli

FRAMES = sorted((MANTIS / "frames").glob("*.tif"))


def arrays():
    return [tifffile.imread(path) for path in FRAMES]


def same(left, right):
    return np.array_equal(left.image, right.image) and np.array_equal(left.zmap, right.zmap)


def test_input_arrays_and_files(mantis_copy):
    assert len(FRAMES) == 3
    folder = ff.stack(mantis_copy, **REAL)
    from_files = ff.stack(FRAMES, **REAL)
    from_arrays = ff.stack(arrays(), **REAL)
    assert same(from_files, folder)
    assert same(from_arrays, folder)
    assert from_arrays.identity == from_files.identity == "stack-001"

    reversed_zmap = ff.stack(arrays()[::-1], **REAL).zmap
    supplied = (folder.zmap != ff.NO_SOURCE) & (reversed_zmap != ff.NO_SOURCE)
    assert np.mean(reversed_zmap[supplied] == 2 - folder.zmap[supplied]) >= 0.99


def noise(shape, dtype=np.uint16):
    return np.random.default_rng(2).integers(0, np.iinfo(dtype).max, shape, dtype)


@pytest.mark.parametrize(
    ("images", "message"),
    [
        ([np.zeros((8, 8), np.float32)], "frame 0.*float32"),
        ([noise((8, 8, 3)), noise((8, 8, 4))], r"frame 1.*\(8, 8, 4\)"),
        ([noise((8, 8, 4))], "frame 0"),
        ([noise((8, 8, 3)), noise((8, 9, 3))], "frame 1"),
        ([noise((8, 8)), noise((8, 8), np.uint8)], "frame 1.*uint8"),
        ([noise((8, 8)), FRAMES[0]], "frame 1"),
        ([FRAMES[0], noise((8, 8))], "frame 1"),
        ([FRAMES[0], MANTIS / "absent.tif"], "frame 1.*absent"),
        ([], "no frames"),
    ],
    ids=[
        "float",
        "alpha-second",
        "alpha",
        "shapes",
        "dtypes",
        "path-after-array",
        "array-after-path",
        "missing-file",
        "empty",
    ],
)
def test_input_validation(images, message, standin, tmp_path):
    # A started CLI would raise FocusForgeError instead.
    standin("fail")
    with pytest.raises((ValueError, FileNotFoundError), match=message):
        ff.stack(images, project_dir=tmp_path / "projects")
    assert list((tmp_path / "projects").iterdir()) == []


@pytest.mark.parametrize(
    ("shape", "dtype"),
    [((64, 64, 3), np.uint8), ((64, 64), np.uint16), ((64, 64), np.uint8)],
    ids=["rgb8", "grey16", "grey8"],
)
def test_input_validation_accepts(shape, dtype):
    result = ff.stack([noise(shape, dtype) for _ in range(3)], auto_crop=False, **REAL)
    assert result.image.shape == shape
    assert result.zmap.shape == shape[:2]
    assert result.image.dtype == np.uint16
    assert result._repr_png_()


def dated_frames(folder):
    """Four frames in two bursts, two hours apart by their capture time."""
    folder.mkdir()
    clocks = ["10:00:00", "10:00:01", "12:00:00", "12:00:01"]
    paths = []
    for index, clock in enumerate(clocks):
        path = folder / f"shot-{index}.tif"
        taken = (36867, "s", 0, f"2020:01:01 {clock}", True)
        tifffile.imwrite(path, noise((64, 64, 3)), photometric="rgb", extratags=[taken])
        paths.append(path)
    return paths


def test_input_one_stack(tmp_path):
    paths = dated_frames(tmp_path / "shots")
    before = [path.read_bytes() for path in paths]
    assert len(ff.stack_all(tmp_path / "shots", **REAL)) == 2
    assert ff.stack(paths, **REAL).ok
    assert [path.read_bytes() for path in paths] == before
    assert sorted((tmp_path / "shots").iterdir()) == paths


def test_input_generator():
    yielded = []

    def frames():
        for path in FRAMES:
            image = tifffile.imread(path)
            yielded.append(weakref.ref(image))
            yield image
            del image

    assert same(ff.stack(frames(), **REAL), ff.stack(arrays(), **REAL))
    gc.collect()
    assert len(yielded) == 3 and all(ref() is None for ref in yielded)


def test_input_generator_bounded(tmp_path, monkeypatch):
    release = threading.Event()
    imwrite = tifffile.imwrite

    def held(*args, **kwargs):
        release.wait(10)
        imwrite(*args, **kwargs)

    monkeypatch.setattr(tifffile, "imwrite", held)
    yielded, first_alive_at_end = [], []

    def frames():
        for index in range(30):
            if index == 29:
                gc.collect()
                first_alive_at_end.append(yielded[0]() is not None)
            image = noise((8, 8))
            yielded.append(weakref.ref(image))
            yield image
            del image

    target = tmp_path / "stack-001-frames"
    staging = threading.Thread(target=_input.stage, args=(frames(), target))
    staging.start()
    time.sleep(0.5)
    pulled_while_blocked = len(yielded)
    release.set()
    staging.join()
    # Four to eight writers, plus the frame waiting for one of them.
    assert 5 <= pulled_while_blocked <= 9
    assert first_alive_at_end == [False]
    assert len(list(target.iterdir())) == 30


SIZE = 3 * 64 * 64 * 3 * 2


@pytest.fixture
def ram(tmp_path, monkeypatch):
    """A stand-in RAM file system with plenty of memory behind it."""
    root = tmp_path / "ram"
    root.mkdir()
    monkeypatch.setattr(_input, "_RAM_ROOT", root)
    monkeypatch.setattr(_input, "_available_memory", lambda: 1 << 30)
    return root


@pytest.fixture
def stacked_from(monkeypatch):
    """The folders handed to ``focusforge-cli stack``."""
    folders = []
    run = _api._run

    def spy(argv, **kwargs):
        if argv[0] == "stack":
            folders.append(Path(argv[1]))
        return run(argv, **kwargs)

    monkeypatch.setattr(_api, "_run", spy)
    return folders


def cache_tmp():
    return Path(os.environ["FOCUSFORGE_CACHE_DIR"]) / "tmp"


@pytest.mark.skipif(sys.platform != "linux", reason="the RAM file system is used on Linux only")
@pytest.mark.parametrize("images", [arrays(), FRAMES], ids=["arrays", "files"])
def test_placement_in_ram(images, ram, stacked_from, monkeypatch):
    size = sum(os.path.getsize(path) for path in FRAMES) if images is FRAMES else SIZE
    # Exactly half of the available memory still fits.
    monkeypatch.setattr(_input, "_available_memory", lambda: 2 * size)
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        ff.stack(images, **REAL)
    assert stacked_from[0].is_relative_to(ram)
    assert list(ram.iterdir()) == []


@pytest.mark.skipif(sys.platform != "linux", reason="the RAM file system is used on Linux only")
@pytest.mark.parametrize("short", ["memory", "ram_file_system"])
def test_placement_too_big_warns(short, ram, stacked_from, monkeypatch):
    if short == "memory":
        monkeypatch.setattr(_input, "_available_memory", lambda: 2 * SIZE - 2)
    else:
        usage = shutil._ntuple_diskusage(SIZE, SIZE, 0)
        monkeypatch.setattr(_input.shutil, "disk_usage", lambda path: usage)
    with pytest.warns(UserWarning, match="memory") as caught:
        ff.stack(arrays(), **REAL)
    assert caught[0].filename == __file__
    assert stacked_from[0].is_relative_to(cache_tmp())
    assert list(cache_tmp().iterdir()) == []


@pytest.mark.parametrize("case", ["generator", "other_system", "folder"])
def test_placement_in_cache(case, ram, stacked_from, monkeypatch, mantis_copy):
    if case == "other_system":
        monkeypatch.setattr(_input.sys, "platform", "darwin")
    images = {"generator": iter(arrays()), "other_system": arrays(), "folder": mantis_copy}
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        ff.stack(images[case], **REAL)
    expected = mantis_copy if case == "folder" else cache_tmp()
    assert stacked_from[0].is_relative_to(expected)
    assert list(ram.iterdir()) == []
    assert list(cache_tmp().iterdir()) == []


@pytest.mark.skipif(sys.platform != "linux", reason="the RAM file system is used on Linux only")
@pytest.mark.parametrize(
    ("mode", "error"), [("fail", ff.FocusForgeError), ("wait-cancel", KeyboardInterrupt)]
)
def test_placement_removed_after_failure(mode, error, ram, stacked_from, standin):
    standin(mode)
    timer = threading.Timer(1.0, os.kill, (os.getpid(), signal.SIGINT))
    if mode == "wait-cancel":
        timer.start()
    try:
        with pytest.raises(error):
            ff.stack(arrays())
    finally:
        timer.cancel()
    assert stacked_from[0].is_relative_to(ram)
    assert list(ram.iterdir()) == []


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/meminfo")
def test_placement_available_memory():
    assert 1 << 20 < _input._available_memory() < 1 << 50


@pytest.mark.parametrize("images", [arrays(), FRAMES], ids=["arrays", "files"])
def test_project_sources_kept(images, tmp_path):
    projects = tmp_path / "projects"
    first = ff.stack(images, project_dir=projects, auto_crop=False, **REAL)
    assert first.project == projects / "stack-001.ffp"
    kept = sorted((projects / "stack-001-frames").iterdir())
    assert [path.name for path in kept] == ["00000.tif", "00001.tif", "00002.tif"]

    def snapshot():
        return [path.read_bytes() for path in [first.project, *kept]]

    before = snapshot()
    second = ff.stack(images, project_dir=projects, **REAL)
    assert second.project == projects / "stack-002.ffp"
    assert snapshot() == before

    # Reading a frame back opens the recorded source, in a new process.
    frame = tmp_path / "frame.tif"
    export = [find_cli(), "export", first.project, "--frame", "0", "--frame-output", frame]
    subprocess.run(export, cwd=tmp_path, check=True, capture_output=True)
    assert np.array_equal(tifffile.imread(frame), arrays()[0])


def test_project_sources_kept_names_exports_apart(tmp_path):
    out = tmp_path / "out"
    first = ff.stack(arrays(), out=out, **REAL)
    second = ff.stack(arrays()[::-1], out=out, **REAL)
    assert first.image_path == out / "stack-001.tif"
    assert second.image_path == out / "stack-002.tif"
    assert np.array_equal(tifffile.imread(first.zmap_path), first.zmap)


@pytest.mark.parametrize("refused", [["symlink"], ["symlink", "link"]], ids=["hard_link", "copy"])
def test_input_link_fallback(refused, tmp_path, monkeypatch):
    shutil.copytree(MANTIS / "frames", Path("frames"))

    def refuse(*args):
        raise OSError("refused")

    for name in refused:
        monkeypatch.setattr(_input.os, name, refuse)
    # Relative to the caller's cwd, not to the CLI's.
    paths = [Path("frames") / path.name for path in FRAMES]
    result = ff.stack(paths, project_dir=tmp_path / "projects", **REAL)
    kept = sorted((tmp_path / "projects" / "stack-001-frames").iterdir())
    assert result.ok and not any(path.is_symlink() for path in kept)
    assert [path.read_bytes() for path in kept] == [path.read_bytes() for path in FRAMES]
    assert kept[0].samefile(paths[0]) == (refused == ["symlink"])


@pytest.mark.parametrize("shape", [(8, 8, 3), (8, 8, 4), (8, 8)], ids=["rgb", "rgba", "grey"])
def test_input_validation_single_image(shape, standin, tmp_path):
    standin("fail")
    with pytest.raises(ValueError, match="one image.*sequence"):
        ff.stack(noise(shape), project_dir=tmp_path / "projects")
    assert list((tmp_path / "projects").iterdir()) == []
