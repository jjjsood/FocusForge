#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Repeat summary, page-cache drop and op lists for timing runs of focusforge-cli.

Usage: tools/perf-summary.py summary [--json] REPORT...
       tools/perf-summary.py drop-cache PATH...
       tools/perf-summary.py ops N --frames F --width W --height H
       tools/perf-summary.py --selftest
Exit:  0 done, 1 refused or unreadable, 2 usage error (drop-cache: also where
       the operating system offers no page-cache drop).
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile


class Refused(Exception):
    """A report set or input that cannot be summarized; the message is the one line printed."""


# Keys whose values must agree across the reports of one command.
IDENTITY = {
    "stack": ("input", "frames", "algorithm", "params", "backend", "tile_size"),
    "export": ("project", "checkpoint", "format", "format_options"),
    "retouch": ("project", "ops"),
}


def _kind(rep: dict) -> str:
    if "stages" in rep:
        return "stack"
    if "format" in rep and "wrote" in rep:
        return "export"
    if "ops" in rep and "checkpoints" in rep:
        return "retouch"
    raise Refused("not a stack, export or retouch --json report")


def _differs(key: str, a, na: str, b, nb: str) -> Refused:
    return Refused(f"{key} differs: {json.dumps(a)} ({na}) vs {json.dumps(b)} ({nb})")


def _number(rep: dict, key: str, name: str) -> float:
    value = rep.get(key)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise Refused(f"{name}: {key} is not a number: {json.dumps(value)}")
    return value


def _load(path: str) -> dict:
    try:
        with open(path) as fh:
            rep = json.load(fh)
    except (OSError, ValueError) as exc:
        raise Refused(f"{path}: {exc}") from exc
    if not isinstance(rep, dict):
        raise Refused(f"{path}: not a JSON object")
    return rep


def _spread(values) -> dict:
    return {"min": min(values), "median": statistics.median(values), "max": max(values)}


def summarize(paths) -> dict:
    """Minimum, median and maximum per non-null stage and of `wall_seconds`.

    Every report is compared with the first; the first difference in kind,
    identity key, `align` presence or stage nullness raises `Refused`.
    """
    reports = [_load(p) for p in paths]
    kind = _kind(reports[0])
    first, first_name = reports[0], paths[0]
    for rep, name in zip(reports[1:], paths[1:]):
        other = _kind(rep)
        if other != kind:
            raise _differs("kind", kind, first_name, other, name)
        for key in IDENTITY[kind]:
            if rep.get(key) != first.get(key):
                raise _differs(key, first.get(key), first_name, rep.get(key), name)
        if kind == "stack":
            present = lambda r: "null" if r.get("align") is None else "present"  # noqa: E731
            if present(rep) != present(first):
                raise _differs("align", present(first), first_name, present(rep), name)
            for stage in sorted(set(first["stages"]) | set(rep["stages"])):
                a, b = first["stages"].get(stage), rep["stages"].get(stage)
                if (a is None) != (b is None):
                    raise _differs(f"stages.{stage}", a, first_name, b, name)
    out = {"kind": kind, "runs": len(reports)}
    if kind == "stack":
        names = [s for s, v in first["stages"].items() if v is not None]
        out["stages"] = {
            s: _spread([_number(r["stages"], s, n) for r, n in zip(reports, paths)]) for s in names
        }
    out["wall_seconds"] = _spread([_number(r, "wall_seconds", n) for r, n in zip(reports, paths)])
    return out


def _table(summary: dict) -> str:
    rows = [(name, spread) for name, spread in summary.get("stages", {}).items()]
    rows.append(("wall", summary["wall_seconds"]))
    lines = [f"{summary['kind']}, {summary['runs']} runs (seconds)", f"{'':10} {'min':>10} {'median':>10} {'max':>10}"]
    lines += [f"{n:10} {s['min']:10.3f} {s['median']:10.3f} {s['max']:10.3f}" for n, s in rows]
    return "\n".join(lines)


def _cache_drop_unavailable():
    """The reason a page-cache drop is not possible here, or `None`."""
    if not hasattr(os, "posix_fadvise"):
        return "os.posix_fadvise is missing; a cold run here needs the operating system's own step"
    if shutil.which("fincore") is None:
        return "fincore (util-linux) is missing; a cold run here needs the operating system's own step"
    return None


def drop_cache(paths) -> list:
    """Drops the page cache of each file (a directory stands for its regular files,
    not recursive) and returns the files still resident afterwards."""
    files = []
    for path in paths:
        if os.path.isdir(path):
            files += sorted(e.path for e in os.scandir(path) if e.is_file())
        else:
            files.append(path)
    resident = []
    for path in files:
        try:
            fd = os.open(path, os.O_RDONLY)
        except OSError as exc:
            raise Refused(f"{path}: {exc}") from exc
        try:
            os.fsync(fd)  # DONTNEED leaves dirty pages
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)
        res = subprocess.run(["fincore", "-n", "-b", "-o", "RES", path], capture_output=True, text=True)
        if res.returncode != 0 or not res.stdout.split():
            raise Refused(f"{path}: fincore failed: {res.stderr.strip()}")
        if int(res.stdout.split()[0]) != 0:
            resident.append(path)
    return resident


def stroke_ops(count: int, frames: int, width: int, height: int) -> list:
    """`count` brush strokes in the shape `retouch --ops` reads: stroke i from frame
    i mod `frames`, a diagonal inside the image shifted right by i pixels modulo a
    tenth of the width, so consecutive strokes overlap and every point stays in
    bounds."""
    radius = max(1.0, min(width, height) / 32)
    span = max(1, width // 10)
    ops = []
    for i in range(count):
        dx = i % span
        points = [(0.2, 0.2), (0.45, 0.5), (0.7, 0.8)]
        path = [{"x": int(fx * width) + dx, "y": int(fy * height)} for fx, fy in points]
        ops.append({"brush-stroke": {"source_id": i % frames, "path": path, "radius": radius, "softness": 0.5}})
    return ops


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="perf-summary.py",
        description="Summarize repeated focusforge-cli timing runs, drop the page cache of input files "
        "and generate op lists for `focusforge-cli retouch --ops`.",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("summary", help="min, median and max of K `--json` reports of one command")
    s.add_argument("--json", action="store_true", help="print one JSON object instead of the table")
    s.add_argument("reports", nargs="+", metavar="REPORT")
    d = sub.add_parser("drop-cache", help="drop the page cache of files (Linux) and check it with fincore")
    d.add_argument("paths", nargs="+", metavar="PATH")
    o = sub.add_parser("ops", help="print N brush-stroke ops as a JSON array")
    o.add_argument("count", type=int, metavar="N")
    for flag in ("frames", "width", "height"):
        o.add_argument(f"--{flag}", type=int, required=True)
    return parser


def main(argv=None) -> int:
    argv = sys.argv[1:] if argv is None else list(argv)
    if argv == ["--selftest"]:
        return _selftest()
    try:
        args = _parser().parse_args(argv)
    except SystemExit as exc:
        return exc.code if isinstance(exc.code, int) else 2
    try:
        if args.command == "summary":
            result = summarize(args.reports)
            print(json.dumps(result, indent=2) if args.json else _table(result))
        elif args.command == "drop-cache":
            reason = _cache_drop_unavailable()
            if reason:
                print(f"perf-summary: {reason}", file=sys.stderr)
                return 2
            resident = drop_cache(args.paths)
            if resident:
                raise Refused("still resident after the drop: " + ", ".join(resident))
        else:
            if min(args.count, args.frames, args.width, args.height) < 1:
                print("perf-summary: N, --frames, --width and --height must be positive", file=sys.stderr)
                return 2
            print(json.dumps(stroke_ops(args.count, args.frames, args.width, args.height)))
    except Refused as exc:
        print(f"perf-summary: {exc}", file=sys.stderr)
        return 1
    return 0


# ----------------------------------------------------------------------------- selftest


def _selftest() -> int:
    """Known answers for `summary`, a refusal, `ops` and the `drop-cache` exit code."""

    def run(*argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            return main(list(argv)), out.getvalue(), err.getvalue()

    def stack(setup, levels=5):
        return {"input": "frames", "frames": ["a.tif"], "algorithm": "laplacian", "backend": "cpu", "tile_size": 512,
                "params": [{"id": "levels", "value": levels}], "align": None,
                "stages": {"setup": setup, "develop": None}, "wall_seconds": 2 * setup}

    def summary(tmp, reports):
        paths = []
        for i, rep in enumerate(reports):
            paths.append(os.path.join(tmp, f"run{i}.json"))
            with open(paths[-1], "w") as fh:
                json.dump(rep, fh)
        return run("summary", "--json", *paths)

    with tempfile.TemporaryDirectory() as tmp:
        for setups, median in (((6.0, 1.0, 2.0), 2.0), ((10.0, 1.0, 3.0, 2.0), 2.5)):
            code, out, _ = summary(tmp, [stack(s) for s in setups])
            got = json.loads(out)
            assert code == 0 and got["stages"] == {"setup": {"min": 1.0, "median": median, "max": max(setups)}}, out
            assert got["wall_seconds"]["median"] == 2 * median, out
        code, _, err = summary(tmp, [stack(1.0), stack(1.0, levels=6)])
        assert code == 1 and len(err.splitlines()) == 1 and "params" in err, err
        code, out, _ = run("ops", "7", "--frames", "3", "--width", "512", "--height", "384")
        sources = [s["brush-stroke"]["source_id"] for s in json.loads(out)]
        assert code == 0 and sources == [i % 3 for i in range(7)], out[:200]
        saved, os.environ["PATH"] = os.environ.get("PATH", ""), ""
        try:
            code, _, err = run("drop-cache", tmp)
        finally:
            os.environ["PATH"] = saved
        assert code == 2 and len(err.splitlines()) == 1, (code, err)
    print("perf-summary selftest ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
