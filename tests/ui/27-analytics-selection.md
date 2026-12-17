# Click through the frames in the Analytics overlay
Start: --language en --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames --analytics --analytics-hold-ms 240000

Use a fresh settings directory and a fresh data directory. Two folders are open: the first tab holds 3 frames, the second (selected) holds 8 frames, 00.tif to 07.tif, and each folder opens with its first frame, 00.tif, selected. The overlay starts open once both folders are loaded. The count of the 8-frame folder starts at launch and is held back for 240 seconds, so until then the rows stay pending (a sweeping bar and a spinner in place of the count) and the overlap bar stays pending (unfilled segments with a moving band, no figure); the steps that need the pending state come first. The count goes on while the overlay is closed, and a finished count is shown at once on every later opening. The dock shows its images as an image list whose rows are 55 px high, so the first seven rows of the second folder fit and 07.tif is partly out of view until the list scrolls; `FFImageRow::area` 0 is 00.tif at the top of the list, and a row counts while any part of it is in view.

The Analytics button sits in the icon bar on the left edge and is clicked by its label **Analytics** inside `AppWindow::icon-bar`; while the overlay is open the button is drawn selected (a light grey background behind its white icon, the same grey the pointer draws on a button it rests on). The window's own close button in the title bar is also labelled "Close"; this path never presses it. The left pane label (`FFCanvas::pane-left`) names the frame the frame pane shows; the overlay covers it while open.

The frame selected in the dock is marked in the overlay: a white vertical line through the overlap bar with a small triangle above it sits on the boundary that carries that frame's number (frame 00.tif is the number 1, 07.tif the number 8), and its row in 'Sharp areas per image' is drawn selected, and stays selected under the pointer.

The overlap bar (`FFOverlapBar::area`) is one hit area 822 px wide from window point x 61 to 883, from y 203 to 244, with its segments from y 203 to 225 and the numbers beneath at y 230 to 242. A click on a boundary's number, on its tick or in the thin gap between the two segments it separates selects that boundary's frame; a click on a segment's body selects nothing, and a pending bar takes no click. A bar step is a `Drag` that presses on the bar's centre and is released at the named window point; the release is the click. Boundary k sits at x 61 + 117.4 (k - 1): the number 1 at 62,236, 3 at 296,236, 6 at 648,236, 8 at 880,236; the tick of boundary 6 at 648,227; the gap of boundary 4 at 413,213. While the pointer rests on a boundary a tooltip "Image k · NN.tif" shows above it and covers the marker's triangle; the white line through the bar stays visible.

The counts of the 8-frame folder are 0, 0, 4, 11, 0, 0, 0, 1 for 00.tif to 07.tif, and its overlap bar reads, left to right, "0 %", "0 %", "0 %", "0 %", "–", "0 %", "100 %". This path never starts a fuse: leave **Fuse stack** alone.

## While counting
1. Drag on the overlap bar from its centre to the number 6 (`FFOverlapBar::area` to window point 648,236).
   Expect: Must not: the triangle leaves the number 1, the row 05.tif is drawn selected, the dock selection leaves 00.tif, or a figure appears in the still pending bar (unfilled segments with a moving band, a spinner in every row).
2. Click the row 02.tif in 'Sharp areas per image' (`FFAnalyticsRow::area` 2).
   Expect: (within 1 s) the dock row 02.tif is drawn selected; in the overlay the row 02.tif is the selected one; every row still shows its spinner and the overlay is still open with the Analytics button drawn selected; on a screenshot taken 1 s after the click the triangle sits above the number 3.
## Select in the dock first
3. Press Escape.
   Expect: (within 1 s) the overlay titled "Analytics" is gone, the Analytics button is drawn plain and the left pane label (`FFCanvas::pane-left`) reads "02.tif".
4. Click the dock row 01.tif (`FFImageRow::area` 1).
   Expect: the left pane label reads "01.tif" and the dock row 01.tif is the selected one; while the pointer rests on it the row stays selected and shows its eye and trash icons.
5. Click **Analytics** (`AppWindow::icon-bar`).
   Expect: (within 1 s) the overlay titled "Analytics" is open with the Analytics button drawn selected, eight rows 00.tif to 07.tif and the numbers 1 to 8 beneath the bar; the triangle sits above the number 2 and the row 01.tif alone is drawn selected.
6. Hover the empty area below the rows (`AppWindow::analytics-overlay` at window point 500,620), then take a screenshot every 20 s until the spinners are gone: the counts arrive 240 s after the launch, and no later step is done before they have.
   Expect: (within 240 s) the spinners are gone and the counts read 0, 0, 4, 11, 0, 0, 0, 1; the overlap bar reads "0 %", "0 %", "0 %", "0 %", "–", "0 %", "100 %"; the triangle sits above the number 2 and the row 01.tif is drawn selected.
## Click a number, a tick and a gap
7. Drag on the overlap bar from its centre to the number 8 (`FFOverlapBar::area` to window point 880,236).
   Expect: (within 2 s) the dock row 07.tif is in view and drawn selected; in the overlay the row 07.tif is drawn selected, a line marks the number 8 in the bar, and the tooltip "Image 8 · 07.tif" shows; the overlay is still open with the Analytics button drawn selected.
8. Press Escape.
   Expect: (within 1 s) the overlay is gone and the left pane label reads "07.tif".
9. Click **Analytics** (`AppWindow::icon-bar`).
   Expect: (within 1 s) the overlay titled "Analytics" is open with the counts 0, 0, 4, 11, 0, 0, 0, 1 shown at once and no spinner; the triangle sits above the number 8 at the bar's right end and the row 07.tif is drawn selected.
10. (human only) Drag on the overlap bar from its centre to the number 1 (`FFOverlapBar::area` to window point 62,236), watching the marker.
    Expect: the triangle and its line slide from the right end to the number 1 in about 150 ms; with Settings > Appearance > Reduce motion on they jump there at once.
11. Drag on the overlap bar from its centre to the number 3 (`FFOverlapBar::area` to window point 296,236).
    Expect: (within 2 s) the dock shows the row 02.tif drawn selected; in the overlay the row 02.tif is drawn selected, a white line runs through the bar above the number 3 and the tooltip "Image 3 · 02.tif" shows; the overlay is still open with the Analytics button drawn selected.
12. Drag on the overlap bar from its centre to the tick of boundary 6 (`FFOverlapBar::area` to window point 648,227).
    Expect: (within 2 s) the dock shows the row 05.tif drawn selected; in the overlay the row 05.tif is drawn selected, a white line runs through the bar above the number 6 and the tooltip "Image 6 · 05.tif" shows; the overlay is still open.
13. Drag on the overlap bar from its centre to the gap between the segments left and right of the number 4 (`FFOverlapBar::area` to window point 413,213).
    Expect: (within 2 s) the dock shows the row 03.tif drawn selected; in the overlay the row 03.tif is drawn selected, a white line runs through the bar above the number 4 and the tooltip "Image 4 · 03.tif" shows; Must not: a tooltip naming two images ("Images 3 and 4" or "Images 4 and 5").
## Click a row
14. Click the row 00.tif in 'Sharp areas per image' (`FFAnalyticsRow::area` 0).
    Expect: (within 1 s) the dock row 00.tif, the first row, is drawn selected; the triangle sits above the number 1 and the row 00.tif is the selected one in the overlay; the overlay is still open.
15. Click the row 04.tif in 'Sharp areas per image' (`FFAnalyticsRow::area` 4).
    Expect: (within 1 s) the dock row 04.tif is drawn selected; the triangle sits above the number 5 and the row 04.tif is the selected one in the overlay; the overlay is still open.
## Must not work
16. Click the overlap bar (`FFOverlapBar::area`, its centre lies in the body of the segment between the numbers 4 and 5).
    Expect: (within 5 s) the tooltip "Images 4 and 5 · 03.tif, 04.tif" over "0 % – likely a gap in focus here" shows; Must not: the triangle leaves the number 5, or the dock selection leaves 04.tif.
17. Drag on the overlap bar from its centre to the body of the segment between the numbers 6 and 7 (`FFOverlapBar::area` to window point 706,213).
    Expect: (within 5 s) the tooltip "Images 6 and 7 · 05.tif, 06.tif" shows; Must not: the triangle leaves the number 5, the row 04.tif loses its selected look, or the dock selection leaves 04.tif.
## Dock and tabs
18. Click the dock row 01.tif, the second row of the dock (`FFImageRow::area` 1).
    Expect: (within 1 s) the dock row 01.tif is drawn selected; the overlay titled "Analytics" is still open, the triangle sits above the number 2 and the row 01.tif is drawn selected.
19. Click the first tab (`FFTab::area` 0).
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded"; the overlay is still open with two unfilled segments and the numbers 1 to 3 beneath; three rows, 00.tif, 01.tif and 02.tif, each show a spinner; the triangle sits above the number 1 and the row 00.tif is drawn selected.
20. Click the row 02.tif in 'Sharp areas per image' (`FFAnalyticsRow::area` 2).
    Expect: (within 1 s) the dock row 02.tif is drawn selected; the triangle sits above the number 3 at the bar's right end and the row 02.tif is the selected one in the overlay; the rows still show their spinners.
21. Click the second tab (`FFTab::area` 1).
    Expect: the dock header reads "Frames" with the count "8" and the note "0 excluded"; the overlay shows the counts 0, 0, 4, 11, 0, 0, 0, 1 at once with no spinner; the triangle sits above the number 2 and the row 01.tif is drawn selected.
22. Click the first tab (`FFTab::area` 0).
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded"; the triangle sits above the number 3 at the bar's right end and the row 02.tif is drawn selected.
23. Press Escape.
    Expect: (within 1 s) the overlay is gone, the Analytics button is drawn plain and the left pane label reads "02.tif".
