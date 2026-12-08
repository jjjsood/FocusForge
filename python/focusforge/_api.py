# SPDX-License-Identifier: GPL-3.0-only
"""Runs focusforge-cli and turns what it writes into Python objects."""

import json
import math
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import zlib
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

from . import _input
from ._cli import find_cli


class FocusForgeError(RuntimeError):
    """focusforge-cli refused or failed a run; the message is its error text."""


@dataclass(eq=False)
class StackResult:
    """The outcome of one stack.

    Attributes:
        identity: the name the CLI reports the stack under: the input folder
            for a single stack, the stack's own name in a batch. A stack given
            as a sequence is ``stack-NNN``.
        ok: whether the stack completed.
        error: why it failed, else ``None``.
        image: the stacked image, uint16, (H, W, 3) or (H, W).
        zmap: uint16 (H, W) index of the source frame of every pixel,
            ``focusforge.NO_SOURCE`` where no frame supplied it.
        project: the kept project file, only with ``project_dir=``.
        image_path: the exported image, only with ``out=``.
        zmap_path: the exported Z-Map, only with ``out=``.

    In a notebook the result displays as a downscaled 8-bit preview.
    """

    identity: str
    ok: bool
    error: str | None = None
    image: object = field(default=None, repr=False)
    zmap: object = field(default=None, repr=False)
    project: Path | None = None
    image_path: Path | None = None
    zmap_path: Path | None = None

    def _repr_png_(self):
        if self.image is None:
            return None
        step = math.ceil(max(self.image.shape[:2]) / 512)
        preview = (self.image[::step, ::step] >> 8).astype("uint8")
        height, width = preview.shape[:2]
        colour = 2 if preview.ndim == 3 else 0
        header = struct.pack(">IIBBBBB", width, height, 8, colour, 0, 0, 0)
        # Each PNG row starts with its filter type, 0 for none.
        rows = b"".join(b"\0" + row.tobytes() for row in preview)
        return b"\x89PNG\r\n\x1a\n" + b"".join(
            struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
            for kind, data in ((b"IHDR", header), (b"IDAT", zlib.compress(rows)), (b"IEND", b""))
        )


def _absolute(path):
    return Path(os.path.abspath(path))


def _cache_dir():
    cache = _absolute(os.environ.get("FOCUSFORGE_CACHE_DIR") or Path.home() / ".cache/focusforge")
    cache.mkdir(parents=True, exist_ok=True)
    return cache


def _relay(stream, lines):
    for line in stream:
        lines.append(line)
        # Looked up per line: notebooks and test runners replace sys.stderr.
        sys.stderr.write(line)
        sys.stderr.flush()


def _tail(path, callback, finished):
    offset = 0
    while True:
        last = finished.wait(0.1)
        data = path.read_bytes()[offset:] if path.exists() else b""
        complete = data.rfind(b"\n") + 1
        offset += complete
        for line in data[:complete].splitlines():
            callback(json.loads(line))
        if last:
            return


def _run(argv, *, cancel_file=None, progress=True, capture_stdout=False):
    """Run the CLI in the cache directory; return (exit code, stdout, stderr).

    A callable ``progress`` receives the records of ``argv``'s
    ``--progress-file``. An interrupt creates ``cancel_file`` and waits for the
    CLI; without one, or on a second interrupt, the CLI is killed.

    Raises:
        KeyboardInterrupt: the run was interrupted or cancelled.
    """
    lines = []
    interrupted = False
    finished = threading.Event()
    tail = None
    with tempfile.TemporaryFile() as stdout, ThreadPoolExecutor(1) as pool:
        process = subprocess.Popen(
            [os.path.abspath(find_cli()), *argv],
            cwd=_cache_dir(),
            stdin=subprocess.DEVNULL,
            stdout=stdout if capture_stdout else subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            encoding="utf-8",
            errors="replace",
        )
        relay = threading.Thread(target=_relay, args=(process.stderr, lines), daemon=True)
        try:
            relay.start()
            if callable(progress):
                records = Path(argv[argv.index("--progress-file") + 1])
                tail = pool.submit(_tail, records, progress, finished)
            while process.returncode is None:
                try:
                    process.wait(timeout=0.1)
                except subprocess.TimeoutExpired:
                    pass
                except KeyboardInterrupt:
                    if interrupted or cancel_file is None:
                        process.kill()
                    else:
                        cancel_file.touch()
                    interrupted = True
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            finished.set()
            relay.join()
            process.stderr.close()
        stdout.seek(0)
        output = stdout.read()
    if interrupted or process.returncode == 130:
        raise KeyboardInterrupt
    if tail:
        tail.result()
    return process.returncode, output, "".join(lines)


def _stack_argv(
    folder,
    projects,
    run,
    *,
    algorithm="laplacian",
    gpu=True,
    progress=True,
    args=(),
    params=None,
    groups=None,
):
    argv = ["stack", str(folder), "-o", str(projects)]
    if algorithm is not None:
        argv += ["--algorithm", algorithm]
    argv += ["--status", str(run / "status.ndjson"), "--cancel-file", str(run / "cancel")]
    for key, value in (params or {}).items():
        if isinstance(value, bool):
            value = "true" if value else "false"
        argv += ["--set", f"{key.replace('_', '-')}={value}"]
    if not gpu:
        argv.append("--cpu")
    if progress is not True:
        argv.append("--no-progress")
    if callable(progress):
        argv += ["--progress-file", str(run / "progress.ndjson")]
    if groups is not None:
        argv += ["--groups", str(groups)]
    return argv + [str(arg) for arg in args]


def _export(record, directory):
    """Export one completed stack; return the image and Z-Map paths."""
    project = record["outputs"][0]
    image = directory / f"{Path(project).stem}.tif"
    zmap = directory / f"{Path(project).stem}-zmap.tif"
    code, _, stderr = _run(["export", project, "-o", str(image), "--zmap", str(zmap)])
    if code:
        raise FocusForgeError(stderr.strip())
    return image, zmap


def _modified(path):
    return path.stat().st_mtime_ns if path.exists() else None


def _stack(source, *, single, out, project_dir, progress, **options):
    import tifffile

    sequence = single and not isinstance(source, (str, bytes, os.PathLike))
    # Frames kept beside a project are not temporary, so they need no RAM.
    root = _input.ram_root(source) if sequence and project_dir is None else None
    if root is None:
        root = _cache_dir() / "tmp"
        root.mkdir(exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="focusforge-", dir=root))
    try:
        projects = _absolute(project_dir) if project_dir is not None else run / "projects"
        exports = _absolute(out) if out is not None else run / "exports"
        projects.mkdir(parents=True, exist_ok=True)
        exports.mkdir(parents=True, exist_ok=True)
        name = groups = None
        if sequence:
            name = _input.free_name(projects, exports)
            folder = (projects if project_dir is not None else run) / f"{name}-frames"
            groups = _input.stage(source, folder)
        else:
            folder = _absolute(source)
        argv = _stack_argv(folder, projects, run, progress=progress, groups=groups, **options)
        manifest = projects / "manifest.json"
        before = _modified(manifest)
        code, _, stderr = _run(argv, cancel_file=run / "cancel", progress=progress)

        # The CLI writes the manifest only once stacks ran, so a failure that
        # leaves it untouched is a refusal of the whole run.
        if code and _modified(manifest) == before:
            raise FocusForgeError(stderr.strip())
        status = run / "status.ndjson"
        text = status.read_text(encoding="utf-8") if status.exists() else ""
        records = [json.loads(line) for line in text.splitlines()]
        if single and not records:
            raise FocusForgeError(stderr.strip() or "the CLI reported no stack")
        if single and len(records) > 1:
            names = ", ".join(record["identity"] for record in records)
            raise ValueError(
                f"{source} holds {len(records)} stacks ({names}); use focusforge.stack_all"
            )

        results = []
        for record in records:
            result = StackResult(name or record["identity"], record["outcome"] == "completed")
            result.error = record["error"]
            if result.ok:
                image, zmap = _export(record, exports)
                result.image = tifffile.imread(image)
                result.zmap = tifffile.imread(zmap)
                if project_dir is not None:
                    result.project = Path(record["outputs"][0])
                if out is not None:
                    result.image_path, result.zmap_path = image, zmap
            results.append(result)
        return results
    finally:
        shutil.rmtree(run, ignore_errors=True)


def stack(
    images_or_folder,
    algorithm="laplacian",
    *,
    out=None,
    project_dir=None,
    gpu=True,
    progress=True,
    args=(),
    **params,
):
    """Focus-stack one stack of frames.

    Args:
        images_or_folder: a directory of frames, or one stack in the order
            given: a sequence of image file paths, or an iterable of NumPy
            arrays (``uint8`` or ``uint16``, (H, W) or (H, W, 3), all alike).
            Arrays are written as they arrive, so one must not be changed after
            it was handed over. The input folder and files are never written.
        algorithm: an id from ``algorithms()``. This beats the algorithm of a
            preset, so pass ``None`` to take it from ``args=["--preset", path]``.
        out: keep the exported image and Z-Map TIFFs in this directory.
        project_dir: keep the project file in this directory. For a sequence
            the frames it re-reads are kept there too, in ``<name>-frames``
            (links where possible, so keep the listed files).
        gpu: ``False`` forces the CPU path.
        progress: ``True`` prints the CLI's progress, ``False`` silences it, a
            callable receives each progress record (a dict with ``stage``,
            ``done`` and ``total``) on another thread.
        args: further ``focusforge-cli stack`` flags, passed verbatim. The CLI
            runs in the cache directory, so paths here must be absolute.
        **params: parameters by name, ``auto_crop=True`` for ``auto-crop``.

    Returns:
        A ``StackResult``.

    Raises:
        FocusForgeError: the run was refused or the stack failed.
        ValueError: the folder holds several stacks (use ``stack_all``), or a
            frame of a sequence is unusable.
        FileNotFoundError: a listed file does not exist.
        KeyboardInterrupt: the run was interrupted.
    """
    (result,) = _stack(
        images_or_folder,
        single=True,
        out=out,
        project_dir=project_dir,
        progress=progress,
        algorithm=algorithm,
        gpu=gpu,
        args=args,
        params=params,
    )
    if not result.ok:
        raise FocusForgeError(result.error)
    return result


def stack_all(
    folder,
    algorithm="laplacian",
    *,
    out=None,
    project_dir=None,
    gpu=True,
    progress=True,
    args=(),
    **params,
):
    """Focus-stack every stack the CLI detects under ``folder``, one after another.

    The arguments are those of ``stack``, except that only a folder is taken.

    Returns:
        A list of ``StackResult``, one per stack. A failed stack has ``ok``
        false and carries its ``error``.

    Raises:
        FocusForgeError: the run was refused before any stack ran, or a
            completed stack could not be exported.
        KeyboardInterrupt: the run was interrupted.
    """
    return _stack(
        folder,
        single=False,
        out=out,
        project_dir=project_dir,
        progress=progress,
        algorithm=algorithm,
        gpu=gpu,
        args=args,
        params=params,
    )


def algorithms():
    """Return the algorithms and parameters, as ``focusforge-cli algorithms --json``."""
    code, output, stderr = _run(["algorithms", "--json"], capture_stdout=True)
    if code:
        raise FocusForgeError(stderr.strip())
    return json.loads(output)
