# Merge two projects by dragging one card onto another
Start: --language en --open fixtures/stack-detection/panasonic-bracket-pair/P5140001.jpg --open fixtures/stack-detection/panasonic-bracket-pair/P5140002.jpg --open fixtures/stack-detection/panasonic-bracket-pair
## Merge into a project that holds one image
1. Click **Open as 2 projects** (`AppWindow::grouping-question`).
   Expect: (within 30 s) the Projects overview is open with the count "4"; the first card "P5140001" and the second card "P5140002" each read "1 frame · no checkpoint yet", the third and fourth cards each read "10 frames · no checkpoint yet".
2. Click the first card (`FFProjectCard::card-area` 0).
   Expect: the overview is gone, the dock header reads "Frames" with the count "1" and the note "0 excluded" and **Fuse stack** is greyed out (within 1 s).
3. Click **Fuse stack** (`FFToolbar::fuse-button`) with one image.
   Expect: Must not: a run starts or a dialog opens; **Fuse stack** stays greyed out.
4. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the count reads "4" and the "Current" chip is on the card "P5140001" (within 1 s).
5. Drag the second card (`FFProjectCard::card-area` 1) to window point 724, 312, the gap between the two top cards, and release.
   Expect: Must not: a dialog opens or the overview closes; the count still reads "4".
6. Drag the second card (`FFProjectCard::card-area` 1) to window point 547, 286, onto the first card, and release.
   Expect: a dialog titled "Merge these projects?" reads 'Merge "P5140002" (1 frame, 10:00:00) into "P5140001" (1 frame, 10:00:00)?' with the buttons **Cancel** and **Merge**.
7. Click **Merge** (`AppWindow::merge-question`).
   Expect: (within 30 s) the dialog is gone, the overview stays open with the count "3", the first card "P5140001" reads "2 frames · no checkpoint yet" and no card is named "P5140002".
8. Click **Projects** (`FFTabStrip::projects-button`).
   Expect: the dock header reads "Frames" with the count "2" and the note "0 excluded" and **Fuse stack** is enabled, not greyed out (within 1 s).
## Remove down to one image
9. Click the second image row, "P5140002.jpg" (`FFImageRow::area` 1).
   Expect: the row is selected and shows a **Remove** trash icon.
10. Click **Remove**, the trash icon (`FFImageRow::image-list-remove-button` 0).
    Expect: the dock header reads "Frames" with the count "1" and the note "0 excluded" and **Fuse stack** is greyed out at once, with no further click.
11. Click the close glyph of the first tab, "P5140001" (`FFTab::close-area` 0).
    Expect: Must not: a dialog appears; the tab "P5140001" is gone and two tabs are left.
## Cancel a merge
12. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the count reads "2"; the first card shows "10:00:00 – 10:00:04", the second "10:00:06 – 10:00:11", and both read "10 frames · no checkpoint yet" (within 1 s).
13. (human only) Drag the first card (`FFProjectCard::card-area` 0) over the second card, hold the button while looking, then move back to the gap between the cards and release.
    Expect: while held over the second card, a see-through copy of the first card follows the pointer and the second card has an orange outline and an orange tint; after the release no dialog opens and both cards are as before.
14. Drag the first card (`FFProjectCard::card-area` 0) to window point 901, 286, onto the second card, and release.
    Expect: a dialog titled "Merge these projects?" reads 'Merge "P5140001-5140010" (10 frames, 10:00:00 – 10:00:04) into "P5140011-5140020" (10 frames, 10:00:06 – 10:00:11)?' with the buttons **Cancel** and **Merge**.
15. Click **Cancel** (`AppWindow::merge-question`).
    Expect: Must not: a project closes or gains images; the dialog is gone, the count reads "2" and both cards read "10 frames · no checkpoint yet".
## A merge of a fused project is refused
16. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overview is gone and the dock header reads "Frames" with the count "10" and the note "0 excluded" (within 1 s).
17. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 60 s) a dialog titled "Keep this fused result?" is on screen.
18. Click **Keep** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone and **Editor** is the selected mode (within 1 s).
19. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the first card reads "10 frames · 1 checkpoint" and the second "10 frames · no checkpoint yet" (within 1 s).
20. Drag the first card (`FFProjectCard::card-area` 0) to window point 901, 286, onto the second card, and release.
    Expect: a dialog titled "Cannot merge these projects" reads '"P5140001-5140010" was already modified. Only fresh stacks can be merged.' with a close glyph and the one button **OK**; Must not: the "Merge these projects?" dialog opens.
21. Click **OK** (`AppWindow::refusal-dialog`).
    Expect: the dialog is gone, the overview stays open with the count "2" and the number on the bell still reads 2 (within 1 s).
22. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the overview is gone (within 1 s).
23. Click **Stacking** (`FFDock::mode-switch`).
    Expect: **Stacking** is the selected mode and **Fuse stack** is shown.
## A merge onto a fused project is refused
24. Click **Projects** (`FFTabStrip::projects-button`).
    Expect: the count reads "2" and the first card reads "10 frames · 1 checkpoint" with an "Unsaved" chip (within 1 s).
25. Drag the second card (`FFProjectCard::card-area` 1) to window point 547, 286, onto the first card, and release.
    Expect: a dialog titled "Cannot merge these projects" names "P5140001-5140010"; Must not: a project closes or gains images.
26. Press Escape.
    Expect: the dialog is gone, the overview stays open and the count still reads "2" (within 1 s).
27. Drag the second card (`FFProjectCard::card-area` 1) to window point 547, 286, onto the first card, and release.
    Expect: the dialog titled "Cannot merge these projects" is on screen again.
28. Click **Close dialog**, the close glyph at the top right of the dialog (`AppWindow::refusal-dialog`).
    Expect: the dialog is gone, the overview stays open and the count still reads "2" (within 1 s).
## A card dropped onto itself
29. Drag the first card (`FFProjectCard::card-area` 0) to window point 600, 340, still on the same card, and release.
    Expect: Must not: a dialog opens or the overview closes; the card still reads "10 frames · 1 checkpoint".
## Refused merges leave no notification
30. Click **Notifications** (`FFIconBar::bell`).
    Expect: Must not: a row about merging is listed; the notification center is open with the count 2 in its heading, one row titled "Opened as 2 projects" and one whose title ends in "not aligned" (within 1 s).
