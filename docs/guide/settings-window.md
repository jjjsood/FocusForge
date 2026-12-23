# The settings window

The settings window holds the preferences that apply to FocusForge as a
whole, not to one [stack](../glossary.md#stack): the graphics card and memory,
the language and look, the folders FocusForge uses, the shortcuts, support
files for bug reports, and updates.

> **Note:** The **Settings** tab in the dock on the right is a different
> thing: it holds the settings of the open stack. See
> [Stacking settings](stacking.md).

Changes are saved at once; there is no OK button.

## Open and close the window

1. Click **Settings**, the gear at the bottom of the narrow icon bar on the
   left edge of the window.
2. Pick a section in the list on the left: **Performance**, **Appearance**,
   **Storage**, **Input**, **Diagnostics** or **About**.
3. To close it, click **Close settings** (the × in its top-right corner) or
   press Esc.

![The main window with a project open and the settings window in front of it, showing the Performance section with the sections Performance, Appearance, Storage, Shortcuts, Diagnostics and About listed at its left](../assets/manual/settings-window/settings-window.png)

*The settings window in front of the main window.*

While it is open, the main window does not react to clicks or shortcuts. A
fuse that is already running keeps running.

To start FocusForge with a section already open, see
[Open and fuse](open-and-fuse.md).

## Performance

**Performance** sets how FocusForge uses your computer while it fuses.

![The Performance section: under Processing the Use graphics card switch is on and the Last run used row is empty; under Memory limits the Memory (RAM) row shows a number with the unit GiB and the VRAM row shows "Not known yet"](../assets/manual/settings-window/settings-performance.png)

*Performance before the first fuse. The memory number depends on your computer.*

| Setting | What it does |
| --- | --- |
| **Use graphics card** | Lets the graphics card do the fusing where it can. On by default. |
| **Last run used** | Says what the last fuse ran on. Empty until a fuse has run. |
| **Memory (RAM)** | The most of the computer's memory a fuse may use. |
| **VRAM** | The most of the graphics card's memory a fuse may use. Reads "Not known yet" until FocusForge has used the card. |

### Use the graphics card

The result is the same with or without the graphics card; the card is usually
faster. Switch **Use graphics card** off if the graphics driver misbehaves or
the card is busy with other work. The switch applies from the next fuse. It
does not change how the window itself is drawn (see
[Machines without a GPU](../getting-started.md#machines-without-a-gpu)).

**Last run used** reads one of these:

| Last run used | Meaning |
| --- | --- |
| "Graphics card", often with the card's name | The card did the work. |
| "Processor (graphics card off)" | You switched the card off. |
| "Processor (faster than the graphics card here)" | FocusForge found the processor faster for this work. Nothing to do. |
| "Processor (graphics card stopped responding)" | The card failed during a fuse. Restart FocusForge to use it again. |
| "Processor (no graphics card found)" | There is no usable card. |
| "Processor" | The processor did the work. |

If no usable card is found, the switch cannot be changed and **VRAM** reads
"Unavailable".

### Limit the memory a fuse may use

FocusForge decides by itself how much memory a fuse may use, and each row
shows that amount. Set a lower one if you want to keep memory free for other
programs. A limit can only lower the amount. It can make a fuse slower but
does not change the result.

- A **Memory (RAM)** limit counts from the next fuse, and in an open editor at
  once. If it is too small for the project's frames, a "Memory limit too
  small" notification says so. A fuse of large TIFF frames can still take more
  than the limit; see
  [How much free RAM a stack needs](../free-ram.md#the-host-memory-limit).
- A **VRAM** limit that you change after FocusForge has used the card counts
  from the next start, and the line "Applies after restart." says so.

On the command line the same limits are `--max-host-memory <SIZE>` and
`--max-vram <SIZE>` of `stack` and `align`; see the
[command-line reference](../reference/cli.md).

### Set a limit

1. Click the number in the row and type a whole number.
2. Pick **MiB** or **GiB** beside it.
3. Press Return, or click somewhere else in the window.

To remove a limit, empty the number and press Return. The row then shows
FocusForge's own amount again.

![The Performance section after 99999 was entered in the Memory (RAM) row: the row shows FocusForge's own amount again, and a red line under it reads "Max <size> possible."](../assets/manual/settings-window/settings-cap-over-maximum.png)

*A number above what the computer has: no limit is stored, and the line names the largest value.*

## Appearance

![The Appearance section with the Language, Image list and Motion groups and the "Show images as" menu open](../assets/manual/settings-window/settings-appearance.png)

*Appearance, with the "Show images as" menu open.*

- **Language**: **System language** (the default), English, Deutsch,
  Français, Español or Italiano. The line "Takes effect after a restart."
  appears when you change it. The command line stays in English.
- **Show images as**: how the [Images panel](images-panel.md) lists the frames:
  **Compact** (names only), **With thumbnails** (default) or
  **Large previews**.
- **Reduce motion**: makes every animation and fade instant.

## Storage

**Storage** shows the folders FocusForge uses, lets you move them and lets you
free disk space.

![The Storage section: under Locations the rows Settings folder, Log folder, Crash report folder and Working folder, each with a path and a folder button; under Cache a Clear cache button](../assets/manual/settings-window/settings-storage.png)

*Storage. Your paths depend on your computer.*

| Folder | What is in it |
| --- | --- |
| **Settings folder** | Your preferences, shortcuts, recent projects and rig profiles (see [The settings file](../settings-file.md)). |
| **Log folder** | A record of what FocusForge does. [Support files](diagnostics.md) include it. |
| **Crash report folder** | Written when FocusForge closes unexpectedly. |
| **Working folder** | Temporary files while you work, including developed frames and results you have not saved. It needs plenty of free space. |

### Change a folder

1. Type the full path in the row, or click the folder button beside it, and
   press Return.
2. Answer the question. For the working, log and crash report folders you
   choose whether the old files stay (**Keep old files**, **Keep old logs**,
   **Keep old reports**) or are deleted (**Delete old files**, **Delete old
   logs**, **Delete old reports**). For the settings folder you click
   **Move settings**, or, if the new folder already holds settings,
   **Use its settings** or **Keep my settings**.
3. Restart FocusForge. The new folder is used from then on, and nothing is
   moved or deleted before. Until you restart, the line under the row says
   what will happen, and its **Undo** link takes the change back.

Deleting old crash reports also deletes reports you have not sent. A new
working folder starts without stored results, so the next fuse of a stack
takes longer once.

If FocusForge cannot use a chosen folder, the line under the row says why:
"Type the full path of a folder.", "FocusForge cannot write to this folder."
or "This folder is inside the current working folder. Pick one outside it."

If a folder is missing or unusable when FocusForge starts (an unplugged drive,
for example), a notification such as "Working folder not available" or
"Settings not found" says what FocusForge does instead. Connect the drive and
restart, or click **Change folder** in the notification. With "Settings not
found", FocusForge runs on default settings and saves no changes until the
folder is back.

### Free disk space used by earlier runs

FocusForge stores some results of a fuse so that fusing the same frames again
is faster. To delete them, click **Clear cache**. Your
[projects](../glossary.md#project), [checkpoints](../glossary.md#checkpoint)
and exported images are not affected. The line under the button then reads
"Cache cleared.". While a fuse is running the button cannot be used
("Not while fusing.").

The command-line equivalent is:

```
focusforge-cli cache clear
```

See [Batch runs from the command line](../reference/batch-runs.md#the-stage-cache).

## Shortcuts

The **Input** section starts with the **Trackpad gestures (Beta)** switch, on
by default. With it on, a two-finger scroll over an image pans it and a pinch
zooms it, on a macOS trackpad, a Windows precision touchpad or under Linux X11.
Switched off, a two-finger scroll acts as the mouse wheel.

Below the switch, **Shortcuts** lists the keys and mouse gestures, grouped under **General**
(both modes), **Stacking**, **Editor** and **Live**. The list scrolls.

![The shortcut list: the line "Default shortcuts." above the General group, with rows such as New project, Open project, Zoom and Show source frame, their keys, and a lock on the rows that cannot be changed](../assets/manual/settings-window/settings-input-map.png)

*The top of the Shortcuts list.*

The line at the top reads "Default shortcuts." or, once your settings have
been read, how many shortcuts differ from the defaults ("1 shortcut
changed.").

### Change a shortcut

1. Click the row. It reads "Press a key…". Rows with a lock cannot be
   changed: the project shortcuts, Esc and the mouse gestures.
2. Press the new key, with Ctrl, Shift or Alt if you like. The row shows the
   old and the new keys.
3. Click **Apply** to keep the change, or **Cancel** (or press Esc) to drop it.

The new key works at once. A key that cannot be used is refused with a red
line under the row: "Space can't be used as a shortcut.", "That key can't be
used as a shortcut.", or the name of the action that already has the key
("… is used by …."). Give that action another key first.

To change what a mouse gesture does, edit the settings file; see
[Change what a mouse gesture does](../settings-file.md#change-what-a-mouse-gesture-does).

### Default shortcuts

| Keys | Action |
| --- | --- |
| **General** | |
| Ctrl + N | New project |
| Ctrl + O | Open project |
| Ctrl + S | Save project |
| Ctrl + W | Close project |
| Esc | Close panel |
| Mouse wheel | Zoom |
| Ctrl + wheel | Step through frames |
| Middle-button drag, or Space + drag | Pan |
| Alt + click | Show source frame |
| O | Overlay on or off |
| Shift + O | Next overlay mode |
| **Stacking** | |
| Shift + wheel | Pan sideways |
| **Editor** | |
| Shift + wheel | Brush size |
| Ctrl + Z | Undo |
| Ctrl + Shift + Z | Redo |
| 1, 2, 3, 4 | Brush mode Normal, Lighten, Darken, Detail |
| P | Brush preview |
| **Live** | |
| Left, Right | Jog the rail back, forward |
| Shift + Left, Shift + Right | Jog the rail in fine steps |
| F8 | Stop motion |

On macOS, Ctrl is the Command key (⌘). Painting with the left mouse button in
the editor is not listed in the window. In lists and menus, Up and Down move
the selection; on a slider, Left and Right move it one step.

## Diagnostics

**Diagnostics** packs FocusForge's log, any crash reports and a short
description of your computer into one ZIP file, the support file, for a bug
report. Nothing is sent anywhere.

![The Diagnostics section: a list of the files that go into the support file with their sizes, the Include crash memory dumps switch off, the Save to field and the Create support file button](../assets/manual/settings-window/settings-diagnostics.png)

*Diagnostics, ready to create a support file.*

To make one, click **Create support file**. The steps and what the file holds
are in [Diagnostics and crash reports](diagnostics.md).

## About

**About** shows the version (quote it in a bug report), the licence
(GPL-3.0-only, with the warranty and copyright notice) and a **Source** link
to the program's code.

![The About section with the version and licence, the switch Check for updates at start, the Check now button, the notice and the source link](../assets/manual/settings-window/settings-about.png)

*About. The version depends on the build you installed.*

### Updates

FocusForge can tell you when a newer release exists. It never downloads or
installs anything.

- **Check for updates at start** (on by default): a newer release raises the
  notification "FocusForge `<version>` is available" with the link
  **Open download page**. Switch it off and FocusForge makes no request at
  start.
- **Check now** asks at once. It answers "FocusForge is up to date.",
  "FocusForge `<version>` is available." with **Open download page** and
  **Skip this version**, or "Couldn't check for updates: …".
- **Skip this version** stops the start-up notification for that release.
  A later release is announced again.

![The About section after Check now found a newer release: the line "FocusForge 0.4.0 is available.", the link Open download page and the button Skip this version](../assets/manual/settings-window/settings-about-newer.png)

*The result of **Check now** for a newer release.*

The request carries only the program's name and version. On the command line
the same check is:

```
focusforge-cli check-update
```

See the [command-line reference](../reference/cli.md#check-update).
