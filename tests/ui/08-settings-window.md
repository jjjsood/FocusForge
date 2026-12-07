# Settings window: performance, storage, shortcuts, diagnostics and about
Start: --open fixtures/mantis-64/frames
## Open the window
1. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
   Expect: the "Settings" window opens (`AppWindow::settings-modal`) with six rail entries Performance, Appearance, Storage, Shortcuts, Diagnostics and About; the content shows "Use graphics card" with its switch knob at the right end on an accent-coloured track (within 1 s).
2. Click **Fuse stack** (`FFToolbar::fuse-button`) while the Settings window is open.
   Expect: Must not: a fuse starts; **Fuse stack** is still enabled (read with `buttons AppWindow::toolbar`) and the Settings window is still open.
## Performance
3. Click **Performance** (`FFNavRailEntry::area` 0).
   Expect: the content shows the headings "PROCESSING" and "MEMORY LIMITS" and the labels "Use graphics card", "Last run used", "Memory (RAM)" and "VRAM", and no label "Host budget" or "VRAM budget"; the Memory (RAM) row shows a whole number beside a unit field reading "GiB" or "MiB"; the VRAM row shows the grey hint "Not known yet" in its number field beside a unit field reading "GiB"; the "Last run used" row shows no value text (within 1 s).
4. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the switch knob moves to the left end and its track turns grey; the "Last run used" row still shows no value text.
5. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the switch knob is back at the right end on an accent-coloured track.
6. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the knob is at the left end on a grey track again.
7. Type "99999999" into the Memory (RAM) number (`FFTextField::input` 0).
   Expect: the field shows a longer whole number containing "99999999" in the neutral tone, and no red line shows under the Memory (RAM) row (a typed number counts only once it is confirmed).
8. Press Return.
   Expect: a red line reading "Max", a size ending in "GiB" or "MiB", and "possible." shows under the Memory (RAM) row; the number field shows a short whole number again, not the long digits.
9. Click the VRAM unit field reading "GiB" (`FFMenu::root`, match 1; match 0 is "Memory (RAM)").
   Expect: a list with the lines "MiB" and "GiB" opens under the unit field (within 1 s).
10. Click "MiB" (`FFMenuList::option-area` 0).
    Expect: the list is gone, the VRAM unit field reads "MiB" and the VRAM number field is still empty with the grey hint "Not known yet".
11. Type "512" into the VRAM number (`FFTextField::input` 1).
    Expect: the field shows "512" in the neutral tone beside "MiB" and the grey hint is gone, and the line "Applies after restart." shows below the MEMORY LIMITS rows (an opened stack's background count has already fixed the VRAM cap, so the note shows from the first edit).
12. Click **Close settings** (`FFSettingsModal::close`).
   Expect: the "Settings" window is gone; the canvas panes are visible again (within 3 s).
13. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: the "Settings" window is open again (within 1 s).
14. Click **Performance** (`FFNavRailEntry::area` 0).
    Expect: "Use graphics card" shows with its switch knob still at the left end on a grey track, the Memory (RAM) row shows its default number again, and the VRAM row reads "512" beside "MiB" (closing the window confirmed the typed number) (within 1 s).
## Storage
15. Click **Storage** (`FFNavRailEntry::area` 2).
    Expect: the heading "LOCATIONS" shows the rows "Settings file", "Logs", "Crash reports" and "Working files", each with a path text (long paths are cut off with "…") and a small folder button at its right end ("Open Settings file folder", "Open Logs folder", "Open Crash reports folder", "Open Working files folder"; greyed out while that folder does not exist yet; these buttons are only looked at, never pressed), and none with the grey text "Unavailable"; "Use graphics card" is gone (within 1 s).
16. Click the "Cache" row label (`FFSettingsActionRow::label`); **Clear cache** is only looked at, never pressed.
    Expect: Must not: the line under the row reads "Cache cleared."; the heading "CACHE" shows the row "Cache" with the grey text "Speeds up fusing a stack again." and an enabled **Clear cache** button (read with `buttons AppWindow::settings-modal`), and the line under the row is empty.
## Shortcuts
17. Click **Shortcuts** (`FFNavRailEntry::area` 3).
    Expect: a line at the top reads either "Default shortcuts.", "<n> shortcuts changed." ("1 shortcut changed." for one) or nothing when an own file changes none (which one depends on this machine's settings file) and no red line; below it a table header "INPUT", "STACKING", "EDITOR", then the heading "PROJECT" over the rows "Ctrl + N", "Ctrl + O", "Ctrl + S" and "Ctrl + W", then the heading "VIEW" over the rows "Wheel", "Shift + Wheel" and "Middle Drag / Space + Drag"; at the bottom edge the heading "FRAMES" may show, whole or cut off by the edge (a top line that wraps over several lines pushes it down); no heading "BINDINGS" (within 1 s). The INPUT column (`FFInputTableRow::input-cell`) reads top to bottom "INPUT", "Ctrl + N", "Ctrl + O", "Ctrl + S", "Ctrl + W", "Wheel", "Shift + Wheel" and "Middle Drag / Space + Drag", optionally followed by "Ctrl + Wheel" partly cut off at the bottom edge; the groups further down are out of view.
18. Click the header "STACKING" (`FFInputTableRow::stacking-cell` 0).
    Expect: nothing changes (a header is not a button), and the STACKING column still reads top to bottom "STACKING", "New project", "Open project", "Save project", "Close project", "Zoom", "Pan sideways" and "Pan", optionally followed by "Step through frames" partly cut off at the bottom edge.
19. Click the header "EDITOR" (`FFInputTableRow::editor-cell` 0).
    Expect: nothing changes (a header is not a button), and the EDITOR column still reads top to bottom "EDITOR", "New project", "Open project", "Save project", "Close project", "Zoom", "Brush size" and "Pan", optionally followed by "Step through frames" partly cut off at the bottom edge.
20. Click the text "Ctrl + N" in the first row (`FFInputTableRow::input-cell` 1).
    Expect: Must not: a field opens or a row changes; the table still shows the headings "PROJECT" and "VIEW" with the same rows.
21. Drag the Shortcuts scrollbar (`FFScrollbar::track-area` 1, the thin bar at the table's right edge) from the middle of its track to a little below the middle (`$M drag FFScrollbar::track-area 1 929 495`).
    Expect: the thumb has moved down and the table up: the heading "PROJECT" is out of view; the heading "BRUSH" over the rows "1", "2", "3", "4" and "P", and the headings "HISTORY" and "MOTION", are in view; the row "Esc" is not in view.
22. Drag the Shortcuts scrollbar (`FFScrollbar::track-area` 1) from the middle of its track to far below its end (`$M drag FFScrollbar::track-area 1 929 700`).
    Expect: the thumb sits at the bottom of the track and the table shows its end: the rows "3", "4" and "P" with "Brush: Darken", "Brush: Detail" and "Brush preview" in the EDITOR column; the heading "HISTORY" over the row "Ctrl + Z / Ctrl + Shift + Z" with "Undo / Redo" in the EDITOR column; the heading "MOTION" over the rows "← / Shift + ←", "→ / Shift + →" and "F8", with "Stop motion" on the "F8" row; and the heading "WINDOW" over the row "Esc" with "Close panel" in both columns, fully in view as the last row.
## Diagnostics
23. Click **Diagnostics** (`FFNavRailEntry::area` 4).
    Expect: (within 10 s) the heading "DIAGNOSTICS" shows a file list holding the rows "adapter.json", "configuration.json", "system.json" and "version.json", each followed by a size, and no "Collecting…" text; "PROJECT" is gone.
24. Click the Include crash memory dumps switch (`FFToggle::area` 1).
    Expect: the switch knob is at the right end on an accent-coloured track and the amber text "May contain private data." appears under it.
25. Click the Include crash memory dumps switch (`FFToggle::area` 1).
    Expect: the knob is at the left end on a grey track and the "May contain private data." text is gone.
26. Click the "Save to" field (`FFDiagnosticsPanel::dest-field`); **Create support file** is only looked at, never pressed.
    Expect: the field shows a non-empty path text (the field is narrower than the path, so its end is cut off); the result line (`FFDiagnosticsPanel::message`) is empty and **Create support file** is listed enabled (read with `buttons AppWindow::settings-modal`).
## Back to Shortcuts
27. Click **Shortcuts** (`FFNavRailEntry::area` 3), whose table was last left scrolled to its end.
    Expect: the table shows from its top again: the line at the top, the header "INPUT", "STACKING", "EDITOR" and the heading "PROJECT" over the row "Ctrl + N" are in view, and the heading "WINDOW" and the row "Esc" are not (within 1 s).
## About
28. Click **About** (`FFNavRailEntry::area` 5).
    Expect: the heading "FOCUSFORGE" shows "Version" with a version number of the form MAJOR.MINOR.PATCH (for example "0.2.1"), with or without a pre-release suffix such as "-rc.1" and "License" with "GPL-3.0-only"; the heading "NOTICE" shows the line "Copyright © 2026 Johannes Sood", below it the line "Additional terms under GPLv3 section 7 apply; see the NOTICE file." and then a paragraph starting "FocusForge is free software"; the row "Source" shows the accent-coloured text "github.com/jjjsood/FocusForge" (within 1 s).
## The "Last run used" line after a fuse with the graphics card off
29. Press Escape (step 26 focused the "Save to" field and steps 27 and 28 switched sections).
    Expect: the "Settings" window and its rail are gone; the canvas panes are visible again (within 1 s).
30. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 60 s) a dialog titled "Keep this fused result?" shows two buttons, "Discard" and "Keep".
31. Click **Keep** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone and the bottom bar status reads "fused" followed by a time (for example "fused 16:34") (within 1 s).
32. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: the "Settings" window is open (within 1 s).
33. Click **Performance** (`FFNavRailEntry::area` 0).
    Expect: the "Last run used" row reads "Processor (graphics card off)" and the Use graphics card switch knob is at the left end on a grey track (within 1 s).
34. Click the Use graphics card switch (`FFToggle::area` 1; the editor is shown after the **Keep**, and match 0 is the bottom bar's overlay switch).
    Expect: the knob is at the right end on an accent-coloured track.
35. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the "Settings" window is gone (within 1 s).
