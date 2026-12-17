# A capture and an empty device search in the pseudo-language
Start: --language qps --simulated-devices none --capture-config-dir .scratch/ui/walk-rigs

Needs a build with the `capture-simulator` feature, and the profile "bench" saved by journey 35. Accented letters and a `~` tail mark a translated text; numbers, file names, paths, setting names and the run's own report line ("no focus gaps") stay plain.

## Device search with nothing to find
1. (human only) Take live stack, open the rig name's menu, choose New profile, choose the rail GRBL and press Search devices.
   Expect: every line of the answer is accented; no device is listed.
2. (human only) Close what opened and press Cancel on the sheet.
   Expect: the sheet is gone.

## A short capture, paused once
3. (human only) Choose "bench" in the rig menu, press Connect, open the Settings tab and replace the whole Output folder text with `.scratch/ui/walk-capture`.
   Expect: the field reads that folder. Must not: any part of your pictures folder stays in it.
4. (human only) Set Start -9, End -8.8, Step 100 and Wait before shot 10, with Re-shoot passes at 1 or more, then press Start capture.
   Expect: the buttons "Páúšé ~~" and "Šţóp ~~" show, the bottom reads "Çápţúŕíñĝ ~~~" and "Šĥóţ 0 óf 3 ~~~", and the tab counts "0 / 3".
5. (human only) Press Pause and wait for the running shot to end.
   Expect: "Ŕéšúmé ~~" shows and the bottom reads "Páúšéď ~~".
6. (human only) Press Resume and wait for the last shot.
   Expect: (within 60 s) "Šţáŕţ çápţúŕé ~~~~" is back and the bottom reads "Ŕéáďý ~~".
7. (human only) Open the Images tab.
   Expect: a card "Ļášţ ŕúñ ~~~" with "3 šĥóţš ďóñé ~~~~", above "Fŕáméš ~~ 3" and three rows named frame-….tif.
8. (human only) Open the notifications.
   Expect: every text of the panel is accented.
