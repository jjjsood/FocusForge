# Fuse a stack for the first time: fused at launch, discard, refusals, keep, fuse again, fuse with alignment off, quit
Start: --language en --fuse fixtures/mantis-512
## The launch fuses with no click
1. Hover the project tab (`FFTab::area` 0) and click nothing until the run has finished.
   Expect: (within 90 s) a dialog titled "Keep this fused result?" shows two buttons, "Discard" and "Keep", and its text contains "could not be aligned"; the tab strip shows exactly one tab, titled "mantis-512", with an "Unsaved" marker.
2. Click **Close** (`FFTabStrip::window-close`).
   Expect: Must not: the window closes without asking; a dialog titled "Quit without saving?" shows the text "1 project has unsaved work."
3. Click **Cancel** (`AppWindow::close-guard`).
   Expect: the quit question is gone, the window is still open and the dialog "Keep this fused result?" with "Discard" and "Keep" is shown.
4. Click **Fuse stack** (`FFToolbar::fuse-button`) while the dialog is open.
   Expect: Must not: a second dialog appears or the first one closes; exactly one "Keep this fused result?" dialog with "Discard" and "Keep" is still shown.
## Discard, and what stays unavailable
5. Click **Discard** (`AppWindow::divergence-warning`).
   Expect: the dialog is gone and the bottom bar shows no status text.
6. Click **Stacking** (`FFDock::mode-switch`).
   Expect: Must not: the Checkpoints list holds a row; it shows the line "None yet — fuse a stack" and the right pane shows a card titled "Not fused yet" with the line "Press Fuse stack."
7. Click **Images** (`FFDock::dock-tabs`).
   Expect: the bottom bar shows no status text, and the toolbar shows a **Fuse stack** button (read with `buttons AppWindow::toolbar`) and no **Pause** or **Cancel** button.
8. Click **Export image** (`FFCheckpointPanel::checkpoint-export`).
   Expect: Must not: an "Export image" dialog opens; **Export image** is greyed out (read with `buttons FFDock::checkpoint-panel`: the line for `FFCheckpointPanel::checkpoint-export` starts with `x`).
9. Click the **Overlay** toggle (`FFBottomBar::overlay-toggle`).
   Expect: Must not: the overlay turns on; the toggle stays off (`checked=false`).
## Fuse again and keep
10. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 60 s) the dialog "Keep this fused result?" with "Discard" and "Keep" is shown again.
11. Click **Keep** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone and the bottom bar status reads "fused" followed by a time (for example "fused 16:34").
12. Click **Stacking** (`FFDock::mode-switch`).
    Expect: the right pane shows a filled composite without the card "Not fused yet"; the Checkpoints list holds one row and the line "None yet — fuse a stack" is gone.
13. Click the **Overlay** toggle (`FFBottomBar::overlay-toggle`).
    Expect: the toggle is on.
## A second discard
14. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 60 s) the dialog "Keep this fused result?" with "Discard" and "Keep" is shown.
15. Click **Discard** (`AppWindow::divergence-warning`).
    Expect: the dialog is gone.
16. Click **Stacking** (`FFDock::mode-switch`).
    Expect: Must not: the Checkpoints list holds a second row; it still holds exactly one row.
## Alignment off: the result is kept with no question
17. Click **Settings** (`FFDock::dock-tabs`).
    Expect: the Settings dock lists the headings "Prepare", "Fuse" and "Align" (Finish sits below the fold), and the **Enabled** switch under Align is on.
18. Click the **Enabled** switch under Align (`FFToggle::area` 0).
    Expect: the switch is off and the Align "Method" label and field are drawn greyed out.
19. Click **Fuse stack** (`FFToolbar::fuse-button`).
    Expect: (within 60 s) the bottom bar status reads "fused" followed by a time, and no dialog titled "Keep this fused result?" is on screen.
20. Click **Stacking** (`FFDock::mode-switch`).
    Expect: the Checkpoints list holds two rows.
## Quit with unsaved work
21. Click **Close** (`FFTabStrip::window-close`).
    Expect: a dialog titled "Quit without saving?" appears with the text "1 project has unsaved work."
22. Click **Quit without saving** (`AppWindow::close-guard`).
    Expect: the window closes, so the next screenshot attempt finds no window.
23. (human only) Look into the folder `fixtures/mantis-512` after the window has closed.
    Expect: it holds only `README.md`, `reference.tif`, the folder `frames` with 8 TIFF files and the folder `golden` with 2 TIFF files; no `.ffp` file or other new file is there.
