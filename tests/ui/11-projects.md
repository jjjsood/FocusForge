# Read the projects overview while working in two projects
Start: --language en --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames
## The gallery with two fresh projects
1. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the overlay (`AppWindow::projects-overlay`) covers the window below the tab strip, with the left rail entries "New project", "Open project…", "Save project", "Close project" and "Recent" (no row under it), the gallery heading "Open projects" and the count "2"; the first card's second line reads "3 frames · no checkpoint yet", the second card's reads "8 frames · no checkpoint yet", both carry an "Unsaved" chip, and no card is headed "Cancelled" (within 1 s).
2. (human only) Click **Projects** (`FFTabStrip::projects-button`) twice, watching the overlay.
   Expect: on the first click the overlay slides out toward the icon bar's right edge while it fades out and is gone in about 150 ms; on the second it slides back in from that edge while it fades in. Nothing of it is drawn over the icon bar, and the toolbar and dock do not move. With Settings > Appearance > Reduce motion on, it appears and disappears at once with no slide.
## Switch between the two projects
3. Click the first card (`FFProjectCard::card-area` 0).
   Expect: the overlay is gone and the dock header reads "Frames" with the count "3" and the note "0 excluded" (within 1 s).
4. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the "Current" chip is on the "3 frames" card and not on the "8 frames" card (within 1 s).
5. Click the second card (`FFProjectCard::card-area` 1).
   Expect: the overlay is gone and the dock header reads "Frames" with the count "8" and the note "0 excluded" (within 1 s).
6. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the "Current" chip is now on the "8 frames" card and not on the "3 frames" card (within 1 s).
7. Click **Projects** (`FFTabStrip::projects-button`) again.
   Expect: the overlay is gone and the dock header still reads "Frames" with the count "8" and the note "0 excluded" (within 1 s).
8. Click the first tab (`FFTab::area` 0).
   Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded" and the tab strip shows two tabs titled "frames".
## Fuse the 3-frame project and read its unsaved card
9. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 60 s) a dialog titled "Keep this fused result?" is on screen.
10. Click **Keep** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone and the bottom bar reads "fused" followed by a time (within 1 s).
11. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the first card's second line reads "3 frames · 1 checkpoint" and the card carries an "Unsaved" chip and a "Current" chip; the second card still reads "8 frames · no checkpoint yet" and has no "Current" chip (within 1 s).
12. Click **Projects** (`FFTabStrip::projects-button`) again.
    Expect: the overlay is gone and the tab strip shows two tabs titled "frames", each with an "Unsaved" marker (within 1 s).
13. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the rail shows "New project" with "Ctrl N", "Open project…" with "Ctrl O", "Save project" with "Ctrl S" and "Close project" with "Ctrl W", and the count reads "2" (within 1 s).
## Close projects with and without unsaved work
14. Click the close glyph of the first tab (`FFTab::close-area` 0).
    Expect: Must not: the project closes at once; a dialog titled "Save this state first?" shows the line "Closing frames" and the text "1 unsaved checkpoint.", and the count behind it still reads "2".
15. Click **Cancel** (`AppWindow::close-guard`).
    Expect: the dialog is gone and the count still reads "2" (within 1 s).
16. Click the close glyph of the second tab (`FFTab::close-area` 1).
    Expect: Must not: a dialog appears; the project closes at once, the count reads "1" and only the card "3 frames · 1 checkpoint" is left, carrying the "Current" chip.
## Save, close and reopen from Recent
17. Click **Save project** (`FFProjectsRail::save-project`).
    Expect: (within 30 s) the card's second line still reads "3 frames · 1 checkpoint", it carries the "Current" chip and the "Unsaved" chip is gone; no file chooser opens.
18. Click **Close project** (`FFProjectsRail::close-project`).
    Expect: Must not: a dialog appears; the overlay stays open, no count is drawn beside the heading, the text "No projects open" is shown and one row "frames" sits under "Recent" in the rail.
19. Click the Recent row "frames" (`FFProjectsRail::recent-row` 0).
    Expect: (within 30 s) the overlay is gone and the tab strip shows one tab titled "frames" with no "Unsaved" marker.
20. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the count reads "1" and the one card reads "3 frames · 1 checkpoint" with the "Current" chip and no "Unsaved" chip (within 1 s).
21. Hover the remaining card (`FFProjectCard::card-area` 0).
    Expect: `buttons AppWindow::projects-overlay` lists **Close** with id `FFProjectCard::close`; no dialog is shown and the count reads "1".
22. Click **Close** (`FFProjectCard::close`).
    Expect: Must not: a dialog appears; the project closes at once, no count is drawn beside the heading and the text "No projects open" is shown with no card listed.
## Rail actions and actions with nothing open
23. Click **Close project** (`FFProjectsRail::close-project`).
    Expect: Must not: a dialog or an error appears; the overlay stays open, no count is drawn beside the heading and the text "No projects open" is shown.
24. (human only) Click **New project** (`FFProjectsRail::new-project`), then cancel the folder chooser that opens.
    Expect: the overlay stays open and still shows "No projects open".
25. (human only) Click **Open project…** (`FFProjectsRail::open-project`), then cancel the file chooser that opens.
    Expect: the overlay stays open and still shows "No projects open".
26. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overlay is gone; the canvas shows the title "No project open" and a button "Open…" (within 1 s).
27. Click **Fuse stack** (`FFToolbar::fuse-button`) with no project open.
    Expect: Must not: a job starts; the bottom bar shows no status text and **Fuse stack** is greyed out (read with `buttons AppWindow::toolbar`: its line starts with `x`).
28. Click **Export image** (`FFCheckpointPanel::checkpoint-export`) with no project open.
    Expect: Must not: an "Export image" dialog opens; **Export image** is greyed out (read with `buttons FFDock::checkpoint-panel`: its line starts with `x`).
29. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the gallery heading reads "Open projects" with no count beside it, the centred text "No projects open" is shown, no card is listed and one row "frames" sits under "Recent" in the rail (within 1 s).
