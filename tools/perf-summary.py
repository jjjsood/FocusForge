#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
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
    """Synthetic reports and files whose answers are known by construction."""
    failed = 0
    total = 0

    def ok(label: str, cond: bool, detail: str = "") -> None:
        nonlocal failed, total
        total += 1
        if cond:
            print(f"ok   {label}")
        else:
            failed += 1
            print(f"FAIL {label}" + (f": {detail}" if detail else ""))

    def run(argv):
        out, err = io.StringIO(), io.StringIO()
        real = sys.stdout, sys.stderr
        sys.stdout, sys.stderr = out, err
        try:
            code = main(argv)
        finally:
            sys.stdout, sys.stderr = real
        return code, out.getvalue(), err.getvalue()

    def stack(stages, **over):
        rep = {
            "input": "frames",
            "frames": ["a.tif", "b.tif", "c.tif"],
            "algorithm": "laplacian",
            "params": [{"id": "levels", "value": 5}],
            "backend": "cpu",
            "tile_size": 512,
            "align": {"frames": 3},
            "stages": {"warp_write": None, **stages},
            "wall_seconds": sum(v for v in stages.values() if v is not None),
        }
        rep.update(over)
        return rep

    def export(wall, **over):
        rep = {
            "project": "p.ffproj",
            "wrote": ["out.tif"],
            "checkpoint": "abc123",
            "format": "tiff",
            "format_options": {"tiff_compression": "none"},
            "wall_seconds": wall,
        }
        rep.update(over)
        return rep

    def retouch(wall, **over):
        rep = {"project": "p.ffproj", "from": "abc", "checkpoints": ["d1", "d2"], "ops": 100, "wall_seconds": wall}
        rep.update(over)
        return rep

    def summary(tmp, reports, *flags):
        paths = []
        for i, rep in enumerate(reports):
            path = os.path.join(tmp, f"run{i}.json")
            with open(path, "w") as fh:
                json.dump(rep, fh)
            paths.append(path)
        return run(["summary", *flags, *paths])

    with tempfile.TemporaryDirectory(prefix="perf-summary-selftest-") as tmp:
        # --- K = 3, TIFF stack: develop null, odd median
        tiff = [
            stack({"setup": 0.5, "develop": None, "align": 2.0, "fuse": 4.0, "finalize": 0.5}),
            stack({"setup": 0.25, "develop": None, "align": 3.0, "fuse": 5.0, "finalize": 1.0}),
            stack({"setup": 0.75, "develop": None, "align": 1.0, "fuse": 6.0, "finalize": 0.5}),
        ]
        code, out, _ = summary(tmp, tiff, "--json")
        got = json.loads(out) if code == 0 else {}
        want = {
            "setup": [0.25, 0.5, 0.75],
            "align": [1.0, 2.0, 3.0],
            "fuse": [4.0, 5.0, 6.0],
            "finalize": [0.5, 0.5, 1.0],
        }
        ok("K=3 stack exits 0", code == 0, str(code))
        ok(
            "K=3 stack min/median/max per stage, null stages left out",
            got.get("kind") == "stack"
            and got.get("runs") == 3
            and got.get("stages") == {k: dict(zip(("min", "median", "max"), v)) for k, v in want.items()}
            and got.get("wall_seconds") == {"min": 7.0, "median": 8.25, "max": 9.25},
            out,
        )
        code, out, _ = summary(tmp, tiff)
        ok(
            "K=3 stack table has a row per stage and the wall",
            code == 0 and all(row in out for row in ("setup", "align", "fuse", "finalize", "wall")) and "develop" not in out,
            out,
        )

        # --- K = 4, RAW stack: develop a number, even median is the mean of the middle two
        raw = [
            stack({"setup": 1.0, "develop": d, "align": a, "fuse": f, "finalize": 1.0})
            for d, a, f in ((10.0, 2.0, 3.0), (20.0, 4.0, 3.0), (30.0, 6.0, 5.0), (40.0, 8.0, 9.0))
        ]
        code, out, _ = summary(tmp, raw, "--json")
        got = json.loads(out) if code == 0 else {}
        stages = got.get("stages", {})
        ok(
            "K=4 stack develop min/median/max, median the mean of the middle two",
            stages.get("develop") == {"min": 10.0, "median": 25.0, "max": 40.0}
            and stages.get("align") == {"min": 2.0, "median": 5.0, "max": 8.0}
            and stages.get("fuse") == {"min": 3.0, "median": 4.0, "max": 9.0}
            and got.get("wall_seconds") == {"min": 17.0, "median": 36.0, "max": 59.0},
            out,
        )

        # --- export and retouch: wall_seconds only
        for label, reports in (
            ("export", [export(w) for w in (2.0, 1.0, 4.0, 3.0)]),
            ("retouch", [retouch(w) for w in (2.0, 1.0, 4.0, 3.0)]),
        ):
            code, out, _ = summary(tmp, reports, "--json")
            got = json.loads(out) if code == 0 else {}
            ok(
                f"K=4 {label} wall_seconds min/median/max, no stages",
                got.get("kind") == label
                and got.get("runs") == 4
                and got.get("wall_seconds") == {"min": 1.0, "median": 2.5, "max": 4.0}
                and "stages" not in got,
                out,
            )

        # --- refusals: exit 1, one line naming the key and both values
        base = stack({"setup": 1.0, "develop": None, "align": 2.0, "fuse": 3.0, "finalize": 1.0})
        cases = [
            ("backend", base, {**base, "backend": "Vulkan"}, "backend", "cpu", "Vulkan"),
            ("input", base, {**base, "input": "other"}, "input", "frames", "other"),
            ("frames", base, {**base, "frames": ["a.tif"]}, "frames", base["frames"], ["a.tif"]),
            ("algorithm", base, {**base, "algorithm": "depth-map"}, "algorithm", "laplacian", "depth-map"),
            ("params", base, {**base, "params": [{"id": "levels", "value": 6}]}, "params", base["params"], [{"id": "levels", "value": 6}]),
            ("tile_size", base, {**base, "tile_size": 1024}, "tile_size", 512, 1024),
            ("align", base, {**base, "align": None}, "align", "present", "null"),
            (
                "stage null against number",
                base,
                {**base, "stages": {**base["stages"], "develop": 1.5}},
                "stages.develop",
                None,
                1.5,
            ),
            ("export checkpoint", export(1.0), export(1.0, checkpoint="def456"), "checkpoint", "abc123", "def456"),
            ("export format", export(1.0), export(1.0, format="png"), "format", "tiff", "png"),
            (
                "export format_options",
                export(1.0),
                export(1.0, format_options={"tiff_compression": "deflate"}),
                "format_options",
                {"tiff_compression": "none"},
                {"tiff_compression": "deflate"},
            ),
            ("export project", export(1.0), export(1.0, project="q.ffproj"), "project", "p.ffproj", "q.ffproj"),
            ("retouch ops", retouch(1.0), retouch(1.0, ops=200), "ops", 100, 200),
            ("retouch project", retouch(1.0), retouch(1.0, project="q.ffproj"), "project", "p.ffproj", "q.ffproj"),
            ("mixed kinds", base, export(1.0), "kind", "stack", "export"),
        ]
        for label, a, b, key, va, vb in cases:
            code, _, err = summary(tmp, [a, a, b])
            lines = err.strip().splitlines()
            ok(
                f"refuses {label}: exit 1, one line naming the key and both values",
                code == 1
                and len(lines) == 1
                and key in lines[0]
                and json.dumps(va) in lines[0]
                and json.dumps(vb) in lines[0],
                f"exit {code}: {err!r}",
            )

        # --- unreadable input and usage
        code, _, err = run(["summary", os.path.join(tmp, "missing.json")])
        ok("unreadable report: exit 1, one line", code == 1 and len(err.strip().splitlines()) == 1, f"exit {code}: {err!r}")
        bad = os.path.join(tmp, "bad.json")
        with open(bad, "w") as fh:
            fh.write("not json")
        code, _, err = run(["summary", bad])
        ok("report that is not JSON: exit 1, one line", code == 1 and len(err.strip().splitlines()) == 1, f"exit {code}: {err!r}")
        code, _, _ = run([])
        ok("no subcommand: exit 2", code == 2, str(code))
        code, _, _ = run(["summary"])
        ok("summary without reports: exit 2", code == 2, str(code))

        # --- ops: N in-bounds strokes in the shape retouch --ops reads
        code, out, _ = run(["ops", "7", "--frames", "3", "--width", "512", "--height", "384"])
        try:
            strokes = [s["brush-stroke"] for s in json.loads(out)]
        except (ValueError, KeyError, TypeError):
            strokes = []
        ok(
            "ops 7 --frames 3: 7 strokes, sources i mod 3, every point in bounds",
            code == 0
            and len(strokes) == 7
            and [s["source_id"] for s in strokes] == [i % 3 for i in range(7)]
            and all(0 <= p["x"] < 512 and 0 <= p["y"] < 384 for s in strokes for p in s["path"]),
            out[:200],
        )
        code, out, _ = run(["ops", "400", "--frames", "18", "--width", "512", "--height", "384"])
        big = [s["brush-stroke"] for s in json.loads(out)] if code == 0 else []
        ok(
            "ops 400: in bounds throughout, consecutive strokes shifted and overlapping",
            len(big) == 400
            and all(0 <= p["x"] < 512 and 0 <= p["y"] < 384 for s in big for p in s["path"])
            and big[1]["path"][0]["x"] - big[0]["path"][0]["x"] == 1
            and big[1]["path"][0]["x"] - big[0]["path"][0]["x"] < big[0]["radius"],
        )

        # --- drop-cache without the operating system's tools: exit 2 with the reason
        real_path = os.environ.get("PATH", "")
        os.environ["PATH"] = ""
        try:
            code, _, err = run(["drop-cache", os.path.join(tmp, "run0.json")])
        finally:
            os.environ["PATH"] = real_path
        ok("drop-cache without fincore: exit 2, one line", code == 2 and len(err.strip().splitlines()) == 1, f"exit {code}: {err!r}")

    # --- drop-cache on a real file; under the repo's .scratch, as /tmp may be tmpfs
    scratch = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), ".scratch")
    os.makedirs(scratch, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="perf-summary-selftest-", dir=scratch) as d:
        probe = os.path.join(d, "probe.bin")
        with open(probe, "wb") as fh:
            fh.write(os.urandom(8 << 20))
            fh.flush()
            os.fsync(fh.fileno())
        with open(probe, "rb") as fh:
            while fh.read(1 << 20):
                pass
        before = _resident(probe) if _cache_drop_unavailable() is None else 0
        code, _, err = run(["drop-cache", d])
        if code == 2:
            print(f"SKIP drop-cache on a written file: {err.strip()}")
        else:
            ok("drop-cache on an fsynced, read-back file: exit 0", code == 0, f"exit {code}: {err!r}")
            ok("probe file resident before the drop", before > 0, str(before))
            ok("drop-cache leaves 0 resident bytes", _resident(probe) == 0, str(_resident(probe)))
        code, _, err = run(["drop-cache", os.path.join(d, "absent.bin")])
        ok("drop-cache of a missing file: not 0", code != 0, f"exit {code}: {err!r}")

    print(f"{total - failed}/{total} passed")
    return 1 if failed else 0


def _resident(path: str) -> int:
    import subprocess

    out = subprocess.run(["fincore", "-n", "-b", "-o", "RES", path], capture_output=True, text=True, check=True)
    return int(out.stdout.split()[0])


if __name__ == "__main__":
    sys.exit(main())
