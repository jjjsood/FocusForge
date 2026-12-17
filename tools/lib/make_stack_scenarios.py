#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Camera-style folders for the stack-detection rules -- stdlib only.

Each folder under `stack-detection/` holds small frames of the `mantis-64`
crops with a standard EXIF sub-IFD and a synthetic MakerNote, plus the split a
folder open should propose for it (`expected.toml`). Output is deterministic.

The three JPEG seeds in `stack-scenario-seeds/` were encoded once with Pillow:

    python3 -c "import sys; sys.path.insert(0,'tools/lib'); import rawtiff; from PIL import Image; [Image.frombytes('RGB',(64,64),rawtiff.read_rect(f'fixtures/mantis-64/frames/{i:02d}.tif',0,0,64,64)[1::2]).save(f'tools/lib/stack-scenario-seeds/mantis-64-{i:02d}.jpg',quality=85) for i in range(3)]"
"""

from __future__ import annotations

import datetime
import functools
import os
import struct
from typing import NamedTuple

import rawtiff

SEEDS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "stack-scenario-seeds")
START = datetime.datetime(2026, 5, 14, 10, 0, 0)
NAME_PREFIX = "P514"  # camera naming: P, month, day, four-digit file number

# camera -> (Make, Model, LensModel, focal length in mm)
CAMERAS = {
    "om": ("OM Digital Solutions", "OM-1", "OM 90mm F3.5 Macro IS PRO", 90),
    "plain": ("OM Digital Solutions", "OM-1", "OM 90mm F3.5 Macro IS PRO", 90),  # no MakerNote
    "damaged": ("OM Digital Solutions", "OM-1", "OM 90mm F3.5 Macro IS PRO", 90),
    "panasonic": ("Panasonic", "DC-G9M2", "LUMIX G MACRO 30/F2.8", 30),
    "canon": ("Canon", "Canon EOS R7", "RF100mm F2.8 L MACRO IS USM", 100),
    "fuji": ("FUJIFILM", "X-T5", "XF80mmF2.8 R LM OIS WR Macro", 80),
}

# OM DriveMode: (mode, mode bits, shooting mode)
DRIVES = {
    "bracket": (5, 0x40, 0),  # Focus Bracketing
    "burst": (1, 0, 0x03),  # Sequential H
    "procap": (1, 0, 0x49),  # ProCap SH2
    "single": (0, 0, 0x01),  # Single Shot
}


class Run(NamedTuple):
    """Consecutive frames of one expected group."""

    group: str
    count: int
    at: float | None  # seconds after START; None writes no capture time
    step: float  # seconds between frames
    camera: str
    drive: str | None  # key of DRIVES
    shot: int  # camera sequence number of the first frame
    sub: bool  # write SubSecTimeOriginal
    f_number: float
    focus: tuple | None  # (first distance in mm, step in mm)
    skip: int  # file numbers left out before the run
    composite: int  # images stacked in camera; 0 for an ordinary frame
    composite_tag: bool  # also write EXIF CompositeImage


def run(group, count, at, step=1.0, *, camera="om", drive=None, shot=1, sub=False,
        f_number=4.0, focus=None, skip=0, composite=0, composite_tag=False) -> Run:
    return Run(group, count, at, step, camera, drive, shot, sub, f_number, focus, skip,
               composite, composite_tag)


class Scenario(NamedTuple):
    about: str
    runs: tuple
    groups: tuple  # (group, reason, confidence, kind), in the order proposed
    jpeg: bool = False
    first_number: int = 1


bracket = functools.partial(run, drive="bracket", focus=(200, 2))
burst = functools.partial(run, drive="burst", sub=True, focus=(250, 0))
procap = functools.partial(run, drive="procap", sub=True, focus=(250, 0))
plain = functools.partial(run, camera="plain")


def _sequences(*groups, kind="focus-bracket", first="directory"):
    """Complete camera sequences: every later group starts at a counter restart."""
    return tuple(
        (group, first if index == 0 else "camera-sequence", "confident", kind)
        for index, group in enumerate(groups)
    )


SCENARIOS = {
    "om-two-brackets-same-second": Scenario(
        "Two focus brackets of 15 shots, all stamped with the same second, no sub-seconds.",
        (bracket("a", 15, 0, 0), bracket("b", 15, 0, 0)),
        _sequences("a", "b"),
    ),
    "om-burst-then-bracket": Scenario(
        "A Sequential H burst of 20 frames at 0.1 s, a 3 s pause, then a bracket of 10.",
        (burst("a", 20, 0, 0.1), bracket("b", 10, 4.9, 0.2, sub=True)),
        (("a", "directory", "confident", "burst"), ("b", "camera-sequence", "confident", "focus-bracket")),
        jpeg=True,
    ),
    "om-procap-two-bursts": Scenario(
        "Two ProCap bursts at 50 frames per second, 2.5 s apart.",
        (procap("a", 20, 0, 0.02), procap("b", 20, 2.88, 0.02)),
        _sequences("a", "b", kind="pro-capture"),
    ),
    "om-bracket-long-interval": Scenario(
        "One bracket of 12 shots with a 90 s pause after shot 6; the shot counter runs on.",
        (bracket("a", 6, 0, 2), bracket("a", 6, 100, 2, shot=7, focus=(212, 2))),
        _sequences("a"),
    ),
    "om-bracket-missing-shot": Scenario(
        "A bracket whose shot 7 is missing from the folder.",
        (bracket("a", 6, 0), bracket("a", 8, 7, shot=8, focus=(214, 2), skip=1)),
        (("a", "directory", "unsure", "focus-bracket"),),
    ),
    "om-in-camera-composite": Scenario(
        "A bracket of 15 shots followed by the image the camera stacked from them.",
        (bracket("a", 15, 0), run("c", 1, 16, composite=15, composite_tag=True)),
        (("a", "directory", "confident", "focus-bracket"), ("c", "composite", "confident", "composite")),
    ),
    "manual-slow-stack": Scenario(
        "A hand-focused stack at one frame every 8 s with one 30 s pause; no MakerNote.",
        (plain("a", 6, 0, 8), plain("a", 6, 70, 8)),
        (("a", "directory", "likely", "manual"),),
    ),
    "manual-long-pause": Scenario(
        "The same 8 s rhythm, but with a 70 s pause: two stacks.",
        (plain("a", 6, 0, 8), plain("b", 6, 110, 8)),
        (("a", "directory", "likely", "manual"), ("b", "rhythm", "likely", "manual")),
    ),
    "manual-aperture-change": Scenario(
        "Ten frames at f/4, a 5 s pause, ten frames at f/8.",
        (plain("a", 10, 0), plain("b", 10, 14, f_number=8.0)),
        (("a", "directory", "likely", "manual"), ("b", "exposure", "likely", "manual")),
    ),
    "manual-focus-reset": Scenario(
        "Single shots at an even rhythm; the focus distance rises, jumps back and rises again.",
        (
            run("a", 8, 0, 2, drive="single", focus=(200, 5)),
            run("b", 8, 16, 2, drive="single", focus=(200, 5)),
        ),
        (("a", "directory", "likely", "manual"), ("b", "focus-reset", "likely", "manual")),
    ),
    "singles-and-stack": Scenario(
        "Three test shots 20 s apart, then a stack at one frame per second.",
        (plain("s", 1, 0), plain("s", 1, 20), plain("s", 1, 40), plain("a", 10, 60)),
        (("a", "rhythm", "likely", "manual"), ("s", "singles", "likely", "singles")),
    ),
    "panasonic-bracket-pair": Scenario(
        "Two Panasonic focus brackets of 10 shots, 2 s apart.",
        (
            run("a", 10, 0, 0.5, camera="panasonic", drive="bracket", sub=True),
            run("b", 10, 6.5, 0.5, camera="panasonic", drive="bracket", sub=True),
        ),
        _sequences("a", "b"),
        jpeg=True,
    ),
    "canon-bracket-no-index": Scenario(
        "Two Canon focus brackets at 0.2 s with a 5 s pause; Canon records no shot number.",
        (
            run("a", 12, 0, 0.2, camera="canon", drive="bracket", sub=True),
            run("b", 12, 7.2, 0.2, camera="canon", drive="bracket", sub=True),
        ),
        (("a", "directory", "likely", "focus-bracket"), ("b", "rhythm", "likely", "focus-bracket")),
    ),
    "filenumber-rollover": Scenario(
        "One stack across the file-number rollover from 9999 to 0001.",
        (plain("a", 4, 0, 2),),
        (("a", "directory", "likely", "manual"),),
        first_number=9998,
    ),
    "reference-like-61": Scenario(
        "61 frames with gaps of 0 or 1 s and no sub-seconds.",
        (plain("a", 61, 0, 0.5),),
        (("a", "directory", "likely", "manual"),),
    ),
    "no-capture-time": Scenario(
        "Frames that carry no capture time at all.",
        (plain("a", 6, None),),
        (("a", "directory", "likely", "manual"),),
    ),
    "om-mixed-day": Scenario(
        "One card: two brackets, a burst and a bracket, two ProCap bursts, a bracket with its "
        "in-camera stack, then three test shots and a hand-focused stack.",
        (
            bracket("a", 15, 0, 0),
            bracket("b", 15, 0, 0),
            burst("c", 20, 600, 0.1),
            bracket("d", 10, 604.9, 0.2, sub=True),
            procap("e", 20, 1200, 0.02),
            procap("f", 20, 1202.88, 0.02),
            bracket("g", 15, 1800),
            run("x", 1, 1816, composite=15),
            run("s", 1, 2400, drive="single"),
            run("s", 1, 2420, drive="single"),
            run("s", 1, 2440, drive="single"),
            run("h", 10, 2460, drive="single", focus=(200, 5)),
        ),
        (
            *_sequences("a", "b"),
            ("c", "camera-sequence", "confident", "burst"),
            ("d", "camera-sequence", "confident", "focus-bracket"),
            *_sequences("e", "f", kind="pro-capture", first="camera-sequence"),
            ("g", "camera-sequence", "confident", "focus-bracket"),
            ("h", "rhythm", "likely", "manual"),
            ("x", "composite", "confident", "composite"),
            ("s", "singles", "likely", "singles"),
        ),
    ),
    "fuji-sequence-pair": Scenario(
        "Two Fujifilm continuous series, 2 s apart, each numbered from 1.",
        (
            run("a", 8, 0, 0.1, camera="fuji", drive="burst", sub=True),
            run("b", 8, 2.7, 0.1, camera="fuji", drive="burst", sub=True),
        ),
        _sequences("a", "b", kind="burst"),
        jpeg=True,
    ),
    "damaged-makernote": Scenario(
        "One OM stack whose MakerNote points past the end of the file, so only the times remain.",
        (run("a", 12, 0, camera="damaged", drive="bracket"),),
        (("a", "directory", "likely", "manual"),),
    ),
}


def _om_note(drive: str | None, shot: int, focus_mm: int | None, composite: int, damaged: bool):
    """OM SYSTEM MakerNote: IFD at +16, every offset counted from the note's start."""

    def build(_offset: int, order: str) -> bytes:
        header = b"OM SYSTEM\x00\x00\x00" + order.encode() + struct.pack(rawtiff._endian(order) + "H", 4)
        settings = [(0x0804, 4, [9, composite] if composite else [0, 0])]
        if drive is not None:
            mode, bits, shooting = DRIVES[drive]
            number = 0 if drive == "single" else shot
            settings.append((0x0600, 3, [mode, number, bits, 0, 4, shooting]))
        subs = [(0x2020, settings)]
        if focus_mm is not None:
            subs.append((0x2050, [(0x0305, 5, [(focus_mm, 1)])]))

        at = len(header) + len(rawtiff.pack_ifd([(tag, 13, [0]) for tag, _ in subs], 16, order))
        pointers, blocks = [], b""
        for tag, entries in subs:
            pointers.append((tag, 13, [0x00FFFFFF if damaged else at + len(blocks)]))
            blocks += rawtiff.pack_ifd(entries, at + len(blocks), order)
        return header + rawtiff.pack_ifd(pointers, 16, order) + blocks

    return build


def _panasonic_note(shot: int):
    """IFD at +12; offsets count from the TIFF header."""

    def build(offset: int, order: str) -> bytes:
        entries = [(0x002A, 3, [3]), (0x002B, 4, [shot])]  # BurstMode, SequenceNumber
        return b"Panasonic\x00\x00\x00" + rawtiff.pack_ifd(entries, offset + 12, order)

    return build


def _canon_note(offset: int, order: str) -> bytes:
    """A bare IFD with offsets from the TIFF header; CameraSettings[0] is its byte length."""
    settings = [0] * 51
    settings[0] = 2 * len(settings)
    settings[50] = 1  # FocusBracketing
    return rawtiff.pack_ifd([(0x0001, 3, settings)], offset, order)


def _fuji_note(shot: int):
    """Always little-endian, IFD at +12, offsets from the note's start."""

    def build(_offset: int, _order: str) -> bytes:
        entries = [(0x1101, 3, [shot]), (0x1103, 4, [(10 << 24) | 2])]  # 10 fps, continuous high
        return b"FUJIFILM" + struct.pack("<I", 12) + rawtiff.pack_ifd(entries, 12, "II")

    return build


def _tags(spec: Run, index: int) -> tuple:
    """(IFD0 entries, EXIF entries) of the run's `index`-th frame."""
    make, model, lens, focal = CAMERAS[spec.camera]
    exif = [
        (33434, 5, [(1, 100)]),  # ExposureTime
        (33437, 5, [(round(spec.f_number * 10), 10)]),  # FNumber
        (34855, 3, [200]),  # ISOSpeedRatings
        (37386, 5, [(focal, 1)]),  # FocalLength
        (42036, 2, lens),  # LensModel
    ]
    if spec.at is not None:
        millis = round((spec.at + index * spec.step) * 1000)
        when = START + datetime.timedelta(seconds=millis // 1000)
        exif.append((36867, 2, when.strftime("%Y:%m:%d %H:%M:%S")))
        if spec.sub:
            exif.append((37521, 2, f"{millis % 1000:03d}"))
    if spec.composite_tag:
        exif.append((42080, 3, [3]))  # CompositeImage: composite captured while shooting

    shot = spec.shot + index
    focus = None if spec.focus is None else spec.focus[0] + index * spec.focus[1]
    if spec.camera in ("om", "damaged"):
        note = _om_note(spec.drive, shot, focus, spec.composite, spec.camera == "damaged")
    elif spec.camera == "panasonic":
        note = _panasonic_note(shot)
    elif spec.camera == "canon":
        note = _canon_note
    elif spec.camera == "fuji":
        note = _fuji_note(shot)
    else:
        note = None
    if note is not None:
        exif.append((37500, 7, note))
    return [(271, 2, make), (272, 2, model)], exif


def _readme(name: str, scenario: Scenario, files: dict) -> str:
    rows = [
        f"| {number} | {len(files[group])} | `{files[group][0]}` .. `{files[group][-1]}` "
        f"| {reason} | {confidence} | {kind} |"
        for number, (group, reason, confidence, kind) in enumerate(scenario.groups, 1)
    ]
    return "\n".join(
        [
            f"# Scenario `{name}`",
            "",
            scenario.about,
            "",
            "## Expected split",
            "",
            "| group | frames | files | opened by | confidence | kind |",
            "|---|---|---|---|---|---|",
            *rows,
            "",
            "`expected.toml` lists every file. The pixels are the `mantis-64` frames, cycled,",
            "as 8-bit images; the EXIF and MakerNote entries are synthetic.",
            "",
            "Generated by `tools/make-fixtures.sh` -- never hand-edit.",
            "",
        ]
    )


def _expected(scenario: Scenario, files: dict) -> str:
    blocks = [
        "\n".join(
            [
                "[[group]]",
                "files = [" + ", ".join(f'"{file}"' for file in files[group]) + "]",
                f'reason = "{reason}"',
                f'confidence = "{confidence}"',
                f'kind = "{kind}"',
                "",
            ]
        )
        for group, reason, confidence, kind in scenario.groups
    ]
    return "\n".join(blocks)


def generate(source_fixtures: str, out_dir: str, set_name: str) -> list:
    """Write every scenario under `out_dir/set_name`. Returns the relative paths."""
    pixels, jpegs = [], []
    for i in range(3):
        path = os.path.join(source_fixtures, "mantis-64", "frames", f"{i:02d}.tif")
        pixels.append(rawtiff.read_rect(path, 0, 0, 64, 64)[1::2])  # high byte of each sample
        with open(os.path.join(SEEDS, f"mantis-64-{i:02d}.jpg"), "rb") as fh:
            jpegs.append(fh.read())

    produced = []
    for name, scenario in SCENARIOS.items():
        os.makedirs(os.path.join(out_dir, set_name, name), exist_ok=True)
        files = {}
        number, frame = scenario.first_number, 0
        for spec in scenario.runs:
            number += spec.skip
            for index in range(spec.count):
                file = f"{NAME_PREFIX}{(number - 1) % 9999 + 1:04d}.{'jpg' if scenario.jpeg else 'tif'}"
                rel = f"{set_name}/{name}/{file}"
                path = os.path.join(out_dir, rel)
                ifd0, exif = _tags(spec, index)
                if scenario.jpeg:
                    payload = b"Exif\x00\x00" + rawtiff.build_exif_payload(ifd0, exif)
                    seed = jpegs[frame % 3]
                    with open(path, "wb") as fh:
                        # APP1 goes directly behind the start-of-image marker.
                        fh.write(seed[:2] + b"\xff\xe1" + struct.pack(">H", len(payload) + 2) + payload + seed[2:])
                else:
                    rawtiff.write_tiff(
                        path, 64, 64, pixels[frame % 3], bits=8, rows_per_strip=64,
                        compression=8, predictor=2, ifd0_extra=ifd0, exif=exif,
                    )
                files.setdefault(spec.group, []).append(file)
                produced.append(rel)
                number += 1
                frame += 1
        for file, text in (
            ("expected.toml", _expected(scenario, files)),
            ("README.md", _readme(name, scenario, files)),
        ):
            rel = f"{set_name}/{name}/{file}"
            with open(os.path.join(out_dir, rel), "w", encoding="utf-8", newline="\n") as fh:
                fh.write(text)
            produced.append(rel)
    return produced
