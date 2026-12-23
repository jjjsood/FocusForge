#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""The editor latency figures of one `trace` GUI session.

Usage: tools/editor-latency.py --machine {laptop,workstation} [--idle] [--json] TRACE
       tools/editor-latency.py --pipette --machine {laptop,workstation} [--json] TRACE
       tools/editor-latency.py --editor-state [--json] TRACE
       tools/editor-latency.py --job-tick [--json] TRACE
       tools/editor-latency.py --result-click [--json] TRACE
       tools/editor-latency.py --selftest
Exit:  0 report printed, 1 trace unusable (one line on stderr, no figures),
       2 usage error.

TRACE is the Chrome trace `FOCUSFORGE_TRACE_FILE` wrote for a session driven
by the procedure in tools/README.md. Every figure is derived from span
timestamps. A brush segment is followed from the input that caused it through
the worker to the first rendered frame that shows it; the stages are joined by
the stroke and segment fields of the spans and by their nesting on a thread.
`--idle` reads a session with no input instead: the frames presented per second
in the 5 s ending 1 s before the last event. A pointer move anywhere in the
window (`gui_pointer`) counts as input.

`--editor-state` prints, per row switch, session open, undo, redo, save and
project open, the count, median and maximum from the action to its result (a
rendered frame, or the end of the save's write) and each session open with its
stroke count; it sets no limit.

`--job-tick` reads a session with a fuse: per job poll tick (`gui_job_poll`),
the controller lock takes (`gui_job_tick_lock`) and their summed wait, the
tick's duration, the progress read, the lock takes on any other thread, and
the settings and image row pushes made inside ticks; it sets no limit.

`--result-click` reads a session that chooses Results rows: per mode (stacking,
editor) and for a first view versus a revisit, the count, median and maximum
of the time from the choice to the first picture and to the full picture. The
first picture is the first frame rendered after the first uploading publish on
the pane the choice shows the result in; the full picture is the first one
after an uploading publish that holds no `gui_publish_preview` span. It sets no
limit.

`--pipette` reads a session of `Alt` presses and releases (`gui_key_alt`): per key,
the time from its arrival to the first rendered frame after the next
`gui_cursor_picking` of the matching value, split into arrival to the key's
`gui_input`, input to cursor stamp, cursor stamp to frame, and the summed
`gui_pick_lookup` time; the first press apart, then presses and releases as
median, p95 and maximum against 33 ms. A key with no cursor stamp before the next
`Alt` key, or one whose cursor stamp comes after a pointer stamp, is counted and
marks the figure `miss`.

`--selftest` builds synthetic traces with known answers and checks every
figure under both machine profiles and every refusal.
"""

import argparse
import bisect
import json
import math
import os
import statistics
import subprocess
import sys
import tempfile

# machine -> (brush p95 ms, cost ratio, settle ms, frame rate Hz, switch ms)
LIMITS = {
    "laptop": (33.0, 1.5, 100.0, 25.0, 150.0),
    "workstation": (33.0, 1.5, 100.0, 60.0, 100.0),
}
STAGES = (
    ("queueing", "UI queueing"),
    ("worker_wait", "worker wait"),
    ("read_warp", "read and warp"),
    ("blend", "blend"),
    ("readback_wait", "readback wait"),
    ("hand_off", "hand-off"),
    ("install", "install"),
    ("copy", "copy"),
    ("overlay_lookup", "overlay lookup"),
    ("overlay_draw", "overlay draw"),
    ("upload", "upload"),
    ("frame", "rendered frame"),
)
# Stages measured on a render job or its install: a segment folded into a later
# render shares that render, so only segments with a render of their own count.
PER_RENDER_STAGES = ("read_warp", "blend", "readback_wait", "hand_off", "install")
LONG_STROKE_MS = 4000.0
LONG_STROKE_SEGMENTS = 10
GESTURE_GAP_MS = 500.0
# The pointer event delivered with a wheel notch starts at most 0.3 ms after
# it in the recorded traces; it belongs to the notch, not to a later action.
OWN_INPUT_MS = 2.0
MIN_GESTURE_ACTIONS = 3
MIN_GESTURE_MS = 250.0
IDLE_LIMIT = 2.0
IDLE_WINDOW_MS = 5000.0
IDLE_TAIL_MS = 1000.0
IDLE_QUIET_MS = 11000.0
IDLE_TIMER_LIMIT = 0.0
COMPLETION_LIMIT_MS = 16.7
COMPLETION_KINDS = ("session", "origin", "checkpoint_render", "thumbnail", "export")
HOVER_MIN_MS = 5000.0
# Alt press or release to the first rendered frame of the other cursor; one
# value for both machine profiles, like the brush's.
PIPETTE_LIMIT_MS = 33.0


class TraceError(Exception):
    """The trace cannot yield trustworthy figures."""


def number(value):
    if isinstance(value, bool):
        return int(value)
    if isinstance(value, (int, float)):
        return value
    try:
        return int(str(value).strip('"'))
    except ValueError:
        return 0


def text(value):
    return str(value).strip('"')


class Span:
    def __init__(self, kind, tid, start, args):
        self.kind, self.tid, self.start, self.end = kind, tid, start, start
        self.stroke = number(args.get("stroke", 0))
        self.segment = number(args.get("segment", 0))
        self.blended = number(args.get("blended", 0))
        self.generation = number(args.get("generation", 0))
        self.count = number(args.get("count", 0))
        self.first = number(args.get("first", 0))
        self.last = number(args.get("last", 0))
        self.coalesced = number(args.get("coalesced", 0))

    def dur(self):
        return self.end - self.start

    def holds(self, other):
        return (
            self.tid == other.tid
            and other.start >= self.start
            and other.end <= self.end
        )


def read_trace(raw):
    """(spans in start order, partial, (first, last) event time in ms) of one
    closed trace array."""
    try:
        events = json.loads(raw)
    except ValueError:
        raise TraceError("the trace is not one closed JSON array") from None
    if not isinstance(events, list):
        raise TraceError("the trace is not one closed JSON array")
    open_spans, spans, summary, times = {}, [], None, []
    for event in events:
        if not isinstance(event, dict):
            continue
        times.append(event.get("ts", 0) / 1000.0)
        tid, phase, at = event.get("tid"), event.get("ph"), event.get("ts", 0) / 1000.0
        if phase == "B":
            args = event.get("args") or {}
            span = None
            if event.get("name") == "timing":
                span = Span(text(args.get("kind", "")), tid, at, args)
            elif event.get("name") == "timing_summary":
                summary = args
            open_spans.setdefault(tid, []).append(span)
        elif phase == "E":
            stack = open_spans.get(tid)
            if not stack:
                raise TraceError("unbalanced B and E events on thread %s" % tid)
            span = stack.pop()
            if span is not None:
                span.end = at
                spans.append(span)
    if any(stack for stack in open_spans.values()):
        raise TraceError("unbalanced B and E events: a span never closed")
    if summary is None:
        raise TraceError("the trace has no timing_summary record")
    if number(summary.get("gui_exhausted_admissions", 0)) > 0:
        raise TraceError("the span budget was exhausted (gui_exhausted_admissions)")
    if text(summary.get("saturated", "false")).lower() == "true":
        raise TraceError("the timing counters saturated")
    spans.sort(key=lambda span: (span.start, -span.end))
    # The processing budget only feeds the readback-wait stage; once it is
    # spent that stage is a lower bound, so it is left out, not refused.
    return spans, number(summary.get("exhausted_admissions", 0)) > 0, (min(times), max(times))


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[max(0, math.ceil(fraction * len(ordered)) - 1)]


def first_at_or_after(spans, start, accept=lambda span: True):
    return next((s for s in spans if s.start >= start and accept(s)), None)


def render_of(spans, stroke_id, segment):
    """The span of `stroke_id`'s own `segment`; a segment folded into a later
    render has none, so it takes the render of the next segment that has one."""
    later = [s for s in spans if s.stroke == stroke_id and s.segment >= segment]
    return min(later, key=lambda s: (s.segment, s.start), default=None)


def stages_of(spans, by_kind, strokes, ui):
    """Per-segment stage times in ms, the input-to-visible times and counts."""
    inputs = [s for s in by_kind.get("gui_input", []) if s.tid == ui]
    frames = by_kind.get("gui_frame_rendered", [])
    rows, visible, unmatched = [], [], 0
    for stroke_id, segments in strokes.items():
        previous = None
        for seg in segments:
            if previous is None:
                before = [i for i in inputs if i.start <= seg.start]
                consumed = before[-1:]
            else:
                consumed = [i for i in inputs if previous.start < i.start <= seg.start]
            previous = seg
            job = render_of(by_kind.get("gui_region_job", []), stroke_id, seg.segment)
            install = render_of(by_kind.get("gui_region_install", []), stroke_id, seg.segment)
            if job is None or install is None:
                unmatched += len(consumed)
                continue
            blends = [b for b in by_kind.get("gui_region_blend", []) if job.holds(b)]
            waits = [
                w for w in by_kind.get("gpu_readback_wait", [])
                if any(b.holds(w) for b in blends)
            ]
            park = first_at_or_after(
                by_kind.get("gui_region_park", []), job.end, lambda p: p.tid == job.tid
            )
            settle = first_at_or_after(
                by_kind.get("gui_region_render_settle", []),
                park.start if park else job.end,
                lambda s: s.holds(install),
            )
            shown = first_at_or_after(
                by_kind.get("gui_composite_shown", []),
                install.start,
                lambda s: s.generation >= install.generation,
            )
            if park is None or settle is None or shown is None:
                unmatched += len(consumed)
                continue
            frame = first_at_or_after(frames, shown.start)
            if frame is None:
                unmatched += len(consumed)
                continue
            publish = None
            for candidate in by_kind.get("gui_canvas_publish", []):
                if candidate.tid == shown.tid and candidate.end <= shown.start:
                    publish = candidate

            def inside_publish(kind):
                return sum(
                    s.dur() for s in by_kind.get(kind, [])
                    if publish is not None and publish.holds(s)
                )

            draw = sum(
                s.dur() for s in by_kind.get("gui_overlay_draw", [])
                if s.tid == shown.tid and install.end <= s.start and s.end <= shown.start
            )
            blend = sum(b.dur() for b in blends)
            rows.append({
                "queueing": seg.start - consumed[0].start if consumed else 0.0,
                "worker_wait": max(0.0, job.start - seg.end),
                "read_warp": job.dur() - blend,
                "blend": blend,
                "readback_wait": sum(w.dur() for w in waits),
                "hand_off": settle.start - park.start,
                "install": install.dur(),
                "copy": inside_publish("gui_publish_copy"),
                "overlay_lookup": inside_publish("gui_publish_overlay_lookup"),
                "overlay_draw": draw,
                "upload": inside_publish("gui_publish_upload"),
                "frame": frame.start - shown.start,
                "job": job.dur(),
                "blended": job.blended,
                "own": job.segment == seg.segment,
                "stroke": stroke_id,
                "segment": seg.segment,
            })
            visible.extend(frame.start - i.start for i in consumed)
    return rows, visible, unmatched


def worst_cost_ratio(rows, strokes, releases):
    """(ratio, stroke id) of the long stroke whose last tenth of job times
    costs most over its first; None when no stroke is long enough."""
    worst = None
    for stroke_id, segments in strokes.items():
        release = releases.get(stroke_id)
        if release is None or len(segments) < LONG_STROKE_SEGMENTS:
            continue
        if release.start - segments[0].start < LONG_STROKE_MS:
            continue
        costs = [r["job"] for r in rows if r["stroke"] == stroke_id and r["own"]]
        if len(costs) < LONG_STROKE_SEGMENTS:
            continue
        tenth = max(1, len(costs) // 10)
        ratio = statistics.fmean(costs[-tenth:]) / statistics.fmean(costs[:tenth])
        if worst is None or ratio > worst[0]:
            worst = (ratio, stroke_id)
    return worst


def blended_per_job(rows, stroke_id):
    """The medians of the path segments a job hands the blend over the first
    and over the last tenth of `stroke_id`'s own jobs; None when no job of
    the trace carries the count."""
    counts = [r["blended"] for r in rows if r["stroke"] == stroke_id and r["own"]]
    if not any(counts):
        return None
    tenth = max(1, len(counts) // 10)
    return {
        "first_tenth": statistics.median(counts[:tenth]),
        "last_tenth": statistics.median(counts[-tenth:]),
    }


def settle_time(by_kind, releases):
    """The worst release-to-final-state time over `releases`, in ms: from the
    release to the frame after the composite shows the newest generation any
    install of the stroke reached, 0 when it showed that before the release.
    None when no stroke installed anything or no frame followed."""
    worst = None
    shows = by_kind.get("gui_composite_shown", [])
    for stroke_id, release in releases.items():
        installs = [
            i for i in by_kind.get("gui_region_install", []) if i.stroke == stroke_id
        ]
        if not installs:
            continue
        reached = max(i.generation for i in installs)
        reaches = lambda s: s.generation >= reached
        if any(s.start < release.start and reaches(s) for s in shows):
            taken = 0.0
        else:
            shown = first_at_or_after(shows, release.start, reaches)
            frame = shown and first_at_or_after(by_kind.get("gui_frame_rendered", []), shown.start)
            if frame is None:
                continue
            taken = frame.start - release.start
        worst = taken if worst is None else max(worst, taken)
    return worst


def gestures(actions):
    groups = []
    for action in actions:
        if groups and action.start - groups[-1][-1].start <= GESTURE_GAP_MS:
            groups[-1].append(action)
        else:
            groups.append([action])
    return groups


def pan_rates(by_kind, period):
    """(Hz, pauses, pause ms) of every pan gesture: the frame rate over the
    frames with input pending. A gap of at least two frame `period`s between
    pan inputs is a pause; its time and its frame are left out."""
    starts = [f.start for f in by_kind.get("gui_frame_rendered", [])]
    found = []
    for group in gestures(by_kind.get("gui_action_pan", [])):
        if len(group) < MIN_GESTURE_ACTIONS:
            continue
        runs = [[group[0]]]
        for action in group[1:]:
            if action.start - runs[-1][-1].start >= 2 * period:
                runs.append([])
            runs[-1].append(action)
        intervals, time = 0, 0.0
        for run in runs:
            first = bisect.bisect_left(starts, run[0].start)
            last = bisect.bisect_left(starts, run[-1].start)
            if last < len(starts):
                intervals += last - first
                time += starts[last] - starts[first]
        if time > 0:
            hertz = 1000.0 * intervals / time
        elif group[-1].start - group[0].start >= MIN_GESTURE_MS:
            # A gesture that lasted and still drew no interval is a stall.
            hertz = 0.0
        else:
            continue
        pause_ms = sum(b[0].start - a[-1].start for a, b in zip(runs, runs[1:]))
        found.append((hertz, len(runs) - 1, pause_ms))
    return found


def zoom_notch_delays(by_kind):
    """(delays in ms, ignored): per wheel notch the time to the first frame
    drawn at or after it. A notch answered by no frame within a gesture gap
    changed nothing (the zoom ladder's end) and is counted in `ignored`."""
    starts = [f.start for f in by_kind.get("gui_frame_rendered", [])]
    delays, ignored = [], 0
    for notch in by_kind.get("gui_action_zoom", []):
        at = bisect.bisect_left(starts, notch.start)
        if at < len(starts) and starts[at] - notch.start <= GESTURE_GAP_MS:
            delays.append(starts[at] - notch.start)
        else:
            ignored += 1
    return delays, ignored


def exact_detail_times(by_kind):
    """(times in ms, superseded, no upload) over the zoom gestures. A gesture's
    time runs from its last notch to the end of its last uploading publish
    before the next action of any kind, a pointer move over the canvas
    (`gui_input` more than OWN_INPUT_MS after the notch) included. A gesture
    with no such publish is superseded when one of its canvas reads started in
    that window, and needed no upload otherwise."""
    actions = sorted(
        span.start
        for kind, spans in by_kind.items()
        if kind.startswith("gui_action_") or kind == "gui_stroke_segment"
        for span in spans
    )
    inputs = sorted(span.start for span in by_kind.get("gui_input", []))

    def next_after(times, moment):
        at = bisect.bisect_right(times, moment)
        return times[at] if at < len(times) else math.inf

    reads = [
        span.start
        for kind in ("gui_canvas_composite_read", "gui_canvas_frame_read")
        for span in by_kind.get(kind, [])
    ]
    uploads = by_kind.get("gui_publish_upload", [])
    times, superseded, no_upload = [], 0, 0
    for group in gestures(by_kind.get("gui_action_zoom", [])):
        last = group[-1].start
        until = min(next_after(actions, last), next_after(inputs, last + OWN_INPUT_MS))
        ends = [
            p.end
            for p in by_kind.get("gui_canvas_publish", [])
            if last <= p.start < until and any(p.holds(u) for u in uploads)
        ]
        if ends:
            times.append(max(ends) - last)
        elif any(last <= start < until for start in reads):
            superseded += 1
        else:
            no_upload += 1
    return times, superseded, no_upload


def switch_times(by_kind):
    steps = by_kind.get("gui_action_source_step", [])
    times = []
    for at, step in enumerate(steps):
        until = steps[at + 1].start if at + 1 < len(steps) else math.inf
        publish = first_at_or_after(
            by_kind.get("gui_frame_pane_publish", []),
            step.start,
            lambda p: p.start < until
            and any(p.holds(u) for u in by_kind.get("gui_publish_upload", [])),
        )
        frame = publish and first_at_or_after(by_kind.get("gui_frame_rendered", []), publish.end)
        if frame is not None:
            times.append(frame.start - step.start)
    return times


# (report key, label, action span kind), in print order.
STATE_ACTIONS = (
    ("row_switch", "row switch", "gui_action_row_switch"),
    ("session_open", "session open", "gui_action_session_open"),
    ("undo", "undo", "gui_action_undo"),
    ("redo", "redo", "gui_action_redo"),
    ("save", "save", "gui_save_project"),
    ("project_open", "project open", "gui_open_paths"),
)
# A row switch's planes are bounded by the next action that is not the
# session open the switch itself starts.
ROW_BOUNDS = (
    "gui_action_row_switch", "gui_action_undo", "gui_action_redo",
    "gui_save_project", "gui_open_paths",
)


def editor_state(raw):
    """The editor-state report dict for the trace text `raw`: per action the
    joined count, median and maximum in ms from the action to its result, and
    each session open with its stroke count; raises TraceError. Sets no limit.

    Row switch: to the first frame after the next `gui_checkpoint_render_settle`
    (else after the action). Session open: to the first frame after the next
    `gui_session_settle`. Undo and redo: to the first frame after the next
    stroke-0 `gui_region_install`. Save: to the end of the next
    `gui_save_write`. Project open: to the first frame after the next
    `gui_settle_open`. A result is looked for only before the next action of
    its kind, so one that cannot be joined is counted as unjoined."""
    spans, _, _ = read_trace(raw)
    by_kind = {}
    for span in spans:
        by_kind.setdefault(span.kind, []).append(span)
    frames = by_kind.get("gui_frame_rendered", [])

    def until(kinds, action):
        return min(
            (s.start for k in kinds for s in by_kind.get(k, []) if s.start > action.start),
            default=math.inf,
        )

    def result(kind, action, kinds, accept=lambda span: True):
        limit = until(kinds, action)
        return first_at_or_after(
            by_kind.get(kind, []), action.start, lambda s: s.start < limit and accept(s)
        )

    def frame_after(moment):
        frame = first_at_or_after(frames, moment)
        return frame and frame.start

    def row_switch(action):
        settle = result("gui_checkpoint_render_settle", action, ROW_BOUNDS)
        return frame_after(settle.end if settle else action.end)

    def session_open(action):
        settle = result("gui_session_settle", action, ("gui_action_session_open",))
        return settle and frame_after(settle.end)

    def stepped(action):
        install = result(
            "gui_region_install", action, ("gui_action_undo", "gui_action_redo"),
            lambda s: s.stroke == 0,
        )
        return install and frame_after(install.end)

    def save(action):
        write = result("gui_save_write", action, ("gui_save_project",))
        return write and write.end

    def project_open(action):
        settle = result("gui_settle_open", action, ("gui_open_paths",))
        return settle and frame_after(settle.end)

    joins = {
        "row_switch": row_switch, "session_open": session_open, "undo": stepped,
        "redo": stepped, "save": save, "project_open": project_open,
    }
    actions, opens = {}, []
    for key, label, kind in STATE_ACTIONS:
        found = by_kind.get(kind, [])
        if not found:
            raise TraceError("no %s in the trace" % label)
        times = []
        for action in found:
            end = joins[key](action)
            if end is not None:
                times.append(end - action.start)
                if key == "session_open":
                    opens.append({"strokes": action.count, "ms": end - action.start})
        if not times:
            raise TraceError("no %s could be joined to its result" % label)
        actions[key] = {
            "count": len(times),
            "median_ms": statistics.median(times),
            "max_ms": max(times),
            "unjoined": len(found) - len(times),
        }
    return {"actions": actions, "session_opens": opens}


def render_editor_state(report):
    lines = []
    for key, label, _ in STATE_ACTIONS:
        figure = report["actions"][key]
        lines.append(
            "%s: %d median %.1f ms max %.1f ms%s"
            % (
                label, figure["count"], figure["median_ms"], figure["max_ms"],
                " (%d unjoined)" % figure["unjoined"] if figure["unjoined"] else "",
            )
        )
    for entry in report["session_opens"]:
        lines.append(
            "session open of %d stroke%s: %.1f ms"
            % (entry["strokes"], "" if entry["strokes"] == 1 else "s", entry["ms"])
        )
    return "\n".join(lines)


# The pane field of a result action -> the publish kind that shows it, and
# the mode field -> its name, in print order.
RESULT_PANES = {0: "gui_frame_pane_publish", 1: "gui_canvas_publish"}
RESULT_MODES = {0: "stacking", 1: "editor"}
RESULT_GROUPS = ("first_view", "revisit")


def result_click(raw):
    """The result-click report dict for the trace text `raw`; raises
    TraceError. Per `gui_action_result_choice`, up to the next one: the time to
    the first picture (the first frame rendered after the first uploading
    publish on the action's pane) and to the full picture (the same, for the
    first publish holding no `gui_publish_preview`). A time with no publish in
    its window is superseded when a next action bounds it and unjoined when the
    trace ends first; neither is timed. A revisit is a (mode, place) chosen
    earlier in the trace. `actions` lists each action with its times, whether
    its first picture is a preview, the preview renders overlapping the window
    from the action to that picture and the choice renders opened from the
    action to the next one (a time comparison: the renders run off the UI
    thread). Sets no limit."""
    spans, _, _ = read_trace(raw)
    by_kind = {}
    for span in spans:
        by_kind.setdefault(span.kind, []).append(span)
    actions = by_kind.get("gui_action_result_choice", [])
    if not actions:
        raise TraceError("no result action in the trace")
    frames = by_kind.get("gui_frame_rendered", [])
    uploads = by_kind.get("gui_publish_upload", [])
    previews = by_kind.get("gui_publish_preview", [])
    seen, groups, per_action = set(), {}, []
    for at, action in enumerate(actions):
        if action.last not in RESULT_PANES or action.coalesced not in RESULT_MODES:
            raise TraceError("a result action names an unknown pane or mode")
        bounded = at + 1 < len(actions)
        until = actions[at + 1].start if bounded else math.inf
        publishes = [
            p for p in by_kind.get(RESULT_PANES[action.last], [])
            if action.start <= p.start < until and any(p.holds(u) for u in uploads)
        ]
        full = next((p for p in publishes if not any(p.holds(v) for v in previews)), None)
        key = (action.coalesced, action.first)
        group_name = "revisit" if key in seen else "first_view"
        group = groups.setdefault(
            (action.coalesced, group_name),
            {"actions": 0, "first_picture": ([], 0, 0), "full_picture": ([], 0, 0)},
        )
        seen.add(key)
        group["actions"] += 1
        timed = {}
        for name, publish in (("first_picture", publishes[:1]), ("full_picture", [full] if full else [])):
            times, superseded, unjoined = group[name]
            frame = publish and first_at_or_after(frames, publish[0].end)
            if frame:
                times.append(frame.start - action.start)
                timed[name] = frame.start - action.start
            elif publish or not bounded:
                unjoined += 1
            else:
                superseded += 1
            group[name] = (times, superseded, unjoined)
        first = publishes[0] if publishes else None
        window_end = first.start if first else until
        per_action.append({
            "mode": RESULT_MODES[action.coalesced],
            "place": action.first,
            "group": group_name,
            "first_ms": timed.get("first_picture"),
            "full_ms": timed.get("full_picture"),
            "preview": bool(first) and any(first.holds(v) for v in previews),
            "preview_renders": sum(
                1 for r in by_kind.get("gui_result_preview_render", [])
                if r.start < window_end and r.end > action.start
            ),
            "choice_renders": sum(
                1 for r in by_kind.get("gui_checkpoint_source_render", [])
                if action.start <= r.start < until
            ),
        })
    report = {}
    for mode, label in RESULT_MODES.items():
        for name in RESULT_GROUPS:
            group = groups.get((mode, name))
            if group is None:
                continue
            entry = {"actions": group["actions"]}
            for picture in ("first_picture", "full_picture"):
                times, superseded, unjoined = group[picture]
                entry[picture] = {
                    "count": len(times),
                    "median_ms": statistics.median(times) if times else None,
                    "max_ms": max(times) if times else None,
                    "superseded": superseded,
                    "unjoined": unjoined,
                }
            report.setdefault(label, {})[name] = entry
    return {"modes": report, "actions": per_action}


def render_result_click(report):
    def figure(entry):
        text = "%d" % entry["count"]
        if entry["count"]:
            text += " median %.1f ms max %.1f ms" % (entry["median_ms"], entry["max_ms"])
        notes = [
            "%d %s" % (entry[key], key) for key in ("superseded", "unjoined") if entry[key]
        ]
        return text + (" (%s)" % ", ".join(notes) if notes else "")

    lines = []
    for mode, groups in report["modes"].items():
        for name, entry in groups.items():
            lines.append(
                "%s %s: %d action%s, first picture %s, full picture %s"
                % (
                    mode, name.replace("_", " "), entry["actions"],
                    "" if entry["actions"] == 1 else "s",
                    figure(entry["first_picture"]), figure(entry["full_picture"]),
                )
            )
    return "\n".join(lines)


def frame_pacing(by_kind):
    """Render, wait and interval of the frames drawn within half a second of
    an input, in ms; None for a trace without frame-begin stamps."""
    begins = [s.start for s in by_kind.get("gui_frame_begin", [])]
    frames = [s.start for s in by_kind.get("gui_frame_rendered", [])]
    inputs = [s.start for s in by_kind.get("gui_input", [])]
    if not begins or len(frames) < 2:
        return None
    renders, waits, intervals = [], [], []
    for previous, frame in zip(frames, frames[1:]):
        at = bisect.bisect_right(begins, previous)
        before = bisect.bisect_right(inputs, frame)
        near = before > 0 and frame - inputs[before - 1] <= GESTURE_GAP_MS
        if at < len(begins) and begins[at] <= frame and near:
            renders.append(frame - begins[at])
            waits.append(begins[at] - previous)
            intervals.append(frame - previous)
    if not renders:
        return None
    return {
        "frames": len(renders),
        **{
            key: {"median_ms": statistics.median(v), "p95_ms": percentile(v, 0.95)}
            for key, v in (("render", renders), ("wait", waits), ("interval", intervals))
        },
    }


def completion_delays(by_kind):
    """Per completion kind, the p95 from a worker's `gui_<kind>_park` end to the
    next `gui_<kind>_settle` start on the UI thread; kinds with no pair are
    left out."""
    out = {}
    for kind in COMPLETION_KINDS:
        settles = by_kind.get("gui_%s_settle" % kind, [])
        delays = []
        for park in by_kind.get("gui_%s_park" % kind, []):
            settle = first_at_or_after(settles, park.end)
            if settle is not None:
                delays.append(settle.start - park.end)
        if delays:
            p95 = percentile(delays, 0.95)
            out[kind] = {
                "p95_ms": p95, "count": len(delays), "limit": COMPLETION_LIMIT_MS,
                "result": "pass" if p95 < COMPLETION_LIMIT_MS else "miss",
            }
    return out


def analyze(raw, machine):
    """The report dict for the trace text `raw`; raises TraceError."""
    spans, partial, _ = read_trace(raw)
    by_kind = {}
    for span in spans:
        by_kind.setdefault(span.kind, []).append(span)
    exact_times, exact_superseded, exact_no_upload = exact_detail_times(by_kind)
    strokes = {}
    for seg in by_kind.get("gui_stroke_segment", []):
        if seg.stroke:
            strokes.setdefault(seg.stroke, []).append(seg)
    for segments in strokes.values():
        segments.sort(key=lambda s: s.segment)
    releases = {
        r.stroke: r for r in by_kind.get("gui_stroke_release", []) if r.stroke
    }
    for name, present in (
        ("stroke", strokes),
        ("release", releases),
        ("pan", by_kind.get("gui_action_pan")),
        ("zoom", by_kind.get("gui_action_zoom")),
        ("source switch", by_kind.get("gui_action_source_step")),
    ):
        if not present:
            raise TraceError("the trace has no %s" % name)
    long_strokes = [
        s for s, segs in strokes.items()
        if len(segs) >= LONG_STROKE_SEGMENTS
        and s in releases
        and releases[s].start - segs[0].start >= LONG_STROKE_MS
    ]
    if not long_strokes:
        raise TraceError("no stroke of at least 4 s and 10 segments")

    ui = by_kind["gui_stroke_segment"][0].tid
    stroke_inputs = [
        sum(1 for i in by_kind.get("gui_input", [])
            if i.tid == ui and strokes[s][0].start <= i.start <= releases[s].start)
        * 1000.0 / (releases[s].start - strokes[s][0].start)
        for s in long_strokes
    ]
    rows, visible, unmatched = stages_of(spans, by_kind, strokes, ui)
    if not visible:
        raise TraceError("no input reached a rendered frame")
    worst = worst_cost_ratio(rows, strokes, releases)
    settle = settle_time(by_kind, releases)
    if worst is None or settle is None:
        raise TraceError("no stroke cost or release settle could be derived")
    ratio = worst[0]
    brush_limit, ratio_limit, settle_limit, rate_limit, switch_limit = LIMITS[machine]
    pans = pan_rates(by_kind, 1000.0 / rate_limit)
    if not pans:
        raise TraceError("no pan gesture of at least %d actions" % MIN_GESTURE_ACTIONS)
    pan_hz, pan_pauses, pan_pause_ms = min(pans)
    notch_delays, notches_ignored = zoom_notch_delays(by_kind)
    if not notch_delays:
        raise TraceError("no zoom notch drew a frame")
    switches = switch_times(by_kind)
    if not switches:
        raise TraceError("no source step reached a rendered frame")

    figures = {
        "brush_p95_ms": (percentile(visible, 0.95), brush_limit, "<="),
        "cost_ratio": (ratio, ratio_limit, "<="),
        "settle_ms": (settle, settle_limit, "<="),
        "pan_frame_rate_hz": (pan_hz, rate_limit, ">="),
        # Two frame periods at the machine's frame rate limit.
        "zoom_notch_p95_ms": (percentile(notch_delays, 0.95), 2000.0 / rate_limit, "<="),
        "switch_ms": (max(switches), switch_limit, "<="),
    }

    def verdict(value, limit, relation):
        return "pass" if (value <= limit if relation == "<=" else value >= limit) else "miss"

    rows_for = lambda key: [
        r for r in rows if r["own"] or key not in PER_RENDER_STAGES
    ]
    report = {
        "machine": machine,
        "valid": True,
        "figures": {
            name: {
                "value": value, "limit": limit, "relation": relation,
                "result": verdict(value, limit, relation),
            }
            for name, (value, limit, relation) in figures.items()
        },
        "blended_per_job": blended_per_job(rows, worst[1]),
        "pan_pauses": pan_pauses,
        "pan_pause_ms": pan_pause_ms,
        "zoom_notches": {"counted": len(notch_delays), "ignored": notches_ignored},
        "switch_median_ms": statistics.median(switches),
        "exact_detail_ms": max(exact_times) if exact_times else None,
        "exact_detail_superseded": exact_superseded,
        "exact_detail_no_upload": exact_no_upload,
        "frame_pacing": frame_pacing(by_kind),
        "completion_delay": completion_delays(by_kind),
        "stages": {
            key: {"median_ms": None, "p95_ms": None}
            if partial and key == "readback_wait"
            else {
                "median_ms": statistics.median(r[key] for r in rows_for(key)),
                "p95_ms": percentile([r[key] for r in rows_for(key)], 0.95),
            }
            for key, _ in STAGES
        },
        "segments": len(rows),
        "inputs": len(visible),
        "inputs_excluded": unmatched,
        "strokes": len(strokes),
        "long_strokes": len(long_strokes),
        "stroke_input_hz": statistics.median(stroke_inputs),
    }
    return report


def idle(raw, machine):
    """The idle report dict for the trace text `raw`; raises TraceError."""
    spans, _, (first, last) = read_trace(raw)
    if last - first < IDLE_QUIET_MS or any(
        last - IDLE_QUIET_MS <= s.start < last - IDLE_TAIL_MS
        and (s.kind in ("gui_input", "gui_pointer") or s.kind.startswith("gui_action_"))
        for s in spans
    ):
        raise TraceError("fewer than 10 s without input before the end of the trace")
    begin = last - IDLE_TAIL_MS - IDLE_WINDOW_MS
    frames = sum(
        1 for s in spans
        if s.kind == "gui_frame_rendered" and begin <= s.start <= last - IDLE_TAIL_MS
    )
    rate = 1000.0 * frames / IDLE_WINDOW_MS
    locks = 1000.0 * sum(
        1 for s in spans
        if s.kind == "gui_timer_lock" and begin <= s.start <= last - IDLE_TAIL_MS
    ) / IDLE_WINDOW_MS
    return {
        "machine": machine,
        "valid": True,
        "figures": {
            "idle_frames_per_s": {
                "value": rate, "limit": IDLE_LIMIT, "relation": "<=",
                "result": "pass" if rate <= IDLE_LIMIT else "miss",
            },
            "idle_timer_locks_per_s": {
                "value": locks, "limit": IDLE_TIMER_LIMIT, "relation": "<=",
                "result": "pass" if locks <= IDLE_TIMER_LIMIT else "miss",
            },
        },
    }


def render_idle(report):
    fig = report["figures"]["idle_frames_per_s"]
    locks = report["figures"]["idle_timer_locks_per_s"]
    return "\n".join((
        "machine: %s" % report["machine"],
        "valid: yes",
        "idle frames: %.1f per second (limit %s %g) %s"
        % (fig["value"], fig["relation"], fig["limit"], fig["result"]),
        "idle timer locks: %.1f per second (limit %s %g) %s"
        % (locks["value"], locks["relation"], locks["limit"], locks["result"]),
    ))


def hover(raw, machine):
    """The hover report dict for the trace text `raw`: frames presented per
    second over the window of pointer moves, from the first `gui_input` to the
    last, next to the input rate; raises TraceError."""
    spans, _, _ = read_trace(raw)
    inputs = [s for s in spans if s.kind == "gui_input"]
    if not inputs:
        raise TraceError("no pointer moves in the trace")
    first, last = inputs[0].start, inputs[-1].start
    if last - first < HOVER_MIN_MS:
        raise TraceError("fewer than 5 s of pointer moves")
    if any(s.kind.startswith("gui_action_") and first <= s.start <= last for s in spans):
        raise TraceError("a stroke or other action inside the pointer moves")
    seconds = (last - first) / 1000.0
    frames = sum(1 for s in spans if s.kind == "gui_frame_rendered" and first <= s.start <= last)
    rate = frames / seconds
    return {
        "machine": machine,
        "valid": True,
        "figures": {
            "hover_frames_per_s": {
                "value": rate, "limit": IDLE_LIMIT, "relation": "<=",
                "result": "pass" if rate <= IDLE_LIMIT else "miss",
            }
        },
        "hover_input_hz": len(inputs) / seconds,
        "hover_seconds": seconds,
    }


def render_hover(report):
    fig = report["figures"]["hover_frames_per_s"]
    return "\n".join((
        "machine: %s" % report["machine"],
        "valid: yes",
        "hover frames: %.1f per second (limit %s %g) %s"
        % (fig["value"], fig["relation"], fig["limit"], fig["result"]),
        "hover inputs: %.1f per second over %.1f s"
        % (report["hover_input_hz"], report["hover_seconds"]),
    ))


def pipette_keys(spans):
    """One row per non-repeat `Alt` press or release (`gui_key_alt`, `first` 1
    for a press): the time to the first rendered frame after the next
    `gui_cursor_picking` of the matching value, in stages. A key with no such
    stamp before the next `Alt` key has `total` None; one whose cursor stamp
    comes after a pointer stamp (`gui_pointer`) is `pointer_led`."""
    by_kind = {}
    for span in spans:
        by_kind.setdefault(span.kind, []).append(span)
    keys = by_kind.get("gui_key_alt", [])
    rows = []
    for index, key in enumerate(keys):
        horizon = keys[index + 1].start if index + 1 < len(keys) else math.inf
        row = {"press": key.first == 1, "total": None, "pointer_led": False}
        rows.append(row)
        cursor = first_at_or_after(
            by_kind.get("gui_cursor_picking", []), key.start,
            lambda s: s.first == key.first and s.start < horizon)
        if cursor is None:
            continue
        frame = first_at_or_after(by_kind.get("gui_frame_rendered", []), cursor.start)
        if frame is None:
            continue
        pointer = first_at_or_after(by_kind.get("gui_pointer", []), key.start)
        row["pointer_led"] = pointer is not None and pointer.start < cursor.start
        handed = first_at_or_after(by_kind.get("gui_input", []), key.start)
        handed_at = handed.start if handed is not None and handed.start <= cursor.start else None
        row["arrival_ms"] = None if handed_at is None else handed_at - key.start
        row["cursor_ms"] = cursor.start - (key.start if handed_at is None else handed_at)
        row["frame_ms"] = frame.start - cursor.start
        row["lookup_ms"] = sum(
            s.dur() for s in by_kind.get("gui_pick_lookup", [])
            if key.start <= s.start <= frame.start)
        row["total"] = frame.start - key.start
    return rows


def pipette_figure(rows):
    totals = [r["total"] for r in rows if r["total"] is not None]
    figure = {
        "count": len(rows),
        "no_frame": sum(1 for r in rows if r["total"] is None),
        "pointer_led": sum(1 for r in rows if r["pointer_led"]),
    }
    stages = {}
    for name in ("arrival_ms", "cursor_ms", "frame_ms", "lookup_ms"):
        values = [r[name] for r in rows if r.get(name) is not None]
        stages[name] = statistics.median(values) if values else None
    figure.update(
        median_ms=statistics.median(totals) if totals else None,
        p95_ms=percentile(totals, 0.95) if totals else None,
        max_ms=max(totals) if totals else None,
        stages=stages,
    )
    return figure


def pipette(raw, machine):
    """The pipette report dict for the trace text `raw`: the first `Alt` press
    apart, the other presses and the releases as median, p95 and maximum from
    the key's arrival to the frame that shows the other cursor, with the stage
    medians; raises TraceError when the trace holds no press."""
    spans, _, _ = read_trace(raw)
    rows = pipette_keys(spans)
    presses = [r for r in rows if r["press"]]
    if not presses:
        raise TraceError("no Alt press in the trace")
    limit = PIPETTE_LIMIT_MS
    first, repeats = presses[0], presses[1:]
    releases = [r for r in rows if not r["press"]]

    def judged(keys):
        figure = pipette_figure(keys)
        clean = figure["no_frame"] == 0 and figure["pointer_led"] == 0
        figure["limit"], figure["relation"] = limit, "<="
        figure["result"] = (
            "pass" if clean and figure["p95_ms"] is not None and figure["p95_ms"] <= limit
            else "miss")
        return figure

    return {
        "machine": machine,
        "valid": True,
        "first_press": judged([first]),
        "press": judged(repeats),
        "release": judged(releases),
    }


def render_pipette(report):
    lines = ["machine: %s" % report["machine"], "valid: yes"]
    for key, label in (
        ("first_press", "first Alt press"), ("press", "Alt press"), ("release", "Alt release")
    ):
        fig = report[key]
        value = fig["p95_ms"]
        lines.append(
            "%s to cursor frame: %s ms p95, median %s, max %s, %d keys (limit %s %g ms) %s"
            % (label, "n/a" if value is None else "%.1f" % value,
               "n/a" if fig["median_ms"] is None else "%.1f" % fig["median_ms"],
               "n/a" if fig["max_ms"] is None else "%.1f" % fig["max_ms"],
               fig["count"], fig["relation"], fig["limit"], fig["result"]))
        if fig["no_frame"] or fig["pointer_led"]:
            lines.append(
                "  no frame until the pointer moved: %d, no cursor change before the next key: %d"
                % (fig["pointer_led"], fig["no_frame"]))
        names = (
            ("arrival_ms", "arrival to input"), ("cursor_ms", "input to cursor"),
            ("frame_ms", "cursor to frame"), ("lookup_ms", "pick lookup"))
        shown = ", ".join(
            "%s %s" % (label, "n/a" if fig["stages"][name] is None else "%.2f" % fig["stages"][name])
            for name, label in names)
        lines.append("  median stages (ms): %s" % shown)
    return "\n".join(lines)


def job_tick(raw):
    """The job-tick report dict for the trace text `raw`: per `gui_job_poll`
    span, the `gui_job_tick_lock` spans it holds, their summed wait, and its
    own duration; raises TraceError."""
    spans, _, _ = read_trace(raw)
    polls = [s for s in spans if s.kind == "gui_job_poll"]
    if not polls:
        raise TraceError("no gui_job_poll span in the trace")
    locks = [s for s in spans if s.kind == "gui_job_tick_lock"]
    starts = [s.start for s in locks]
    counts, waits = [], []
    for poll in polls:
        window = locks[bisect.bisect_left(starts, poll.start):bisect.bisect_right(starts, poll.end)]
        held = [lock for lock in window if poll.holds(lock)]
        counts.append(len(held))
        waits.append(sum(lock.dur() for lock in held))
    poll_threads = {poll.tid for poll in polls}
    reads = [s.dur() for s in spans if s.kind == "gui_job_progress_read"]

    def summary(values):
        if not values:
            return None
        return {
            "median": statistics.median(values),
            "p95": percentile(values, 0.95),
            "max": max(values),
        }

    def pushes(kind):
        return sum(1 for s in spans if s.kind == kind and any(p.holds(s) for p in polls))

    return {
        "valid": True,
        "polls": len(polls),
        "locks_per_poll": summary(counts),
        "lock_wait_ms": summary(waits),
        "off_thread_locks": sum(1 for lock in locks if lock.tid not in poll_threads),
        "progress_read_ms": summary(reads),
        "poll_ms": summary([poll.dur() for poll in polls]),
        "settings_row_pushes": pushes("gui_settings_rows"),
        "image_row_pushes": pushes("gui_image_rows"),
    }


def render_job_tick(report):
    def line(label, figure, unit=""):
        if figure is None:
            return "%s: n/a" % label
        return "%s: median %.3f%s, p95 %.3f%s, max %.3f%s" % (
            label, figure["median"], unit, figure["p95"], unit, figure["max"], unit)

    return "\n".join((
        "valid: yes",
        "job polls: %d" % report["polls"],
        line("locks per poll", report["locks_per_poll"]),
        line("lock wait per poll", report["lock_wait_ms"], " ms"),
        "off-thread locks: %d" % report["off_thread_locks"],
        line("progress read", report["progress_read_ms"], " ms"),
        line("poll duration", report["poll_ms"], " ms"),
        "landing pushes in polls: settings rows %d, image rows %d"
        % (report["settings_row_pushes"], report["image_row_pushes"]),
    ))


def render(report):
    figures = report["figures"]
    lines = ["machine: %s" % report["machine"], "valid: yes"]
    labels = (
        ("brush_p95_ms", "brush input-to-visible p95", "ms"),
        ("cost_ratio", "cost per segment, last tenth over first", "x"),
        ("settle_ms", "release to final state", "ms"),
        ("pan_frame_rate_hz", "pan frame rate", "Hz"),
        ("zoom_notch_p95_ms", "zoom notch to visible p95", "ms"),
        ("switch_ms", "source switch to updated view", "ms"),
    )
    for key, label, unit in labels:
        fig = figures[key]
        lines.append(
            "%s: %.2f %s (limit %s %g %s) %s"
            % (label, fig["value"], unit, fig["relation"], fig["limit"], unit, fig["result"])
        )
        if key == "pan_frame_rate_hz":
            lines.append(
                "  pan input pauses left out: %d (%.0f ms)"
                % (report["pan_pauses"], report["pan_pause_ms"])
            )
        elif key == "zoom_notch_p95_ms":
            notches = report["zoom_notches"]
            lines.append(
                "  zoom notches: %d counted, %d ignored (no frame within %g ms)"
                % (notches["counted"], notches["ignored"], GESTURE_GAP_MS)
            )
    blended = report["blended_per_job"]
    lines.append(
        "segments blended per job: n/a"
        if blended is None
        else "segments blended per job, first / last tenth: %g / %g"
        % (blended["first_tenth"], blended["last_tenth"])
    )
    lines.append("  source switch median: %.1f ms" % report["switch_median_ms"])
    exact = report["exact_detail_ms"]
    lines.append(
        "zoom to exact detail: %s (no limit; %d gestures superseded, %d needed no upload)"
        % (
            "n/a" if exact is None else "%.1f ms" % exact,
            report["exact_detail_superseded"],
            report["exact_detail_no_upload"],
        )
    )
    pacing = report.get("frame_pacing")
    if pacing:
        lines.append("frame pacing near input, %d frames (median / p95, ms):" % pacing["frames"])
        for key, label in (("render", "render"), ("wait", "wait before render"), ("interval", "interval")):
            lines.append("  %-18s %8.2f %8.2f" % (label, pacing[key]["median_ms"], pacing[key]["p95_ms"]))
    for kind, delay in report.get("completion_delay", {}).items():
        lines.append(
            "completion delay %s: p95 %.1f ms over %d (limit < %g ms) %s"
            % (kind, delay["p95_ms"], delay["count"], delay["limit"], delay["result"])
        )
    lines.append("brush stages (median / p95, ms):")
    for key, label in STAGES:
        stage = report["stages"][key]
        if stage["median_ms"] is None:
            lines.append("  %-16s %8s %8s  (processing span budget spent)" % (label, "n/a", "n/a"))
        else:
            lines.append("  %-16s %8.2f %8.2f" % (label, stage["median_ms"], stage["p95_ms"]))
    lines.append("stroke inputs per second: %.1f (no limit)" % report["stroke_input_hz"])
    lines.append(
        "segments: %d, inputs: %d (excluded %d), strokes: %d (long %d)"
        % (report["segments"], report["inputs"], report["inputs_excluded"],
           report["strokes"], report["long_strokes"])
    )
    return "\n".join(lines)


# ---------------------------------------------------------------- selftest


class Builder:
    """Synthetic trace spans on three threads: UI 1, worker 2, background 3."""

    UI, WORKER, BACKGROUND = 1, 2, 3

    def __init__(self):
        self.spans = []
        self.generation = 0

    def add(self, tid, kind, start, end=None, **args):
        end = start if end is None else end
        self.spans.append((tid, kind, start, end, args))

    def stroke(self, stroke_id, origin, count, gap, jobs, merged=(), blended=None):
        """`count` segments `gap` ms apart; segment k costs jobs(k) ms and,
        given `blended`, hands the blend blended(k) path segments.

        Segment at t: input t-8, segment span [t, t+2], job from t+5 (blend 4
        ms with a 1 ms readback wait), park +1, settle +2 after the park
        (install 2 ms inside), publish 1 ms each of copy, lookup and upload,
        overlay draw 1 ms, shown 6 ms after the install, frame 3 ms later.
        Input to frame is 28 + job. A segment in `merged` was folded into the
        next one's render: it has no job, park or install of its own.
        """
        for k in range(1, count + 1):
            t, job = origin + gap * k, jobs(k)
            fields = {"stroke": stroke_id, "segment": k, "area": 100}
            if blended is not None:
                fields["blended"] = blended(k)
            self.add(self.UI, "gui_input", t - 8, t - 7)
            self.add(self.BACKGROUND, "gui_input", t - 3, t - 2)
            self.add(self.UI, "gui_stroke_segment", t, t + 2, **fields)
            if k in merged:
                continue
            start, end = t + 5, t + 5 + job
            self.add(self.WORKER, "gui_region_job", start, end, **fields)
            self.add(self.WORKER, "gui_region_blend", start + 2, start + 6)
            self.add(self.WORKER, "gpu_readback_wait", start + 3, start + 4)
            self.add(self.WORKER, "gui_region_park", end + 1, end + 2)
            self.add(self.BACKGROUND, "gui_region_park", t - 100, t - 99)
            self.install(stroke_id, k, end + 3, area=100)
            self.add(self.BACKGROUND, "gui_thumbnail", t, t + 30)

    def install(self, stroke_id, segment, settle_at, area=100):
        """A settle at `settle_at`, its install, the publish and the frame."""
        self.generation += 1
        gen = self.generation
        self.add(self.UI, "gui_region_render_settle", settle_at, settle_at + 4)
        self.add(
            self.UI, "gui_region_install", settle_at + 1, settle_at + 3,
            stroke=stroke_id, segment=segment, area=area, generation=gen,
        )
        base = settle_at + 3
        self.add(self.UI, "gui_canvas_publish", base + 1, base + 4, generation=gen)
        self.add(self.UI, "gui_publish_copy", base + 1, base + 2)
        self.add(self.UI, "gui_publish_overlay_lookup", base + 2, base + 3)
        self.add(self.UI, "gui_publish_upload", base + 3, base + 4)
        self.add(self.UI, "gui_overlay_draw", base + 4, base + 5)
        self.add(self.UI, "gui_composite_shown", base + 6, generation=gen)
        self.add(self.UI, "gui_frame_rendered", base + 9)

    def release(self, stroke_id, at, segments, settle_ms, render=True):
        """A release that re-renders its tiles and shows them `settle_ms` later,
        or, without `render`, one that installs nothing."""
        self.add(self.UI, "gui_stroke_release", at, at + 1, stroke=stroke_id, segment=segments)
        if not render:
            return
        self.generation += 1
        gen = self.generation
        shown = at + settle_ms - 3
        self.add(
            self.UI, "gui_region_install", at + 2, at + 4,
            stroke=stroke_id, segment=0, area=100, generation=gen,
        )
        self.add(self.UI, "gui_composite_shown", shown, generation=gen)
        self.add(self.UI, "gui_frame_rendered", at + settle_ms)

    def gesture(self, kind, origin, count, step, interval):
        """`count` actions `step` ms apart, a frame `interval` ms apart."""
        for i in range(count):
            self.add(self.UI, kind, origin + step * i, origin + step * i + 1)
        last = origin + step * (count - 1)
        t = origin + 2
        while t <= last + interval:
            self.add(self.UI, "gui_frame_rendered", t)
            t += interval
        return last

    def switch(self, at, delay):
        """A source step answered `delay` ms later by an uploading publish."""
        self.add(self.UI, "gui_action_source_step", at, at + 1)
        start = at + delay
        self.add(self.UI, "gui_frame_pane_publish", start, start + 10)
        self.add(self.UI, "gui_publish_upload", start + 2, start + 6)
        self.add(self.UI, "gui_frame_rendered", start + 15)

    def events(self, summary=None, drop=None, unbalance=False):
        per_tid = {}
        for index, (tid, kind, start, end, args) in enumerate(self.spans):
            if kind == drop:
                continue
            per_tid.setdefault(tid, []).append((start, -end, index, kind, end, args))
        out = []
        for tid, spans in per_tid.items():
            stack = []

            def close(until):
                while stack and stack[-1] <= until:
                    out.append((stack.pop(), tid, "E", None, None))

            for start, _, _, kind, end, args in sorted(spans, key=lambda s: s[:3]):
                close(start)
                out.append((start, tid, "B", kind, args))
                stack.append(end)
            close(math.inf)
        out.sort(key=lambda e: e[0])
        events = [
            {"ph": "B", "name": "timing_summary", "tid": 1, "ts": 0,
             "args": summary if summary is not None else {
                 "gui_exhausted_admissions": "0", "exhausted_admissions": "0",
                 "saturated": "false"}},
            {"ph": "E", "tid": 1, "ts": 0},
        ]
        for at, tid, phase, kind, args in out:
            event = {"ph": phase, "tid": tid, "ts": at * 1000.0}
            if phase == "B":
                event["name"] = "timing"
                event["args"] = dict(args, kind='"%s"' % kind)
            events.append(event)
        if unbalance:
            events.pop()
        return events

    def text(self, **kwargs):
        return json.dumps(self.events(**kwargs))


def sample_session(
    merged=(), long_cost=lambda k: 20 if k >= 19 else 10, blended=None, quiet=False
):
    """Two strokes (20 and 12 segments, 6 s each), a pan, two zoom bursts and
    three source steps, with figures known by construction. The segments of
    `merged` on the first stroke have no render of their own; `blended`, if
    given, is the first stroke's segments blended per job; with `quiet` the
    releases install nothing."""
    b = Builder()
    b.stroke(1, 0, 20, 300, long_cost, merged, blended)
    b.release(1, 6500, 20, 60, render=not quiet)
    b.stroke(2, 7000, 12, 500, lambda k: 12)
    b.release(2, 13500, 12, 40, render=not quiet)
    b.gesture("gui_action_pan", 15000, 150, 20, 20)
    last_a = b.gesture("gui_action_zoom", 20000, 5, 100, 20)
    last_b = b.gesture("gui_action_zoom", 22000, 5, 100, 20)
    for last, delay in ((last_a, 30), (last_b, 40)):
        b.add(Builder.UI, "gui_canvas_publish", last + delay, last + delay + 5)
        b.add(Builder.UI, "gui_publish_upload", last + delay + 1, last + delay + 4)
    for at, delay in ((25000, 30), (26000, 40), (27000, 105)):
        b.switch(at, delay)
    return b


def close(left, right):
    return abs(left - right) < 1e-6


def expect_error(raw, fragment, label):
    try:
        analyze(raw, "laptop")
    except TraceError as error:
        assert fragment in str(error), "%s: %s" % (label, error)
        return
    raise AssertionError("%s: the trace was accepted" % label)


def exact_detail_of(builder):
    spans, _, _ = read_trace(builder.text())
    by_kind = {}
    for span in spans:
        by_kind.setdefault(span.kind, []).append(span)
    return exact_detail_times(by_kind)


def publish(builder, at):
    """An uploading canvas publish of 10 ms from `at`."""
    builder.add(Builder.UI, "gui_canvas_publish", at, at + 10)
    builder.add(Builder.UI, "gui_publish_upload", at + 2, at + 8)


def exact_detail_cases():
    # Six notches 400 ms apart: the first four read and upload, the
    # last two change nothing. A pause of 21 s follows, then a brush stroke
    # whose publishes upload; the figure is never the stroke's.
    b = Builder()
    origin = 1000
    last = b.gesture("gui_action_zoom", origin, 6, 400, 20)
    for notch in range(4):
        at = origin + 400 * notch
        b.add(Builder.WORKER, "gui_canvas_frame_read", at + 5, at + 120, first=2, count=1000)
        publish(b, at + 130)
    b.stroke(1, last + 21000, 5, 300, lambda k: 10)
    times, superseded, no_upload = exact_detail_of(b)
    assert (times, superseded, no_upload) == ([], 0, 1), (times, superseded, no_upload)

    # A last notch that uploads reports its own publish, 130 + 10 ms after it.
    b = Builder()
    last = b.gesture("gui_action_zoom", origin, 6, 400, 20)
    b.add(Builder.WORKER, "gui_canvas_composite_read", last + 5, last + 120, first=1, count=1000)
    publish(b, last + 130)
    b.stroke(1, last + 21000, 5, 300, lambda k: 10)
    times, superseded, no_upload = exact_detail_of(b)
    assert (len(times), superseded, no_upload) == (1, 0, 0), (times, superseded, no_upload)
    assert close(times[0], 140.0), times

    # A second gesture 700 ms after the first cuts off its 800 ms read; the
    # first gesture is superseded and its late publish is not the second's,
    # which reports its own 60 ms.
    b = Builder()
    first = b.gesture("gui_action_zoom", origin, 3, 100, 20)
    b.add(Builder.WORKER, "gui_canvas_frame_read", first + 10, first + 810, first=2, count=1000)
    publish(b, first + 820)
    second = b.gesture("gui_action_zoom", first + 700, 3, 100, 20)
    publish(b, second + 50)
    b.stroke(1, second + 21000, 5, 300, lambda k: 10)
    times, superseded, no_upload = exact_detail_of(b)
    assert (len(times), superseded, no_upload) == (1, 1, 0), (times, superseded, no_upload)
    assert close(times[0], 60.0), times

    # A buttonless pointer move over the canvas is an action: the publish it
    # triggers 3 s after the last notch is not the gesture's. Each notch
    # arrives inside its own `gui_input` and is followed 0.1 ms later by the
    # pointer event Slint delivers with it; neither ends the gesture's window.
    for uploads, expected in ((False, None), (True, 140.0)):
        b = Builder()
        last = b.gesture("gui_action_zoom", origin, 6, 400, 20)
        for notch in range(6):
            at = origin + 400 * notch
            b.add(Builder.UI, "gui_input", at - 0.01, at + 0.01)
            b.add(Builder.UI, "gui_input", at + 0.1, at + 0.2)
        if uploads:
            b.add(Builder.WORKER, "gui_canvas_frame_read", last + 5, last + 120, first=2, count=1000)
            publish(b, last + 130)
        b.add(Builder.UI, "gui_input", last + 3000, last + 3001)
        publish(b, last + 3010)
        b.stroke(1, last + 21000, 5, 300, lambda k: 10)
        times, superseded, no_upload = exact_detail_of(b)
        if expected is None:
            assert (times, superseded, no_upload) == ([], 0, 1), (times, superseded, no_upload)
        else:
            assert (len(times), superseded, no_upload) == (1, 0, 0), (times, superseded, no_upload)
            assert close(times[0], expected), times


def state_trace(drop=None, extra=None):
    """Editor-state actions with figures known by construction: two row
    switches (30 ms with a settle, 12 ms on cached planes), session opens of
    1 and 3 strokes (40 and 90 ms), two undos (20 and 40 ms), two redos (25 and
    35 ms), a save (85 ms to the end of the write) and a project open (60 ms).
    """
    b, ui, worker = Builder(), Builder.UI, Builder.WORKER
    b.add(ui, "gui_action_row_switch", 1000, 1001)
    b.add(ui, "gui_checkpoint_render_settle", 1020, 1022)
    b.add(ui, "gui_frame_rendered", 1030)
    b.add(ui, "gui_action_row_switch", 2000, 2001)
    b.add(ui, "gui_frame_rendered", 2012)
    for at, strokes, delay in ((3000, 1, 40), (4000, 3, 90)):
        b.add(ui, "gui_action_session_open", at, at + 1, count=strokes)
        b.add(ui, "gui_session_settle", at + delay - 4, at + delay - 2)
        b.add(ui, "gui_frame_rendered", at + delay)
    for kind, at, delay in (
        ("gui_action_undo", 5000, 20), ("gui_action_undo", 5100, 40),
        ("gui_action_redo", 5200, 25), ("gui_action_redo", 5300, 35),
    ):
        b.add(ui, kind, at, at + 1)
        b.add(ui, "gui_region_install", at + delay - 8, at + delay - 6, stroke=0, area=100)
        b.add(ui, "gui_frame_rendered", at + delay)
    b.add(ui, "gui_save_project", 6000, 6002)
    b.add(worker, "gui_save_write", 6005, 6085)
    b.add(ui, "gui_open_paths", 7000, 7001)
    b.add(ui, "gui_settle_open", 7050, 7052)
    b.add(ui, "gui_frame_rendered", 7060)
    if extra:
        extra(b)
    return b.text(drop=drop)


def editor_state_selftest():
    report = editor_state(state_trace())
    actions = report["actions"]
    known = {
        "row_switch": (2, 21.0, 30.0),
        "session_open": (2, 65.0, 90.0),
        "undo": (2, 30.0, 40.0),
        "redo": (2, 30.0, 35.0),
        "save": (1, 85.0, 85.0),
        "project_open": (1, 60.0, 60.0),
    }
    assert list(actions) == list(known), actions
    for name, (count, median, worst) in known.items():
        figure = actions[name]
        assert figure["count"] == count and figure["unjoined"] == 0, (name, figure)
        assert close(figure["median_ms"], median) and close(figure["max_ms"], worst), (name, figure)
    assert report["session_opens"] == [{"strokes": 1, "ms": 40.0}, {"strokes": 3, "ms": 90.0}], report
    assert "limit" not in json.dumps(report) and "result" not in json.dumps(report), report
    text_report = render_editor_state(report)
    assert "pass" not in text_report and "miss" not in text_report, text_report
    assert "session open: 2 median 65.0 ms max 90.0 ms" in text_report, text_report
    assert "session open of 3 strokes: 90.0 ms" in text_report, text_report

    def refused(raw, fragment, label):
        try:
            editor_state(raw)
        except TraceError as error:
            assert fragment in str(error), "%s: %s" % (label, error)
            return
        raise AssertionError("%s: the trace was accepted" % label)

    for kind, name in (
        ("gui_action_row_switch", "row switch"),
        ("gui_action_session_open", "session open"),
        ("gui_action_undo", "undo"),
        ("gui_action_redo", "redo"),
        ("gui_save_project", "save"),
        ("gui_open_paths", "project open"),
    ):
        refused(state_trace(drop=kind), "no %s in the trace" % name, "without " + name)
    refused(state_trace(drop="gui_save_write"), "no save could be joined", "a save with no write")
    refused("[", "not one closed JSON array", "an unclosed trace")
    events = json.loads(state_trace())
    refused(json.dumps(events[2:]), "no timing_summary", "a missing summary")
    refused(json.dumps(events[:-1]), "unbalanced", "unbalanced events")
    exhausted = events
    exhausted[0]["args"]["gui_exhausted_admissions"] = "3"
    refused(json.dumps(exhausted), "span budget was exhausted", "an exhausted graphical budget")

    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, "trace.json")
        run = lambda *args: subprocess.run(
            [sys.executable, "-I", os.path.abspath(__file__), *args], capture_output=True, text=True)
        with open(path, "w") as handle:
            handle.write(state_trace())
        shown = run("--editor-state", path)
        assert shown.returncode == 0 and "undo: 2 median" in shown.stdout, shown
        assert json.loads(run("--editor-state", "--json", path).stdout) == report
        assert run("--editor-state", "--idle", path).returncode == 2
        with open(path, "w") as handle:
            handle.write(state_trace(drop="gui_action_undo"))
        gone = run("--editor-state", path)
        assert gone.returncode == 1 and gone.stdout == "" and "no undo" in gone.stderr, gone


def add_result_choices(b, base=0):
    """Result choices with figures known by construction, from `base` ms on.
    Editor (left pane):
    a first view with a preview publish at 35 ms and the full one at 75 ms, a
    first view of 55 ms beside an uploading publish on the other pane, a
    revisit with a preview publish only and a revisit with none. Stacking
    (Composite): a first view of 45 ms and a last revisit whose preview
    publish is the trace's end. Renders on other threads: a preview render
    ending before the first click and one overlapping the third click's
    window, a choice render opened at each of the first and second clicks."""
    ui = Builder.UI

    def choice(at, place, mode, publishes):
        at += base
        pane = 1 - mode
        b.add(ui, "gui_action_result_choice", at, at + 1, first=place, last=pane, count=3, coalesced=mode)
        for delay, preview in publishes:
            start = at + delay
            b.add(ui, "gui_canvas_publish" if pane else "gui_frame_pane_publish", start, start + 10)
            b.add(ui, "gui_publish_upload", start + 2, start + 6)
            if preview:
                b.add(ui, "gui_publish_preview", start + 1, start + 9)
            b.add(ui, "gui_frame_rendered", start + 15)

    b.add(Builder.BACKGROUND, "gui_result_preview_render", base + 900, base + 990)
    b.add(Builder.BACKGROUND, "gui_result_preview_render", base + 2990, base + 3010)
    b.add(Builder.WORKER, "gui_checkpoint_source_render", base + 1005, base + 1300)
    b.add(Builder.WORKER, "gui_checkpoint_source_render", base + 2005, base + 2400)
    choice(1000, 0, 1, ((20, True), (60, False)))
    b.add(ui, "gui_canvas_publish", base + 2010, base + 2020)
    b.add(ui, "gui_publish_upload", base + 2012, base + 2016)
    b.add(ui, "gui_frame_rendered", base + 2025)
    choice(2000, 1, 1, ((40, False),))
    choice(3000, 0, 1, ((20, True),))
    choice(4000, 1, 1, ())
    choice(5000, 0, 0, ((30, False),))
    choice(6000, 0, 0, ((20, True),))


def result_trace(drop=None):
    b = Builder()
    add_result_choices(b)
    return b.text(drop=drop)


def result_click_selftest():
    report = result_click(result_trace())
    modes = report["modes"]
    assert list(modes) == ["stacking", "editor"], modes
    assert list(modes["editor"]) == ["first_view", "revisit"], modes
    figure = lambda count, median, worst, superseded=0, unjoined=0: {
        "count": count, "median_ms": median, "max_ms": worst,
        "superseded": superseded, "unjoined": unjoined,
    }
    known = {
        ("editor", "first_view"): (2, figure(2, 45.0, 55.0), figure(2, 65.0, 75.0)),
        ("editor", "revisit"): (2, figure(1, 35.0, 35.0, 1), figure(0, None, None, 2)),
        ("stacking", "first_view"): (1, figure(1, 45.0, 45.0), figure(1, 45.0, 45.0)),
        ("stacking", "revisit"): (1, figure(1, 35.0, 35.0), figure(0, None, None, 0, 1)),
    }
    for (mode, group), (actions, first, full) in known.items():
        assert modes[mode][group] == {
            "actions": actions, "first_picture": first, "full_picture": full,
        }, (mode, group, modes[mode][group])
    # The render at 2005 is the second click's, not the first's; the one at
    # 2990 overlaps the third click's window.
    assert report["actions"] == [
        {"mode": mode, "place": place, "group": group, "first_ms": first, "full_ms": full,
         "preview": preview, "preview_renders": previews, "choice_renders": choices}
        for mode, place, group, first, full, preview, previews, choices in (
            ("editor", 0, "first_view", 35.0, 75.0, True, 0, 1),
            ("editor", 1, "first_view", 55.0, 55.0, False, 0, 1),
            ("editor", 0, "revisit", 35.0, None, True, 1, 0),
            ("editor", 1, "revisit", None, None, False, 0, 0),
            ("stacking", 0, "first_view", 45.0, 45.0, False, 0, 0),
            ("stacking", 0, "revisit", 35.0, None, True, 0, 0),
        )
    ], report["actions"]
    lines = render_result_click(report).splitlines()
    assert len(lines) == 4, lines
    assert lines[0].startswith("stacking first view: 1 action, first picture 1 median 45.0 ms max 45.0 ms"), lines
    assert "full picture 0 (1 unjoined)" in lines[1], lines
    assert "full picture 0 (2 superseded)" in lines[3], lines

    def refused(raw, fragment, label):
        try:
            result_click(raw)
        except TraceError as error:
            assert fragment in str(error), "%s: %s" % (label, error)
            return
        raise AssertionError("%s: the trace was accepted" % label)

    refused(result_trace(drop="gui_action_result_choice"), "no result action in the trace", "no action")
    refused("[", "not one closed JSON array", "an unclosed trace")
    events = json.loads(result_trace())
    refused(json.dumps(events[:-1]), "unbalanced", "unbalanced events")
    refused(json.dumps(events[2:]), "no timing_summary", "a missing summary")
    events[0]["args"]["gui_exhausted_admissions"] = "3"
    refused(json.dumps(events), "span budget was exhausted", "an exhausted graphical budget")

    # The other modes read a trace holding result choices as one without.
    after = lambda b: add_result_choices(b, 50000)
    assert editor_state(state_trace(extra=after)) == editor_state(state_trace())
    mixed = sample_session()
    add_result_choices(mixed, 50000)
    assert analyze(mixed.text(), "laptop") == analyze(sample_session().text(), "laptop")

    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, "trace.json")
        run = lambda *args: subprocess.run(
            [sys.executable, "-I", os.path.abspath(__file__), *args], capture_output=True, text=True)
        with open(path, "w") as handle:
            handle.write(result_trace())
        shown = run("--result-click", path)
        assert shown.returncode == 0 and shown.stdout.strip() == render_result_click(report), shown
        assert json.loads(run("--result-click", "--json", path).stdout) == report
        for other in ("--idle", "--hover", "--editor-state", "--job-tick"):
            assert run("--result-click", other, path).returncode == 2, other
        with open(path, "w") as handle:
            handle.write(result_trace(drop="gui_action_result_choice"))
        gone = run("--result-click", path)
        assert gone.returncode == 1 and gone.stdout == "" and "no result action" in gone.stderr, gone


def pipette_trace(keys, drop=None):
    """`keys`: (at ms, pressed, cursor ms after the key or None, frame ms after
    the cursor stamp, pointer stamp at or None, input span at the key)."""
    b = Builder()
    for at, pressed, cursor, frame, pointer, handed in keys:
        b.add(Builder.UI, "gui_key_alt", at, first=int(pressed), count=1)
        if handed:
            b.add(Builder.UI, "gui_input", at + 0.5, at + 1.5)
            b.add(Builder.UI, "gui_pick_lookup", at + 1.0, at + 1.5)
        if pointer is not None:
            b.add(Builder.UI, "gui_pointer", pointer)
        if cursor is not None:
            b.add(Builder.UI, "gui_cursor_picking", at + cursor, first=int(pressed), count=1)
            b.add(Builder.UI, "gui_frame_rendered", at + cursor + frame)
    b.add(Builder.UI, "gui_frame_rendered", keys[-1][0] + 1000)
    return b.text(drop=drop)


def pipette_selftest():
    # A press that draws a frame 12 ms later (0.5 to its input, 2.5 to the
    # cursor stamp, 9 to the frame, 0.5 ms of lookup); a release answered 10 ms
    # later with no input span; a press whose cursor stamp comes after a
    # pointer stamp (70 ms); a release with no stamp before the next key; a
    # press and a release answered at once.
    mixed = pipette_trace([
        (100, True, 3, 9, None, True),
        (200, False, 4, 6, None, False),
        (300, True, 60, 10, 350, True),
        (400, False, None, 0, None, False),
        (500, True, 4, 6, None, False),
        (600, False, 3, 5, None, False),
    ])
    report = pipette(mixed, "workstation")
    first, press, release = report["first_press"], report["press"], report["release"]
    assert (first["count"], first["p95_ms"], first["result"]) == (1, 12.0, "pass"), first
    assert first["stages"] == {
        "arrival_ms": 0.5, "cursor_ms": 2.5, "frame_ms": 9.0, "lookup_ms": 0.5}, first
    assert (press["count"], press["pointer_led"], press["max_ms"], press["result"]) == (
        2, 1, 70.0, "miss"), press
    assert (release["count"], release["no_frame"], release["median_ms"], release["result"]) == (
        3, 1, 9.0, "miss"), release
    assert release["stages"]["arrival_ms"] is None, release
    assert report["machine"] == "workstation" and report["valid"], report
    lines = render_pipette(report).splitlines()
    assert lines[2].startswith("first Alt press to cursor frame: 12.0 ms p95"), lines
    assert "no frame until the pointer moved: 1, no cursor change before the next key: 0" in lines[5], lines
    assert "no frame until the pointer moved: 0, no cursor change before the next key: 1" in lines[8], lines

    clean = pipette(pipette_trace([
        (100, True, 3, 9, None, True), (200, False, 4, 6, None, False),
        (300, True, 4, 6, None, True), (400, False, 3, 5, None, False),
    ]), "laptop")
    assert [clean[k]["result"] for k in ("first_press", "press", "release")] == ["pass"] * 3, clean
    slow = pipette(pipette_trace([
        (100, True, 3, 9, None, True), (200, False, 4, 6, None, False),
        (300, True, 30, 6, None, True), (400, False, 3, 5, None, False),
    ]), "laptop")
    assert (slow["press"]["p95_ms"], slow["press"]["result"]) == (36.0, "miss"), slow
    assert slow["release"]["result"] == "pass", slow

    # A trace without an Alt press is refused, and so is one with only a release.
    try:
        pipette(pipette_trace([(100, False, 3, 9, None, False)]), "workstation")
    except TraceError as error:
        assert "no Alt press in the trace" in str(error), error
    else:
        raise AssertionError("a trace without an Alt press was accepted")
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, "trace.json")
        run = lambda *args: subprocess.run(
            [sys.executable, "-I", os.path.abspath(__file__), *args], capture_output=True, text=True)
        with open(path, "w") as handle:
            handle.write(mixed)
        shown = run("--pipette", "--machine", "workstation", path)
        assert shown.returncode == 0 and shown.stdout.strip() == render_pipette(report), shown
        assert json.loads(run("--pipette", "--machine", "workstation", "--json", path).stdout) == report
        assert run("--pipette", "--hover", "--machine", "workstation", path).returncode == 2
        with open(path, "w") as handle:
            handle.write(pipette_trace([(100, False, 3, 9, None, False)]))
        gone = run("--pipette", "--machine", "workstation", path)
        assert gone.returncode == 1 and gone.stdout == "" and "no Alt press" in gone.stderr, gone
        assert len(gone.stderr.strip().splitlines()) == 1, gone


def selftest():
    editor_state_selftest()
    result_click_selftest()
    pipette_selftest()
    session = sample_session()
    laptop = analyze(session.text(), "laptop")
    station = analyze(session.text(), "workstation")
    fig = lambda report, key: report["figures"][key]
    # Input to frame is 28 + job: 18 x 38 and 2 x 48 on stroke 1, 12 x 40 on
    # stroke 2; the nearest-rank p95 of 32 inputs is the 31st.
    assert close(fig(laptop, "brush_p95_ms")["value"], 48.0), laptop
    assert close(fig(laptop, "cost_ratio")["value"], 2.0), laptop
    # A trace without the `blended` field is valid and reports none.
    assert laptop["blended_per_job"] is None, laptop
    assert "segments blended per job: n/a" in render(laptop), render(laptop)
    # The worst stroke's first and last tenth (2 of its 20 jobs) hand the blend
    # 5 and 40 segments.
    counted = analyze(
        sample_session(blended=lambda k: 5 if k <= 10 else 40).text(), "laptop"
    )
    assert counted["blended_per_job"] == {"first_tenth": 5.0, "last_tenth": 40.0}, counted
    assert close(fig(counted, "cost_ratio")["value"], 2.0), counted
    assert "segments blended per job, first / last tenth: 5 / 40" in render(counted), render(counted)
    assert close(fig(laptop, "settle_ms")["value"], 60.0), laptop
    # Releases that install nothing: both strokes' last ticks were shown long
    # before, so the figure is 0 ms.
    quiet = analyze(sample_session(quiet=True).text(), "laptop")
    assert close(fig(quiet, "settle_ms")["value"], 0.0), quiet
    assert fig(quiet, "settle_ms")["result"] == "pass", quiet
    assert close(fig(quiet, "cost_ratio")["value"], 2.0), quiet

    # The last tick of a 3-segment stroke installs at 919 and is shown at 927,
    # on the frame at 930: a release that installs nothing settles on that
    # frame, or at once when the tick was shown before it.
    def settle_of(release_at):
        b = Builder()
        b.stroke(1, 0, 3, 300, lambda k: 10)
        b.release(1, release_at, 3, 0, render=False)
        spans, _, _ = read_trace(b.text())
        by_kind = {}
        for span in spans:
            by_kind.setdefault(span.kind, []).append(span)
        return settle_time(by_kind, {1: by_kind["gui_stroke_release"][0]})

    assert close(settle_of(920.0), 10.0), settle_of(920.0)
    assert close(settle_of(1000.0), 0.0), settle_of(1000.0)
    # The sample's pan draws a frame every 20 ms; each zoom notch is shown 2 ms
    # later. The zoom limit is two frame periods at the machine's pan rate.
    assert close(fig(laptop, "pan_frame_rate_hz")["value"], 50.0), laptop
    assert close(fig(laptop, "zoom_notch_p95_ms")["value"], 2.0), laptop
    assert close(fig(laptop, "zoom_notch_p95_ms")["limit"], 80.0), laptop
    assert close(fig(station, "zoom_notch_p95_ms")["limit"], 2000.0 / 60.0), station
    assert close(fig(laptop, "switch_ms")["value"], 120.0), laptop
    assert close(laptop["switch_median_ms"], 55.0), laptop
    assert close(laptop["exact_detail_ms"], 45.0), laptop
    assert (laptop["exact_detail_superseded"], laptop["exact_detail_no_upload"]) == (0, 0), laptop
    assert "zoom to exact detail: 45.0 ms (no limit; 0 gestures superseded, 0 needed no upload)" in render(laptop), render(laptop)
    exact_detail_cases()
    assert (laptop["segments"], laptop["inputs"], laptop["inputs_excluded"]) == (32, 32, 0)
    assert (laptop["strokes"], laptop["long_strokes"]) == (2, 2)
    # Segments 3 and 5 were merged into the renders of segments 4 and 6: each
    # input counts with the frame that showed it, 300 ms after its own.
    shown_late = analyze(sample_session(merged=(3, 5)).text(), "laptop")
    assert (
        shown_late["segments"], shown_late["inputs"], shown_late["inputs_excluded"]
    ) == (32, 32, 0), shown_late
    assert close(fig(shown_late, "brush_p95_ms")["value"], 338.0), shown_late
    # Segment 2 folded into segment 3's 30 ms render: that render enters the
    # cost ratio once (20 / 10), not as two rows (20 / 20 over the first two).
    cost = lambda k: {1: 10, 3: 30}.get(k, 20)
    folded = analyze(sample_session(merged=(2,), long_cost=cost).text(), "laptop")
    assert close(fig(folded, "cost_ratio")["value"], 2.0), folded
    assert folded["segments"] == 32, folded
    blends = analyze(sample_session().text(), "laptop")["stages"]["blend"]
    assert folded["stages"]["blend"] == blends, folded["stages"]["blend"]
    results = lambda report: {k: v["result"] for k, v in report["figures"].items()}
    assert results(laptop) == {
        "brush_p95_ms": "miss", "cost_ratio": "miss", "settle_ms": "pass",
        "pan_frame_rate_hz": "pass", "zoom_notch_p95_ms": "pass", "switch_ms": "pass",
    }, results(laptop)
    assert results(station) == {
        "brush_p95_ms": "miss", "cost_ratio": "miss", "settle_ms": "pass",
        "pan_frame_rate_hz": "miss", "zoom_notch_p95_ms": "pass", "switch_ms": "miss",
    }, results(station)
    assert fig(station, "brush_p95_ms")["limit"] == 33.0
    assert fig(laptop, "brush_p95_ms")["limit"] == 33.0
    assert laptop["frame_pacing"] is None, laptop["frame_pacing"]
    paced = {
        kind: [Span(kind, 1, at, {}) for at in times]
        for kind, times in (
            ("gui_input", (0.0,)),
            ("gui_frame_begin", (10.0, 40.0, 5000.0)),
            ("gui_frame_rendered", (0.0, 30.0, 45.0, 5010.0)),
        )
    }
    pacing = frame_pacing(paced)
    # Two frames follow the input within half a second: begin 10 ms after the
    # previous frame and 20 ms to render, then begin 10 ms after, 5 ms to render.
    assert pacing["frames"] == 2, pacing
    assert close(pacing["render"]["median_ms"], 12.5), pacing
    assert close(pacing["wait"]["median_ms"], 10.0), pacing
    assert close(pacing["interval"]["median_ms"], 22.5), pacing
    assert frame_pacing({**paced, "gui_frame_begin": []}) is None
    stages = laptop["stages"]
    for key, median in (
        ("queueing", 8.0), ("worker_wait", 3.0), ("read_warp", 6.0), ("blend", 4.0),
        ("readback_wait", 1.0), ("hand_off", 2.0), ("install", 2.0), ("copy", 1.0),
        ("overlay_lookup", 1.0), ("overlay_draw", 1.0), ("upload", 1.0), ("frame", 3.0),
    ):
        assert close(stages[key]["median_ms"], median), (key, stages[key])
    assert close(stages["read_warp"]["p95_ms"], 16.0), stages["read_warp"]
    assert "pass" in render(laptop) and "miss" in render(laptop)
    # Delivered inputs per second: 19 over 6.2 s on stroke 1, 11 over 6 s on
    # stroke 2 (the input before a stroke's first segment is not counted).
    assert close(laptop["stroke_input_hz"], (19 / 6.2 + 11 / 6.0) / 2), laptop["stroke_input_hz"]
    assert "stroke inputs per second: 2.4" in render(laptop), render(laptop)

    # Idle: the 5 s ending 1 s before the last event, at most 2 frames a second.
    def quiet(frames, end=15000.0, before=None):
        b = Builder()
        for at in frames:
            b.add(Builder.UI, "gui_frame_rendered", at)
        if before:
            b.add(Builder.UI, before[0], end - before[1], end - before[1] + 1)
        b.add(Builder.BACKGROUND, "gui_thumbnail", end, end + 1)
        return b

    redraw = [i * 46.8 for i in range(320)]
    for machine in LIMITS:
        for label, frames, per_second, result in (
            ("settled", [100.0, 3000.0], 0.0, "pass"),
            ("two frames in the window", [9500.0, 12000.0], 0.4, "pass"),
            ("at the limit", [9100.0 + 400 * i for i in range(10)], 2.0, "pass"),
            ("above the limit", [9100.0 + 400 * i for i in range(11)], 2.2, "miss"),
            ("outside the window", [14500.0, 14900.0, 8000.0], 0.0, "pass"),
            ("every 46.8 ms", redraw, None, "miss"),
        ):
            report = idle(quiet(frames).text(), machine)
            figure = report["figures"]["idle_frames_per_s"]
            assert figure["limit"] == 2.0 and figure["relation"] == "<=", (machine, label, figure)
            assert figure["result"] == result, (machine, label, figure)
            if per_second is None:
                assert 20.0 < figure["value"] < 22.0, (machine, label, figure)
            else:
                assert close(figure["value"], per_second), (machine, label, figure)
    assert "idle frames: 0.4 per second (limit <= 2) pass" in render_idle(
        idle(quiet([9500.0, 12000.0]).text(), "laptop")
    )
    for kind in ("gui_input", "gui_action_pan"):
        for age, fragment in ((8000.0, "fewer than 10 s without input"), (10500.0, "fewer than 10 s without input")):
            try:
                idle(quiet([], before=(kind, age)).text(), "laptop")
            except TraceError as error:
                assert fragment in str(error), (kind, age, error)
            else:
                raise AssertionError("%s %g ms before the end was accepted" % (kind, age))
    assert idle(quiet([], before=("gui_input", 11500.0)).text(), "laptop")["valid"]
    # The keystroke that closes the window (Alt of Alt+F4) falls in the last
    # second, outside the figure's window, and does not void the leg.
    assert idle(quiet([], before=("gui_input", 70.0)).text(), "laptop")["valid"]
    # A pointer move over the shell leaves `gui_pointer` and no `gui_input`: a
    # hover tail 3 s before the end is refused whatever the frames, the same
    # trace 11.5 s before the end reads 0.0 and is no hover trace.
    def hovered(last_move, end=15000.0):
        b = Builder()
        for i in range(int(last_move / 50.0) + 1):
            b.add(Builder.UI, "gui_pointer", i * 50.0, i * 50.0)
        for i in range(int(last_move / 96.0) + 1):
            b.add(Builder.UI, "gui_frame_rendered", i * 96.0)
        b.add(Builder.BACKGROUND, "gui_thumbnail", end, end + 1)
        return b.text()

    for machine in LIMITS:
        try:
            idle(hovered(12000.0), machine)
        except TraceError as error:
            assert "fewer than 10 s without input" in str(error), (machine, error)
        else:
            raise AssertionError("a hover tail 3 s before the end was accepted")
        settled = hovered(3500.0)
        figure = idle(settled, machine)["figures"]["idle_frames_per_s"]
        assert close(figure["value"], 0.0) and figure["result"] == "pass", (machine, figure)
        try:
            hover(settled, machine)
        except TraceError as error:
            assert "no pointer moves in the trace" in str(error), (machine, error)
        else:
            raise AssertionError("shell pointer moves were read as a hover window")
    try:
        idle(quiet([], end=6000.0).text(), "laptop")
    except TraceError as error:
        assert "fewer than 10 s without input" in str(error), error
    else:
        raise AssertionError("a trace shorter than 11 s was accepted")

    # Idle timer locks: one `gui_timer_lock` span per controller-locking timer
    # tick; 33 a second (every 30 ms) misses, none passes.
    for label, ticks, per_second, result in (
        ("no tick", [], 0.0, "pass"),
        ("every 30 ms", [i * 30.0 for i in range(500)], 33.2, "miss"),
        ("one tick in the window", [9500.0], 0.2, "miss"),
        ("ticks outside the window", [100.0, 14500.0], 0.0, "pass"),
    ):
        b = quiet([])
        for at in ticks:
            b.add(Builder.UI, "gui_timer_lock", at, at + 0.1)
        figure = idle(b.text(), "laptop")["figures"]["idle_timer_locks_per_s"]
        assert close(figure["value"], per_second), (label, figure)
        assert figure["result"] == result and figure["limit"] == 0.0, (label, figure)
    assert "idle timer locks: 0.0 per second (limit <= 0) pass" in render_idle(
        idle(quiet([]).text(), "laptop")
    )

    # Job tick: the `gui_job_tick_lock` spans each `gui_job_poll` holds, their
    # summed wait, the poll's own duration; a lock on another thread is
    # counted off-thread and belongs to no poll.
    b = Builder()
    for index, (locks, duration) in enumerate(((10, 1.0), (10, 2.0), (12, 3.0))):
        at = 100.0 * index
        b.add(Builder.UI, "gui_job_poll", at, at + duration)
        for k in range(locks):
            b.add(Builder.UI, "gui_job_tick_lock", at + 0.05 * k, at + 0.05 * k + 0.01)
        b.add(Builder.UI, "gui_job_progress_read", at + 0.6, at + 0.62)
    b.add(Builder.UI, "gui_settings_rows", 200.7, 200.8)
    b.add(Builder.UI, "gui_settings_rows", 400.0, 400.1)
    b.add(Builder.BACKGROUND, "gui_job_tick_lock", 50.0, 50.5)
    report = job_tick(b.text())
    assert report["polls"] == 3, report
    assert report["locks_per_poll"] == {"median": 10, "p95": 12, "max": 12}, report
    assert close(report["lock_wait_ms"]["median"], 0.1), report
    assert close(report["lock_wait_ms"]["max"], 0.12), report
    assert report["off_thread_locks"] == 1, report
    assert close(report["progress_read_ms"]["median"], 0.02), report
    assert close(report["poll_ms"]["median"], 2.0) and close(report["poll_ms"]["p95"], 3.0), report
    assert report["settings_row_pushes"] == 1 and report["image_row_pushes"] == 0, report
    text = render_job_tick(report)
    assert "locks per poll: median 10.000, p95 12.000, max 12.000" in text, text
    assert "off-thread locks: 1" in text, text
    b = Builder()
    b.add(Builder.UI, "gui_timer_lock", 0.0, 0.1)
    try:
        job_tick(b.text())
    except TraceError as error:
        assert "no gui_job_poll span" in str(error), error
    else:
        raise AssertionError("a trace without a job poll was accepted")

    # Completion delay: worker park end to the next UI settle start, p95.
    for label, gaps, result in (
        ("3 ms", [3.0] * 5, "pass"),
        ("100 ms", [100.0] * 5, "miss"),
        ("one slow of twenty", [3.0] * 19 + [100.0], "pass"),
        ("two slow of twenty", [3.0] * 18 + [100.0] * 2, "miss"),
    ):
        b = Builder()
        for index, gap in enumerate(gaps):
            at = 1000.0 * index
            b.add(Builder.BACKGROUND, "gui_origin_park", at, at + 1.0)
            b.add(Builder.UI, "gui_origin_settle", at + 1.0 + gap, at + 2.0 + gap)
        spans, _, _ = read_trace(b.text())
        by_kind = {}
        for span in spans:
            by_kind.setdefault(span.kind, []).append(span)
        delay = completion_delays(by_kind)["origin"]
        assert delay["result"] == result and delay["count"] == len(gaps), (label, delay)
        assert close(delay["p95_ms"], max(gaps) if result == "miss" else 3.0), (label, delay)
    assert completion_delays({}) == {}

    # Hover: frames per second over the window of pointer moves.
    def moving(frames, moves, end=20000.0, extra=()):
        b = Builder()
        for at in moves:
            b.add(Builder.UI, "gui_input", at, at + 1)
        for at in frames:
            b.add(Builder.UI, "gui_frame_rendered", at)
        for kind, at in extra:
            b.add(Builder.UI, kind, at, at + 1)
        b.add(Builder.BACKGROUND, "gui_thumbnail", end, end + 1)
        return b

    moves = [1000.0 + 20.0 * i for i in range(501)]
    near = lambda left, right: abs(left - right) < 0.2
    for machine in LIMITS:
        for label, frames, per_second, result in (
            ("no frame", [], 0.0, "pass"),
            ("two frames", [2000.0, 8000.0], 0.2, "pass"),
            ("at the limit", [1000.0 + 500 * i for i in range(20)], 2.0, "pass"),
            ("a frame per input", moves, 50.0, "miss"),
            ("outside the window", [500.0, 12000.0], 0.0, "pass"),
        ):
            report = hover(moving(frames, moves).text(), machine)
            figure = report["figures"]["hover_frames_per_s"]
            assert figure["limit"] == 2.0 and figure["relation"] == "<=", (machine, label, figure)
            assert figure["result"] == result, (machine, label, figure)
            assert near(figure["value"], per_second), (machine, label, figure)
            assert near(report["hover_input_hz"], 50.0), (machine, label, report)
    text = render_hover(hover(moving([2000.0], moves).text(), "laptop"))
    assert "hover frames: 0.1 per second (limit <= 2) pass" in text, text
    assert "hover inputs: 50.1 per second over 10.0 s" in text, text
    for label, builder, fragment in (
        ("no input", moving([], []), "no pointer moves"),
        ("under 5 s", moving([], moves[:200]), "fewer than 5 s"),
        ("a stroke", moving([], moves, extra=[("gui_action_pan", 5000.0)]), "inside the pointer moves"),
    ):
        try:
            hover(builder.text(), "laptop")
        except TraceError as error:
            assert fragment in str(error), (label, error)
        else:
            raise AssertionError("%s was accepted" % label)
    # An action after the moves is outside their window.
    assert hover(moving([], moves, extra=[("gui_action_pan", 15000.0)]).text(), "laptop")["valid"]
    # The full-session figures ignore the spans a skipped move and a stage push add.
    noisy = sample_session()
    for at in range(0, 9000, 100):
        noisy.add(Builder.UI, "gui_input_unchanged", float(at), at + 0.5)
        noisy.add(Builder.UI, "gui_stage_view_push", float(at), at + 2.0)
    assert analyze(noisy.text(), "laptop") == laptop, "new span kinds change the session figures"

    # Refusals: each names its problem and yields no report.
    expect_error("{}", "not one closed JSON array", "an object")
    expect_error(session.text()[:-3], "not one closed JSON array", "a cut file")
    events = session.events()
    expect_error(json.dumps(events[2:]), "timing_summary", "no summary")
    for field, value in (("gui_exhausted_admissions", "3"), ("saturated", "true")):
        summary = {"gui_exhausted_admissions": "0", "exhausted_admissions": "0",
                   "saturated": "false", field: value}
        expect_error(session.text(summary=summary), "budget" if field != "saturated" else "saturated", field)
    spent = analyze(session.text(summary={
        "gui_exhausted_admissions": "0", "exhausted_admissions": "5", "saturated": "false"}), "laptop")
    assert spent["stages"]["readback_wait"]["median_ms"] is None, spent["stages"]
    assert spent["stages"]["blend"]["median_ms"] is not None, spent["stages"]
    assert "n/a" in render(spent)
    expect_error(session.text(unbalance=True), "unbalanced", "a missing E")
    for kind, name in (
        ("gui_stroke_segment", "stroke"), ("gui_stroke_release", "release"),
        ("gui_action_pan", "pan"), ("gui_action_zoom", "zoom"),
        ("gui_action_source_step", "source switch"),
    ):
        expect_error(session.text(drop=kind), "no %s" % name, name)
    short = Builder()
    short.stroke(1, 0, 12, 300, lambda k: 10)
    short.release(1, 4000, 12, 60)
    short.gesture("gui_action_pan", 5000, 10, 20, 20)
    short.gesture("gui_action_zoom", 6000, 3, 100, 20)
    short.switch(7000, 30)
    expect_error(short.text(), "no stroke of at least 4 s and 10 segments", "a short stroke")
    lone = Builder()
    lone.stroke(1, 0, 12, 300, lambda k: 10)
    lone.release(1, 6000, 12, 60)
    lone.gesture("gui_action_pan", 7000, 1, 20, 20)
    lone.gesture("gui_action_zoom", 8000, 2, 100, 20)
    lone.switch(9000, 30)
    expect_error(lone.text(), "no pan gesture of at least 3 actions", "a single-action pan")
    stall = Builder()
    stall.stroke(1, 0, 12, 300, lambda k: 10)
    stall.release(1, 6000, 12, 60)
    stall.gesture("gui_action_pan", 7000, 10, 100, 5000)
    stall.gesture("gui_action_zoom", 8000, 10, 100, 20)
    stall.switch(9000, 30)
    report = analyze(stall.text(), "laptop")
    assert report["figures"]["pan_frame_rate_hz"]["value"] <= 1.0, report["figures"]

    # Pan and zoom rows on synthetic motion between a stroke and a source step.
    def motion(machine, build):
        b = Builder()
        b.stroke(1, 0, 12, 300, lambda k: 10)
        b.release(1, 6000, 12, 60)
        build(b)
        b.switch(30000, 30)
        return b

    def drag(b, start, stop):
        """Pan inputs every 8 ms, a frame every 16 ms from 2 ms after the first
        input to the first frame after the last."""
        for t in range(start, stop + 1, 8):
            b.add(Builder.UI, "gui_action_pan", t, t + 1)
        for t in range(start + 2, stop + 17, 16):
            b.add(Builder.UI, "gui_frame_rendered", t)

    def notches(b, origin, count, shown, step=200):
        """`count` notches `step` ms apart, each answered `shown(i)` ms later by
        a frame, or by none when that is None."""
        for i in range(count):
            at = origin + step * i
            b.add(Builder.UI, "gui_action_zoom", at, at + 1)
            if shown(i) is not None:
                b.add(Builder.UI, "gui_frame_rendered", at + shown(i))

    # A pan with a 300 ms input pause in the middle: two 1 s drags at 16 ms a
    # frame. The pause is neither duration nor frame; counting it reads 54 Hz.
    def paused(b):
        drag(b, 7000, 8000)
        drag(b, 8300, 9300)
        notches(b, 12000, 5, lambda i: 10)

    for machine, limit in (("laptop", 25.0), ("workstation", 60.0)):
        report = analyze(motion(machine, paused).text(), machine)
        pan = report["figures"]["pan_frame_rate_hz"]
        assert close(pan["value"], 62.5) and pan["result"] == "pass", (machine, pan)
        assert pan["limit"] == limit and pan["relation"] == ">=", (machine, pan)
        assert report["pan_pauses"] == 1, report

    # A notch at the zoom ladder's end draws no frame: it is not counted, and
    # the next frame (the source step's) is not its answer.
    def ladder_end(b):
        drag(b, 7000, 8000)
        notches(b, 12000, 5, lambda i: 10)
        notches(b, 14000, 3, lambda i: None)

    report = analyze(motion("workstation", ladder_end).text(), "workstation")
    zoom = report["figures"]["zoom_notch_p95_ms"]
    assert close(zoom["value"], 10.0) and zoom["result"] == "pass", zoom
    assert report["zoom_notches"] == {"counted": 5, "ignored": 3}, report
    assert "5 counted, 3 ignored" in render(report), render(report)

    # A slow notch misses on both machines: 4 of 20 notches shown 120 ms later.
    def slow(b):
        drag(b, 7000, 8000)
        notches(b, 12000, 20, lambda i: 120 if i % 5 == 4 else 10)

    for machine, limit in (("laptop", 80.0), ("workstation", 2000.0 / 60.0)):
        zoom = analyze(motion(machine, slow).text(), machine)["figures"]["zoom_notch_p95_ms"]
        assert close(zoom["value"], 120.0) and zoom["result"] == "miss", (machine, zoom)
        assert close(zoom["limit"], limit) and zoom["relation"] == "<=", (machine, zoom)

    # A trace in which every notch drew nothing is refused, not passed.
    def dead(b):
        drag(b, 7000, 8000)
        notches(b, 12000, 5, lambda i: None)

    expect_error(motion("laptop", dead).text(), "no zoom notch drew a frame", "notches that changed nothing")

    # The command line: exit 1 with one stderr line and no figure, exit 2 on usage.
    with tempfile.TemporaryDirectory() as folder:
        path = os.path.join(folder, "trace.json")
        script = os.path.abspath(__file__)
        run = lambda *args: subprocess.run(
            [sys.executable, "-I", script, *args], capture_output=True, text=True)
        with open(path, "w") as handle:
            handle.write("[")
        bad = run("--machine", "laptop", path)
        assert bad.returncode == 1 and bad.stdout == "", bad
        assert len(bad.stderr.strip().splitlines()) == 1, bad.stderr
        with open(path, "w") as handle:
            handle.write(session.text())
        good = run("--machine", "workstation", "--json", path)
        assert good.returncode == 0, good.stderr
        assert json.loads(good.stdout)["figures"]["pan_frame_rate_hz"]["result"] == "miss"
        assert run("--machine", "desktop", path).returncode == 2
        assert run(path).returncode == 2
        assert run("--machine", "laptop").returncode == 2
        with open(path, "w") as handle:
            handle.write(quiet(redraw).text())
        miss = run("--idle", "--machine", "laptop", path)
        assert miss.returncode == 0 and "idle frames: 21." in miss.stdout and "miss" in miss.stdout, miss
        assert json.loads(run("--idle", "--machine", "laptop", "--json", path).stdout)["valid"]
        with open(path, "w") as handle:
            handle.write(moving(moves, moves).text())
        miss = run("--hover", "--machine", "laptop", path)
        assert miss.returncode == 0 and "hover frames: 50." in miss.stdout and "miss" in miss.stdout, miss
        assert json.loads(run("--hover", "--machine", "laptop", "--json", path).stdout)["valid"]
        with open(path, "w") as handle:
            handle.write(moving([], moves[:200]).text())
        refused = run("--hover", "--machine", "laptop", path)
        assert refused.returncode == 1 and refused.stdout == "", refused
        assert "fewer than 5 s" in refused.stderr, refused.stderr
        assert run("--hover", "--idle", "--machine", "laptop", path).returncode == 2
        with open(path, "w") as handle:
            handle.write(quiet([], before=("gui_input", 8000.0)).text())
        refused = run("--idle", "--machine", "laptop", path)
        assert refused.returncode == 1 and refused.stdout == "", refused
        assert "fewer than 10 s without input" in refused.stderr, refused.stderr
    print("editor-latency selftest: ok")


def main():
    parser = argparse.ArgumentParser(description="Editor latency figures of one trace.")
    parser.add_argument("trace", nargs="?", help="the Chrome trace file of one session")
    parser.add_argument("--machine", choices=sorted(LIMITS), help="limit profile")
    parser.add_argument("--idle", action="store_true", help="frames per second of an idle session")
    parser.add_argument("--hover", action="store_true", help="frames per second of pointer moves")
    parser.add_argument(
        "--pipette", action="store_true",
        help="times from an Alt press or release to the frame that shows the other cursor")
    parser.add_argument("--json", action="store_true", help="print one JSON object")
    parser.add_argument(
        "--editor-state", action="store_true",
        help="times of row switch, session open, undo, redo, save and project open")
    parser.add_argument(
        "--result-click", action="store_true",
        help="times from choosing a Results row to its first and its full picture")
    parser.add_argument("--selftest", action="store_true", help="check the analyzer itself")
    parser.add_argument(
        "--job-tick", action="store_true",
        help="controller locks, lock wait and duration of the job poll timer's ticks")
    args = parser.parse_args()
    if args.hover + args.idle + args.pipette + args.editor_state + args.job_tick + args.result_click > 1:
        parser.error(
            "--hover, --idle, --pipette, --editor-state, --job-tick and --result-click "
            "are separate figures")
    if args.selftest:
        selftest()
        return 0
    machine_free = args.editor_state or args.job_tick or args.result_click
    if args.trace is None or (args.machine is None and not machine_free):
        parser.error("a TRACE and --machine are required")
    try:
        with open(args.trace, encoding="utf-8") as handle:
            if args.editor_state:
                report = editor_state(handle.read())
            elif args.job_tick:
                report = job_tick(handle.read())
            elif args.result_click:
                report = result_click(handle.read())
            else:
                report = (
                    hover if args.hover else idle if args.idle
                    else pipette if args.pipette else analyze)(handle.read(), args.machine)
    except (OSError, TraceError) as error:
        print("editor-latency: %s" % error, file=sys.stderr)
        return 1
    renderer = (
        render_editor_state if args.editor_state
        else render_job_tick if args.job_tick
        else render_result_click if args.result_click
        else render_hover if args.hover else render_idle if args.idle
        else render_pipette if args.pipette else render)
    print(json.dumps(report, indent=2) if args.json else renderer(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
