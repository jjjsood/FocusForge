# Open a camera RAW folder, a single TIFF file and an 8-bit compressed stack, then reach the empty start
Start: --language en --open fixtures/panasonic-lx7-rw2 --open fixtures/mantis8-64-lzw-p2-tile-ii --open fixtures/mantis-64/frames/00.tif --open fixtures/retouch --slow-open 20
## While the folders load
1. Click **Zoom in** (`FFZoomCluster::zoom-in`) within a few seconds of launch, while the first folder is still loading.
   Expect: the canvas shows the text "Loading…" with a spinner and the zoom readout, the text between **Zoom out** and **Zoom in** (`FFZoomCluster::zoom-readout`), reads "—" (a "65%" elsewhere is the overlay opacity, not the readout).
## Three inputs, three projects
2. Click **Fit** (`FFZoomCluster::zoom-fit`) and wait for the fourth input, a folder that holds no frames, to be read.
   Expect: (within 180 s; take a fresh screenshot every 10 s for the full 180 s before calling a mismatch: the fourth input is read about 60–90 s after launch, and two tabs with "Loading…" before then is the expected in-between state) the tab strip shows three tabs, the canvas no longer shows "Loading…" and a dialog titled "No frames here" with the text "No TIFF, JPEG or RAW images in this folder." and the button "Choose another folder…" is on screen.
## The refusal is dismissed with a key
3. Press Escape.
   Expect: (within 3 s; shoot again while the dialog is still see-through) the dialog "No frames here" is gone, no file chooser is on screen and the tab strip still shows three tabs.
4. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: (within 3 s; shoot again while the overlay is still see-through) the overlay (`AppWindow::projects-overlay`) shows four cards and the count "4" and the note "1 did not open"; the first card is named "frame" with the second line "1 frame · no checkpoint yet", the second card is named "mantis8-64-lzw-p2-tile-ii" with "3 frames · no checkpoint yet", the third is named "00" with "1 frame · no checkpoint yet", the fourth is headed "Not a project" and named "retouch"; the "Current" chip is on the third card and not on the first.
## A camera RAW folder opens as a one-frame project
5. Click the first card, "frame" (`FFProjectCard::card-area` 0).
   Expect: (within 3 s; shoot again while the overlay is still see-through) the overlay is gone, the tab strip shows three tabs and no dialog "No frames here" is on screen; the left pane label (`FFCanvas::pane-left`) reads "frame.rw2" and shows the picture.
6. Click **Images** (`FFDock::dock-tabs`).
   Expect: the dock header reads "Frames" with the count "1" and the note "0 excluded" and the list shows 1 row, "frame.rw2", with a small picture and not "No preview".
7. Click the first frame row (`FFImageRow::area` 0).
   Expect: the left pane label still reads "frame.rw2" and the list still shows 1 row.
8. Click **Fuse stack** (`FFToolbar::fuse-button`) while only this one frame is open.
   Expect: Must not: a fuse starts or a dialog opens; the bottom bar still shows no status text and **Fuse stack** is greyed out (read with `buttons AppWindow::toolbar`: its line starts with `x`).
## A single TIFF file opens as a one-frame project
9. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the "Current" chip is on the first card, "frame", and not on the third card, "00".
10. Click the third card, "00" (`FFProjectCard::card-area` 2).
   Expect: the overlay is gone, the left pane label (`FFCanvas::pane-left`) reads "00.tif" and the dock header reads "Frames" with the count "1" and the note "0 excluded".
11. Click **Fuse stack** (`FFToolbar::fuse-button`) while only this one frame is open.
   Expect: Must not: a fuse starts or a dialog opens; the bottom bar still shows no status text and **Fuse stack** is greyed out (read with `buttons AppWindow::toolbar`: its line starts with `x`).
## An 8-bit compressed-TIFF folder fuses like the plain stack
12. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the "Current" chip is on the third card, "00", and not on the second card.
13. Click the second card (`FFProjectCard::card-area` 1).
   Expect: the overlay is gone and the dock header reads "Frames" with the count "3" and the note "0 excluded".
14. Click **Images** (`FFDock::dock-tabs`).
   Expect: the list shows 3 rows.
15. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 60 s) a dialog titled "Keep this fused result?" is on screen.
16. Click **Keep** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone and the bottom bar reads "fused" followed by a time.
17. Click **Stacking** (`FFDock::mode-switch`).
   Expect: the right pane shows a filled composite and the Checkpoints list holds one row.
## Close the projects and reach the empty start
18. Click the close glyph of the second tab (`FFTab::close-area` 1).
    Expect: a dialog titled "Save this state first?" shows the line "Closing mantis8-64-lzw-p2-tile-ii" and the text "1 unsaved checkpoint."
19. Click **Close anyway** (`AppWindow::close-guard`).
    Expect: the dialog is gone and the tab strip shows two tabs, "frame" and "00".
20. Click the close glyph of the first tab (`FFTab::close-area` 0).
    Expect: Must not: a dialog appears; the tab strip shows one tab, named "00".
21. Click the close glyph of the remaining tab (`FFTab::close-area` 0).
    Expect: Must not: a dialog appears; the tab strip shows no tab and the canvas shows the title "No project open" (`FFEmptyState::empty-title`) and a button "Open…".
22. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overlay shows the gallery heading "Projects" with the count "1" and the note "1 did not open" and one card, headed "Not a project" and named "retouch"; no card shows a frame count.
23. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overlay is gone and the canvas shows the text "Open the frames of a stack, or drop a folder." and a filled **Open…** button (`FFEmptyState::open`); no pane labelled "Composite" is visible.
24. Click **Zoom in** (`FFZoomCluster::zoom-in`).
    Expect: the zoom readout (`FFZoomCluster::zoom-readout`) reads "—" and the bottom bar shows no status text.
25. Click **Fit** (`FFZoomCluster::zoom-fit`).
    Expect: the zoom readout still reads "—" and the canvas still shows the title "No project open".
26. Click the **Overlay** toggle (`FFBottomBar::overlay-toggle`).
    Expect: Must not: the toggle turns on; it stays off and dimmed, and the right dock shows the tabs **Images** and **Settings** with "No project open." under them.
27. (human only) Click **Open…** (`FFEmptyState::open`), then cancel the file chooser that opens.
    Expect: a native file chooser titled "Open images" opens with the file-type choices "TIFF images", "JPEG images" and "Camera RAW"; after cancelling it the canvas still shows the title "No project open" and the tab strip shows no tab.
28. (human only) Press `Ctrl+N`, then cancel the folder chooser that opens.
    Expect: a native folder chooser titled "Choose a folder" opens, not the "Open images" one; after cancelling it the canvas still shows the title "No project open".
