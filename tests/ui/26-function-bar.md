# Use the function bar at the minimum window width
Start: --language en --open fixtures/mantis-512/frames --fuse-tabs 0 --enter-editor --size 1200x700
The function bar is the toolbar row of the editor: the Brush chip and the Pipette chip at its left, then **Undo** and **Redo** at its right; **Save checkpoint** is at the bottom of the dock. A chip is two buttons: its body ("Brush", "Pipette") chooses the tool and, on the chip of the tool in use, opens the flyout and closes it again like its chevron ("Brush settings", "Pipette settings"); `buttons AppWindow::editor-toolbar` lists all of them, reads the chips' enabled as false although they react, so a step reads only their checked, and lists the flyout's segments and switch while one is open. The Brush flyout's tracks run from x 153 to x 253, centre lines y 142 (Size), 178 (Softness) and 214 (Opacity; `FFSlider::drag-area` 3), whatever the window width. The Composite is the pane `FFCanvas::pane-right` (window points 502,92 to 924,700).
## The bar at the minimum width
1. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: (within 120 s) the dialog "Keep this fused result?" is gone; the Checkpoints list shows 1 row; the toolbar row shows the Brush chip reading "Normal", the Pipette chip, then **Undo** and **Redo**; it shows no "Search tools" field, no key caps "Ctrl" and "K", no "+" slot, no captions "Size" or "Soft" and no mode menu.
2. Press Ctrl+k.
   Expect: Must not: a list or a field opens; `buttons AppWindow::editor-toolbar` lists exactly **Brush** (checked=true), **Brush settings**, **Pipette** (checked=false), **Pipette settings**, **Undo** and **Redo** (enabled false).
## The Brush flyout, its sliders and its mode
3. Click **Brush settings** (`AppWindow::editor-toolbar`), the chevron of the Brush chip.
   Expect: a flyout titled "Brush" opens under the chip with no key cap beside its title and the rows Size, Softness reading "30%", Opacity reading "100%", Mode and Preview; `buttons AppWindow::editor-toolbar` lists **Normal** with checked=true, **Lighten**, **Darken** and **Detail** with checked=false and **Preview** with checked=false.
4. (human only) Drag the Size slider thumb to the left end of its track, to window point 150,142 (`FFSlider::drag-area` 1).
   Expect: the text beside the Size slider reads "1px" and the dot in the Brush chip is at its smallest.
5. (human only) Click the Opacity track once at window point 228,214, without moving the pointer.
   Expect: the text beside the Opacity slider reads "75%"; a plain click that leaves it at "100%" is the answer "no" and is written down.
6. Drag the Opacity slider thumb to window point 178,214, a quarter of the way along its track (`FFSlider::drag-area` 3).
   Expect: the text beside the Opacity slider reads "26%"; the text beside the Softness slider still reads "30%".
7. Press 3 right after the drag.
   Expect: the Brush chip reads "Darken"; `buttons AppWindow::editor-toolbar` lists **Darken** with checked=true and **Normal** with checked=false; the flyout is still open.
8. Click **Lighten** (`AppWindow::editor-toolbar`), a Mode segment.
   Expect: the Brush chip reads "Lighten"; `buttons AppWindow::editor-toolbar` lists **Lighten** with checked=true and **Darken** with checked=false; the flyout is still open.
9. Drag the Opacity slider thumb to window point 228,214 (`FFSlider::drag-area` 3).
   Expect: the text beside the Opacity slider reads "75%".
10. Press Escape right after the drag.
    Expect: the flyout is gone and `buttons AppWindow::editor-toolbar` lists no **Lighten**; the Brush chip still reads "Lighten".
## The mode keys
11. Press 3.
    Expect: the Brush chip reads "Darken".
12. Press 1.
    Expect: the Brush chip reads "Normal".
## The Pipette flyout
13. Click **Pipette settings** (`AppWindow::editor-toolbar`), the chevron of the Pipette chip.
    Expect: a flyout titled "Pipette" opens under the chip with the key caps "Alt" and "Click" beside its title and the line "Use the shortcut above on the result to pick the frame that spot came from."; it has no slider and no Mode row; `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=false.
14. Click **Brush settings** (`AppWindow::editor-toolbar`).
    Expect: one flyout is open, titled "Brush", with Softness reading "30%", Opacity reading "75%" and **Normal** checked=true; the Pipette flyout is gone.
15. Press Ctrl+k while the Brush flyout is open.
    Expect: Must not: the flyout closes or a list or a field opens; `buttons AppWindow::editor-toolbar` still lists **Normal** and **Preview**.
16. Press Escape.
    Expect: the flyout is gone; `buttons AppWindow::editor-toolbar` lists no **Normal**.
## Choosing the tool by its chip
17. Click **Pipette** (`AppWindow::editor-toolbar`), the body of the Pipette chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=true and **Brush** with checked=false; the Brush chip still reads "Normal".
18. Click **Pipette** (`AppWindow::editor-toolbar`) again, the body of the armed Pipette chip.
    Expect: a flyout titled "Pipette" opens; `buttons AppWindow::editor-toolbar` still lists **Pipette** with checked=true and **Brush** with checked=false.
19. Click **Brush** (`AppWindow::editor-toolbar`), the body of the Brush chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Brush** with checked=true and **Pipette** with checked=false; the flyout titled "Pipette" is still open.
20. Click **Brush** (`AppWindow::editor-toolbar`) again.
    Expect: one flyout is open, titled "Brush"; the Pipette flyout is gone; `buttons AppWindow::editor-toolbar` still lists **Brush** with checked=true and **Pipette** with checked=false.
21. Click **Brush** (`AppWindow::editor-toolbar`) again.
    Expect: the flyout is gone and `buttons AppWindow::editor-toolbar` lists no **Normal**; it still lists **Brush** with checked=true and **Pipette** with checked=false.
## Paint and save at the minimum width
22. Press 2.
    Expect: the Brush chip reads "Lighten".
23. Drag across the Composite from its centre to window point 880,400 (`FFCanvas::pane-right`).
    Expect: (within 120 s) `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true.
24. Click **Save checkpoint** (`FFCheckpointPanel::save-checkpoint`).
    Expect: the Checkpoints list shows 2 rows; `buttons AppWindow::editor-toolbar` lists **Undo** and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false.
## The Preview switch with the flyout open
25. Click **Brush settings** (`AppWindow::editor-toolbar`).
    Expect: the flyout titled "Brush" is open; `buttons AppWindow::editor-toolbar` lists **Lighten** with checked=true and **Preview** with checked=false.
26. Press p.
    Expect: `buttons AppWindow::editor-toolbar` lists **Preview** with checked=true; the flyout is still open and the Brush chip still reads "Lighten".
27. Press p.
    Expect: `buttons AppWindow::editor-toolbar` lists **Preview** with checked=false; the flyout is still open.
## Closing the flyout and a restart
28. Click the Composite (`FFCanvas::pane-right`) while the flyout is open.
    Expect: Must not: a stroke is painted; the flyout is gone, `buttons AppWindow::editor-toolbar` lists **Undo** and **Redo** with enabled false, and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled false and the Checkpoints list shows 2 rows.
29. (human only) Close the window and start it again with the same `Start:` arguments, settings folder and save folder, click **Keep**, then click **Brush settings** (`AppWindow::editor-toolbar`).
    Expect: the Brush chip reads "Lighten"; the flyout shows Opacity reading "75%" (the reading step 9 left), Size reading "1px" and **Preview** checked=false; the toolbar row shows no "Search tools" field.
