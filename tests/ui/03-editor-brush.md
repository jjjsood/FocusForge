# Retouch a fused result in the editor
Start: --open fixtures/mantis-64/frames --fuse-tabs 0 --enter-editor --size 1200x700
## Enter the editor
1. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog "Keep this fused result?" is gone; the bottom bar reads "fused" followed by a time (for example "fused 16:34"); the toolbar row shows the Brush chip reading "Normal" and the Pipette chip; the CHECKPOINTS list in the right dock shows 1 row (within 60 s).
2. Click **STACKING** (`FFModeSwitch::stacking-half`).
   Expect: the toolbar row shows the **Fuse stack** button at its left and no longer shows the Brush or Pipette chip; nothing is drawn at its right end (**Save checkpoint** is only in the editor toolbar).
3. Click the Composite pane (`FFCanvas::pane-right`) while STACKING is selected.
   Expect: Must not: the toolbar row shows the Brush chip, the Pipette chip or **Undo**; it still shows the **Fuse stack** button.
4. Click **EDITOR** (`FFModeSwitch::editor-half`).
   Expect: the toolbar row shows the Brush chip reading "Normal", the Pipette chip and **Save checkpoint**, and no longer shows **Fuse stack**; `buttons AppWindow::editor-toolbar` lists **Brush** with checked=true, **Pipette** with checked=false, and **Undo**, **Redo** and **Save checkpoint** with enabled false (nothing was painted); the CHECKPOINTS list shows 1 row.
5. Click **Undo** (`FFEditorToolbar::undo`).
   Expect: Must not: **Redo** becomes enabled; `buttons AppWindow::editor-toolbar` still lists **Undo** and **Redo** with enabled false.
6. Click **Save checkpoint** (`AppWindow::editor-toolbar`) before any stroke.
   Expect: Must not: the CHECKPOINTS list grows; it still shows 1 row and `buttons AppWindow::editor-toolbar` lists **Save checkpoint** with enabled false.
## Brush size and softness
7. Click **Brush settings** (`AppWindow::editor-toolbar`), the chevron of the Brush chip.
   Expect: a flyout titled "Brush" opens under the chip with the rows Size reading "60px", Softness reading "30%", Opacity reading "100%", Mode and Preview; `buttons AppWindow::editor-toolbar` lists **Normal** with checked=true and the Preview switch with checked=false.
8. Drag the Size slider thumb a quarter of the way along its track, to window point 181,142 (`FFSlider::drag-area` 1). The flyout's tracks are 100 px wide and run from x 156 to x 256 whatever the window width: Size at y 142, Softness at y 178, Opacity at y 214 (`FFSlider::drag-area` 3, not used here); the Overlay slider in the bottom bar is `FFSlider::drag-area` 0. The Size scale is logarithmic, so a quarter of the way reads a small number.
   Expect: the text beside the Size slider reads "3px"; the text beside the Softness slider still reads "30%".
9. Drag the Size slider thumb to the left end of its track, to window point 150,142 (`FFSlider::drag-area` 1).
   Expect: the text beside the Size slider reads "1px".
10. Drag the Size slider thumb to the right end of its track, to window point 262,142 (`FFSlider::drag-area` 1).
    Expect: the text beside the Size slider reads "60px".
11. Drag the Softness slider thumb a quarter of the way along its track, to window point 181,178 (`FFSlider::drag-area` 2).
    Expect: the text beside the Softness slider reads "25%"; the text beside the Size slider still reads "60px".
12. Drag the Softness slider thumb to the right end of its track, to window point 262,178 (`FFSlider::drag-area` 2).
    Expect: the text beside the Softness slider reads "100%".
13. Click **Brush settings** (`AppWindow::editor-toolbar`) again.
    Expect: the flyout is gone; the toolbar row still shows the Brush chip and the Pipette chip.
14. Click **STACKING** (`FFModeSwitch::stacking-half`).
    Expect: the toolbar row shows the **Fuse stack** button and no longer shows the Brush or Pipette chip; the dock shows the tabs **Images** and **Settings**.
15. Click **Settings** (`FFDockTabs::settings-tab`).
    Expect: the dock shows a field labelled "Method" under the heading FUSE.
16. Click **EDITOR** (`FFModeSwitch::editor-half`).
    Expect: the toolbar row shows the Brush chip and the Pipette chip; `buttons AppWindow::editor-toolbar` lists **Undo**, **Redo** and **Save checkpoint** with enabled false; the dock shows no **Images** or **Settings** tab.
17. Click **Brush settings** (`AppWindow::editor-toolbar`).
    Expect: the flyout titled "Brush" shows Size reading "60px" and Softness reading "100%" (the values are kept).
18. Click **Brush settings** (`AppWindow::editor-toolbar`) again.
    Expect: the flyout is gone.
## Source frame
19. Click the second frame row, "01.tif" (`FFImageRow::area` 2; instance 0 is the Results row, so the frame rows are 1 for "00.tif" and 2 for "01.tif"; the row of "02.tif" lies below the visible list in a window this low and is not clicked).
    Expect: the dock list shows the heading "3 frames" with the file names 00.tif and 01.tif; the left pane label (`FFCanvas::pane-left`) reads "01.tif".
20. Click the first frame row, "00.tif" (`FFImageRow::area` 1).
    Expect: the left pane label (`FFCanvas::pane-left`) reads "00.tif".
21. Click **Pipette** (`AppWindow::editor-toolbar`), the body of the Pipette chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=true and **Brush** with checked=false.
22. Click **Brush** (`AppWindow::editor-toolbar`), the body of the Brush chip.
    Expect: `buttons AppWindow::editor-toolbar` lists **Pipette** with checked=false and **Brush** with checked=true.
23. Alt+click the Composite pane (`FFCanvas::pane-right`).
    Expect: the left pane label shows one of "00.tif", "01.tif" or "02.tif", the frame picked at that point; `buttons AppWindow::editor-toolbar` still lists **Pipette** with checked=false.
## Stroke, undo and redo
24. Drag across the Composite pane from its centre to window point 880,400 (`FFCanvas::pane-right`).
    Expect: (within 120 s) `buttons AppWindow::editor-toolbar` lists **Undo** and **Save checkpoint** with enabled true and **Redo** with enabled false.
25. Click **Undo** (`FFEditorToolbar::undo`).
    Expect: `buttons AppWindow::editor-toolbar` lists **Undo** with enabled false and **Redo** with enabled true.
26. Click **Undo** again while it is greyed out (`FFEditorToolbar::undo`).
    Expect: Must not: **Undo** becomes enabled or **Redo** becomes greyed out; `buttons AppWindow::editor-toolbar` still lists **Undo** with enabled false and **Redo** with enabled true.
27. Click **Redo** (`FFEditorToolbar::redo`).
    Expect: `buttons AppWindow::editor-toolbar` lists **Redo** with enabled false and **Undo** with enabled true.
28. Click **Redo** again while it is greyed out (`FFEditorToolbar::redo`).
    Expect: Must not: **Redo** becomes enabled or **Undo** becomes greyed out; `buttons AppWindow::editor-toolbar` still lists **Redo** with enabled false and **Undo** with enabled true.
29. Click **Undo** (`FFEditorToolbar::undo`).
    Expect: `buttons AppWindow::editor-toolbar` lists **Undo** with enabled false and **Redo** with enabled true.
30. Drag across the Composite pane from its centre to window point 880,400 (`FFCanvas::pane-right`).
    Expect: Must not: **Redo** stays enabled; (within 120 s) `buttons AppWindow::editor-toolbar` lists **Redo** with enabled false and **Undo** with enabled true.
31. (human only) Drag a long curve across the Composite pane, holding the button down for several seconds.
    Expect: a ring outline follows the pointer for the whole drag and the Composite shows a soft trail along the curve; the enabled **Undo** arrow in the toolbar sits on a filled square slightly lighter than the toolbar.
## Save a checkpoint
32. Click **Save checkpoint** (`AppWindow::editor-toolbar`).
    Expect: the CHECKPOINTS list shows 2 rows; `buttons AppWindow::editor-toolbar` lists **Save checkpoint**, **Undo** and **Redo** with enabled false.
33. Click **Save checkpoint** (`AppWindow::editor-toolbar`) again without a new stroke.
    Expect: Must not: a third row appears in the CHECKPOINTS list; it still shows 2 rows.
