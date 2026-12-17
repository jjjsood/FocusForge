# Retouch from checkpoints: choose a result as brush source, paint from it, delete it
Start: --language en --open fixtures/mantis-512/frames --fuse-tabs 0 --enter-editor

Use a fresh settings directory, where "Show images as" is set to With thumbnails. The journey builds four results in one tab, in this order: the fuse that starts with the window (Details, ends in the keep question, answered with **Keep**), a second fuse with alignment switched off (no question; its result becomes the edited state), a third fuse with alignment back on and the algorithm "Focus map" (keep question again), and one stroke painted from the Details result and saved as a checkpoint. The order matters: the Sources lists a result only while it shares the pixel grid of the edited state, so the alignment-off result is the one left out, as the line "1 hidden: different alignment". The Checkpoints list counts rows from 0, newest first (`FFCheckpointRow::area` 0 is the newest). In the Images dock `FFImageRow::area` counts the rows that exist on screen in visible order, starting at the first row under the heading "Results"; the hidden line counts, headings do not, and a row scrolled out of the list is not counted. Selecting a frame scrolls the list, so after step 21 the first result row is out of view and the counts shift by one (steps 23 and 31 say so). `FFSectionHeading::root` counts the headings in view in the same way. The Settings dock lists Prepare, Align, Fuse, Finish from the top. While the Checkpoints list is shown, the scrollbar of the Settings dock is `FFScrollbar::track-area` 1 (0 is the Checkpoints list's), and the dock must be scrolled to the end before the field Method under Fuse is in full view: there it is `FFMenu::root` 1 (Align's field is 0 and counts even when it is scrolled out of view; scrolled to the top, Fuse's list is cut off by the dock edge). The left pane label (`FFCanvas::pane-left`) reads a frame's file name ("00.tif") or "Checkpoint · " with the algorithm and a time, and it is cut at 300 px, so the steps quote only its start. Alt+click is `click-id FFCanvas::pane-right --hold Alt`; the Composite's centre is where the stroke starts, so an Alt+click on it lands on the stroke. The undo arrow and the redo arrow in the toolbar are read with `buttons AppWindow::editor-toolbar` and **Save checkpoint** at the bottom of the dock with `buttons FFDock::checkpoint-panel`: enabled or greyed. **Save project** saves a pending stroke as a checkpoint too, so a stroke that was painted and not saved with **Save checkpoint** appears as one more checkpoint after the project is saved.

## Build four results
1. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: (within 120 s) the dialog is gone; the Checkpoints list shows 1 row; the Sources list starts with the heading "Results" and the count "1", then one row reading "Details" with the pills "Base" and "Unsaved".
2. Click **Stacking** (`FFDock::mode-switch`).
   Expect: the toolbar shows **Fuse stack**; the dock shows the tabs **Images** and **Settings**.
3. Click **Settings** (`FFDock::dock-tabs`).
   Expect: the dock lists the headings "Prepare", "Align" and "Fuse".
4. Click the **Enabled** switch under Align (`FFToggle::area` 0).
   Expect: the switch is off; the heading "Align" has no "Default" note.
5. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 120 s) no question appears and the window shows the editor; the Checkpoints list shows 2 rows; the Sources list shows "Results" with the count "1", one row reading "Details", and under it the line "1 hidden: different alignment".
6. Click **Stacking** (`FFDock::mode-switch`).
   Expect: the toolbar shows **Fuse stack**.
7. Click **Settings** (`FFDock::dock-tabs`).
   Expect: the dock lists the headings "Prepare", "Align" and "Fuse"; the **Enabled** switch under Align is off.
8. Click the **Enabled** switch under Align (`FFToggle::area` 0).
   Expect: the switch is on.
9. Drag the Settings scrollbar (`FFScrollbar::track-area` 1) from the top to the end of its track (`$M drag FFScrollbar::track-area 1 1193 705`).
   Expect: the heading "Fuse" with the field **Method** reading "Details" and the row "Reset all" are visible.
10. Click the field **Method** under Fuse (`FFMenu::root` 1).
   Expect: three lines "Details", "Soft transitions" and "Focus map" appear under the field.
11. Click the entry **Focus map**, the last of the three (`FFMenuList::option-area` 2).
   Expect: the list is gone and the field reads "Focus map".
12. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 120 s) a dialog titled "Keep this fused result?" shows the buttons "Discard" and "Keep".
13. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone and the window shows the editor; the Checkpoints list shows 3 rows; the Sources list shows "Results" with the count "2": the first row "Focus map" with the pills "Base" and "Unsaved", the second row "Details" with "Unsaved" only; the line "1 hidden: different alignment" follows them.
## A result on the left in stacking
14. Click **Stacking** (`FFDock::mode-switch`).
   Expect: the toolbar shows **Fuse stack**.
15. Click **Images** (`FFDock::dock-tabs`); the dock is still on Settings from step 11.
   Expect: the dock list starts with the heading "Results" and the count "2", the first row "Focus map" with the pills "Base" and "Unsaved", the second row "Details" with "Unsaved" only.
16. Click the second result row, "Details" (`FFImageRow::area` 1).
   Expect: the left pane label (`FFCanvas::pane-left`) starts "Checkpoint · Details"; the Composite pane (`FFCanvas::pane-right`) shows the same picture as in the screenshot of step 13, with its flat blotches, unlike the smooth picture now on the left; the top row of the Checkpoints list (`FFCheckpointRow::area` 0) is still the selected one; the toolbar still shows **Fuse stack**.
## Paint from a result
17. Click **Editor** (`FFDock::mode-switch`).
   Expect: the left pane label (`FFCanvas::pane-left`) starts "Checkpoint · Details"; the "Details" row is selected; frame 00.tif is not selected.
18. (human only) Move the pointer over the Composite (`FFCanvas::pane-right`).
   Expect: the brush ring is white and shows a small layers glyph at its centre.
19. Drag across the Composite pane from its centre to window point 1000,400 (`FFCanvas::pane-right`).
   Expect: (within 120 s) `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true.
20. Click **Save checkpoint** (`FFCheckpointPanel::save-checkpoint`, beneath the checkpoint list at the dock's bottom, left of **Export image**).
   Expect: the Checkpoints list shows 4 rows, the first reading "Retouch on Focus map"; the Sources list shows "Results" with the count "3": "Focus map" with "· 1 stroke" and the pills "Base" and "Unsaved", "Focus map" with "Fusion" and "Unsaved", and "Details" with "Unsaved"; the left pane label still starts "Checkpoint · Details"; `buttons AppWindow::editor-toolbar` lists **Undo** with enabled false and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false.
## The stroke remembers its source
21. Press Down.
   Expect: frame 00.tif is selected and the left pane label (`FFCanvas::pane-left`) reads "00.tif"; no result row is selected.
22. Alt+click the Composite at its centre (`FFCanvas::pane-right`, `--hold Alt`).
   Expect: the "Details" result row is selected and frame 00.tif is not; the left pane label (`FFCanvas::pane-left`) starts "Checkpoint · Details".
23. Click the line "1 hidden: different alignment" (the `FFImageRow::area` match right after the "Details" row: 2 when the first result row is wholly scrolled out of view, 3 while part of it is still in the list; check with a screenshot that the click lands on the line, not on a row).
   Expect: Must not: the line takes the selection, a frame row becomes selected or the left pane label changes; the "Details" row stays selected and the label still starts "Checkpoint · Details".
## Delete a result that a stroke uses
24. Hover the last row of the Checkpoints list (`FFCheckpointRow::area` 3).
   Expect: `buttons FFDock::checkpoint-panel` lists **Delete checkpoint** (`FFCheckpointRow::trash`) once; no dialog is shown.
25. Click **Delete checkpoint** (`FFCheckpointRow::trash`).
   Expect: a dialog titled "Delete this checkpoint?" opens with the context line "Details · " and a time; its text reads "1 brush stroke paints from this checkpoint. It is hidden, not deleted, so it keeps working."; its buttons read **Cancel** and **Delete**.
26. Click **Delete** (`AppWindow::checkpoint-delete`).
   Expect: the dialog is gone; the Checkpoints list shows 3 rows, one of them reading "Details"; no row in the Sources list reads "Details"; the line "1 hidden: different alignment" is still there; the left pane label (`FFCanvas::pane-left`) reads "00.tif".
27. Alt+click the Composite at its centre (`FFCanvas::pane-right`, `--hold Alt`).
   Expect: Must not: a result row is selected or the left pane label starts "Checkpoint · "; frame 00.tif stays selected and the label reads "00.tif".
## Save the project
28. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the overview (`AppWindow::projects-overlay`) opens; `buttons AppWindow::projects-overlay` lists **Save project** with enabled true; the project's card reads "8 frames · 3 checkpoints" and carries an "Unsaved" chip.
29. Click **Save project** (`FFProjectsRail::save-project`).
   Expect: (within 30 s) no file chooser opens; the card still reads "8 frames · 3 checkpoints" and carries no "Unsaved" chip; the tab strip shows no "Unsaved" marker.
30. Press Escape.
   Expect: (within 1 s) the overview is gone and the Images dock shows the editor list with no pill reading "Unsaved".
31. Click the heading "Frames" with the count "8" (`FFSectionHeading::root` 1 when the heading "Results" is scrolled out of the list, else 2; match 0 is "Checkpoints").
   Expect: the frame rows are gone and the list is back at its top: "Results" with the count "2", the first row "Focus map" with "· 1 stroke" and the pill "Base", the second row "Focus map" with the pill "Fusion", no pill reads "Unsaved", the line "1 hidden: different alignment", then the heading "Frames" with the count "8" with a right-pointing arrow.
32. Drag across the Composite pane from its centre to window point 1000,500 (`FFCanvas::pane-right`).
   Expect: (within 30 s) the tab strip shows the "Unsaved" marker again and `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true.
## Paint over the stroke
33. (human only) Hold Ctrl and roll the mouse wheel up one notch over the Composite (`FFCanvas::pane-right`).
   Expect: the second result row, "Focus map" with "Fusion", is selected and the left pane label starts "Checkpoint · Focus map"; Ctrl+wheel steps through the result rows first, then the frames, and the label follows.
34. (human only) Drag across the Composite pane from its centre to window point 1000,400 (`FFCanvas::pane-right`).
   Expect: the area painted by the first stroke is covered: it shows the "Focus map" result without that stroke.
35. Click the first result row, "Focus map" with "Base" (`FFImageRow::area` 0).
   Expect: the left pane label (`FFCanvas::pane-left`) starts "Checkpoint · Focus map" and ends "· 1 stroke"; the first result row is selected and no other row is.
