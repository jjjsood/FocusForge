# Rebind a shortcut in the Settings window
Start: --language en --open fixtures/mantis-64/frames --fuse-tabs 0 --enter-editor --size 1100x800
Use a fresh settings directory and a fresh data directory. Before the launch, write `[updates]` and `check_on_start = false` as two lines into `focusforge/settings.toml` inside that settings directory (create the folder), so the window makes no release check at start. The launch opens the editor on a fused result and writes the default shortcuts into that file (`[[input.bindings]]` tables, each a `trigger = "…"` line over an `editor = "…"` or `stacking = "…"` line). Steps that read that file mean `focusforge/settings.toml` inside the settings directory. The window asks for 1100x800 and may open at 1200x760; the fuse ends in the keep question, which step 1 answers; the Shortcuts list is taller than the panel and is moved with its scrollbar, and only the rows in view exist for the driver.
## Open Settings in the editor
1. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: (within 60 s) the dialog "Keep this fused result?" is gone and the toolbar row shows the Brush chip and the Pipette chip.
2. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
   Expect: the "Settings" window is open (within 1 s).
## The list
3. Click **Shortcuts** (`FFNavRailEntry::area` 3).
   Expect: the content shows the line "Default shortcuts." and below it the heading "General" over the rows "New project", "Open project", "Save project", "Close project" and "Close panel", each with a lock icon before its key caps ("Ctrl" "N" on the first); no header row "Input", "Stacking", "Editor", no heading "Project" or "View" and no line of hint text (within 1 s).
4. Drag the Shortcuts scrollbar (`FFScrollbar::track-area` 2, after the two list scrollbars of the dock) from the middle of its track to a little below it (`$M drag FFScrollbar::track-area 2 939 450`).
   Expect: the headings "Stacking" over "Pan sideways" and "Editor" over "Brush size", "Undo", "Redo", "Brush: Normal", "Brush: Lighten", "Brush: Darken", "Brush: Detail" and "Brush preview" are in view; "Pan sideways" and "Brush size" show a lock icon, "Undo" shows "Ctrl" "Z" and "Brush preview" shows "P" with no lock icon.
## A row that cannot be rebound
5. Click the row "Pan sideways" (`FFShortcutRow::area` 1).
   Expect: Must not: any row reads "Press a key…"; "Pan sideways" still shows its lock icon with "Shift" "Wheel".
## Rebind and cancel
6. Click the row "Brush preview" (`FFShortcutRow::area` 9).
   Expect: the row reads "Press a key…" at its right end in place of its key caps.
7. Press b.
   Expect: the row shows "P", an arrow, "B" and the buttons **Cancel** and **Apply**; the settings file still holds `trigger = "p"` above `editor = "toggle-brush-preview"` and holds no line `trigger = "b"`.
8. Click **Cancel** (`AppWindow::settings-modal`).
   Expect: the row shows "P" (a pencil icon before it is fine) and no "B"; **Cancel** and **Apply** are gone; the settings file holds no line `trigger = "b"`.
9. Click the row "Brush preview" (`FFShortcutRow::area` 9).
   Expect: the row reads "Press a key…".
10. Press b.
   Expect: the row shows "P", an arrow, "B", **Cancel** and **Apply** again.
11. Click **Apply** (`AppWindow::settings-modal`).
   Expect: the row shows "B" (a pencil icon before it is fine) and no "P"; **Cancel** and **Apply** are gone and no red line shows under the row; the settings file holds `trigger = "b"` above `editor = "toggle-brush-preview"` and no line `trigger = "p"`.
## A key that is taken
12. Click the row "Undo" (`FFShortcutRow::area` 3).
    Expect: the row reads "Press a key…".
13. Press Ctrl+k.
    Expect: the row shows "Ctrl" "Z", an arrow, "Ctrl" "K", **Cancel** and **Apply**.
14. Click **Apply** (`AppWindow::settings-modal`).
    Expect: Must not: the row "Undo" shows "Ctrl" "K"; the row shows "Ctrl" "Z" again with a red line under it reading "Ctrl + K is used by Search tools."; the settings file still holds `trigger = "ctrl+z"` above `editor = "undo"`.
## Escape and hover
15. Click the row "Brush: Normal" (`FFShortcutRow::area` 5).
    Expect: the row reads "Press a key…" and the red line under "Undo" is gone.
16. Press Escape.
    Expect: the row shows "1" again and no row reads "Press a key…"; the "Settings" window is still open with its rail.
17. Hover the row "Brush: Darken" (`FFShortcutRow::area` 7).
    Expect: a pencil icon shows left of "3" on that row and on no other row.
## The change is kept
18. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the "Settings" window is gone (within 3 s).
19. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: the "Settings" window is open (within 1 s).
20. Click **Shortcuts** (`FFNavRailEntry::area` 3).
    Expect: the line at the top reads "1 shortcut changed." and no red line shows under it (within 1 s).
## The new key works in the editor
21. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the "Settings" window is gone (within 3 s).
22. Hover the Composite at window point 600,400, inside its image at 1100x800 and at 1200x760 (`FFCanvas::pane-right`), with the Preview switch at its default (off).
    Expect: Must not: a preview shows; the preview is absent. "Present" means `shot <png> --crop FFBrushCursor::preview` writes a picture, "absent" means that call reports `0 elements with id 'FFBrushCursor::preview'`.
23. Press b.
    Expect: the preview is present, with the pointer still on the Composite.
24. Press p.
    Expect: Must not: the preview turns off; the preview is still present (P no longer toggles it).
25. Press b.
    Expect: the preview is absent.
