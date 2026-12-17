# Source image presentations
Start: --language en --open fixtures/mantis-512/frames --settings-section appearance --dock-tab images

Use a fresh settings directory. The "Show images as" choices belong to the open Appearance modal. Reopen Settings with the Settings icon in the icon bar (bottom-left); Appearance remains selected. Source instances are numbered in visible order. For each drag, resolve the second visible preview image (`FFImageRow::large-identity`, instance 1) immediately before starting, and drop at its centre. The filename or timestamp below that preview is not the drop target. Use the logical coordinates returned by `get_element_properties` for every drag target: centre = absolutePosition + size / 2. Never multiply these coordinates by the window scale factor or derive them from screenshot pixels. Keep the pointer inside the source viewport. A normal filename click also places the pointer over that source before locating its eye or delete button. A row height is the distance between the tops of two neighbouring rows: the difference of the y in absolutePosition that `get_element_properties` returns for `FFImageRow::area` instances 0 and 1.
## Appearance and Compact
1. Click **Show images as** (`FFMenu::root` 1).
   Expect: Compact, With thumbnails and Large previews appear; With thumbnails is checked.
2. Click **Show images as** (`FFMenu::root` 1) again.
   Expect: Must not: the choice changes; the list closes and "Show images as" still reads With thumbnails.
3. Click **Show images as** (`FFMenu::root` 1).
   Expect: Compact, With thumbnails and Large previews appear; With thumbnails is checked.
4. Click **Compact** (`FFMenuList::option-area` 0).
   Expect: the menu closes and "Show images as" reads Compact.
5. Click **Close settings** (`FFSettingsModal::close`).
   Expect: the modal disappears (a modal drawn see-through is still fading out: shoot again after 2 s); the row height is 26. Read the row height with `get_element_properties` on `FFImageRow::area` instances 0 and 1 (difference of their y), not from the screenshot.
6. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
   Expect: Settings opens on Appearance with Compact selected.
7. Click **Show images as** (`FFMenu::root` 1).
   Expect: the three "Show images as" choices appear.
8. Click **Large previews** (`FFMenuList::option-area` 2).
   Expect: the menu closes and "Show images as" reads Large previews.
9. Click **Close settings** (`FFSettingsModal::close`).
   Expect: the row height is 200 and each row shows a large image that keeps its proportions. Read the row height with `get_element_properties` on `FFImageRow::area` instances 0 and 1 (difference of their y), not from the screenshot.

## Large previews and source actions
10. Click **first visible source filename** (`FFImageRow::large-name-slot`).
    Expect: that source receives a selection marker.
11. Drag **first visible source filename** (`FFImageRow::large-name-slot`) to the centre of the second visible preview image (`FFImageRow::large-identity`, instance 1), using its logical element geometry without scale conversion.
    Expect: the first two source names exchange positions; no drag handle appears.
12. Drag **first visible source image** (`FFImageRow::large-identity`) to the centre of the second visible preview image (`FFImageRow::large-identity`, instance 1), using its logical element geometry without scale conversion.
    Expect: the first two source names return to their order before the filename drag.
13. Hover the timestamp of the first Large preview row (`FFImageRow::large-timestamp-slot` 0).
    Expect: eye and delete icons replace the timestamp of that row (`buttons FFDock::images-panel` lists **Exclude** `FFImageRow::large-exclude-button` and **Remove** `FFImageRow::large-remove-button`); the filename beside them reads "00.tif" and the second row still shows "—" as its timestamp.
14. Click **first visible source filename** (`FFImageRow::large-name-slot`).
    Expect: the first source is selected and eye/delete are visible in its timestamp area.
15. Click **Exclude**, the eye on the first source (`FFImageRow::large-exclude-button`). The buttons exist only while the pointer rests on that row: hover its timestamp area (`FFImageRow::large-timestamp-slot` 0) right before the click, and again if the click finds no element.
    Expect: that source dims without changing the source order or count.
16. Click **second visible source filename** (`FFImageRow::large-name-slot`) (instance 1).
    Expect: the second source is selected with eye/delete visible; the excluded first source stays dimmed.
17. Click **Remove**, the single visible delete button on the hovered second source (`FFImageRow::large-remove-button`, instance 0). Only the hovered row mounts its action buttons: hover its timestamp area (`FFImageRow::large-timestamp-slot` 1) right before the click, and again if the click finds no element; do not use source-row instance 1 for this button.
    Expect: source count decreases by one; no confirmation appears before a first checkpoint.

## Back to With thumbnails
18. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: Settings opens on Appearance with Large previews selected.
19. Click **Show images as** (`FFMenu::root` 1).
    Expect: the three "Show images as" choices appear.
20. Click **With thumbnails** (`FFMenuList::option-area` 1).
    Expect: the menu closes and "Show images as" reads With thumbnails.
21. Click **Close settings** (`FFSettingsModal::close`).
    Expect: rows return to the With thumbnails size, a row height of 57 (read it as in step 5); remaining source order and exclusion state persist.

## Language
22. Click **Settings** (`FFIconBar::settings`, icon bar at the bottom-left).
    Expect: Settings opens on Appearance; the section "Language" with its "Language" field is above "Image list".
23. Click **Language** (`FFMenu::root` 0).
    Expect: System language, English, Deutsch, Français, Español and Italiano appear in this order; System language is checked.
24. Click **Deutsch** (`FFMenuList::option-area` 2).
    Expect: the menu closes, "Language" reads Deutsch and "Takes effect after a restart." shows under the field; Must not: any other text of the window turns German.
25. Click **Language** (`FFMenu::root` 0).
    Expect: the six entries appear; Deutsch is checked.
26. Click **English** (`FFMenuList::option-area` 1).
    Expect: the menu closes, "Language" reads English and "Takes effect after a restart." is gone.
27. Click **Close settings** (`FFSettingsModal::close`).
    Expect: the modal disappears (a modal drawn see-through is still fading out: shoot again after 2 s).

## Language after a restart
28. Click **Settings** (`FFIconBar::settings`).
    Expect: Settings opens on Appearance and "Language" reads English.
29. Click **Language** (`FFAppearanceTab::language-menu`).
    Expect: six entries appear; English is checked.
30. Click **Deutsch** (`FFMenuList::option-area` 2).
    Expect: "Language" reads Deutsch and "Takes effect after a restart." shows under the field.
31. (human only) Close the window, choosing **Quit without saving** if asked, then start it again with only the same settings folder (no `--open` and no `--language`).
    Expect: the dock reads "Kein Projekt geöffnet."; in Settings, Appearance, the language field reads Deutsch with no line about restarting under it.
