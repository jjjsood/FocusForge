# Overlays
Reach: open a folder (`--open`), press **Fuse stack**, answer **Keep**; the overlay controls are at the right of the bottom bar, in the stacking view and the editor. The overlay is drawn over the Composite pane.
Sub-features: the mode button and its list (Depth, Focus Peaking), the overlay switch, the opacity slider, the keys `o` (overlay on or off) and `Shift+o` (next mode), Escape closing the open list, all of them inert until the active tab holds a finished fuse, one mode for every tab, Depth again after a restart.
Ids: `FFBottomBar::overlay-selector` (the mode button), `FFMenuList::option-area` 0 "Depth" and 1 "Focus Peaking" in its list, `FFBottomBar::overlay-toggle` (the same element as `FFToggle::area` 0), `FFBottomBar::overlay-slider` (its drag area is `FFSlider::drag-area` 0), `FFCanvas::pane-right` (click it before a key), `AppWindow::bottom-bar` (for `buttons`).
Gotchas:
- `buttons AppWindow::bottom-bar` lists the mode button under its mode name; while the overlay cannot be used it is greyed, listed as disabled and a click on it opens nothing.
- `FFMenuList::option-area` 0 and 1 are the mode list's lines only while it is open and no other menu is.
- The keys reach the window only after a click on a pane, and not while a dialog or the Settings window is open.
- The mode is one per window and lasts for the session: it holds across tabs and is Depth again after a restart. Choosing a mode never turns the overlay on.
- Human only: colours and the look of both modes over the Composite (journey 28 step 15), and the restart (journey 28 step 34).
Guides: 28-overlay-selector.md, 07-navigation.md
Book: guide/gui.md#the-bottom-bar
Sources: crates/ui/ui/shell/bottom_bar.slint, crates/gui/src/canvas.rs, crates/gui/src/gpu_canvas.rs, crates/gui/src/input_map.rs
