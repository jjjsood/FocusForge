# Export a fused result: refusal before a fuse, dialog, formats, settings, cancel, Escape, write
Start: --language en --open fixtures/mantis-64/frames
## Export stays unavailable before a kept fuse
1. Click **Export image** (`FFCheckpointPanel::checkpoint-export`) before anything is fused.
   Expect: Must not: a dialog titled "Export image" opens; **Export image** is greyed out (read with `buttons` within `FFDock::checkpoint-panel`: enabled false); the Checkpoints list shows the line "None yet — fuse a stack".
2. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 60 s) the dialog "Keep this fused result?" with **Discard** and **Keep** is shown; it has no icon button at its top-right corner (`buttons AppWindow::divergence-warning` does not list **Close dialog**).
3. Click **Export image** (`FFCheckpointPanel::checkpoint-export`) while the "Keep this fused result?" dialog is open.
   Expect: Must not: a dialog titled "Export image" opens; the "Keep this fused result?" dialog is still shown and the Checkpoints list still shows "None yet — fuse a stack".
4. Press Escape while the "Keep this fused result?" dialog is open.
   Expect: Must not: the dialog closes; the "Keep this fused result?" dialog is still shown with **Discard** and **Keep** (`buttons AppWindow::divergence-warning` lists both) and the Checkpoints list still shows "None yet — fuse a stack".
5. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone, the Checkpoints list shows 1 row, the line "None yet — fuse a stack" is gone and **Export image** is enabled (read with `buttons` within `FFDock::checkpoint-panel`).
## Read the dialog
6. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: a dialog titled "Export image" opens with the context line "Unsaved result", a "Format" row with the segments TIFF, PNG, JPEG and DNG with TIFF highlighted, the heading "TIFF settings" over "Bit depth" reading "16-bit" and "Compression" reading "None", no "Quality" row, and a "Keep EXIF and colour profile" switch; an icon button **Close dialog** sits at the panel's top-right corner (`buttons AppWindow::export-dialog` lists it).
7. Click the "Bit depth" field showing "16-bit" (`FFMenu::root`, match 0; match 1 is "Compression").
   Expect: a list with the options 16-bit and 8-bit opens under the field, with a check mark beside 16-bit; no focus ring surrounds the field.
8. Click the option 8-bit (`FFMenuList::option-area`, match 1).
   Expect: the list is closed and the "Bit depth" field reads "8-bit".
9. Click the switch beside "Keep EXIF and colour profile" (`FFToggle::area`, match 1; match 0 is the bottom bar's overlay switch).
   Expect: the switch is off (it was on before the click).
10. Click the switch beside "Keep EXIF and colour profile" (`FFToggle::area`, match 1).
   Expect: the switch is on again.
11. Click the "Compression" field showing "None" (`FFMenu::root`, match 1; match 0 is "Bit depth").
   Expect: a list with the options None, LZW and ZIP opens under the field, with a check mark beside None.
12. Click the option ZIP (`FFMenuList::option-area`, match 2).
   Expect: the list is closed and the "Compression" field reads "ZIP".
## Change the format
13. Click **PNG** in the Format row (`FFSegmented::segment` 3; 0 and 1 are the dock's mode switch, 2 is TIFF).
   Expect: the heading reads "PNG settings" over "Bit depth" and "Compression" reading "Normal"; "TIFF settings" and "Quality" are not shown.
14. Click **JPEG** in the Format row (`FFSegmented::segment` 4).
   Expect: the heading reads "JPEG settings" over a "Quality" row with a slider whose value reads "95" and a "Chroma subsampling" row with the segments 4:4:4 and 4:2:0; "Bit depth" and "Compression" are not shown; `buttons AppWindow::export-dialog` lists **JPEG** with checked=true and **PNG** with checked=false.
15. Click **4:4:4** in the Chroma subsampling row (`FFSegmented::segment` 6).
   Expect: `buttons AppWindow::export-dialog` lists **4:4:4** with checked=true and **4:2:0** with checked=false.
16. Click **4:2:0** in the Chroma subsampling row (`FFSegmented::segment` 7).
   Expect: `buttons AppWindow::export-dialog` lists **4:2:0** with checked=true and **4:4:4** with checked=false.
17. Click **DNG** in the Format row (`FFSegmented::segment` 5).
   Expect: the heading reads "DNG settings" over the line "16-bit, uncompressed, camera colour."; "Bit depth", "Compression" and "Quality" are not shown, the "Keep EXIF and colour profile" switch is still shown, and `buttons AppWindow::export-dialog` lists **DNG** with checked=true and **JPEG** with checked=false.
## A DNG export of a TIFF stack is refused
18. Click **Export** (`AppWindow::export-dialog`) while the Format row shows DNG.
   Expect: Must not: a file chooser or a heading "Exporting…" is shown; the dialog shows the red heading "Can't export this image" and the line "• DNG needs a project stacked from camera RAW files; this one was stacked from TIFF or JPEG images."; `buttons AppWindow::export-dialog` lists **Close** and **Close dialog** and no **Export** or **Cancel**.
19. Click **Close** (`AppWindow::export-dialog`), the footer button.
   Expect: the "Export image" dialog is gone and the Checkpoints list still shows 1 row.
## Close, Escape and Cancel write nothing
20. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: the dialog "Export image" opens with the heading "TIFF settings", the "Compression" field reading "None" and the "Keep EXIF and colour profile" switch on; "JPEG settings" and "ZIP" are not shown.
21. Click the "Compression" field showing "None" (`FFMenu::root`, match 1).
   Expect: a list with the options None, LZW and ZIP opens under the field, with a check mark beside None.
22. Press Escape while the list is open.
   Expect: Must not: the dialog closes; the list is closed, the "Export image" dialog is still shown with the heading "TIFF settings" and the "Compression" field reading "None".
23. Press Escape again.
   Expect: Must not: a heading "Exporting…" or a file chooser is shown; the "Export image" dialog is gone, the Checkpoints list still shows 1 row and the bottom bar still reads "fused" followed by a time.
## What the dialog says it exports
24. Drag across the Composite pane from its centre to window point 1000,400 (`FFCanvas::pane-right`).
   Expect: **Save checkpoint** is no longer greyed out (read with `buttons` within `FFDock::checkpoint-panel`: enabled true).
25. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: the dialog "Export image" opens with the context line "Unsaved edits on Details · " followed by a date and time; the context line "Unsaved result" is not shown.
26. Click **Close dialog** (`AppWindow::export-dialog`), the icon button at the panel's top-right corner.
   Expect: Must not: a heading "Exporting…" or a file chooser is shown; the "Export image" dialog is gone and the Checkpoints list still shows 1 row.
27. Click **Save checkpoint** (`FFCheckpointPanel::save-checkpoint`).
   Expect: the Checkpoints list shows 2 rows; **Save checkpoint** is greyed out (read with `buttons` within `FFDock::checkpoint-panel`: enabled false).
28. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: the dialog "Export image" opens with the context line "Retouch checkpoint on Details · " followed by a date and time; no context line starting "Unsaved edits on" is shown.
29. Click **Cancel** (`AppWindow::export-dialog`).
   Expect: the "Export image" dialog is gone and the Checkpoints list shows 2 rows.
## Escape on the delete question deletes nothing
30. Hover the first row of the Checkpoints list (`FFCheckpointRow::area` 0).
   Expect: a red trash icon shows at the right edge of the first row; `buttons FFDock::checkpoint-panel` lists **Delete checkpoint** with id `FFCheckpointRow::trash`; no dialog is shown.
31. Click **Delete checkpoint** (`FFCheckpointRow::trash`).
   Expect: a dialog titled "Delete this checkpoint?" opens with the buttons **Cancel** and **Delete**.
32. Press Escape while the "Delete this checkpoint?" dialog is open.
   Expect: Must not: a row disappears; the dialog is gone and the Checkpoints list still shows 2 rows.
## Export writes the file
33. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: the dialog "Export image" opens with the heading "TIFF settings".
34. Click **Export** (`AppWindow::export-dialog`).
   Expect: (within 60 s) no file chooser opens and the "Export image" dialog is gone; the Checkpoints list still shows 2 rows.
35. (human only) Click **Export image**, then **Export**, on a stack large enough that the heading "Exporting…" stays visible for a moment, and press Escape while it shows.
   Expect: the "Export image" dialog is gone at once, as with **Close dialog**, and the exported file is still written to the save folder.
