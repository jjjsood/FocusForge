# Choose the overlay over the Composite: Depth and Focus Peaking, by button and by key
Start: --language en --open fixtures/mantis-64/frames --open fixtures/mantis-512/frames --slow-run 1 --slow-run-seconds 600

The overlay controls sit at the right of the bottom bar, before the zoom controls: the mode button (`FFBottomBar::overlay-selector`), which reads the chosen mode, the overlay switch (`FFToggle::area` 0) and the opacity slider (`FFSlider::drag-area` 0). `buttons AppWindow::bottom-bar` lists the mode button under its mode name, disabled while it cannot be used. Use a fresh settings folder.

## Before a fuse
1. Click the first tab (`FFTab::area` 0).
   Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded", the right pane shows the card "Not fused yet", and the bottom bar shows a greyed mode button reading "Depth", the overlay switch off and dimmed and the greyed slider reading "65%"; `buttons AppWindow::bottom-bar` lists "Depth" as disabled, and no visible word "Overlay" stands beside the switch (the switch's own entry in `buttons` is named "Overlay").
2. Click the greyed mode button (`FFBottomBar::overlay-selector`).
   Expect: Must not: a list opens above the button; no line "Focus Peaking" shows anywhere and the button still reads "Depth".
3. Click the Composite pane (`FFCanvas::pane-right`).
   Expect: the right pane still shows the card "Not fused yet" and the mode button still reads "Depth".
4. Press o.
   Expect: Must not: the overlay switch turns on; it stays off and dimmed.
5. Press Shift+o.
   Expect: Must not: the mode button reads "Focus Peaking"; it still reads "Depth", greyed.
## A held fuse
6. Click **Fuse stack** (`FFToolbar::fuse-button`); this is the first run of the launch, which `--slow-run 1` holds for up to 600 s.
   Expect: (within 60 s) the bottom bar status reads "Fusing" with "0%" beside it and the right pane shows the card "Fusing" and nothing else: no small card "Sharpness" with the words "blurred" and "sharp".
7. Click **Cancel** (`FFToolbar::cancel-button`).
   Expect: (within 30 s) the toolbar shows **Fuse stack** again and the right pane shows the card "Not fused yet".
## Fuse and keep
8. Click **Fuse stack** (`FFToolbar::fuse-button`).
   Expect: (within 60 s) a dialog titled "Keep this fused result?" shows two buttons, "Discard" and "Keep".
9. (human only) Watch the right pane in the first seconds after the click of step 8, while the result grows with a grid on the parts not fused yet.
   Expect: no card "Sharpness" shows over the growing result at any moment.
10. Click **Keep** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone and the bottom bar status reads "fused" followed by a time (within 1 s).
11. Click **Stacking** (`FFDock::mode-switch`).
    Expect: the right pane is labelled "Composite" and shows a filled image; the mode button reads "Depth" at full strength and the overlay switch is off; `buttons AppWindow::bottom-bar` lists "Depth" as enabled.
## Choose a mode from the list
12. Click the overlay switch (`FFToggle::area` 0), then, before looking at the result, hover the bottom bar status (`FFBottomBar::status-text`) so that the pointer and its tooltip leave the switch and the slider.
    Expect: the switch is on, the slider reads "65%" at full strength and the mode button still reads "Depth".
13. Click the mode button reading "Depth" (`FFBottomBar::overlay-selector`).
    Expect: (within 1 s) a list opens above the button with two lines, "Depth" marked as the chosen one and "Focus Peaking".
14. Click **Focus Peaking** (`FFMenuList::option-area` 1).
    Expect: the list is gone, the mode button reads "Focus Peaking" and the overlay switch is still on.
15. (human only) Compare the two panes.
    Expect: an orange tint lies on the sharper parts of the Composite, blurred areas keep their own colours, no legend shows and the frame pane on the left has no tint.
16. Click the Composite pane (`FFCanvas::pane-right`).
    Expect: the mode button still reads "Focus Peaking" and the overlay switch is still on.
17. Click the mode button reading "Focus Peaking" (`FFBottomBar::overlay-selector`).
    Expect: (within 1 s) the list is open with "Focus Peaking" marked as the chosen line.
18. Press Escape.
    Expect: Must not: the mode changes; the list is gone (within 1 s) and the button still reads "Focus Peaking".
19. Click the mode button reading "Focus Peaking" (`FFBottomBar::overlay-selector`).
    Expect: (within 1 s) the list is open with the lines "Depth" and "Focus Peaking".
20. Click **Depth** (`FFMenuList::option-area` 0).
    Expect: the list is gone, the mode button reads "Depth" and the overlay switch is still on.
## Keys
21. Click the Composite pane (`FFCanvas::pane-right`).
    Expect: the mode button reads "Depth" and no list is open.
22. Press o.
    Expect: the overlay switch is off, the slider is greyed and the mode button still reads "Depth".
23. Press o.
    Expect: the overlay switch is on and the slider is at full strength.
24. Press Shift+o.
    Expect: the mode button reads "Focus Peaking" and the overlay switch is still on.
25. Press Shift+o.
    Expect: the mode button reads "Depth" and the overlay switch is still on.
26. Press Shift+o.
    Expect: the mode button reads "Focus Peaking".
## Opacity and switch
27. Drag the overlay slider (`FFSlider::drag-area` 0) to window point 940,738, near the track's right end, then, before looking at the result, hover the bottom bar status (`FFBottomBar::status-text`) so that the pointer and its tooltip leave the slider.
    Expect: the percentage beside the slider reads a value above 65%.
28. Click the overlay switch (`FFToggle::area` 0), then, before looking at the result, hover the bottom bar status (`FFBottomBar::status-text`) so that the pointer and its tooltip leave the switch and the slider.
    Expect: the switch is off, the slider is greyed and the mode button still reads "Focus Peaking".
## One mode for the whole window
29. Click the second tab (`FFTab::area` 1).
    Expect: the dock header reads "Frames" with the count "8" and the note "0 excluded" and the mode button reads "Focus Peaking", greyed; `buttons AppWindow::bottom-bar` lists "Focus Peaking" as disabled.
30. Click the first tab (`FFTab::area` 0).
    Expect: the dock header reads "Frames" with the count "3" and the note "0 excluded" and the mode button reads "Focus Peaking" at full strength; `buttons AppWindow::bottom-bar` lists "Focus Peaking" as enabled.
## Appearance and a restart
31. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: (within 1 s) the "Settings" window is open.
32. Click **Appearance** (`FFNavRailEntry::area` 1).
    Expect: Must not: a row "Show sharpness while fusing" shows; the rows "Show images as" and "Reduce motion" are shown (within 1 s).
33. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the "Settings" window is gone and the mode button still reads "Focus Peaking" (within 1 s).
34. (human only) Close the window and start it again with the same `Start:` arguments, settings folder and save folder; answer **Quit without saving** if the window asks.
    Expect: the mode button in the bottom bar reads "Depth", greyed.
