# Settings window: performance, storage, shortcuts, diagnostics and about
Start: --language en --open fixtures/mantis-64/frames
## Open the window
1. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
   Expect: the "Settings" window opens (`AppWindow::settings-modal`) with six rail entries Performance, Appearance, Storage, Shortcuts, Diagnostics and About; the content shows "Use graphics card" with its switch on (within 1 s).
2. Click **Fuse stack** (`FFToolbar::fuse-button`) while the Settings window is open.
   Expect: Must not: a fuse starts; **Fuse stack** is still enabled (read with `buttons AppWindow::toolbar`) and the Settings window is still open.
## Performance
3. Click **Performance** (`FFNavRailEntry::area` 0).
   Expect: the content shows the headings "Processing" and "Memory limits" and the labels "Use graphics card", "Last run used", "Memory (RAM)" and "VRAM", and no label "Host budget" or "VRAM budget"; the Memory (RAM) row shows a whole number beside a unit field reading "GiB" or "MiB"; the VRAM row shows the grey hint "Not known yet" in its number field beside a unit field reading "GiB"; the "Last run used" row shows no value text (within 1 s).
4. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the switch is off; the "Last run used" row still shows no value text.
5. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the switch is on again.
6. Click the Use graphics card switch (`FFToggle::area` 1).
   Expect: the switch is off again.
7. Type "99999999" into the Memory (RAM) number (`FFTextField::input` 0).
   Expect: the field shows a longer whole number containing "99999999" in the neutral tone, and no red line shows under the Memory (RAM) row (a typed number counts only once it is confirmed); a focus ring surrounds the number field.
8. Press Return.
   Expect: a red line reading "Max", a size ending in "GiB" or "MiB", and "possible." shows under the Memory (RAM) row; the number field shows a short whole number again, not the long digits.
9. Click the VRAM unit field reading "GiB" (`FFMenu::root`, match 1; match 0 is "Memory (RAM)").
   Expect: a list with the lines "MiB" and "GiB" opens under the unit field (within 1 s); no focus ring surrounds the unit field.
10. Click "MiB" (`FFMenuList::option-area` 0).
    Expect: the list is gone, the VRAM unit field reads "MiB" and the VRAM number field is still empty with the grey hint "Not known yet".
11. Type "512" into the VRAM number (`FFTextField::input` 1).
    Expect: the field shows "512" in the neutral tone beside "MiB" and the grey hint is gone, and the line "Applies after restart." shows below the Memory limits rows (an opened stack's background count has already fixed the VRAM cap, so the note shows from the first edit).
12. Click **Close settings** (`FFSettingsModal::close`).
   Expect: the "Settings" window is gone; the canvas panes are visible again (within 3 s).
13. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: the "Settings" window is open again (within 1 s).
14. Click **Performance** (`FFNavRailEntry::area` 0).
    Expect: "Use graphics card" shows with its switch still off, the Memory (RAM) row shows its default number again, and the VRAM row reads "512" beside "MiB" (closing the window confirmed the typed number) (within 1 s).
## Storage
15. Click **Storage** (`FFNavRailEntry::area` 2).
    Expect: the heading "Locations" shows the rows "Settings folder", "Log folder", "Crash report folder" and "Working folder", each with a text field holding a folder path (a long path ends at the field's edge) and a folder button at its right end ("Choose the folder for your settings", "Choose the folder for logs", "Choose the folder for crash reports", "Choose the folder for working files", read with `buttons AppWindow::settings-modal`; these buttons are only looked at, never pressed), and no line under any field; "Use graphics card" is gone (within 1 s).
16. Click the "Cache" row label (`FFSettingsActionRow::label`); **Clear cache** is only looked at, never pressed.
    Expect: Must not: the line under the row reads "Cache cleared."; the heading "Cache" shows the row "Cache" with the grey text "Speeds up fusing a stack again." and an enabled **Clear cache** button (read with `buttons AppWindow::settings-modal`), and the line under the row is empty.
## Shortcuts
17. Click **Shortcuts** (`FFNavRailEntry::area` 3).
    Expect: a line at the top reads either "Default shortcuts.", "<n> shortcuts changed." ("1 shortcut changed." for one) or nothing when an own file changes none (which one depends on this machine's settings file) and no red line; below it the heading "General" over the rows "New project", "Open project", "Save project", "Close project", "Close panel", "Zoom", "Step through frames", "Pan" and "Show source frame", each with a lock icon before its key caps ("Ctrl" "N" on the first, "Middle Drag" "/" "Space" "Drag" on "Pan"); no table header "Input", "Stacking", "Editor", no heading "Project", "View" or "Bindings"; the row "Overlay" (key "O", no lock icon) is the last row; it may need scrolling to when a top line wraps over several lines (within 1 s).
18. Click the row "New project" (`FFShortcutRow::area` 0).
    Expect: Must not: any row reads "Press a key…" or shows **Apply**; "New project" still shows its lock icon with "Ctrl" "N".
19. Click the row "Pan" (`FFShortcutRow::area` 7).
    Expect: Must not: any row reads "Press a key…" or shows **Apply**; "Pan" still shows its lock icon with its two gestures.
20. Hover the row "Show source frame" (`FFShortcutRow::area` 8).
    Expect: Must not: a pencil icon shows on it; the row keeps its lock icon before "Alt" "Click".
21. Drag the Shortcuts scrollbar (`FFScrollbar::track-area` 1, the thin bar at the list's right edge) from the middle of its track to a little below the middle (`$M drag FFScrollbar::track-area 1 939 495`).
    Expect: the thumb has moved down and the list up: the row "New project" is out of view and the row "Undo" under the heading "Editor" is in view.
22. Drag the Shortcuts scrollbar (`FFScrollbar::track-area` 1) from the middle of its track to far below its end (`$M drag FFScrollbar::track-area 1 939 700`).
    Expect: the thumb sits at the bottom of the track and the list shows its end: the rows "Brush: Detail" and "Brush preview" under "Editor"; the heading "Live" over the rows "Jog back", "Jog forward", "Jog back (fine)", "Jog forward (fine)" and "Stop motion", the last one fully in view as the last row; the row "New project" is out of view.
## Diagnostics
23. Click **Diagnostics** (`FFNavRailEntry::area` 4).
    Expect: (within 10 s) the heading "Diagnostics" shows a file list holding the rows "adapter.json", "configuration.json", "system.json" and "version.json", each followed by a size, and no "Collecting…" text; "Project" is gone.
24. Click the Include crash memory dumps switch (`FFToggle::area` 1).
    Expect: the switch is on and the text "May contain private data." appears under it.
25. Click the Include crash memory dumps switch (`FFToggle::area` 1).
    Expect: the switch is off and the "May contain private data." text is gone.
26. Click the "Save to" field (`FFDiagnosticsPanel::dest-field`); **Create support file** is only looked at, never pressed.
    Expect: the field shows a non-empty path text (a long path shows only in part); the result line (`FFDiagnosticsPanel::message`) is empty and **Create support file** is listed enabled (read with `buttons AppWindow::settings-modal`).
## Back to Shortcuts
27. Click **Shortcuts** (`FFNavRailEntry::area` 3), whose list was last left scrolled to its end.
    Expect: the list shows from its top again: the line at the top and the heading "General" over the row "New project" are in view, and the heading "Live" and the row "Stop motion" are not (within 1 s).
## About
28. Click **About** (`FFNavRailEntry::area` 5).
    Expect: the heading "FocusForge" shows "Version" with a version number of the form MAJOR.MINOR.PATCH (for example "0.2.1"), with or without a pre-release suffix such as "-rc.1" and "License" with "GPL-3.0-only"; the heading "Notice" shows the line "Copyright © 2026 Johannes Sood", below it the line "Additional terms under GPLv3 section 7 apply; see the NOTICE file." and then a paragraph starting "FocusForge is free software"; the row "Source" shows the accent-coloured text "github.com/jjjsood/FocusForge" (within 1 s).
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
    Expect: the "Last run used" row reads "Processor (graphics card off)" and the Use graphics card switch is off (within 1 s).
34. Click the Use graphics card switch (`FFToggle::area` 1; the editor is shown after the **Keep**, and match 0 is the bottom bar's overlay switch).
    Expect: the switch is on.
35. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the "Settings" window is gone (within 1 s).
