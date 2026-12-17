# Preview the brush source inside the brush ring
Start: --language en --open fixtures/mantis-512/frames --open fixtures/mantis-64/frames --fuse-tabs 0,1 --enter-editor --size 1200x700
The preview is the picture drawn inside the brush ring of the Composite while the Preview switch is on and the pointer rests on an image point. The switch is the last row of the Brush flyout, which **Brush settings** (`AppWindow::editor-toolbar`) opens under the Brush chip; `buttons AppWindow::editor-toolbar` lists **Preview** only while that flyout is open, and while it is open the next press anywhere else, on a tab or on the canvas included, only closes it, so a step closes the flyout first. "The preview is present" means `shot <png> --crop FFBrushCursor::preview` writes a picture; "the preview is absent" means that call reports `0 elements with id 'FFBrushCursor::preview'`. A click on the Preview switch or on the **Pipette** chip changes the preview at the next pointer move over a pane (or at **Press p**), so a check follows a hover. The panes of the 1200x700 window: the frame pane starts at window point 64,92 and the Composite at 502,92, each 422 x 608; the image fills the pane's full width, so a point near a pane corner lies outside the image.
## Enter the editor on both tabs
1. Click **Keep** (`AppWindow::divergence-warning`) once the dialog "Keep this fused result?" shows. Both fuses run after launch and the dialog can take up to 120 s to appear; until then the bottom bar reads "Queued (2)" or a progress line and `buttons AppWindow::divergence-warning` finds nothing, which only means the fuse is still running: shoot every 10 s, keep waiting, and do not give up. The tab with 3 frames is the active one.
   Expect: (within 120 s of the launch) the dialog is gone (a dialog drawn see-through is still fading out: shoot again after 2 s); the dock list shows the heading "Frames" with the count "3"; the Checkpoints list shows 1 row.
2. Click the first tab (`FFTab::area` 0).
   Expect: (within 180 s) the dialog "Keep this fused result?" is shown and the dock header reads "Frames" with the count "8" and the note "0 excluded".
3. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone; the dock list shows the heading "Frames" with the count "8"; the Checkpoints list shows 1 row; `buttons AppWindow::editor-toolbar` lists **Brush** with checked=true, **Pipette** with checked=false and **Undo** and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false.
## The Preview switch
4. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`), with the Preview switch off.
   Expect: Must not: a preview shows; the preview is absent.
5. Click **Brush settings** (`AppWindow::editor-toolbar`), the chevron of the Brush chip.
   Expect: a flyout titled "Brush" opens under the Brush chip; `buttons AppWindow::editor-toolbar` lists **Preview** with checked=false.
6. Click **Preview** (`AppWindow::editor-toolbar`, the switch on the flyout's last row, `FFToggle::area` 1).
   Expect: `buttons AppWindow::editor-toolbar` lists **Preview** with checked=true.
7. Click **Brush settings** (`AppWindow::editor-toolbar`) again.
   Expect: the flyout is gone; `buttons AppWindow::editor-toolbar` lists no **Preview**.
## The switch on the other tab
8. Click the second tab (`FFTab::area` 1).
   Expect: the dock list shows the heading "Frames" with the count "3".
9. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`).
   Expect: the preview is present (the switch turned on on the first tab holds on this tab).
10. Click the first tab (`FFTab::area` 0).
    Expect: the dock list shows the heading "Frames" with the count "8".
## The preview follows the pointer
11. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`).
    Expect: the preview is present; a full-window shot shows the brush ring at the centre of both panes.
12. Hover the Composite at window point 608,290, up and left of its centre (`FFCanvas::pane-right`).
    Expect: the preview is present; a full-window shot shows the brush ring up and left of the centre in both panes.
13. Hover the frame pane at its centre, window point 275,396 (`FFCanvas::pane-left`).
    Expect: the preview is present (the pointer over the frame pane carries it to the Composite's ring); a full-window shot shows the brush ring at the centre of both panes.
14. (human only) Hold Ctrl and roll the mouse wheel down one notch over the Composite, then up one notch.
    Expect: the left pane label reads "01.tif" after the first notch and "00.tif" after the second; the ring's inside shows the new frame as soon as the left pane does.
15. (human only) Move the pointer slowly across the Composite, then across the frame pane.
    Expect: inside the Composite's ring the selected frame shows at about 80 % over the result and fades at the ring's soft edge, following the pointer; the frame pane's ring shows no second picture.
## Where the preview is hidden
16. Hover the Composite at window point 506,96, 4 px inside its top-left corner, outside the image (`FFCanvas::pane-right`).
    Expect: Must not: a preview shows; the preview is absent.
17. Click **Pipette** (`AppWindow::editor-toolbar`), the body of the Pipette chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=true and **Brush** with checked=false.
18. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`), with the pipette armed.
    Expect: Must not: a preview shows; the preview is absent, **Pipette** still lists checked=true and the left pane label still reads "00.tif".
19. Click **Brush** (`AppWindow::editor-toolbar`), the body of the Brush chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=false and **Brush** with checked=true.
20. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`).
    Expect: the preview is present.
21. (human only) Hold Alt with the pointer resting on the Composite, then release it.
    Expect: while Alt is held the pipette cursor shows and the ring has no picture; after the release the ring with its picture is back.
## The result in its own window
22. Click the Composite's undock control (`FFUndockControl::area` 1).
    Expect: (within 5 s) a second window titled "FocusForge — Composite" opens; the main window shows one pane, labelled "00.tif".
23. Hover the second window's pane (`ComparisonWindow::input`, in the second window, `--window 1`).
    Expect: the preview is present in the second window (`shot <png> --window 1 --crop FFBrushCursor::preview` writes a picture) and absent in the main window (`shot <png> --window 0 --crop FFBrushCursor::preview` reports `0 elements`).
24. Hover the main window's pane (`FFCanvas::pane-left`, `--window 0`).
    Expect: Must not: the main window shows a preview (its crop shot reports `0 elements`); the second window's crop shot still writes a picture.
25. Click the dock control (`FFUndockControl::area` 0, in the second window, `--window 1`, by id: `click-id FFUndockControl::area 0 --window 1`; a lookup by the label "Back to main window" finds no button).
    Expect: the main window shows two panes, the frame pane and the pane labelled "Composite"; `buttons AppWindow::editor-toolbar` lists **Undo** and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false; the Checkpoints list shows 1 row.
## Hovering changed nothing
26. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
    Expect: the dialog "Export image" shows the context line "Unsaved result"; no context line starting "Unsaved edits on" is shown.
27. Press Escape.
    Expect: Must not: an edit shows; the dialog is gone, `buttons AppWindow::editor-toolbar` lists **Undo** and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false and the Checkpoints list shows 1 row.
## A stroke with the preview on
28. Drag across the Composite from its centre to window point 880,400 (`FFCanvas::pane-right`).
    Expect: (within 120 s) `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true.
29. Click **Undo** (`FFEditorToolbar::undo`).
    Expect: `buttons AppWindow::editor-toolbar` lists **Undo** with enabled false and **Redo** with enabled true.
30. Click **Redo** (`FFEditorToolbar::redo`).
    Expect: `buttons AppWindow::editor-toolbar` lists **Redo** with enabled false and **Undo** with enabled true.
31. Hover the Composite at its centre, window point 713,396 (`FFCanvas::pane-right`).
    Expect: the preview is present after the stroke, the undo and the redo.
32. (human only) Press in the Composite, move the pointer slowly, hold still, then release.
    Expect: the ring never shows the old, unpainted picture: it shows the preview from the press until the stroke paints, the painted result while the button is down, and the preview again after the release.
## The p key switches it off and on
33. Press p.
    Expect: Must not: a preview shows; the preview is absent although the pointer still rests on the Composite.
34. Press p.
    Expect: the preview is present at once, with the pointer still on the Composite.
35. (human only) Quit without saving (**Close** `FFTabStrip::window-close`, then **Quit without saving**), start the same command again with the same settings folder, click **Keep** on both tabs, then click **Brush settings** (`AppWindow::editor-toolbar`).
    Expect: the Preview switch in the Brush flyout is on.
