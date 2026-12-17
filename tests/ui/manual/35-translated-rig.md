# The rig, its dialogs and the live settings in the pseudo-language
Start: --language qps --simulated-devices several --capture-config-dir .scratch/ui/walk-rigs

Needs a build with the `capture-simulator` feature. Delete `.scratch/ui/walk-rigs` first: the folder must hold no rig profile.

The language `qps` shows every translated text with accented letters and a tail of `~`: "Fit" reads "Fíţ ~". A text in plain English letters is a failure unless it is listed here or in the step. Plain at any step: numbers, times, units, file and folder paths, device paths and their detail lines, the profile name "bench", the rail names "Simulator", "WeMacro", "GRBL", "External driver", and the names of rig and timing settings ("Backlash prerun", "Coarse step", "Fine step", "Source frames", "Port", "Baud rate", "Axis", "Shutter output", "Shutter pulse", "Wait before shot (s)", "Wait after shot (s)", "Max wait for frame (s)", "Re-shoot passes"). The characters `{}` or `{n}` anywhere on screen are a failure. A button label must end inside its button, and no text may be cut off.

No step here starts a capture: the output folder starts in your pictures folder.

## Live stack and a new rig profile
1. Click **Ţáķé ļívé šţáçķ** (`FFEmptyState::live-stack`; English "Take live stack").
   Expect: a tab "Ĺívé šţáçķ ~~~", the greyed button "Šţáŕţ çápţúŕé ~~~~", the rig name "Ñó ŕíĝ ~~" and a bar over the canvas with "Báçķ ~~" and "Fóŕŵáŕď ~~~".
2. Click **the rig name** (`FFRigHeader::name`).
   Expect: a menu shows greyed "Ţéšţ çóññéçţíóñ… ~~~~ ~" and "Éďíţ pŕófíļé… ~~~~", and enabled "Ñéŵ pŕófíļé… ~~~~".
3. Click **Ñéŵ pŕófíļé… ~~~~** (`FFDock::rig-header`; English "New profile…").
   Expect: a sheet shows "Ŕíĝ ~", "Ñéŵ pŕófíļé ~~~~", the columns "Ŕáíļ ~~", "Ţŕíĝĝéŕ ~~~", "Fŕáméš ~~", the line "Pŕófíļé ñámé íš míššíñĝ ~~~~ ~~~" and a greyed "Šávé ~~".
4. Click **Ŕáíļ ~~** (`AppWindow::rig-overlay`; the rail list).
   Expect: a list shows "Simulator", "WeMacro", "GRBL" and "External driver".
5. Click **GRBL** (`FFMenuList::option-area` 2).
   Expect: accented "Móvéméñţ ~~~", "Šéáŕçĥ ďévíçéš ~~~~ ~" and "Áďď šéţţíñĝ ~~~~" show. Plain here: the red line starting "required:" and "None", "Coolant", "Spindle". Those three words must each be readable, not running into one another.
6. Click **Šéáŕçĥ ďévíçéš ~~~~ ~** (`AppWindow::rig-overlay`; English "Search devices").
   Expect: a dialog "Çĥóóšé á ďévíçé ~~~~ ~" lists /dev/ttyUSB0 and /dev/ttyUSB1 and has the buttons "Çáñçéļ ~~" and "Çĥóóšé ~~".
7. Click **Çáñçéļ ~~** (`AppWindow::device-choice`; English "Cancel").
   Expect: the dialog is gone and the sheet still shows. Must not: the Port field holds a device.
8. Click **Ŕáíļ ~~** (`AppWindow::rig-overlay`).
   Expect: the list with the four rail names shows.
9. Click **Simulator** (`FFMenuList::option-area` 0).
   Expect: a field "Source frames" shows and the second and third column read "Fŕóm ţĥé ŕáíļ ~~~~".
10. Type **bench** into the profile name field (`FFTextField::input` 0).
    Expect: the name field reads "bench".
11. Type **fixtures/mantis-64/frames** into the Source frames field (`FFField::input` 3).
    Expect: "Šávé ~~" is enabled and the line "Pŕófíļé ñámé íš míššíñĝ" is gone.
12. Click **Šávé ~~** (`AppWindow::rig-overlay`; English "Save").
    Expect: the sheet is gone; the rig reads "bench", "Ñóţ çóññéçţéď ~~~~", with the button "Çóññéçţ ~~~". Must not: a rig menu opens by itself.

## Connection test
13. Click **the rig name** (`FFRigHeader::name`); leave it if the menu already shows.
    Expect: the menu shows "Pŕófíļéš ~~~", "bench" with a check mark, and enabled "Ţéšţ çóññéçţíóñ… ~~~~ ~".
14. Click **Ţéšţ çóññéçţíóñ… ~~~~ ~** (`FFDock::rig-header`; English "Test connection…").
    Expect: (within 30 s) a dialog "Çóññéçţíóñ ţéšţ ~~~~ ~" lists "Ŕáíļ íñfó ~~~", "Móvé ~~", "Póšíţíóñ çĥéçķ ~~~~ ~", "Ţŕíĝĝéŕ ~~~", "Fŕámé ~~" with "Fŕámé áŕŕívéď ~~~~", "Ŕéţúŕñ ~~", all ticked, and "Ŕéšúļţ ~~ Páššéď ~~".
15. Click **Çļóšé ~~** (`AppWindow::connection-test`; English "Close").
    Expect: the dialog is gone; the position reads "−10.000 mm", the button reads "Ďíšçóññéçţ ~~~" and the box "Ñéxţ ŕúñ ~~~" shows "Ŕáñĝé ~~", "Šţép ~~" and "3 páššéš ~~~".

## Jog bar
16. Click **Báçķ ~~** (`FFJogBar::bar`; English "Back").
    Expect: Must not: the position changes from "−10.000 mm". A red line at the bottom starts "Ĵóĝ báçķ:", names "−10.100 mm" and shows whole, ending in `~`, not in "…" or "...".
17. Click **Fíñé 2 µm ~~~** (`FFJogBar::bar`).
    Expect: that segment is selected.
18. Click **Fóŕŵáŕď ~~~** (`FFJogBar::bar`; English "Forward").
    Expect: the position reads "−9.998 mm" and the red line is gone.

## Live settings and their refusals
19. Click **Šéţţíñĝš ~~~** (`FFDock::dock-tabs`; English "Settings").
    Expect: the headings "Ŕáñĝé ~~", "Ţímíñĝ ~~", "Óúţpúţ ~~", the labels "Šţáŕţ (mm) ~~~", "Éñď (mm) ~~~", "Šţép (µm) ~~~" and the button "Fíñď ŕáñĝé ~~~".
20. Type **abc** into Start and press Return (`FFField::input` 0).
    Expect: the field is marked red, the rig panel reads "Šţáŕţ íš ñóţ váļíď ~~~~ ~~" and "Šţáŕţ çápţúŕé ~~~~" stays greyed.
21. Click into Start (`FFField::input` 0), press Backspace three times and type **-9**.
    Expect: Start reads "-9".
22. Type **-8.8** into End (`FFField::input` 1).
    Expect: End reads "-8.8".
23. Type **100** into Step and press Return (`FFField::input` 2).
    Expect: the bottom left reads "Ŕéáďý ~~", the rig panel "Fŕáméš ~~ 3", "≈ 3 s" and "0.200 mm", and "Šţáŕţ çápţúŕé ~~~~" is enabled.
24. Click **the jog mode list** (`FFJogBar::mode-field`).
    Expect: a list shows "Šéţ ~" with a check mark and "Ĝó ţó ~~".
25. Click **the jog mode list** (`FFJogBar::mode-field`).
    Expect: the list is gone.
26. Click **Fíñď ŕáñĝé ~~~** (`AppWindow::dock`; English "Find range").
    Expect: a card "Fíñď ŕáñĝé ~~~" shows "Fŕóm (mm) ~~~" with -9, "Ţó (mm) ~~~" with -8.8, an empty "Šţép (µm) ~~~" and a greyed "Šéáŕçĥ ~~".
27. Type **100** into the card's Step (`FFField::input` 5).
    Expect: "Šéáŕçĥ ~~" is enabled.
28. Click **Šéáŕçĥ ~~** (`AppWindow::dock`; English "Search").
    Expect: (within 30 s) the card reads "Šéáŕçĥíñĝ 3 óf 3 ~~~~ ~" and a red line "Ñó šúƀĵéçţ fóúñď ƀéţŵééñ Fŕóm áñď Ţó." with its `~` tail.
29. Click **Çļóšé Fíñď ŕáñĝé ~~~~ ~** (`AppWindow::dock`; English "Close Find range").
    Expect: the card is gone and "Šţáŕţ çápţúŕé ~~~~" is enabled.

## Editing the profile
30. Click **the rig name** (`FFRigHeader::name`).
    Expect: the menu shows "bench" and "Éďíţ pŕófíļé… ~~~~".
31. Click **Éďíţ pŕófíļé… ~~~~** (`FFDock::rig-header`; English "Edit profile…").
    Expect: a sheet "Éďíţ pŕófíļé ~~~~" shows with the name "bench"; the whole label "Ţéšţ çóññéçţíóñ ~~~~ ~" lies inside its button's outline.
32. Click into the name field (`FFTextField::input` 0) and press Backspace five times.
    Expect: the name is empty, "Šávé ~~" is greyed and "Pŕófíļé ñámé íš míššíñĝ ~~~~ ~~~" shows at the bottom.
33. Hover **the rig sheet** (`AppWindow::rig-overlay`).
    Expect: the red line under the empty name field is accented like every other text, not plain English.
34. Click **Çáñçéļ ~~** (`AppWindow::rig-overlay`; English "Cancel").
    Expect: the sheet is gone and the rig still reads "bench". Must not: the profile loses its name.
