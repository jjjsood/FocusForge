# Opening and fusing in detail

[Your first stack](first-stack.md) shows the short way from a folder of
frames to a finished image. This chapter holds everything that page leaves
out: which frames FocusForge reads, every way to open a stack, folders with
several stacks, camera RAW frames, every message FocusForge can show when a
folder or project will not open, and how to follow, pause, queue or retry a
fuse.

## Which frames FocusForge reads

- **The frames of one [stack](../glossary.md#stack)**: the photographs you
  shot at different focus distances, all of the same scene. FocusForge reads
  **TIFF** files (`.tif`, `.tiff`; 8-bit or 16-bit), **JPEG** files (`.jpg`,
  `.jpeg`) and **camera RAW** files (`.dng`, `.cr2`, `.cr3`, `.nef`, `.arw`,
  `.raf`, `.orf`, `.rw2` and many more). Frames are read upright: a frame
  stored sideways, as many cameras do, is turned by its orientation tag.
- **One folder per stack** is the easiest way to work. A folder that holds
  several stacks is fine too; FocusForge asks how to split it (see
  [A folder with several stacks](#a-folder-with-several-stacks)).
- **Two or more frames.** A single frame has nothing to combine with, so
  **Fuse stack** stays greyed out. One TIFF, JPEG or camera RAW file still
  opens, as a one-frame project (see
  [Camera RAW, JPEG and compressed TIFF](#camera-raw-jpeg-and-compressed-tiff)).

FocusForge never changes or moves your frames. Everything it makes is kept
in the window until you save it as a [project](../glossary.md#project) file.

## Ways to open a stack

There are several ways to open a stack. All of them end the same way: one
new tab per stack.

### From the start page

When no project is open, the window shows a start page with one button:

![The start page: the FocusForge wordmark above a card titled "No project open", the text "Open the frames of a stack, or drop a folder.", an orange Open… button, a Take live stack button and the caption "Drop a folder or stack".](../assets/manual/first-stack/empty-window.png)

*The start page, shown whenever no project is open or the **+** tab is selected.*

1. Click **Open…**. Your system's file chooser opens, titled "Open images".
2. Go to the folder with your frames and select all of them (usually
   `Ctrl+A`, or `Cmd+A` on a Mac). The chooser can show TIFF frames, JPEG
   frames or camera RAW files.
3. Confirm. The frames open in a new tab, sorted by file name.

**Open…** opens exactly the files you picked, and nothing else from their
folder. Pick files of one kind from one folder: a choice that mixes kinds or
folders is refused (see
[When a folder or project will not open](#when-a-folder-or-project-will-not-open)).

### Drop a folder or frames onto the window

Drag a folder, or a set of frames, from your file manager onto the start
page. A folder is read the same way as with **New project** below, so a
folder with several stacks asks how to split it. The caption under **Open…**
reads "Drop a folder or stack"; where your system cannot deliver drops to
the window, it reads "Drag and drop doesn't work here. Use Open." instead.

> **Note:** Dropping onto a tab that already holds a project does not open a
> second project: it adds the dropped frames to that tab's stack (see
> [The Images panel](images-panel.md)). To open a new project while other
> tabs are open, click the **+** tab first and drop onto its start page. A
> dropped project file (`.ffp`) always opens as its own tab.

### Choose a folder: New project

Press `Ctrl+N`, or click **New project** in the side rail of the projects
overview (open it with **Projects**, the grid button at the left end of the
tab strip). A folder chooser opens, titled "Choose a folder". Choose the
folder that holds your frames (or a folder of several stacks) and confirm.

### Reopen a saved project: Open project…

Press `Ctrl+O`, or click **Open project…** in the projects overview's side
rail, and choose a `.ffp` file. The project opens with its frames and
every [checkpoint](../glossary.md#checkpoint) you saved. Saving
and the projects overview are explained in
[Checkpoints and saving](history.md) and
[Projects, notifications and quitting](batch-runs.md).

### From a terminal

`focusforge-gui --open path/to/frames/` starts the window with that folder
or project already open; see [Starting from a terminal](#starting-from-a-terminal).

### How FocusForge reads a folder

- **A folder that holds a `frames` subfolder** is read through it: the
  frames in `frames/` form the stack, other subfolders are not looked at, and
  loose TIFF files beside `frames/` (a reference image, for example) are
  ignored.
- **Subfolders without frames** (notes, sidecar files) are skipped. The
  window records this as a notification titled "Some images were skipped",
  whose message reads, for example, "1 subfolder skipped:" followed by the
  folder's path, and lists each skipped folder in the projects overview as a
  "Not a project" card. The frames themselves open normally.

## What you see after opening

![The window right after opening an eight-frame stack: the tab "frames" with an Unsaved chip, the Fuse stack button, the first frame in the left pane, a "Not fused yet" card in the right pane, and the frame list on the right headed Frames 8 with the note 0 excluded.](../assets/manual/first-stack/main-window.png)

*A freshly opened stack, ready to fuse.*

- The **tab** is named after the folder. Its **Unsaved** chip means the
  project has not been saved to a file yet.
- The left pane shows the frame selected in the **Images** list on the
  right, labelled with its file name; the list header counts the frames
  ("Frames 8" with the note "0 excluded").
- The right pane, **Composite**, shows the card "Not fused yet" with the line
  "Press Fuse stack."
- The **Checkpoints** list reads "None yet — fuse a stack", and
  **Export image** and the **Overlay** switch stay greyed out until you have
  a result.


[The window](gui.md) tours every part of this screen.

While a large folder is being read, the window keeps responding and a
"Loading…" indicator with a spinner appears over the canvas once the load
has taken longer than half a second. It stays until the new tab shows its
first frame and the previews in view.

## A folder with several stacks

When you open a folder (with **New project**, by dropping it, or with
`--open`), FocusForge proposes how its frames split into stacks. It goes by
the folders, the file names and what the camera recorded in each file, not by
what is in the picture. When in doubt it splits: joining two projects again
takes [one drag](batch-runs.md#merge-two-projects).

### Where FocusForge splits

Two things are kept apart from the start:

- **Subfolders.** The frames of each subfolder are looked at on their own and
  never joined with another folder's, so a folder you sorted by hand stays
  sorted.
- **File kinds.** Camera RAW, JPEG and TIFF files each form stacks of their
  own.

Within that, FocusForge takes the frames in the order they were shot and
compares each one with the frame before it. It asks these questions in this
order, and the first one with an answer decides. A question is skipped when
the files do not record what it needs.

1. **Camera sequence.** Many cameras record that a frame belongs to a focus
   bracket, a burst, a Pro Capture sequence or an exposure bracket, and which
   shot it is. Shot 1, a different kind of sequence, or a shot number that
   does not go up starts a new stack. While the shot numbers keep rising, the
   frames stay together whatever the questions below would say, even across a
   pause of several minutes.
2. **Camera and lens.** A different camera body, lens or focal length starts
   a new stack.
3. **Exposure.** So does any change of aperture, and a change of ISO or
   shutter speed by more than one stop: 1/60 s to 1/125 s splits, 1/60 s to
   1/100 s does not.
4. **Focus.** So does a focus distance that jumps back, against the direction
   the stack has been moving.
5. **File number.** So does a jump in the camera's file numbers (9999
   followed by 0001 is not a jump). A series you have deleted frames from
   therefore splits at each gap.
6. **Rhythm.** So does a pause more than eight times as long as your usual
   pace between frames, and longer than 1.5 seconds (3 seconds when the camera
   records whole seconds only).
7. **A long pause.** Finally, a pause of more than a minute starts a new
   stack.

Some frames are grouped differently:

- A folder from a capture run, whose `capture-log.ndjson` lists every frame,
  is one stack however long the pauses were.
- Pictures the camera stacked itself (in-camera composites) form a group of
  their own, so a finished picture is not fused with its source frames.
- When a folder splits, frames that end up on their own, such as test shots,
  are gathered into one group of singles.
- Frames without a capture time, next to frames that have one, form a group of
  their own. A folder in which no frame has a capture time is not split by
  time.

### How sure FocusForge is

Each proposed stack gets one of three levels:

| Level | Meaning |
|---|---|
| **confident** | The camera numbered the shots 1, 2, 3 and so on with none missing, or the group holds in-camera composites, or it is a capture run's folder. |
| **likely** | Everything else, for example a stack from a camera that records no sequence. |
| **unsure** | A shot number is missing from the camera's sequence, or these frames have no capture time while others have one. Have a look at this one. |

An unsure stack carries a warning mark on its
[project card](batch-runs.md#read-a-project-card). To see the level of every
stack, and why the folder was cut where it was, run
`focusforge-cli stack <folder> --explain` (see
[Troubleshooting](../troubleshooting.md#this-folder-holds-n-stacks-of-m-frames-each)).

### The question

If the folder holds exactly one stack, it opens straight away. If it holds
more, the window asks first:

![The question "This folder holds more than one stack" over "This folder holds 2 stacks of 15 frames each." and "focus bracket ×2", with the buttons Cancel, Open as one project and Open as 2 projects.](../assets/manual/first-stack/grouping-question.png)

*A folder holding two focus brackets of fifteen frames each.*

The question counts the frames of each stack: "This folder holds 2 stacks of
15 frames each.", or "This folder holds 2 stacks (3 and 4 frames)." when the
stacks differ in size. The line below counts the kinds of stack, for example
"focus bracket ×2". The kinds are "focus bracket", "burst", "Pro Capture",
"exposure bracket", "in-camera stacked", "singles" and "manual" (no camera
sequence recorded). Choose one answer:

| Button | What happens |
|---|---|
| **Open as one project** | All the frames open as one stack in one tab. Use it when FocusForge split a stack you shot in one go. Not offered when the folder's stacks hold more than one kind of file (camera RAW, JPEG, TIFF), because such a stack cannot be fused. |
| **Open as N projects** | Each proposed stack opens in its own tab, and the [Projects overview](batch-runs.md#a-folder-with-several-stacks) opens so you can check them. |
| **Cancel** | Nothing opens. |

A project is named after its first and last file, for example
"P5140001-5140015". Where the file names give no such range (`00.tif` to
`02.tif`), it takes its folder's name.

While the question is up, the rest of the window does not react.

## Camera RAW, JPEG and compressed TIFF

- **Camera RAW** frames open exactly like TIFF frames: a folder of RAW
  files is a stack.
- **JPEG** frames open and fuse like TIFF frames. A JPEG holds 8 bits per
  colour, which FocusForge widens to its 16-bit range.
- **Compressed TIFF** files (LZW or Deflate, in strips or tiles, either byte
  order) open and fuse like uncompressed ones, and so do 8-bit TIFF files.
  Uncompressed 16-bit TIFFs open fastest. A TIFF compressed with JPEG
  (`Compression=7`) is not read. See
  [Choose a file format](../stacking/shooting-practice.md#choose-a-file-format).
- **One file** opens as a one-frame project named after the file (`00.tif`
  gives a tab named `00`). The frame list reads "Frames 1" with the note "0 excluded" and
  **Fuse stack** is greyed out, so you can look at a frame or check how it is
  read.

![The window after opening one file, 00.tif: the tab is named 00, the Frame pane shows the frame, the Composite pane reads "Not fused yet", the Images tab is headed Frames 1 with the note 0 excluded and lists a single row, and the Fuse stack button is dimmed.](../assets/manual/first-stack/one-frame.png)

*One TIFF file opened as a one-frame project.*

## When a folder or project will not open

A path that cannot be opened never closes the window and never changes the
tab you are on: a dialog says what is wrong, and everything you already had
open stays as it was. Dialogs that offer a **Cancel** (or a **Close** for an
already opened project) also have an **x** at their top right that does the
same.

### "No frames here"

![The dialog "No frames here" with the text "No TIFF, JPEG or RAW images in this folder." and the buttons Cancel and Choose another folder….](../assets/manual/first-stack/refusal-no-frames.png)

*A folder without any frames FocusForge can read.*

The folder holds no TIFF, JPEG or camera RAW files, so there is nothing to
stack. The dialog reads "No TIFF, JPEG or RAW images in this folder."

- Click **Choose another folder…** to choose a different folder right away.
- Click **Cancel**, or press `Escape`, to close the dialog without choosing.

The projects overview also lists the folder as a "Not a project" card
("No stack images in this folder."): FocusForge did not touch it.

The same dialog appears when files you picked or dropped cannot form one
stack, with one of these messages:

| Message | What to do |
|---|---|
| "These files mix camera RAW and TIFF. A stack is one kind of file." (the kinds named are the ones you picked: "camera RAW and JPEG", or "camera RAW, JPEG and TIFF") | Pick files of one kind: only RAW, only JPEG or only TIFF. |
| "These files are in different folders. A stack's frames share one folder." | Move the frames into one folder, or open the folder that holds them with **New project**. |

### "These frames cannot be read"

A TIFF frame that FocusForge cannot read is refused when the folder or the
files are opened, before any tab exists, instead of failing later at
**Fuse stack**. The dialog has one button, **Close**, and names the file, never
the folder:

| Message | Meaning |
|---|---|
| "`<name>` is a BigTIFF file, which FocusForge cannot read. Save the frames as standard TIFF and open them again." | The frame is a BigTIFF file (the 64-bit variant of TIFF). |
| "`<name>` uses a TIFF layout FocusForge cannot read. Save the frames as standard 8- or 16-bit TIFF and open them again." | The frame is stored in a layout other than standard 8- or 16-bit grey or colour TIFF. |
| "`<name>` is not a TIFF file, though its name says so." | The file ends in .tif or .tiff but does not start like a TIFF file. |
| "`<name>` is damaged." | The file cannot be read as a TIFF. |
| "`<name>` could not be read: …" | The file could not be opened or read; the operating system's reason follows. |

The projects overview lists the folder as a "Not a project" card. Re-export
the frames from your raw converter or photo editor as standard TIFF, then
open them again.

### "Frame missing"

Pressing **Fuse stack** on a project whose frame has been moved or deleted
shows "`<name>` is missing. Put it back to fuse again." On a project saved to
a file the dialog also offers **Find frames…**, which asks for the folder that
holds the frames now, next to **Cancel**; on a project that was never saved it
offers **Close** only.

### "This project cannot be opened"

![The dialog "This project cannot be opened" with the text "This file is not a FocusForge project." and a Close button.](../assets/manual/first-stack/refusal-not-a-project.png)

*A file with the project extension that is not a FocusForge project.*

The file you opened ends in `.ffp` but cannot be read as a project. The
message says why:

| Message | Meaning |
|---|---|
| "This file is not a FocusForge project." | The file is something else that was given the `.ffp` name. |
| "The project file is incomplete." | The file is incomplete, for example after an interrupted copy or a full disk. |
| "The project file is damaged." | The file was changed or corrupted after FocusForge wrote it. |
| "The project file can't be read: …" | The system refused to read it; the rest of the message gives the reason (a missing permission, for example). |

Click **Close** or press `Escape`. If you still have the frames, open their
folder and fuse again: that makes a new project. A project written by an
older FocusForge that lacks records the current version needs is refused
the same way, and re-fusing its frames makes a current project. A RAW
project saved by an older FocusForge, which kept a clipped result, shows the
"damaged" message too; open the RAW frames and fuse again.

## Damaged or moved projects

A project file remembers which frames it was made from: by where they were,
and by a fingerprint of their content. When you reopen a project, FocusForge
checks both. If the frames have moved or changed since, one of two dialogs
appears.

### "The frames are no longer there"

![The dialog "The frames are no longer there" naming the project "missing", with the text "3 of 3 frames are missing." and "Results still show. Retouching and fusing again need the frames." and the buttons Close and Find frames….](../assets/manual/first-stack/sources-missing.png)

*A project whose frames were moved or deleted.*

The project opens, but some or all of its frames cannot be found where it
recorded them. The dialog counts them, for example "3 of 3 frames are missing.", and
explains what still works: "Results still show. Retouching and fusing again
need the frames."

- Click **Find frames…** and choose the folder the frames are in now.
- Click **Close** to keep working without them. You can still look at the
  fused results. In the **Images** list, each missing frame reads "File missing", and the left pane reads "Cannot show this frame:" with the
  file name. The projects overview shows the project with a "Frames missing"
  card, whose **Find frames…** you can use later.

### "These frames have changed" {#the-source-frames-are-not-the-same}

![The dialog "These frames have changed" for mismatch.ffp, with the text "These are not the 3 frames this project was made from. Opening anyway can make the brush paint from the wrong frames." and the buttons Cancel, Find frames… and a red Open anyway.](../assets/manual/first-stack/mismatch.png)

*A project whose frames were changed or replaced.*

Files with the right names are where the project expects them, but their
content is not what the project was made from: they were edited, re-exported
or swapped for other frames. The dialog reads "These are not the 3 frames this project was made
from." and warns
why that matters: the project's [Z-Map](../glossary.md#z-map) records, for
every pixel, which frame it came from by that frame's place in the row. If
the row is wrong, every retouch points at the wrong frame.

| Button | What happens |
|---|---|
| **Find frames…** | Choose the folder holding the original frames; the project then opens unchanged. |
| **Open anyway** | Opens the project with the frames as they are now. Use it only if you know the frames still match (for example, you only changed their metadata). |
| **Cancel** (or the **x**) | Nothing opens. |

### Find frames…

**Find frames…** opens a folder chooser. FocusForge accepts the folder only
when its files have the names the project recorded *and* their content
matches the recorded fingerprint, so a folder of different frames with the
same names cannot slip in. When the folder fits, the project opens unchanged
(or its missing frames come back) and you can retouch and fuse again.

When it does not fit, a dialog titled "These are not the project's frames"
says why, for example "3 of 3 frames are not in this folder" or "2 of 3
images here are not this project's frames".
Click **Close** or press `Escape`, then try another folder.

The command-line side of damaged projects (accepting changed frames, exit
codes) is in [Troubleshooting](../troubleshooting.md#source-frames-changed-since-this-project-was-written).

## What the bottom bar shows during a fuse

While the run is going, the toolbar shows **Pause** and **Cancel**, the tab
shows a small play mark, and the **Images** list and **Settings** tab are
dimmed: they apply to the next fuse, not the running one. The bottom bar
shows what the run is doing:

| Stage | What happens | Step shown |
|---|---|---|
| **Developing** | Reads each frame of a camera RAW, JPEG, 8-bit TIFF, or compressed or tiled TIFF stack once, before anything else (RAW frames are developed here). A stack of only uncompressed 16-bit TIFF frames, in strips and without a rotation tag, skips this stage | "3 of 8" (frames done) |
| **Preparing** | Measures each frame's brightness and evens out exposure differences between frames | A count that rises to its total (frames for camera RAW, steps for TIFF and JPEG): "3 of 8" |
| **Aligning** | [Alignment](../glossary.md#alignment): shifts, scales and turns the frames so they line up | "5 of 8" (frames done), or "reused" when an earlier run's alignment of the same frames is reused |
| **Fusing** | Picks the sharpest parts of every frame and blends them into the [composite](../glossary.md#composite) | How much of the picture is done, for example "18%" |
| **Finishing** | Completes and stores the result | — |

A stage is skipped when its setting is off; [Stacking settings](stacking.md) and
[Alignment](alignment.md) say which.

> **Tip:** You can pan, zoom and look at frames while a fuse runs. The fuse
> slows down a little while you do, so the view stays smooth.

## When some frames could not be aligned

When every frame lined up, the result is kept straight away. After a fuse
in which some frames did not line up, FocusForge still fuses them, as they
were shot, and then asks whether the result is worth keeping:

![The dialog "Keep this fused result?" reading "00.tif and 02.tif could not be aligned and were fused as they are.", with the buttons Discard and Keep.](../assets/manual/first-stack/keep-question.png)

*The question after a fuse in which two frames could not be aligned.*

The dialog names the frames, for example "00.tif and 02.tif could not be
aligned and were fused as they are." (past five names it counts the rest). A
frame that did not line up can leave a double edge or a soft patch where it
contributed, but often the result is fine, especially when the frame was
barely out of place.

- Click **Keep** to keep the result. It becomes a checkpoint, the bottom bar
  reads "fused" with the time (for example "fused 16:34"), and the window
  switches to the editor so you can look at it closely. A notification
  records how many frames were not aligned, for example "2 frames not
  aligned".
- Click **Discard** to throw it away. Nothing is added; the tab is back to
  "Not fused yet", ready for another try with other
  settings (see [Alignment](alignment.md)).

The question belongs to its tab: it shows only while that tab is selected,
and until you answer it, clicking other tabs or **Projects** does nothing.
It has no **x** and `Escape` does not close it; you choose one of the two.

Every fuse you keep adds another checkpoint, so you can fuse again with other
settings and compare. A fuse with alignment switched off (the **Enabled**
switch under Align in the **Settings** tab) is always kept without the
question.

> **Warning:** A kept result lives in the tab until you save the project;
> the tab's **Unsaved** chip reminds you. Save with `Ctrl+S` before you close
> the window; see [Checkpoints and saving](history.md).

## Pause, resume and cancel

You can stop a running fuse at any time from the toolbar.

![The toolbar of a paused fuse: Resume and Cancel buttons.](../assets/manual/first-stack/fuse-paused.png)

*A paused fuse: **Resume** takes the place of **Pause**.*

- **Pause** holds the run at the next frame or step it finishes. The button
  turns into **Resume**, the bottom bar reads "Paused". A paused run keeps everything it has done so far.
- **Resume** carries on where the run stopped.
- **Cancel** stops the run, paused or not. A greyed-out **Cancelling…**
  button shows for a moment, then **Fuse stack** comes back. Nothing is
  written and earlier checkpoints are untouched. The projects overview keeps
  a "Cancelled" card ("Nothing was saved.") with a
  **Run again** button; see
  [Projects, notifications and quitting](batch-runs.md).

## Fuse several stacks: the queue

FocusForge fuses one stack at a time. If you press **Fuse stack** on another
tab while a fuse is running, that tab waits in line:

- Before you press it, the button on the waiting tab already reads
  **Queued**, as a hint that it will not start at once.
- Once pressed, the tab shows a **…** mark, the bottom bar reads its place in
  line, for example "Queued (2)" (the running fuse counts as 1), and the
  toolbar offers only **Cancel**.

![A tab waiting in line: the toolbar shows only Cancel, the bottom bar reads "Queued (2)", the waiting tab carries a … mark and the running tab a play mark.](../assets/manual/first-stack/fuse-queued.png)

*The second tab waits while the first one is fused.*

The waiting tab starts on its own as soon as the running fuse has finished,
also when the finished one is waiting for its **Keep** or **Discard**
answer. To stop both, cancel the waiting tab first: cancelling the running
one lets the next in line start.

## When a fuse fails

A fuse can fail, for example when a frame's file is damaged. The run then
stops and says so:

![The window after a failed fuse: the toolbar shows Retry, the bottom bar reads Failed in red, the bell in the left bar shows the number 1, and the frame 02.tif in the Images list shows "No preview" in place of its picture.](../assets/manual/first-stack/fuse-failed.png)

*A fuse that failed because one frame's file is cut short.*

- The bottom bar reads "Failed", in red.
- **Retry** takes the place of **Fuse stack**. It starts the same fuse again.
- A notification names the step that failed: "Setup failed" (the frames or
  the settings could not be used), "Alignment failed", or "Preparing failed",
  "Fusing failed", "Developing failed" or "Writing failed". Its message opens
  with a sentence naming the unreadable file, for example "02.tif can't be
  read. It may be damaged or changed.",
  followed by the reason on the next line. The project's card in the projects
  overview reads "Stacking failed" with the step below it, for example
  "Failed while aligning". The notification
  shows as a short pop-up message while the window is in front, and stays in
  the notification center behind the bell, where its full message names the
  file and the reason.

A full disk is one cause of "Setup failed". Before the first stage starts, a
fuse checks that the volumes it writes to have room for the run, and refuses
when one does not. The full message then reads, for example,
"`<dir>` has `N` bytes (`X` GB) free, but the run needs `M` bytes (`Y` GB)
there", with one such sentence per volume, joined by "; ". Free space on that
volume, or choose a folder on a volume with more room, then press **Retry**.

**Retry** only helps when the cause was passing (a network drive that was
briefly away, for example). For a damaged frame, look for a frame row that
reads "No preview" in the **Images** list, exclude or remove that
frame (see [The Images panel](images-panel.md)) and fuse again.

> **Note:** If the graphics device the window uses disappears (a driver
> reset, a GPU unplugged), the canvas stops updating and the window closes
> itself a moment later rather than hanging. See
> [Diagnostics and crash reports](diagnostics.md) for where that is logged.

## Starting from a terminal

`focusforge-gui` opens the window; with `--open` it opens a folder or a
project straight away:

```bash
focusforge-gui --open path/to/frames/
```

A folder proposes stacks exactly as **New project** does, and opens each
stack as its own tab (after asking, if there are several); a `.ffp` path
reopens a saved project. `--open` can be given more than once: each path is
opened in turn, the next one waiting for the one before it to finish. A path
that fails to open shows the same dialog as in the window, rather than
closing it. Paths without `--open` are accepted too, so
`focusforge-gui frames/ other/` opens like a drop of those paths; this is what
a file manager's "Open with" passes.

Other options start the window in a chosen state; `focusforge-gui --help`
lists them all.

| Option | Effect |
|---|---|
| `--fuse <FOLDER>` | Opens the folder as one unsaved project and fuses it at once, as pressing **Fuse stack** would. No project file is saved unless you save it. A folder holding several stacks asks first and fuses only if you answer **One project**. A path that is missing or not a folder refuses the launch (exit 2); a folder with no readable frames shows the same dialog as in the window. Cannot be combined with paths, `--open` or `--fuse-tabs`. |
| `--algorithm <ID>` | With `--fuse`: the fusion algorithm of that run instead of the default. An unknown ID refuses the launch (exit 2). |
| `--set <KEY=VALUE>` | With `--fuse`: sets a parameter of that run, repeatable, with the same keys as [`focusforge-cli stack --set`](../reference/cli.md). An unknown key or a value out of range refuses the launch (exit 2). The settings panel shows the values. |
| `--fuse-tabs 0,1` | Selects those tabs in turn and presses **Fuse stack** on each once `--open` has loaded, so give one `--open <folder>` per stack (a folder that reads as several stacks first asks how to split it, and until that is answered no tab exists for the option to select). An index repeated, as in `0,0`, waits until the earlier run has settled and its **Keep** or **Discard** question is answered. |
| `--projects-overlay` | Opens the projects overview. With `--open` it stays open after the load lands; with `--fuse-tabs` it opens once the last run settles. |
| `--toolbar-state idle\|running\|paused\|cancelling\|failed` | Shows that transport state in the toolbar until a real run starts. |
| `--save-folder <DIR>` | Writes every project save and image export into this existing folder under its proposed name, with no save dialog. A file appears under its final name only once it is complete; a write cut short leaves a `.partial` file. Closing the window waits for an export that is still writing. A folder that is missing or not writable refuses the launch (exit 2). Frames given as paths open as one stack, so a program that launches the window can read its results from this folder once the process exits. |
| `--settings-section <TAB>` | Opens the settings window on that tab (`performance`, `appearance`, `storage`, `input-map`, `diagnostics` or `about`); see [The settings window](settings-window.md). |
| `--config-dir <DIR>` | Reads and writes `<DIR>/focusforge/settings.toml` instead of the settings file in your user folder; see [The settings window](settings-window.md). |

The remaining options in `--help` (screenshots, previews, slowed runs and the
like) exist for checking the window's own behaviour and are not needed for
everyday work.
