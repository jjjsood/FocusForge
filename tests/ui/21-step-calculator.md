# Plan a focus stack with the step calculator
Start: --language en --open fixtures/mantis-64/frames

Use a fresh settings directory and a fresh data directory. The calculator button sits at the top of the 48 px icon bar on the left edge, above the bell and Settings; it is reached by its label **Step calculator** inside `AppWindow::icon-bar`. The overlay (`AppWindow::calculator-overlay`) covers the canvas below the toolbar and above the bottom bar; the right dock stays visible. While it is open the button is drawn selected: a highlighted background.

The overlay holds an Optics switch (Lens (f-stop) | Objective (NA)), five entered boxes, a Summary band with an Entered row and a Calculated row, and the **Close** button (label "Close", top right). With the lens the five boxes are `FFField::input` 0 to 4 in layout order: Time per frame (s), Magnification (×), f-stop, Overlap (%), Depth range (mm). With the objective the Magnification box and its label are gone and do not count: the four boxes are `FFField::input` 0 Time per frame, 1 Numerical aperture (NA), 2 Overlap, 3 Depth range. Defaults: 1, 1, 8, 25, 5 (objective NA 0.25). A box shows what was typed; a comma counts as the decimal point and the box then shows a point. Every keystroke re-plans: a value outside the allowed range or text that is not a number draws the box red and a line under it, and the calculated values keep the last valid plan, which can be an earlier keystroke of the same entry.

This path never starts a fuse: leave **Fuse stack** alone. The window's own close button in the title bar (`FFTabStrip::window-close`) is also labelled "Close"; this path never presses it, and every **Close** step below names `AppWindow::calculator-overlay` as its search scope.

A typed value replaces the old one only after the old text is cleared: click the box, press Ctrl+a (lowercase a; the driver takes the key as written), press Backspace, then type. An empty box counts as "Not a number".

## Open and read the Lens defaults
1. Click **Step calculator** (`AppWindow::icon-bar`).
   Expect: the overlay titled "Step calculator" covers the canvas; the toolbar row above it and the right dock are still drawn and the dock header still reads "Frames" with the count "3" and the note "0 excluded"; the calculator button is drawn selected (highlighted background).
2. Click **Lens (f-stop)** (`AppWindow::calculator-overlay`).
   Expect: the Lens (f-stop) segment is highlighted; the Calculated row reads Numerical aperture 0.031, Depth of field 563.2 µm, Step 422.4 µm, Frames 13, Duration 13 s.
3. Click the Time per frame box (`FFField::input` 0).
   Expect: the five boxes read 1, 1, 8, 25 and 5 in the order Time per frame, Magnification, f-stop, Overlap, Depth range; the Entered row reads Optics f-stop, Magnification 1×, f-stop 8, Overlap 25 %, Depth range 5 mm, Time per frame 1 s; no line is drawn under any box.
4. (human only) Look at the illustration.
   Expect: the lens illustration (camera on a rail, a subject) shows 13 evenly spaced focus planes, leader lines from the boxes to their parts, an inset titled "First two planes, enlarged", dimension marks reading Step 422.4 µm, Depth of field 563.2 µm and "Frames 13 Duration 13 s", and a legend "Entered" and "Calculated". The drawing sits centred in the overlay body, and every entered box is as tall as the Optics switch (28 px).
## Must not work: no Apply values
5. Hover the overlay (`AppWindow::calculator-overlay`), then look for an **Apply values** button.
   Expect: Must not: an **Apply values** button exists; `buttons AppWindow::calculator-overlay` lists only **Close**, **Lens (f-stop)** with checked=true and **Objective (NA)** with checked=false.
## Close and reopen
6. Click **Close** (`AppWindow::calculator-overlay`).
   Expect: the overlay is gone, the canvas shows the frame again, and the calculator button is drawn plain (no highlighted background) (within 1 s).
7. Click **Step calculator** (`AppWindow::icon-bar`).
   Expect: the overlay titled "Step calculator" is open again with the button drawn selected; the Calculated row reads Numerical aperture 0.031 and Frames 13.
8. (human only) Click **Step calculator** (`AppWindow::icon-bar`) twice, watching the overlay.
   Expect: on the first click the overlay slides out toward the icon bar's right edge while it fades out and is gone in about 150 ms; on the second it slides back in from that edge while it fades in. Nothing of it is drawn over the icon bar, and the toolbar and dock do not move. With Settings > Appearance > Reduce motion on, it appears and disappears at once with no slide.
9. Click the Time per frame box (`FFField::input` 0).
   Expect: the overlay is still open and the box still reads 1.
10. Press Escape.
    Expect: the overlay is gone and the button is drawn plain (within 1 s).
11. Click **Step calculator** (`AppWindow::icon-bar`).
    Expect: the overlay is open with Lens (f-stop) highlighted.
## Objective optics
12. Click **Objective (NA)** (`AppWindow::calculator-overlay`).
    Expect: the segment "Objective (NA)" is highlighted; the label "Magnification (×)" is gone; the label "Numerical aperture (NA)" shows with a box reading 0.25; the Entered row reads Optics NA; the Calculated row has no Numerical aperture cell and reads Depth of field 8.8 µm, Step 6.6 µm, Frames 759, Duration 12 min 39 s.
13. Click the Depth range box (`FFField::input` 3).
    Expect: the box reads 5 and the Calculated row is unchanged.
14. Press Ctrl+a (lowercase a).
    Expect: the text in the Depth range box is drawn selected.
15. Press Backspace.
    Expect: Must not: new calculated values; the Depth range box is empty and marked invalid, the line "Not a number" shows under it, and the Calculated row still reads Depth of field 8.8 µm, Step 6.6 µm, Frames 759, Duration 12 min 39 s.
16. Type "0.1" into the Depth range box (`FFField::input` 3).
    Expect: the line under the box is gone; the box reads 0.1; the Entered row reads Depth range 0.1 mm; the Calculated row reads Depth of field 8.8 µm, Step 6.6 µm, Frames 17, Duration 17 s.
17. (human only) Look at the illustration.
    Expect: the objective illustration (an objective in place of the lens) shows 17 evenly spaced focus planes and has no leader line to a Magnification box.
## Out-of-range entry and its correction
18. Click **Lens (f-stop)** (`AppWindow::calculator-overlay`).
    Expect: the Lens (f-stop) segment is highlighted; the label "Magnification (×)" and its box are back; the Calculated row reads Numerical aperture 0.031, Depth of field 563.2 µm, Step 422.4 µm, Frames 2, Duration 2 s (the range 0.1 mm was kept).
19. Click the Overlap box (`FFField::input` 3).
    Expect: the box reads 25.
20. Press Ctrl+a (lowercase a).
    Expect: the text in the Overlap box is drawn selected.
21. Press Backspace.
    Expect: Must not: new calculated values; the Overlap box is empty and marked invalid, the line "Not a number" shows under it, and the Calculated row still reads Step 422.4 µm and Frames 2.
22. Type "95" into the Overlap box (`FFField::input` 3).
    Expect: Must not: 95 is planned; the box reads 95 and is marked invalid, the line "value 95 is outside the allowed range [0, 90]" shows under it inside the inset card, the Entered row reads Overlap 9 % (the last valid keystroke), and the Calculated row reads Numerical aperture 0.031, Depth of field 563.2 µm, Step 512.51 µm, Frames 2, Duration 2 s.
23. Click the Overlap box (`FFField::input` 3).
    Expect: the box still reads 95 and the line is still shown.
24. Press Ctrl+a (lowercase a).
    Expect: the text in the Overlap box is drawn selected.
25. Press Backspace.
    Expect: the box is empty and the line under it reads "Not a number".
26. Type "12,5" into the Overlap box (`FFField::input` 3).
    Expect: the line under the box is gone and the box is no longer marked invalid; the box reads 12.5 (point, not comma); the Entered row reads Overlap 12.5 %; the Calculated row reads Depth of field 563.2 µm, Step 492.8 µm, Frames 2.
## One overlay at a time
27. Click **Projects** (`FFTabStrip::projects-button`, an icon button without label text: `click-id FFTabStrip::projects-button`).
    Expect: the projects overview (`AppWindow::projects-overlay`) shows the heading "Open projects"; the title "Step calculator" is gone and the calculator button is drawn plain (within 1 s).
28. Click **Step calculator** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Step calculator" is open and the heading "Open projects" is gone.
29. Click **Notifications** (`FFIconBar::bell`).
    Expect: the notification center opens beside the icon bar reading "Notifications"; the title "Step calculator" is gone and the calculator button is drawn plain (within 1 s).
30. Click **Step calculator** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Step calculator" is open and the notification center is gone.
## Without a project
31. Click **Close** (`AppWindow::calculator-overlay`).
    Expect: the overlay is gone (within 1 s).
32. Click the "+" after the last tab (`FFTabStrip::plus-button`).
    Expect: the canvas reads "No project open" and the bottom bar shows no status text.
33. Click **Step calculator** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Step calculator" is open over the empty window and the calculator button is drawn selected; the Optics switch shows Lens (f-stop) and Objective (NA).
34. Press Escape.
    Expect: the overlay is gone (within 1 s).
