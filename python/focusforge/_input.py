# SPDX-License-Identifier: GPL-3.0-only
"""Puts a sequence of images into a folder the CLI can stack."""

import itertools
import json
import os
import shutil
import sys
import threading
import warnings
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

_RAM_ROOT = Path("/dev/shm")


def _available_memory():
    try:
        with open("/proc/meminfo", encoding="ascii") as meminfo:
            for line in meminfo:
                if line.startswith("MemAvailable:"):
                    return int(line.split()[1]) * 1024
    except OSError:
        pass
    return 0


def _size(images):
    """The bytes the staged frames take, ``None`` when that is unknown."""
    if not isinstance(images, (list, tuple)):
        return getattr(images, "nbytes", None)
    return sum(
        getattr(image, "nbytes", 0)
        if not isinstance(image, (str, os.PathLike))
        # A missing file is reported by stage(), with its frame number.
        else os.path.getsize(image) if os.path.isfile(image) else 0
        for image in images
    )


def ram_root(images):
    """The RAM file system if the frames of ``images`` fit there, else ``None``.

    Warns when they are too large for it.
    """
    size = _size(images)
    if size is None or sys.platform != "linux" or not _RAM_ROOT.is_dir():
        return None
    # The file system can be far smaller than the memory, as in containers.
    room = min(_available_memory(), shutil.disk_usage(_RAM_ROOT).free) // 2
    if size <= room:
        return _RAM_ROOT
    warnings.warn(
        f"{size >> 20} MiB of frames do not fit in memory; staging them on disk",
        stacklevel=4,
    )
    return None


def free_name(*folders):
    """The first ``stack-NNN`` that none of ``folders`` holds yet."""
    for number in itertools.count(1):
        name = f"stack-{number:03d}"
        taken = (f"{name}-frames", f"{name}.ffp", f"{name}.tif")
        if not any((folder / entry).exists() for folder in folders for entry in taken):
            return name


def _link(source, target):
    try:
        os.symlink(source, target)
    except OSError:
        try:
            os.link(source, target)
        except OSError:
            shutil.copy2(source, target)


def _check_array(index, image, first):
    import numpy as np

    if not isinstance(image, np.ndarray):
        raise ValueError(f"frame {index}: expected a NumPy array, got {type(image).__name__}")
    if image.dtype not in (np.uint8, np.uint16):
        raise ValueError(f"frame {index}: dtype must be uint8 or uint16, got {image.dtype}")
    if image.ndim != 2 and not (image.ndim == 3 and image.shape[2] == 3):
        raise ValueError(f"frame {index}: shape must be (H, W) or (H, W, 3), got {image.shape}")
    if first and (image.shape, image.dtype) != first:
        raise ValueError(
            f"frame {index}: {image.dtype} {image.shape} differs from "
            f"frame 0, {first[1]} {first[0]}"
        )


def stage(images, frames_dir):
    """Write or link ``images`` into the new folder ``frames_dir``, in order.

    Arrays are written by a thread pool as they arrive, so one must not be
    changed after it was handed over.

    ``frames_dir`` is named ``<name>-frames``. Returns the groups file written
    beside it, which makes the frames one stack called ``<name>``.

    The images are all file paths or all arrays. On any failure the folder is
    removed again.

    Raises:
        ValueError: an array has an unsupported type or shape, or there is none.
        FileNotFoundError: a listed file does not exist.
    """
    import tifffile

    # Iterating one image yields its rows, which would pass as grey frames.
    shape = getattr(images, "shape", None)
    if shape is not None and (len(shape) == 2 or (len(shape) == 3 and shape[2] in (3, 4))):
        raise ValueError(f"got one image of shape {shape}; pass a sequence of images")
    writers = min(8, max(4, os.cpu_count() or 4))
    # Keeps a generator from running ahead of the writers.
    slots = threading.Semaphore(writers)
    frames_dir.mkdir()
    try:
        files = first = None
        names, writes = [], []
        with ThreadPoolExecutor(writers) as pool:
            for index, image in enumerate(images):
                is_file = isinstance(image, (str, os.PathLike))
                if files is None:
                    files = is_file
                if is_file != files:
                    raise ValueError(f"frame {index}: file paths and arrays cannot be mixed")
                if is_file:
                    source = Path(os.path.abspath(image))
                    if not source.is_file():
                        raise FileNotFoundError(f"frame {index}: no file {source}")
                    names.append(f"{index:05d}{source.suffix}")
                    _link(source, frames_dir / names[-1])
                else:
                    _check_array(index, image, first)
                    first = first or (image.shape, image.dtype)
                    photometric = "rgb" if image.ndim == 3 else "minisblack"
                    names.append(f"{index:05d}.tif")
                    slots.acquire()
                    write = pool.submit(
                        tifffile.imwrite, frames_dir / names[-1], image, photometric=photometric
                    )
                    write.add_done_callback(lambda _: slots.release())
                    writes.append(write)
        for write in writes:
            write.result()
        if not names:
            raise ValueError("no frames to stack")
    except BaseException:
        shutil.rmtree(frames_dir, ignore_errors=True)
        raise
    name = frames_dir.name.removesuffix("-frames")
    groups = frames_dir.with_name(f"{name}-groups.toml")
    # A JSON string or list of strings is also valid TOML.
    groups.write_text(
        f"[[group]]\nname = {json.dumps(name)}\nframes = {json.dumps(names)}\n", encoding="utf-8"
    )
    return groups
