# Set stacking parameters, reset them and keep them per project tab
Start: --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames --dock-tab settings --slow-run 1
## Locked while a fuse runs
1. Click the second project tab (`FFTab::area` 1).
   Expect: the Settings dock lists the headings "PREPARE", "ALIGN", "FUSE" and "FINISH"; the toolbar shows the **Fuse stack** button.
2. Click **Fuse stack** (`FFToolbar::fuse-button`); this is the first run of the launch, which `--slow-run 1` holds in its fuse stage for at least 150 s.
   Expect: (within 60 s) the bottom bar status reads "Aligning" or "Fusing" (the run aligns before its held fuse stage), the toolbar shows the buttons **Pause** and **Cancel**, the **Fuse stack** button is gone and the Settings panel is drawn dimmed.
3. Click **Pause** (`FFToolbar::pause-button`).
   Expect: the toolbar shows the **Resume** button instead of **Pause** and the bottom bar status reads "Paused".
4. Click the **Enabled** switch under ALIGN (`FFToggle::area` 0) while the run is paused.
   Expect: Must not: the switch turns off; the Settings panel stays dimmed and the switch stays on.
5. Click **Cancel** (`FFToolbar::cancel-button`).
   Expect: (within 30 s) the **Fuse stack** button is back in the toolbar, the buttons **Pause**, **Resume** and **Cancel** are gone and the Settings panel is no longer dimmed.
## Defaults and Reset all on the second tab
6. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the row "Reset all" is visible below the FINISH rows; `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x` (disabled); the Auto-crop switch is on and the FINISH heading shows "DEFAULT".
7. Click **Reset all** (`FFResetAll::area`) while it is disabled.
   Expect: Must not: it becomes enabled or the Auto-crop switch turns off; `buttons FFDock::settings-panel` lists **Reset all** still with its line starting `x`.
8. Click the **Auto-crop** switch (`FFToggle::area` 1) on the second tab.
   Expect: the switch is off, the FINISH heading has no "DEFAULT" badge and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x` (enabled).
## Values stay with their tab
9. Click the first project tab (`FFTab::area` 0).
   Expect: the Auto-crop switch is on, the FINISH heading shows "DEFAULT" and `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x`.
10. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the headings "PREPARE", "ALIGN" and "FUSE" each show "DEFAULT"; the FUSE "Method" field reads "Details" and the ALIGN "Method" field reads "Pyramidal ECC".
## Method picker
11. Click the **Method** menu under FUSE (`FFMenu::root` 1).
   Expect: a list opens under it with the entries "Details", "Soft transitions" and "Focus map" in that order, their ids "laplacian", "weighted-average" and "depth-map" in grey, and a check mark beside "Details"; the list has 3 entries.
12. Click the entry **Soft transitions**, grey id "weighted-average" (`FFMenuList::option-area` 1).
   Expect: the list is gone; the field reads "Soft transitions"; a row "Prefer sharpest frame" with a readout reading "4.0" appears under FUSE; the FUSE heading still shows its "DEFAULT" badge.
13. Click the **More** bar under the FUSE heading, the third **More** bar of the panel (`FFMoreToggle::header-area` 2).
   Expect: the arrow at the right end of that bar points up; the FUSE "Method" field reads "Soft transitions".
14. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the row "Sharpness radius (px)" with a readout reading "16" is shown below the open "More" bar, the row "Prefer sharpest frame" is shown above that bar, and the row "Reset all" is visible at the bottom of the dock.
15. Click the middle of the track of the **Prefer sharpest frame** slider (`FFSlider::drag-area` 0).
   Expect: the readout reads 4.4, 4.5 or 4.6 and the FUSE heading has no "DEFAULT" badge.
16. Click the middle of the track of the **Sharpness radius (px)** slider (`FFSlider::drag-area` 1).
   Expect: the Sharpness radius (px) readout reads "8".
17. Click the **Method** menu under FUSE (`FFMenu::root` 0; with the dock scrolled to the end it is the only Method field in view).
   Expect: the list opens with a check mark beside "Soft transitions" (grey id "weighted-average").
18. Click the entry **Focus map**, grey id "depth-map", the last entry of the list (`FFMenuList::option-area` 2).
   Expect: the field reads "Focus map"; the row "Prefer sharpest frame" is gone; the rows "Sharpness radius (px)" (value "4") and "Smoothing (px)" (value "8") are shown under "More".
19. Click the open **More** bar under the FUSE heading (`FFMoreToggle::header-area` 1; with the dock scrolled to the end the ALIGN bar is index 0, partly out of view).
   Expect: the rows "Sharpness radius (px)" and "Smoothing (px)" are gone.
20. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the heading "PREPARE" is visible at the top of the dock and the "More" bar under the ALIGN "Method" field is visible.
## ALIGN switch and menus
21. Click the **More** bar under the ALIGN heading, below the ALIGN "Method" field, the second **More** bar of the panel (`FFMoreToggle::header-area` 1).
   Expect: a row "Corrects" appears below that bar and reads "Shift, rotation and scale".
22. Click the **Enabled** switch under ALIGN (`FFToggle::area` 0).
   Expect: the switch is off; the ALIGN "Method" label and field, the "More" bar and the "Corrects" label are drawn greyed out; the "Enabled" label is not greyed out.
23. Click the **Method** menu under ALIGN (`FFMenu::root` 0) while ALIGN is switched off.
   Expect: Must not: a list opens under it; the grey id text "pyramidal-ecc" is not shown.
24. Click the **Enabled** switch under ALIGN (`FFToggle::area` 0).
   Expect: the switch is on; the ALIGN "Method" label and field, the "More" bar and the "Corrects" label are no longer greyed out; the ALIGN heading has no "DEFAULT" badge (writing the Enabled switch counts as a change, even back to on); the rows "Corrects" (reading "Shift, rotation and scale") and "Max iterations" (reading "400") are shown.
25. Click the **Corrects** field (`FFMenu::root` 1).
   Expect: a list opens under it with the entries "Shift only" and "Shift, rotation and scale", the grey ids "translation" and "rotation-scale" and a check mark beside "Shift, rotation and scale".
26. Click **Shift only** (`FFMenuList::option-area` 0).
   Expect: the list is gone; the Corrects field reads "Shift only"; the ALIGN heading has no "DEFAULT" badge; the heading "PREPARE" is visible at the top of the dock.
## More fold-outs
27. Click the **More** bar under the PREPARE heading, the first **More** bar of the panel (`FFMoreToggle::header-area` 0).
   Expect: the rows "Equalize brightness" and "Max brightness boost (×)" appear in the PREPARE section and "Max brightness boost (×)" reads "1.25".
28. Click the open **More** bar under the PREPARE heading (`FFMoreToggle::header-area` 0).
   Expect: the rows "Equalize brightness" and "Max brightness boost (×)" are gone.
29. Click the open **More** bar under the ALIGN heading, the second **More** bar of the panel (`FFMoreToggle::header-area` 1).
   Expect: the row "Corrects" is gone.
## Reset all
30. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the row "Reset all" is visible below the FINISH rows and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x`.
31. Click the **Auto-crop** switch (`FFToggle::area` 1) on the first tab.
   Expect: the switch is off and the FINISH heading has no "DEFAULT" badge.
32. Click **Reset all** (`FFResetAll::area`).
   Expect: the Auto-crop switch is on, the FINISH heading shows "DEFAULT" again and `buttons FFDock::settings-panel` lists **Reset all** with its line starting `x`.
33. Drag the Settings scrollbar (`FFScrollbar::track-area`) back to the start of its track (`$M drag FFScrollbar::track-area 0 1193 225`).
   Expect: the headings "PREPARE", "ALIGN" and "FUSE" each show "DEFAULT" and the FUSE Method field still reads "Focus map".
34. Click the second project tab (`FFTab::area` 1).
   Expect: Must not: the FUSE Method field of this tab reads "Focus map" (it reads "Details") or the FINISH heading shows "DEFAULT" (it has no badge).
35. Drag the Settings scrollbar (`FFScrollbar::track-area`) from the top to the end of its track (`$M drag FFScrollbar::track-area 0 1193 705`).
   Expect: the Auto-crop switch is off, the FINISH heading has no "DEFAULT" badge and `buttons FFDock::settings-panel` lists **Reset all** with its line not starting `x`.
