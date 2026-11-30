# Manage the frame list before and after a checkpoint
Start: --open fixtures/mantis-512/frames --settings-section appearance

A menu field and its options are clicked by id, never by label: `click-id FFMenu::root` opens the field, `click-id FFMenuList::option-area <N>` picks option N (counted from 0, top first); a lookup by the label ("Presentation", "List", "Name", "Capture time") finds no button.
## Compact list
1. Click **Presentation** (`FFMenu::root`, by id: `click-id FFMenu::root`).
   Expect: a list opens under the field with the lines "List", "Image list" and "Large previews"; "Image list" is checked.
2. Click **List** (`FFMenuList::option-area` 0, by id: `click-id FFMenuList::option-area 0`).
   Expect: the list is gone and the Presentation field reads "List".
3. Click **Close settings** (`FFSettingsModal::close`).
   Expect: the Settings window is gone (a window drawn see-through is still fading out: shoot again after 2 s); the Images dock lists 00.tif to 07.tif one compact line each, with no preview images.
## Header and selection
4. Click **Settings** (`FFDockTabs::settings-tab`).
   Expect: the dock shows a list of parameter rows; the text "8 frames" is not visible.
5. Click **Images** (`FFDockTabs::images-tab`).
   Expect: the dock header reads "8 frames · 0 excluded"; the list shows the rows 00.tif to 07.tif; two small icon buttons (a folder with a plus, and up/down arrows) sit at the right end of the header.
6. Hover the eighth frame row (`FFImageRow::area` 7), then click it. The icons show only while the pointer is on the row.
   Expect: the left pane label (`FFCanvas::pane-left`) reads "07.tif"; row 7 shows an eye icon and a red trash icon in place of the capture time.
## Exclude and remove before the first checkpoint
7. Click **Exclude**, the eye icon (`FFImageRow::list-exclude-button` 0).
   Expect: the dock header reads "8 frames · 1 excluded"; the name "07.tif" is drawn dimmer than "00.tif" and its icon is a crossed-out eye.
8. Click **Include**, the crossed-out eye icon (`FFImageRow::list-exclude-button` 0).
   Expect: the dock header reads "8 frames · 0 excluded"; the name "07.tif" is drawn as bright as "00.tif" and its icon is an open eye.
9. Click **Remove**, the red trash icon (`FFImageRow::list-remove-button` 0) on the eighth row.
   Expect: no dialog opens; the dock header reads "7 frames · 0 excluded" and the last row is "06.tif".
10. (human only) Click **Add images**, the folder with a plus at the right end of the header (`FFImagesPanel::add-button`).
   Expect: the system file dialog opens.
11. (human only) In the file dialog choose `fixtures/mantis-512/frames/07.tif` and confirm.
   Expect: the file dialog closes; the dock header reads "8 frames · 0 excluded" and the last row is "07.tif".
## Sort and reorder
12. Click **Sort** (`FFImagesPanel::sort-button`).
   Expect: a menu opens under the header with two lines, "Name" and "Capture time", and no check mark on either.
13. Click "Capture time" (`FFMenuList::option-area` 1).
   Expect: the menu is gone and no dialog opens.
14. Click **Sort** (`FFImagesPanel::sort-button`).
   Expect: the menu opens with a check mark (✓) on the "Capture time" line and none on the "Name" line.
15. Click "Name" (`FFMenuList::option-area` 0).
   Expect: the menu is gone, no dialog opens, and the first three rows read 00.tif, 01.tif, 02.tif from top to bottom.
16. (human only) Press on the file name of the first row (`FFImageRow::list-name-slot` 0), drag down by one row height and release.
   Expect: the first three rows read 01.tif, 00.tif, 02.tif from top to bottom; open the sort menu (`FFImagesPanel::sort-button`) and neither line has a check mark; close it by pressing the sort button again.
17. Click **Sort** (`FFImagesPanel::sort-button`).
   Expect: the menu opens with the lines "Name" and "Capture time" and the "Capture time" line has no check mark.
18. Click "Name" (`FFMenuList::option-area` 0).
   Expect: the menu is gone and the first three rows read 00.tif, 01.tif, 02.tif from top to bottom.
## Fuse and keep a first checkpoint
19. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: the "Keep this fused result?" dialog is shown (within 60 s).
20. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone; the toolbar row shows the Brush chip reading "Normal" and the Pipette chip; the CHECKPOINTS list shows 1 row (within 60 s).
## Exclude and remove with a checkpoint
21. Click **STACKING** (`FFModeSwitch::stacking-half`).
   Expect: the toolbar shows the **Fuse stack** button; the dock header ends with "· 0 excluded" and the add and sort icons are shown at its right end; the dock list starts with the heading "Results" and the count "1", then one result row reading "Details" with the pills "BASE" and "UNSAVED", then a heading ending "frames · 0 excluded" above the row 00.tif ("8 frames" when 07.tif was added back by hand, else "7 frames").
22. Click the second frame row (`FFImageRow::area` 2; the result row is `FFImageRow::area` 0 and headings are not counted).
   Expect: the left pane label (`FFCanvas::pane-left`) reads "01.tif" (within 30 s: a notice that lies over the label closes by itself); the row "01.tif" shows the eye icon and the red trash icon.
23. Click the result row (`FFImageRow::area` 0).
   Expect: Must not: a dialog opens, the CHECKPOINTS list gains a row, the toolbar leaves STACKING, or the result row shows an eye or trash icon; the result row is drawn with a light wash and a bar at its left edge and the row "01.tif" has no wash; the left pane label (`FFCanvas::pane-left`) starts "Checkpoint · Details" and the left pane shows the fused picture (within 60 s); the Composite pane (`FFCanvas::pane-right`) looks as before the click (the only result is also the current position).
24. Click the second frame row (`FFImageRow::area` 2).
   Expect: the row "01.tif" is selected again and the result row has no wash; the left pane label (`FFCanvas::pane-left`) reads "01.tif"; the Composite pane shows the fused image; the row shows the eye icon and the red trash icon.
25. Click **Exclude**, the eye icon (`FFImageRow::list-exclude-button` 0).
   Expect: no dialog opens and the dock header ends with "· 1 excluded"; the name "01.tif" is drawn dimmer than "00.tif".
26. Click **Include**, the crossed-out eye icon (`FFImageRow::list-exclude-button` 0). The icons show only while the pointer is on the row "01.tif": when they are gone, hover the row (`FFImageRow::area` 2) first.
   Expect: no dialog opens and the dock header ends with "· 0 excluded".
27. Click **Remove**, the red trash icon (`FFImageRow::list-remove-button` 0) on the row "01.tif", hovering the row first (`FFImageRow::area` 2) when its icons are gone.
   Expect: a dialog titled "Remove and fuse again?" opens with the line "The whole stack is fused from scratch. This project already holds 1 checkpoint, and confirming keeps every one of them." and the buttons **Cancel**, **New project instead**, **Exclude instead** and **Remove and re-fuse**, beside a **Close dialog** icon button at its top-right corner.
28. Click **Cancel** (`AppWindow::frame-warning`).
   Expect: Must not: the "01.tif" row is removed or a second checkpoint is added; the dialog is gone, the row "01.tif" is still listed and the CHECKPOINTS list shows 1 row.
29. Hover the row "01.tif" (`FFImageRow::area` 2), then click it. The icons show only while the pointer is on the row.
   Expect: the left pane label (`FFCanvas::pane-left`) reads "01.tif"; the row shows the eye icon and the red trash icon.
30. Click **Remove**, the red trash icon (`FFImageRow::list-remove-button` 0) on the row "01.tif".
   Expect: the dialog titled "Remove and fuse again?" is shown with the buttons **Cancel**, **New project instead**, **Exclude instead** and **Remove and re-fuse** and the **Close dialog** icon button at its top-right corner.
31. Click **Close dialog** (`AppWindow::frame-warning`), the icon button at the dialog's top-right corner.
   Expect: Must not: the "01.tif" row is removed or a second checkpoint is added; the dialog is gone, the row "01.tif" is still listed and the CHECKPOINTS list shows 1 row.
32. Click the row "01.tif" (`FFImageRow::area` 2).
   Expect: the left pane label (`FFCanvas::pane-left`) reads "01.tif"; the row shows the eye icon and the red trash icon.
33. Click **Remove**, the red trash icon (`FFImageRow::list-remove-button` 0) on the row "01.tif".
   Expect: the dialog titled "Remove and fuse again?" is shown with the buttons **Cancel**, **New project instead**, **Exclude instead** and **Remove and re-fuse**.
34. Click **Remove and re-fuse** (`AppWindow::frame-warning`).
   Expect: the "Remove and fuse again?" dialog is gone and the "Keep this fused result?" dialog is shown (within 60 s).
35. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone; the CHECKPOINTS list shows 2 rows; the dock list no longer has "01.tif" and the frame row under 00.tif reads "02.tif" (within 60 s).
