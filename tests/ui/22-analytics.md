# Count the sharp areas of every frame in the Analytics overlay
Start: --language en --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames --analytics --analytics-hold-ms 25000

Use a fresh settings directory and a fresh data directory. Two folders are open: the first tab holds 3 frames, the second (selected) holds 8 frames. The overlay starts open once both folders are loaded. Every count is held back for 25 seconds, so the rows stay pending (a sweeping bar and a spinner in place of the count, no number) and the overlap bar stays pending (neutral segments, no figure) until a count has finished once. The count follows the selected tab: it starts when a stack is loaded, a count that was left unfinished by opening another folder starts again when its tab is selected, and a finished count is kept and shown at once on every later opening. Steps that wait for the rows say `(within 60 s)`.

The Analytics button sits in the 48 px icon bar on the left edge, directly under the step calculator button, above the bell and Settings; it is reached by its label **Analytics** inside `AppWindow::icon-bar`, and it is never greyed out. The overlay (`AppWindow::analytics-overlay`) covers the canvas below the toolbar and above the bottom bar; the right dock stays visible. While it is open the button is drawn selected: a light grey background behind its white icon, the same grey the pointer draws on a button it rests on, so a button the pointer was left on after a click looks selected too. The overlay is titled "Analytics". With a stack of at least two images it shows the overlap bar block above the list, both while counting and once the counts are final: the heading "Sharpness overlap", the caption "Sharp areas shared by neighbouring images", the legend chips "0 %", "5 %" and "20 %+", and the bar with one segment per neighbour pair and the image numbers 1 to N on the segment boundaries. Below it come the heading "Sharp areas per image" with the subtitle "Areas sharpest in each image" and one row per frame in the dock's order: a coloured chip, the file name, a bar and the count at the right edge. While a count is not final the row shows a spinner in place of the count and the bar segments are neutral with no figure. With no project open the overlay shows only the centred panel "No stack loaded": no heading, no caption, no bar and no rows.

`buttons` lists nothing of the overlap bar, so every bar step reads a screenshot; this path only hovers the bar and never clicks it. A finished segment with data shows its whole-percent share; a segment of a pair without any sharp area shows a hollow outline with a dash "–". Hovering a finished segment (`FFOverlapBar::area`, whose centre is the middle pair on 8 images, or a window point to pick another pair) shows a two-line tooltip; a pending bar shows none.

The frame selected in the dock is marked in the overlay, while counting and once the counts are final: a vertical line through the bar with a small triangle above it sits on the boundary that carries that frame's number, and its row is drawn selected. Each folder opens with its first frame, 00.tif, selected, so this path shows the marker on the number 1 and the row 00.tif selected throughout.

The counts of the 8-frame folder are 0, 0, 4, 11, 0, 0, 0, 1 for 00.tif to 07.tif; the bar of a row is its count divided by the largest count (11), so 03.tif fills the track and the rows with 0 show an empty track. The overlap bar of the 8-frame folder reads, left to right, "0 %", "0 %", "0 %", "0 %", "–", "0 %", "100 %". The 3-frame folder counts 0 for all three frames and its two bar segments both read "–". No row shows a position in millimetres.

This path never starts a fuse: leave **Fuse stack** alone. The window's own close button in the title bar (`FFTabStrip::window-close`) is also labelled "Close"; this path never presses it, and every **Close** step below names `AppWindow::analytics-overlay` as its search scope.

## Open at launch and read the rows
1. Hover **Analytics** (`AppWindow::icon-bar`, the button at window point 22,100: `hover AppWindow::icon-bar 22 100`).
   Expect: the overlay titled "Analytics" covers the canvas with the heading "Sharpness overlap" and, below the bar block, the heading "Sharp areas per image" with the subtitle "Areas sharpest in each image"; the bar shows seven unfilled segments with a soft moving band and the numbers 1 to 8 beneath, and no figure in any segment; Must not: a percent figure or a dash is shown in the bar; eight rows are listed at once in the order 00.tif to 07.tif, each with its chip and name, a bar and a spinner at the right edge but no number; a small triangle sits above the number 1 of the bar and the row 00.tif alone is the selected one; no panel "No stack loaded"; the toolbar row, the right dock and the bottom bar are still drawn and the dock header reads "Frames" with the count "8" and the note "0 excluded"; the Analytics button is drawn selected.
2. Hover **Close** (`AppWindow::analytics-overlay`).
   Expect: (within 60 s) the spinners are gone and eight rows are listed in the order 00.tif, 01.tif, 02.tif, 03.tif, 04.tif, 05.tif, 06.tif, 07.tif, each row with a small coloured chip left of its name and its count at the right edge reading 0, 0, 4, 11, 0, 0, 0, 1.
3. Hover **Analytics** (`AppWindow::icon-bar`, the button at window point 22,100: `hover AppWindow::icon-bar 22 100`).
   Expect: the bar of 03.tif fills its track to the right end; the bar of 02.tif is shorter than that of 03.tif and longer than that of 07.tif; the rows 00.tif, 01.tif, 04.tif, 05.tif and 06.tif show an empty track; Must not: any row shows a figure in millimetres.
4. (human only) Look at the rows.
   Expect: the eight chips are eight different colours, the rows sit on an even pitch, the names start at one x, the bars start at one x and end at one x, and the counts are right-aligned.
## The overlap bar
5. Hover **Close** (`AppWindow::analytics-overlay`).
   Expect: (within 60 s) above the heading "Sharp areas per image" sit the heading "Sharpness overlap", the caption "Sharp areas shared by neighbouring images" and the legend chips "0 %", "5 %" and "20 %+"; the bar has seven segments reading, left to right, "0 %", "0 %", "0 %", "0 %", "–", "0 %", "100 %", with the numbers 1, 2, 3, 4, 5, 6, 7, 8 beneath the boundaries; Must not: the bar shows a moving band or fewer than seven segments.
6. Hover the overlap bar (`FFOverlapBar::area`).
   Expect: (within 5 s) a tooltip with two lines appears, "Images 4 and 5 · 03.tif, 04.tif" over "0 % – likely a gap in focus here".
7. Hover the dash segment between the numbers 5 and 6 of the overlap bar (`FFOverlapBar::area` at window point 589,213).
   Expect: (within 5 s) a tooltip with two lines appears, "Images 5 and 6 · 04.tif, 05.tif" over "No sharp areas in either image"; Must not: the second line names a percentage.
8. (human only) Look at the bar and its legend.
   Expect: the legend chips run from red ("0 %") over yellow ("5 %") to green ("20 %+"); the segments of the pairs 3-4 and 4-5 are full red, those of 1-2, 2-3 and 6-7 a pale red, the segment of 5-6 an outline only, and the segment of 7-8 a pale green.
## Close and reopen
9. Click **Close** (`AppWindow::analytics-overlay`).
   Expect: the overlay is gone, the canvas shows the frame again, and the Analytics button is drawn plain (within 1 s).
10. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Analytics" is open with the button drawn selected and eight rows listed at once whose counts read 0, 0, 4, 11, 0, 0, 0, 1; Must not: a spinner is shown, or the panel "No stack loaded".
11. (human only) Click **Analytics** (`AppWindow::icon-bar`) twice, watching the overlay.
    Expect: on the first click the overlay slides out toward the icon bar's right edge while it fades out and is gone in about 150 ms; on the second it slides back in from that edge while it fades in. Nothing of it is drawn over the icon bar, and the toolbar and dock do not move. With Settings > Appearance > Reduce motion on, it appears and disappears at once with no slide.
12. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay is gone (within 1 s). The button's look is not checked here, since the pointer still rests on it.
13. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Analytics" is open again with eight rows listed at once whose counts read 0, 0, 4, 11, 0, 0, 0, 1 and no spinner.
14. Press Escape.
    Expect: the overlay is gone (within 1 s). The button's look is not checked here, since the pointer still rests on it.
15. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: (within 60 s) the overlay titled "Analytics" lists eight rows whose counts read 0, 0, 4, 11, 0, 0, 0, 1 and no spinner is left.
## The count follows the selected tab
16. Click the first tab (`FFTab::area` 0).
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded"; the overlay titled "Analytics" is still open with the button drawn selected, the bar shows two unfilled segments with the numbers 1 to 3 beneath and no figure, and three rows are listed, 00.tif, 01.tif and 02.tif, each with a spinner in place of its count; Must not: the eight rows of the other folder stay listed, or a percent figure is shown in the bar.
17. Hover **Close** (`AppWindow::analytics-overlay`).
    Expect: (within 60 s) the bar shows two hollow segments, each with a dash "–" and no percent, and the numbers 1 to 3 beneath; three rows are listed, 00.tif, 01.tif and 02.tif, each with the count 0 and an empty track; Must not: the rows 03.tif to 07.tif are listed.
18. Hover the image row 00.tif in the right dock (`AppWindow::analytics-overlay` at window point 1100,293).
    Expect: the dock header still reads "Frames" with the count "3" and the note "0 excluded" and the rows 00.tif, 01.tif and 02.tif stay listed in the dock; the overlay titled "Analytics" is still open, the triangle stays above the number 1 and the row 00.tif in the overlay stays the selected one.
19. Click the second tab (`FFTab::area` 1).
    Expect: (within 60 s) the dock header reads "Frames" with the count "8" and the note "0 excluded", the bar reads "0 %", "0 %", "0 %", "0 %", "–", "0 %", "100 %" with the numbers 1 to 8 beneath, and eight rows are listed whose counts read 0, 0, 4, 11, 0, 0, 0, 1.
## One overlay at a time
20. Click **Projects** (`FFTabStrip::projects-button`, an icon button without label text: `click-id FFTabStrip::projects-button`).
    Expect: the projects overview (`AppWindow::projects-overlay`) shows the heading "Open projects"; the title "Analytics" is gone and the Analytics button is drawn plain (within 1 s).
21. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Analytics" is open and the heading "Open projects" is gone.
22. Click **Notifications** (`FFIconBar::bell`).
    Expect: the notification center opens beside the icon bar reading "Notifications"; the title "Analytics" is gone and the Analytics button is drawn plain (within 1 s).
23. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Analytics" is open and the notification center is gone.
24. Click **Step calculator** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Step calculator" is open, the title "Analytics" is gone, the Analytics button is drawn plain and the calculator button is drawn selected (within 1 s).
25. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the overlay titled "Analytics" is open, the title "Step calculator" is gone, the calculator button is drawn plain and the Analytics button is drawn selected (within 1 s).
## Without a project
26. Click **Close** (`AppWindow::analytics-overlay`).
    Expect: the overlay is gone (within 1 s).
27. Click the "+" after the last tab (`FFTabStrip::plus-button`).
    Expect: the canvas reads "No project open" and the bottom bar shows no status text.
28. Click **Analytics** (`AppWindow::icon-bar`).
    Expect: the Analytics button is enabled (`buttons AppWindow::icon-bar` lists **Analytics** without a leading `x`); the overlay titled "Analytics" opens with only a centred panel holding the line "No stack loaded".
29. Hover **Close** (`AppWindow::analytics-overlay`).
    Expect: Must not: the heading "Sharpness overlap", the heading "Sharp areas per image", an overlap bar, any row, a spinner or a count figure is shown; the panel "No stack loaded" stays.
30. Click the first tab (`FFTab::area` 0).
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded"; the overlay titled "Analytics" is still open, the panel "No stack loaded" is gone, (within 3 s) the bar shows two hollow segments each with a dash "–" and the numbers 1 to 3 beneath, and three rows are listed, 00.tif, 01.tif and 02.tif, each with the count 0 and no spinner, shown at once from the count kept in step 17.
31. Hover **Close** (`AppWindow::analytics-overlay`).
    Expect: the three rows 00.tif, 01.tif and 02.tif each still show the count 0 and no spinner is left.
32. Press Escape.
    Expect: the overlay is gone and the Analytics button is drawn plain (within 1 s).
