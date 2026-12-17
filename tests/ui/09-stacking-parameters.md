# Set stacking parameters, reset them and keep them per project tab
Start: --language en --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames --dock-tab settings --slow-run 1
## Locked while a fuse runs
1. Click **Fuse stack** (`FFToolbar::fuse-button`) on the second project tab, the one selected at launch; this is the first run of the launch, which `--slow-run 1` holds in its fuse stage for at least 150 s.
   Expect: (within 60 s) the bottom bar status reads "Aligning" or "Fusing" (the run aligns before its held fuse stage), the toolbar shows the buttons **Pause** and **Cancel**, the **Fuse stack** button is gone and the Settings panel is drawn dimmed.
2. Click **Pause** (`FFToolbar::pause-button`).
   Expect: the toolbar shows the **Resume** button instead of **Pause** and the bottom bar status reads "Paused".
3. Click the **Enabled** switch under Align (`FFToggle::area` 0) while the run is paused.
   Expect: Must not: the switch turns off; the Settings panel stays dimmed and the switch stays on.
4. Click **Cancel** (`FFToolbar::cancel-button`).
   Expect: (within 30 s) the **Fuse stack** button is back in the toolbar, the buttons **Pause**, **Resume** and **Cancel** are gone and the Settings panel is no longer dimmed.
## Defaults and Reset all on the second tab
5. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the row "Reset all" is visible below the Finish rows; `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x` (disabled); the Auto-crop switch is on and the Finish heading shows "Default".
6. Click **Reset all** (`FFResetAll::area`) while it is disabled.
   Expect: Must not: it becomes enabled or the Auto-crop switch turns off; `buttons FFDock::settings-panel` lists **Reset all** still with its line starting `x`.
7. Click the **Auto-crop** switch (`FFToggle::area` 1) on the second tab.
   Expect: the switch is off, the Finish heading has no "Default" note and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x` (enabled).
## Values stay with their tab
8. Click the first project tab (`FFTab::area` 0).
   Expect: the Auto-crop switch is on, the Finish heading shows "Default" and `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x`.
9. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the headings "Prepare", "Align" and "Fuse" each show "Default"; the Fuse "Method" field reads "Details" and the Align "Method" field reads "Pyramidal ECC".
## Method picker
10. Click the **Method** menu under Fuse (`FFMenu::root` 1).
   Expect: a list opens under it with the entries "Details", "Soft transitions" and "Focus map" in that order, their ids "laplacian", "weighted-average" and "depth-map" in grey, and a check mark beside "Details"; the list has 3 entries; no focus ring surrounds the Method field.
11. Click the entry **Soft transitions**, grey id "weighted-average" (`FFMenuList::option-area` 1).
   Expect: the list is gone; the field reads "Soft transitions"; a row "Prefer sharpest frame" with a readout reading "4.0" appears under Fuse; the Fuse heading still shows its "Default" note.
12. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`); the third **More** bar of the panel lies below the visible part of the dock until then.
   Expect: the Fuse "More" bar (arrow pointing down) and the Fuse "Method" field reading "Soft transitions" are in view.
13. Click the **More** bar under the Fuse heading (`FFMoreToggle::header-area` 1; with the dock scrolled to the end the Align bar is index 0, and the Prepare bar, scrolled out of view, is not counted).
   Expect: the arrow at the right end of that bar points up; the row "Sharpness radius (px)" with a readout reading "16" is shown below it and the row "Prefer sharpest frame" above it; the Fuse "Method" field reads "Soft transitions".
14. Click the middle of the track of the **Prefer sharpest frame** slider (`FFSlider::drag-area` 0).
   Expect: the readout reads 4.4, 4.5 or 4.6 and the Fuse heading has no "Default" note.
## Method picker from the keyboard
15. Press Shift+Tab; the keyboard focus moves back from the slider to the Fuse **Method** field.
   Expect: a focus ring surrounds the Fuse "Method" field, which reads "Soft transitions"; no list is open.
16. Press Return.
   Expect: a list opens under the Fuse "Method" field with the entries "Details", "Soft transitions" and "Focus map" and a check mark beside "Soft transitions".
17. Press Escape.
   Expect: Must not: the field changes; the list is gone and the field still reads "Soft transitions".
18. Press Space.
   Expect: the list opens again with a check mark beside "Soft transitions".
19. Press Down.
   Expect: the list stays open with the entry "Focus map" highlighted and the field still reads "Soft transitions" (an arrow key alone picks nothing).
20. Press Return.
   Expect: the list is gone; the field reads "Focus map"; the row "Prefer sharpest frame" is gone; the rows "Sharpness radius (px)" (value "4") and "Smoothing (px)" (value "8") are shown under "More".
21. Click the open **More** bar under the Fuse heading (`FFMoreToggle::header-area` 1; with the dock scrolled to the end the Align bar is index 0, partly out of view).
   Expect: the rows "Sharpness radius (px)" and "Smoothing (px)" are gone.
22. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the heading "Prepare" is visible at the top of the dock and the "More" bar under the Align "Method" field is visible.
## Align switch and menus
23. Click the **More** bar under the Align heading, below the Align "Method" field, the second **More** bar of the panel (`FFMoreToggle::header-area` 1).
   Expect: a row "Corrects" appears below that bar and reads "Shift, rotation and scale".
24. Click the **Enabled** switch under Align (`FFToggle::area` 0).
   Expect: the switch is off; the Align "Method" label and field, the "More" bar and the "Corrects" label are drawn greyed out; the "Enabled" label is not greyed out.
25. Click the **Method** menu under Align (`FFMenu::root` 0) while Align is switched off.
   Expect: Must not: a list opens under it; the grey id text "pyramidal-ecc" is not shown.
26. Click the **Enabled** switch under Align (`FFToggle::area` 0).
   Expect: the switch is on; the Align "Method" label and field, the "More" bar and the "Corrects" label are no longer greyed out; the Align heading has no "Default" note (writing the Enabled switch counts as a change, even back to on); the rows "Corrects" (reading "Shift, rotation and scale") and "Max iterations" (reading "400") are shown.
27. Click the **Corrects** field (`FFMenu::root` 1).
   Expect: a list opens under it with the entries "Shift only" and "Shift, rotation and scale", the grey ids "translation" and "rotation-scale" and a check mark beside "Shift, rotation and scale"; no focus ring surrounds the Corrects field.
28. Click **Shift only** (`FFMenuList::option-area` 0).
   Expect: the list is gone; the Corrects field reads "Shift only"; the Align heading has no "Default" note; the heading "Prepare" is visible at the top of the dock.
29. Click the open **More** bar under the Align heading, the second **More** bar of the panel (`FFMoreToggle::header-area` 1).
   Expect: the row "Corrects" is gone.
## Reset all
30. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the row "Reset all" is visible below the Finish rows and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x`.
31. Click the **Auto-crop** switch (`FFToggle::area` 1) on the first tab.
   Expect: the switch is off and the Finish heading has no "Default" note.
32. Click **Reset all** (`FFResetAll::area`).
   Expect: the Auto-crop switch is on, the Finish heading shows "Default" again and `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x`.
33. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the headings "Prepare", "Align" and "Fuse" each show "Default" and the Fuse Method field still reads "Focus map".
34. Click the second project tab (`FFTab::area` 1).
   Expect: Must not: the Fuse Method field of this tab reads "Focus map" (it reads "Details") or the Finish heading shows "Default" (it has no note).
35. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the Auto-crop switch is off, the Finish heading has no "Default" note and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x`.
