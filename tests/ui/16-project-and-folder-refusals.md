# Open folders and projects that are refused, mismatched, missing or grouped, then fuse a stack that fails
Start: --language en --open fixtures/open-rejected --open fixtures/open-root-and-subfolder --open fixtures/projects/missing.ffp --open fixtures/projects/mismatch.ffp --open fixtures/stack-detection/om-mixed-day --open fixtures/stack-detection/om-bracket-missing-shot --open fixtures/projects/corrupt.ffp
Use a fresh settings directory and a fresh data directory. Before the launch, write `[updates]` and `check_on_start = false` as two lines into `focusforge/settings.toml` inside that settings directory (create the folder), so the window makes no release check at start and no "FocusForge … is available" record appears.
## Four dialogs stand stacked, dismissed from the top
1. Click **Projects** (`FFTabStrip::projects-button`) while the launch's dialogs are up.
   Expect: (within 30 s) Must not: the Projects overview opens; a dialog titled "This project cannot be opened" with the text "This file is not a FocusForge project." and a **Close** button stays on top.
2. Click **Close** (`AppWindow::refusal-dialog`), the dialog's only button (`buttons AppWindow::refusal-dialog` lists it alone).
   Expect: that dialog is gone and a dialog titled "The frames are no longer there" shows the name "missing.ffp" and the text "3 of 3 frames are missing."; its footer buttons read "Close" and "Find frames…", beside a **Close dialog** icon button at its top-right corner (`buttons AppWindow::sources-missing-dialog` lists all three).
3. Click **Close dialog** (`AppWindow::sources-missing-dialog`), the icon button at the dialog's top-right corner.
   Expect: that dialog is gone and a dialog titled "These frames have changed" shows the name "mismatch.ffp" with the buttons "Cancel", "Find frames…" and "Open anyway", beside a **Close dialog** icon button at its top-right corner.
4. Click **Open anyway** (`AppWindow::mismatch-dialog`).
   Expect: that dialog is gone and a dialog titled "This folder holds more than one stack" shows the sentence "This folder holds 10 stacks (15, 15, 20, 10, 20, 20, 15, 10, 1 and 3 frames)." and, starting on a new line below it, "focus bracket ×4, burst ×1, Pro Capture ×2, manual ×1, in-camera stacked ×1, singles ×1"; the footer buttons read "Cancel", "Open as one project" and "Open as 10 projects" (`buttons AppWindow::grouping-question` lists these three); it has no **Close dialog** icon button.
5. Click **Projects** (`FFTabStrip::projects-button`) while the question is up.
   Expect: Must not: the Projects overview opens; the dialog "This folder holds more than one stack" stays on screen.
## Opening as 10 projects shows the overview
6. Click **Open as 10 projects** (`AppWindow::grouping-question`).
   Expect: (within 30 s) the question is gone and the Projects overview is open by itself, with the heading "Projects", the count "16" and the note "1 did not open" and under the heading the line "om-mixed-day holds 10 stacks, each opened as its own project. Drag a card onto another to merge them."; the bell shows the number 2; the cards "open-rejected" and "open-root-and-subfolder" carry "manual" after the name and read "3 frames · no checkpoint yet".
7. Drag the gallery scrollbar (`FFScrollbar::track-area`, instance 0) to window point 1189,330.
   Expect: the card whose name starts "P5140001" and reads "14 frames · no checkpoint yet" shows an amber circled exclamation mark before "focus bracket 1-15" and the time line "10:00:00 – 10:00:14"; the card marked "Current" reads "focus bracket 1-15", "15 frames · no checkpoint yet" and "10:00:00" with no exclamation mark; the card "mismatch" reads "3 frames · 1 checkpoint" with no kind word after its name.
8. Drag the gallery scrollbar (`FFScrollbar::track-area`, instance 0) to window point 1189,469.
   Expect: these four cards show, none with an exclamation mark: "focus bracket 1-15", 15 frames, "10:00:00"; "burst 1-20", 20 frames, "10:10:00 – 10:10:01"; "focus bracket 1-10", 10 frames, "10:10:04 – 10:10:06"; "Pro Capture 1-20", 20 frames, "10:20:00".
9. Drag the gallery scrollbar (`FFScrollbar::track-area`, instance 0) to window point 1189,617.
   Expect: these four cards show, none with an exclamation mark: "Pro Capture 1-20", 20 frames, "10:20:02 – 10:20:03"; "focus bracket 1-15", 15 frames, "10:30:00 – 10:30:14"; "manual", 10 frames, "10:41:00 – 10:41:09"; "in-camera stacked", "1 frame · no checkpoint yet", "10:30:16".
10. Drag the gallery scrollbar (`FFScrollbar::track-area`, instance 0) to window point 1189,750.
    Expect: the card "P5140117-5140119" reads "singles", "3 frames · no checkpoint yet" and "10:40:00 – 10:40:40"; the last card is headed "Not a project" with the name "notes"; no card is named "corrupt".
11. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overview is gone, the dock header reads "Frames" with the count "15" and the note "0 excluded", the right pane reads "Not fused yet" and the toolbar shows **Fuse stack**; Must not: a stack starts fusing on its own.
12. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overview is open with the count "16" and the note "1 did not open" and the card "P5140117-5140119" still reads "singles"; Must not: the line "om-mixed-day holds 10 stacks, …" shows under the heading again.
13. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overview is gone and the toolbar shows **Fuse stack**.
## The split and the skipped subfolder are recorded
14. Click **Notifications** (`FFIconBar::bell`).
    Expect: the center opens with the count 2 in its heading, the row "Opened as 10 projects" above the row "Some images were skipped", each with a line starting "Import"; the bell shows no number.
15. Click the row "Opened as 10 projects" (`FFNotificationRow::card`, instance 0).
    Expect: the row shows the message "om-mixed-day holds 10 stacks, each opened as its own project. Drag a card onto another to merge them."
16. Click the row "Some images were skipped" (`FFNotificationRow::card`, instance 1).
    Expect: the row shows the message "1 subfolder skipped: notes".
17. Click **Notifications** (`FFIconBar::bell`).
    Expect: the center is gone.
## Each opened tab
18. Click the tab "missing" (`FFTab::area`, instance 0), the leftmost tab shown, cut off so that only its close button shows. The strip is scrolled to the last tab, and `FFTab::area` counts the tabs that reach into the strip from the left edge, so every instance number below follows from the strip's position after the previous step.
    Expect: Must not: a dialog is on screen; the first row of the frames in the Images list reads "File missing" and the left pane reads "Cannot show this frame:".
19. Click the tab "mismatch" (`FFTab::area`, instance 3), the third tab shown; instance 0 is "open-root-and-subfolder", scrolled out of sight to the left.
    Expect: (within 5 s) the dock header reads "Frames" with the count "3" and the note "0 excluded" and the row 00.tif of the Images list shows a picture, not "File missing".
20. Click the left arrow of the tab strip (`FFTabStrip::left-arrow`).
    Expect: the leftmost tab shown is "open-root-and-subfolder" (its name may end in "…").
21. Click the tab "open-root-and-subfolder" (`FFTab::area`, instance 1), the leftmost tab shown; instance 0 is "open-rejected", scrolled out of sight to the left.
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded" and the Images list shows the rows 00.tif, 01.tif and 02.tif.
22. Click the left arrow of the tab strip (`FFTabStrip::left-arrow`).
    Expect: the leftmost tab shown is "open-rejected" and the left arrow is greyed out.
23. Click the tab "open-rejected" (`FFTab::area`, instance 0), the leftmost tab shown.
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded", the row 02.tif reads "No preview" and the toolbar shows **Fuse stack**.
## A stack the run rejects fails and fails again on Retry
24. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 30 s) the bottom bar status reads "Failed", the toolbar button reads "Retry" (`FFToolbar::retry-button`) and the bell shows the number 1; Must not: the dialog "Keep this fused result?" appears.
25. Click **Retry** (`FFToolbar::retry-button`).
    Expect: (within 30 s) the bottom bar status reads "Failed", the toolbar button still reads "Retry" and the bell shows the number 2; Must not: a composite is filled or the dialog "Keep this fused result?" appears.
26. Click **Notifications** (`FFIconBar::bell`).
    Expect: the center heading shows the count 4 and the list has two rows titled "Alignment failed" above the rows "Opened as 10 projects" and "Some images were skipped".
27. Click **Notifications** (`FFIconBar::bell`).
    Expect: the center is gone, **Retry** is still shown and no dialog is on screen.
