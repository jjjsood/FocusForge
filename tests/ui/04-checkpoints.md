# Fuse again, restore and delete checkpoints
Start: --language en --open fixtures/mantis-64/frames --fuse-tabs 0,0
## Fuse twice at launch
1. Hover the bottom bar status (`FFBottomBar::status-text`) while the first "Keep this fused result?" question is shown.
   Expect: Must not: a second run starts; the dialog "Keep this fused result?" is still shown, the bottom bar shows no status text and the Checkpoints list reads "None yet — fuse a stack".
2. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the second run starts on its own and a dialog titled "Keep this fused result?" is shown again; the Checkpoints list shows 1 row (within 60 s).
3. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone; the bottom bar reads "fused" followed by a time; the Checkpoints list shows 2 rows, each with an algorithm name above a HH:MM:SS time; the toolbar row shows the Brush chip and the Pipette chip (within 60 s).
## Select a checkpoint
4. Click the second row of the Checkpoints list (`FFCheckpointRow::area` 1).
   Expect: the second row is the selected one and the first is not; the right pane (`FFCanvas::pane-right`) shows a filled composite; no dialog is shown.
5. Click the first row of the Checkpoints list (`FFCheckpointRow::area` 0).
   Expect: the first row is the selected one and the second is not; the list still shows 2 rows.
## Fuse again over a stroke
6. Drag across the Composite pane from its centre to window point 1000,400 (`FFCanvas::pane-right`).
   Expect: (within 60 s) `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true; the first row of the Checkpoints list is still the selected one.
7. Click **Stacking** (`FFDock::mode-switch`).
   Expect: the toolbar row shows the **Fuse stack** button at its left and no longer shows the Brush or Pipette chip.
8. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: a dialog titled "Save your edits first?" appears with the line "Fusing frames" and the text "1 unsaved brush stroke will be lost."; its buttons read "Cancel", "Save and fuse" and "Fuse anyway", beside a **Close dialog** icon button at its top-right corner.
9. Click **Cancel** (`AppWindow::close-guard`).
   Expect: Must not: the stack is fused again; the dialog is gone, the bottom bar still reads "fused" followed by a time, no "Keep this fused result?" dialog is shown and the Checkpoints list still shows 2 rows.
10. Click **Editor** (`FFDock::mode-switch`).
    Expect: the toolbar row shows the Brush chip and the Pipette chip; `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true (the stroke is still there).
11. Click **Stacking** (`FFDock::mode-switch`).
    Expect: the toolbar row shows the **Fuse stack** button and no longer shows the Brush or Pipette chip.
12. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: the dialog titled "Save your edits first?" appears again with the buttons "Cancel", "Save and fuse" and "Fuse anyway" and the **Close dialog** icon button at its top-right corner.
13. Click **Fuse anyway** (`AppWindow::close-guard`).
    Expect: the dialog "Save your edits first?" is gone and a new dialog "Keep this fused result?" is shown (within 60 s).
14. Click **Discard** (`AppWindow::divergence-warning`).
    Expect: Must not: a third row is added; the dialog is gone and the Checkpoints list still shows 2 rows.
15. Click **Editor** (`FFDock::mode-switch`).
    Expect: the toolbar row shows the Brush chip and the Pipette chip; `buttons AppWindow::editor-toolbar` lists **Undo** with enabled true and `buttons FFDock::checkpoint-panel` lists **Save checkpoint** with enabled true (a discarded run keeps the stroke).
## Restore over a stroke
16. Click the second row of the Checkpoints list (`FFCheckpointRow::area` 1).
    Expect: a dialog titled "Save this state first?" appears with a line starting "Restoring" and ending in a HH:MM:SS time, and the text "1 brush stroke since the last checkpoint is not saved."; its buttons read "Cancel", "Save first, then restore" and "Discard and restore", beside a **Close dialog** icon button at its top-right corner.
17. Click **Cancel** (`AppWindow::close-guard`).
    Expect: Must not: the second row becomes the selected one; the dialog is gone, the first row of the Checkpoints list is still the selected one and `buttons AppWindow::editor-toolbar` still lists **Undo** with enabled true.
18. Click the second row of the Checkpoints list (`FFCheckpointRow::area` 1).
    Expect: the dialog titled "Save this state first?" appears again with the buttons "Cancel", "Save first, then restore" and "Discard and restore".
19. Click **Close dialog** (`AppWindow::close-guard`), the icon button at the dialog's top-right corner.
    Expect: Must not: the second row becomes the selected one; the dialog is gone, the first row of the Checkpoints list is still the selected one and `buttons AppWindow::editor-toolbar` still lists **Undo** with enabled true.
20. Click the second row of the Checkpoints list (`FFCheckpointRow::area` 1).
    Expect: the dialog titled "Save this state first?" appears again with the buttons "Cancel", "Save first, then restore" and "Discard and restore".
21. Press Escape while the dialog "Save this state first?" is open.
    Expect: Must not: the second row becomes the selected one; the dialog is gone, the first row of the Checkpoints list is still the selected one and `buttons AppWindow::editor-toolbar` still lists **Undo** with enabled true.
22. Click the second row of the Checkpoints list (`FFCheckpointRow::area` 1).
    Expect: the dialog titled "Save this state first?" appears again with the buttons "Cancel", "Save first, then restore" and "Discard and restore".
23. Click **Discard and restore** (`AppWindow::close-guard`).
    Expect: the dialog is gone; the second row of the Checkpoints list is the selected one and the first is not; the list still shows 2 rows; `buttons AppWindow::editor-toolbar` lists **Undo** with enabled false.
24. Click the first row of the Checkpoints list (`FFCheckpointRow::area` 0).
    Expect: Must not: a "Save this state first?" dialog appears; no dialog is shown, the first row is the selected one and the second is not.
## Delete a checkpoint
25. Hover the first row of the Checkpoints list (`FFCheckpointRow::area` 0).
    Expect: a red trash icon shows at the right edge of the first row; the second row shows none; `buttons FFDock::checkpoint-panel` lists **Delete checkpoint** with id `FFCheckpointRow::trash` (once, for the first row); the list still shows 2 rows and no dialog is shown.
26. Click **Delete checkpoint** (`FFCheckpointRow::trash`).
    Expect: a dialog titled "Delete this checkpoint?" opens with the first row's "algorithm · HH:MM:SS" as its context line and no text under it; its buttons read **Cancel** and **Delete**, beside a **Close dialog** icon button at its top-right corner.
27. Click **Cancel** (`AppWindow::checkpoint-delete`).
    Expect: Must not: a row disappears; the dialog is gone and the Checkpoints list still shows 2 rows.
28. Hover the first row of the Checkpoints list again (`FFCheckpointRow::area` 0; the click on **Cancel** moved the pointer off the row).
    Expect: `buttons FFDock::checkpoint-panel` lists **Delete checkpoint** with id `FFCheckpointRow::trash`; no dialog is shown.
29. Click **Delete checkpoint** (`FFCheckpointRow::trash`).
    Expect: the "Delete this checkpoint?" dialog opens again.
30. Click **Close dialog** (`AppWindow::checkpoint-delete`), the icon button at the dialog's top-right corner.
    Expect: Must not: a row disappears; the dialog is gone and the Checkpoints list still shows 2 rows.
31. Hover the first row of the Checkpoints list again (`FFCheckpointRow::area` 0; the click on **Close dialog** moved the pointer off the row).
    Expect: `buttons FFDock::checkpoint-panel` lists **Delete checkpoint** with id `FFCheckpointRow::trash`; no dialog is shown.
32. Click **Delete checkpoint** (`FFCheckpointRow::trash`).
    Expect: the "Delete this checkpoint?" dialog opens again.
33. Click **Delete** (`AppWindow::checkpoint-delete`).
    Expect: the dialog is gone; the Checkpoints list shows 1 row and no "None yet — fuse a stack" line; the remaining row is the selected one.
34. Hover the remaining row of the Checkpoints list (`FFCheckpointRow::area` 0).
    Expect: Must not: a red trash icon appears on it; `buttons FFDock::checkpoint-panel` does not list **Delete checkpoint**.
35. Click the first row of the Checkpoints list (`FFCheckpointRow::area` 0).
    Expect: no dialog is shown; the first row is the selected one.
