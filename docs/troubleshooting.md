# Troubleshooting and FAQ

This chapter starts from what you see: a dialog, a notification, a red
"Failed", a line on the terminal. Find the message (your browser's search
works well here), read what it means, and follow the fix. Each entry links to
the section of the manual that explains the function behind it.

Messages are quoted exactly as FocusForge shows them. Where a message names a
file or a number, this page writes it as `<path>`, `N` or "…".

## Opening a folder or project

### "No frames here"

![The dialog "No frames here" with the text "No TIFF, JPEG or RAW images in this folder." and the buttons Cancel and Choose another folder….](assets/manual/first-stack/refusal-no-frames.png)

*The refusal for a folder that holds nothing FocusForge can stack.*

> No TIFF, JPEG or RAW images in this folder.

**Cause:** the folder you opened holds no frames FocusForge can read. PNG
files are not stacked; neither are documents or sidecar files.

**Fix:** click **Choose another folder…** and choose the folder that holds the
frames, or click **Cancel** or press `Escape`. If your frames are PNG files, export TIFFs or JPEGs
from your raw converter instead, or open the [camera RAW](glossary.md#camera-raw) files directly.

The same dialog title appears with other messages:

| Message | Cause and fix |
|---|---|
| "Not a stack folder or a FocusForge project." | You opened a single file that is neither a frame nor a project file. Open the folder of frames or the `.ffp` file instead. |
| "`<name>` is a BigTIFF file, which FocusForge cannot read. Save the frames as standard TIFF and open them again." (titled "These frames cannot be read") | A frame is BigTIFF, or uses a TIFF layout other than standard 8- or 16-bit TIFF ("`<name>` uses a TIFF layout FocusForge cannot read. Save the frames as standard 8- or 16-bit TIFF and open them again."). Re-export the frames as standard TIFF. The same title also carries "`<name>` is not a TIFF file, though its name says so." (the file is not a TIFF despite its .tif or .tiff name: restore or re-export it), "`<name>` is damaged." (restore or re-export it) and "`<name>` could not be read: …" (the operating system's reason follows: check that the file is there and readable). |
| "`<name>` is missing. Put it back to fuse again." (titled "Frame missing") | You pressed **Fuse stack** on a project whose frames were moved or deleted. On a saved project, **Find frames…** chooses the folder that holds them now; one never saved offers only **Close**. See [The frames are no longer there](#the-frames-are-no-longer-there). |

See: ["No frames here"](guide/open-and-fuse.md#no-frames-here) in *Opening and fusing in detail*.

### "These images are not one stack"

The dialog title for a set of files that cannot form one stack:

| Message | Cause and fix |
|---|---|
| "These files mix camera RAW and TIFF. A stack is one kind of file." | Pick files of one kind. The message names the kinds you mixed: "camera RAW and JPEG", "JPEG and TIFF" or "camera RAW, JPEG and TIFF". |
| "These files are in different folders. A stack's frames share one folder." | Move the frames into one folder, or open the folder with **New project**. |

### "The selected images must all have one size" (Lightroom Classic or darktable)

```
The selected images must all have one size. Most are 512x340, but odd.tif is 365x364. Deselect it and try again.
```

```
The selected images must all have one size, but no size is shared by most of them: <list>. Keep only images of one size and try again.
```

**Cause:** the photos you sent from Lightroom Classic or darktable are not all
the same size in pixels, so they cannot form one stack. The sizes and file
names shown here are examples; the message names yours. An image that is the
result of an earlier FocusForge run is marked as such in the list.

**Fix:** deselect the images the message names (or, in the second message,
keep only images of one size) and send the selection again. See
[Use FocusForge from Lightroom Classic and darktable](reference/host-integration.md).

### "This project cannot be opened"

![The dialog "This project cannot be opened" with the text "This file is not a FocusForge project." and a Close button.](assets/manual/first-stack/refusal-not-a-project.png)

*A file named `.ffp` that is not a FocusForge project.*

| Message | Cause |
|---|---|
| "This file is not a FocusForge project." | The file was given the `.ffp` name but is something else. |
| "The project file is incomplete." | The file is incomplete: an interrupted copy or download, or a full disk while saving. |
| "The project file is damaged." | The file was changed or corrupted after FocusForge wrote it, or it was written by an older version that lacks records the current one needs. |
| "The project file can't be read: …" | The system refused to read the file; the rest of the message says why, for example a missing permission. |

**Fix:** click **Close**. Try a backup copy of the project if you have one.
Otherwise open the folder of frames and fuse again: that makes a new project
(retouching you did in the damaged one is lost).

See: ["This project cannot be opened"](guide/open-and-fuse.md#this-project-cannot-be-opened).

### A RAW project saved by an earlier version

A RAW project saved by an earlier version stored a clipped 16-bit result.
FocusForge keeps a RAW result unclipped, so it refuses the old project.
The window shows the damaged-history message of
["This project cannot be opened"](#this-project-cannot-be-opened). The
command line names the cause:

```
error: <path>: is a RAW project saved by an older version, which stored a clipped 16-bit result; stack its source frames again to open it
```

**Fix:** open the RAW frames and fuse again; that makes a project in the
current form. Exit status 1.
See: ["This project cannot be opened"](guide/open-and-fuse.md#this-project-cannot-be-opened).

### "The frames are no longer there"

> N of N frames are missing.

**Cause:** the project opened, but its [source frames](glossary.md#source-frame)
are not where it recorded them: the folder was moved, renamed or deleted, or
the project file was copied to another computer without its frames. History
and [Z-Map](glossary.md#z-map) are intact, and fused results still show.

**Fix:** click **Find frames…** and choose the folder the frames are in now.
If you click **Close**, you can still look at and export fused results, but
not retouched [checkpoints](glossary.md#checkpoint), and you cannot fuse again until the frames are
back. The project's card in the projects overview reads "Frames missing" and
offers **Find frames…** later.

See: ["The frames are no longer there"](guide/open-and-fuse.md#the-frames-are-no-longer-there).

### "These frames have changed" {#the-source-frames-are-not-the-same}

> These are not the N frames this project was made from. Opening anyway can make the brush paint from the wrong frames.

**Cause:** files with the right names are where the project expects them, but
their content changed: they were edited, re-exported from the raw converter,
or replaced by other frames with the same names. Retouching paints from
frames by their place in the row, so wrong frames would put wrong pixels into
the result.

**Fix:** click **Find frames…** and choose the folder with the original
frames. Use **Open anyway** only when you know the pictures themselves did not
change (for example, you only edited their metadata). **Cancel** opens
nothing.

See: ["These frames have changed"](guide/open-and-fuse.md#the-source-frames-are-not-the-same).
On the command line, see
[`source frame(s) changed since this project was written`](#source-frames-changed-since-this-project-was-written).

### "These are not the project's frames"

**Cause:** the folder you chose with **Find frames…** does not hold the
project's frames. The message says why, for example "3 of 3 frames are not in
this folder" or "2 of 3 images here are not this project's frames".

**Fix:** click **Close** and use **Find frames…** again with another
folder. FocusForge accepts a folder only when both the names and the content
of the files match, so renaming other frames does not help.

See: [Find frames…](guide/open-and-fuse.md#find-frames).

### "This folder holds N stacks of M frames each."

This is a question, not an error ("This folder holds 2 stacks (3 and 4
frames)." when the stacks differ in size). FocusForge found more than one
stack: different subfolders or file kinds, or a change in the camera's own
sequence, the camera or exposure settings, the focus, the file numbers or the
pace of shooting.

**Fix:** choose **Open as N projects** to get one project per stack, or
**Open as one project** if it really is one stack (not offered for a mix of RAW,
JPEG and TIFF files). If you have already opened
them separately,
[drag one card onto the other](guide/batch-runs.md#merge-two-projects) in the
Projects overview. See
[A folder with several stacks](guide/open-and-fuse.md#a-folder-with-several-stacks).

**If the split is wrong,** run this in a terminal and send what it prints with
your report:

```bash
focusforge-cli stack <folder> --explain
```

It changes nothing and lists every frame under the stack it was put in, with
the columns time, file (the file number), sequence, aperture, shutter, ISO,
focus and decision. The last column says whether the frame joins the one before
it, or why it was cut off from it. A `-` means there is nothing to show.

### "Some images were skipped"

> N subfolders skipped: …

**Cause:** the folder you opened has subfolders without frames, such as notes
or sidecar files. They were left alone; the frames opened normally. Each one
also shows as a "Not a project" card in the projects overview.

**Fix:** nothing to do. If a skipped subfolder does hold a stack, open it on
its own. See
[How FocusForge reads a folder](guide/open-and-fuse.md#how-focusforge-reads-a-folder).

### A frame reads "No preview"

In the **Images** list a row reads "No preview", and the **Frame**
pane reads "Cannot show this frame:" with the file name.

**Cause:** FocusForge cannot decode that file: it is damaged or cut short. A
fuse of the stack will fail; see the next section. (A TIFF layout FocusForge
does not read is refused when the folder is opened instead; see
"These frames cannot be read", under ["No frames here"](#no-frames-here).)

**Fix:** exclude or remove the frame in the **Images** panel, or restore or
re-export it. See [Which files can FocusForge read?](#which-files-can-focusforge-read)
and [The Images panel](guide/images-panel.md#leave-a-frame-out-of-the-next-fuse).

### "Cannot show this checkpoint:"

You click an [earlier result](guide/images-panel.md#look-at-an-earlier-result)
and the **Frame** pane reads "Cannot show this checkpoint:" with the result's
name.

**Cause:** FocusForge cannot build that picture. A retouched checkpoint needs
your source frames, and one may be missing or changed; or the disk that holds the **Working folder** cannot take the temporary file.

**Fix:**

1. Put the frames back, or [locate them](guide/open-and-fuse.md#find-frames).
2. Free space on the disk of the **Working folder**, listed under
   [Storage](guide/settings-window.md#storage).
3. Click the result again.

## Fusing

### "Failed": "Setup failed", "Alignment failed", "Preparing failed" or "Fusing failed"

![The window after a failed fuse: the toolbar shows Retry, the bottom bar reads Failed in red, the bell in the left bar shows the number 1, and the frame 02.tif in the Images list shows "No preview" in place of its picture.](assets/manual/first-stack/fuse-failed.png)

*A failed fuse: **Retry** in the toolbar, "Failed" in the bottom bar, one notification on the bell.*

The bottom bar reads "Failed" in red, **Retry** replaces **Fuse stack**, the
bell shows a new notification, and the project's card in the projects
overview reads "Stacking failed". The notification's title names the step that
failed ("Writing failed" and "Developing failed" are the other two); its full
message (click the bell, then the row) opens with a sentence naming the file,
for example "02.tif can't be read. It may be damaged or changed.", and
the line below gives the reason, for example:

| Full message | Cause |
|---|---|
| "`<path>`: IFD value for tag 273 runs past end of file" | The frame's file is cut short, for example by an interrupted copy. |

**Fix:** **Retry** runs the same fuse again, which only helps when the cause
was passing (a network drive that was briefly away). For a damaged
frame, exclude or remove it, or replace it with an intact copy of the file,
and fuse again. A TIFF layout FocusForge cannot read is refused when the
folder is opened, see ["These frames cannot be read"](guide/open-and-fuse.md#these-frames-cannot-be-read).

See: [When a fuse fails](guide/open-and-fuse.md#when-a-fuse-fails) and
[Cards that need attention](guide/batch-runs.md#cards-that-need-attention).

### Not enough free space

```
<dir> has N bytes (X GB) free, but the run needs M bytes (Y GB) there
```

**Cause:** before it starts, a fuse measures the room on every volume it
writes to and refuses when one is too small. In the window this is a "Setup
failed" notification and the bottom bar reads "Failed"; on the command line
the line above follows `error:` and the exit status is 1. Nothing is written.
With several volumes, one such sentence per volume is joined by "; ".

**Fix:** free space on the volume named, or write to a volume with more room
(`-o` on the command line), then **Retry** or run the command again.
See: [When a fuse fails](guide/open-and-fuse.md#when-a-fuse-fails).

### "Low disk space"

```
<folder> has N.N GB free, M.M GB needed. Switching frames will be slower.
```

**Cause:** the disk that holds the **Working folder** is too full for the
temporary files that make switching between camera RAW frames quick.

**Fix:**

1. Free space on that disk; the folder is listed under
   [Storage](guide/settings-window.md#storage).
2. Save the project, close it and open it again.

### "Not enough free RAM to read this file"

```
<file>: not enough free RAM to read this file. It needs 820 MB of working memory, which takes about 42 MB more free RAM. Close other programs, or convert the frames to TIFF.
```

```
<file>: needs 136 MB of working memory, but the memory limit allows 134 MB for it. Raise the memory limit to at least 542 MB or close other programs, or convert the frames to TIFF.
```

**Cause:** one frame needs more memory than is free now (first message) or
than the **Memory (RAM)** limit you set allows (second message). Camera RAW and
JPEG frames meet these messages; TIFF frames are refused only by a limit far
below anything you would set. On the command line the line follows `error:`
and the exit status is 1; in the window it is the message of the failed run,
see
["Failed"](#failed-setup-failed-alignment-failed-preparing-failed-or-fusing-failed).

**Fix:**

1. Close other programs and start the fuse again. The first message says how
   much more free RAM it needs.
2. For the second message, raise or remove the limit: **Memory (RAM)** under
   [Limit the memory a fuse may use](guide/settings-window.md#limit-the-memory-a-fuse-may-use),
   or `--max-host-memory` on the command line. The message names the smallest
   limit that works.
3. Convert camera RAW or JPEG frames to TIFF, which needs the least.

How much free RAM each kind of frame needs is in
[How much free RAM a stack needs](free-ram.md).

### "The host-derived memory budget cannot hold the alignment's shared reference data"

```
the host-derived memory budget of 465140457 B cannot hold the alignment's shared reference data and one registration (607693354 B); free memory on this machine or align fewer or smaller frames
```

**Cause:** not enough RAM is free to line the frames up. The numbers are
bytes: the memory FocusForge may use and the memory the alignment needs; they
differ with your frames and your computer. TIFF, JPEG and camera RAW frames can
meet this message. Nothing is processed.

**Fix:** close other programs and start the fuse again. The amounts to free
per kind of frame are in
[How much free RAM a stack needs](free-ram.md#the-least-free-ram-that-works).

### "Keep this fused result?"

> 00.tif and 02.tif could not be aligned and were fused as they are.

**Cause:** the fuse finished, but some frames could not be
[aligned](glossary.md#alignment) and were used unmoved. Very blurred frames at
the ends of a stack often cannot be aligned and contribute little anyway.

**Fix:** look at the result. If it shows no doubled edges or smeared
detail, click **Keep**. Otherwise click **Discard** and try one change at a
time: exclude the named frames, set **Corrects** to **Shift only**, or
change **Align each frame to**. The question needs an answer; `Escape` does not
close it.

See: [When a frame cannot be aligned](guide/alignment.md#when-a-frame-cannot-be-aligned).

### "N frames not aligned"

A record, not an error: you kept a result with frames that could not be
aligned. Nothing to do. See
[When some frames could not be aligned](guide/open-and-fuse.md#when-some-frames-could-not-be-aligned).

### "Brightness not fully matched"

> `<file>` could not be brought to the same brightness as the other frames.

**Cause:** [brightness equalization](glossary.md#brightness-equalization)
needed a larger change for the named frame than **Max brightness boost (×)**
allows, so the frame stays a little brighter or darker than the rest. A
**Target brightness (stops)** beyond about a third of a stop causes one such
notice per frame at the default limit.

**Fix:** if you see blotches where that frame contributed, raise **Max
brightness boost (×)** and fuse again, or exclude the frame.

See: [When a frame needs more than the limit](guide/stacking.md#when-a-frame-needs-more-than-the-limit).

### "Processing notice"

A record, not an error: the fuse had to take another route and still
finished normally. The message says which, for example that alignment or
fusing moved from the graphics card to the processor (a card with too little
memory, or one that failed during the run), or that the alignment kept for
fusing again could not be written, so the next fuse of these frames aligns
them afresh. The result is the same; only the time it took changes. If such
notices keep coming, see
[The graphics card is not used](#the-graphics-card-is-not-used) below.

If the graphics card runs out of memory during a fuse, FocusForge carries on
with less at once, or finishes on the processor. The result is the same; the
notice (it starts "GPU ran out of device memory in fuse") tells you why the
run took longer. Closing other programs that use the graphics card helps.

### **Fuse stack** waits and **Detail levels** reads "Allowed range 1 to N"

A saved project can hold a **Detail levels** value deeper than its frames support.
The slider then keeps the stored number, the line "Allowed range 1 to N"
appears under it, and **Fuse stack** does nothing until the value is back
in range.

**Fix:** move the **Detail levels** slider (it ends at the deepest level the frames
support), or click **Reset all**. See [Details](guide/stacking.md#details).

### **Run again** does nothing

**Run again** on a "Stacking failed" or "Cancelled" card does nothing while
any fuse is running, in this project or another. Wait for that run to end, or cancel
it, then click again. See [Run a stack again](guide/batch-runs.md#run-a-stack-again).

### The window closed by itself during a fuse

**Cause:** the graphics device the window draws with disappeared (a driver
reset, an external graphics card unplugged). Rather than hang, the window
closes itself a moment later.

**Fix:** start FocusForge again; if it left a crash report, the next start
says so (see ["Last session crashed"](#previous-session-stopped)). If it
happens again, update the graphics driver and make a
[support file](glossary.md#diagnostics-bundle) for a bug report.

See: [When a fuse fails](guide/open-and-fuse.md#when-a-fuse-fails) and
[Diagnostics and crash reports](guide/diagnostics.md).

### The graphics card is not used {#the-graphics-card-is-not-used}

**Last run used** in the settings window's **Performance** section says what
the last fuse ran on. A fuse on the processor gives the same result as one on
the graphics card, only more slowly.

| Last run used | Cause and fix |
|---|---|
| "Processor (graphics card off)" | **Use graphics card** is off. Switch it on for the next fuse. |
| "Processor (graphics card stopped responding)" | The graphics card failed during a fuse. Restart FocusForge to use it again. |
| "Processor (faster than the graphics card here)" | Nothing to fix: FocusForge picked the faster of the two. |
| "Processor (no graphics card found)" | No usable graphics card. Install or update the graphics driver. |

See: [Use the graphics card](guide/settings-window.md#use-the-graphics-card).

### "Stopped while developing" and "Failed while developing" {#stopped-while-developing-and-failed-while-developing}

The project's card in the projects overview names the stage a run ended in.
For a camera RAW, JPEG, 8-bit TIFF, or compressed or tiled TIFF stack that can
be the first stage, **Developing**: "Stopped while developing" after you cancelled, "Failed while developing" after a
failure whose message names the file.

**Cause and fix:** a frame that cannot be read fails the run here,
before anything is fused; exclude or remove that frame and fuse again.
See: [Projects, notifications and quitting](guide/batch-runs.md#cards-that-need-attention).

### The window is slow on a machine without a GPU

The log holds the warning:

```
no GPU-backed adapter works; rendering on the software adapter <name>
```

**Cause:** none of the graphics adapters in the computer can draw the
window, as in a virtual machine or a Remote Desktop session, so
FocusForge draws it on a software adapter. Panning, zooming and the live
view are slower there. Fusing never computes on a software adapter: it runs
on the processor.

**Fix:** nothing is required. For a faster window, run FocusForge on the
machine itself, or install a graphics driver. The **Use graphics card** switch does not change this.
See: [Machines without a GPU](getting-started.md#machines-without-a-gpu).

## Adding frames

### "No TIFF, JPEG or RAW images to add" and similar

| Notification | Cause and fix |
|---|---|
| "No TIFF, JPEG or RAW images to add" | What you dropped or picked holds no TIFF, JPEG or camera RAW frames. |
| "Cannot mix camera RAW and TIFF in one stack" | The project and the files you added hold more than one kind of frame; the message names the kinds ("camera RAW and JPEG", "camera RAW, JPEG and TIFF"). Add files of the project's kind. |
| "Switch to Stacking to add images" | The tab is in the editor. Click **Stacking** first. |
| "Adding images waits for the run to finish" | This project is being fused. Wait, or cancel the fuse. |
| "Still checking the last images added" | The previous add is still being compared with the frames already there. Wait a moment. |

See: [Add frames](guide/images-panel.md#add-frames).

## Capture

For [shooting with a focusing rail](guide/capture.md).

### "No rail found. Plug it in." and other search messages

| Message | Cause and fix |
|---|---|
| "No rail found. Plug it in." | No rail answers on USB. Check the cable and that the rail has power, then search again. |
| "No rail found. Switch it on." | No rail answers over Bluetooth. Switch it on and search again. |
| "No Bluetooth on this computer." | The computer has no Bluetooth adapter that is on. Switch it on, or connect the rail by USB. |
| "Several rails found. Turn Auto off to pick one." | Switch **Auto** off and pick your rail with the search button. |
| "Disconnect to search." | The rig is connected. Click **Disconnect** first. |

### "Rig not connected: …" and a connection that fails

The rig box shows why, for example "Device not found", "Device not responding",
"Rail did not move", "Driver not confirmed" or "Not in this version". **Start
capture** shows the same reason behind "Rig not connected:".

**Fix:** check power and cable (or Bluetooth), close any other program that is
using the rail, check the port or device under **Edit profile…**, and click
**Connect** again. For "Driver not confirmed", connect again and choose **Run
and connect**. To find the step that fails, use **Test connection…**.

### The connection test does not say "Passed"

| Result | Cause and fix |
|---|---|
| "Passed, frame not checked" | The rail and trigger work, and the rig does not send pictures. You can shoot; the pictures stay on the camera's card. |
| "Trigger cannot fire" | No way to fire the camera is set up. Choose one under **Trigger**, or set a GRBL controller's **Shutter output**. |
| "Failed at Connect" or "Failed at Rail info" | The rail does not answer. Check power, cable or Bluetooth, and the port or device in the profile. |
| "Failed at Move", "Failed at Position check" or "Failed at Return" | The rail did not reach the position. Check that it is free to move and has power. |
| "Failed at Trigger" | The camera could not be fired. Check the shutter cable or the camera's network. |
| "Failed at Frame" | The picture did not reach the computer. Check that the camera fired, and its network or upload folder. |

### "No preview: this rig does not send frames."

**Cause:** the rig fires the camera but has no way to get its pictures, so
there is nothing to show and focus gaps are not checked.

**Fix:** set **Frames** in the rig profile, or shoot as it is and copy the
pictures from the card afterwards.

### "No frame arrived: …" in the frame list

**Cause:** a picture did not reach the computer in time, or the file in the
upload folder did not fit the shot. The rest of the line says why.

**Fix:** with a **Camera upload folder**, the capture goes on and shoots that
position again during the re-shoots. Run the connection test to measure the
camera's clock again, have the camera send one file per shot, or raise **Max
wait for frame (s)**. With Canon CCAPI the capture stops; fix the connection and
click **Resume**.

### **Start capture** is greyed

The line under the button names what is missing: "Choose a rig", "Connect the
rig", "Set the range", "Range is outside the travel", "Wait for the rail to
stop", "Wait for Fuse stack to finish", "Wait for Find range to finish", "Close
Step calculator", "Set an output folder", "Give the output folder a full path"
or "This path runs through a file". Do what it says.

### Find range proposes nothing

| Message | Fix |
|---|---|
| "No subject found between From and To." | Widen **From** and **To**, and check that the subject is lit and in the frame. |
| "Subject goes past … mm. Widen From and To." | The subject is still sharp at the end of the sweep. Move that end further out. |

## Saving and exporting

### "Save failed"

> Couldn't save `<name>`: …

**Cause:** the project file could not be written: a full disk, a folder you
may not write to, a drive that went away. Everything stays held in the tab;
nothing is lost.

**Fix:** fix the cause the message names (free some space, choose another
folder), then save again with `Ctrl+S`.

See: [Saving a project](guide/history.md#saving-a-project).

### "Can't export this image"

![The Export image dialog refusing: the red heading "Can't export this image" over the lines "mantis_014.tif — missing" and "mantis_037.tif — changed", and the buttons Close and Find frames….](assets/manual/export/export-refused.png)

*An export refused because two source frames are gone or changed.*

**Cause:** a retouched checkpoint is rebuilt from your source frames, and one
of them is "— missing" or "— changed". Other
lines name other causes:

| The dialog says | Fix |
|---|---|
| "JPEG can't be bigger than 65,535 pixels on a side. This image is …" | Export as TIFF or PNG. |
| "PNG and JPEG can't save this image's extra channels. Use TIFF." | Export as TIFF. |
| "DNG needs a project stacked from camera RAW files; this one was stacked from TIFF or JPEG images." | Export as TIFF, PNG or JPEG. |
| "DNG can't hold this image's colour." | Export as TIFF. |
| "Can't save …" | Choose another folder or free some disk space. |
| "Some export settings aren't valid: …" | Close the dialog, open it again and choose the settings again. |

**Fix for missing or changed frames:** click **Find frames…** and choose
the folder with the original frames; the export then runs. A plain fused
checkpoint always exports, because it is stored in the project.

See: [When an export is refused](guide/export.md#when-an-export-is-refused).

## Settings and diagnostics

### "Max … possible." under a memory row

> Max 17.4 GiB possible.

**Cause:** the number you confirmed in **Memory (RAM)** (or **VRAM**) is above
what the computer can give, so FocusForge stored no limit and shows its own
amount again.

**Fix:** enter a number at or below the maximum the line names, or leave the
row as it is.

See: [Set a limit](guide/settings-window.md#set-a-limit).

### "Couldn't check for updates: …"

The update check in **About** shows this when the release server could not be
reached or its answer could not be read; the reason follows the colon. Nothing
else is affected. Try again when the network is back. On the command line:

```
focusforge-cli check-update
```

See [`check-update`](reference/cli.md#check-update) and
[Updates](guide/settings-window.md#updates).

### My mouse gestures are ignored

**Cause:** something in the `[input]` table of the settings file is wrong, so
FocusForge started with its default gestures.

**Fix:** open [**Shortcuts**](guide/settings-window.md#shortcuts) in the
settings window. A red line names the file, the line and the problem. Correct
that line and restart. See
[Change what a mouse gesture does](settings-file.md#change-what-a-mouse-gesture-does).

### "Couldn't clear the cache: …" or "Not while fusing."

**Clear cache** in **Storage** is not available during a fuse ("Not while
fusing."); wait for the fuse to finish. "Couldn't clear the cache: …" gives
the system's reason.
See: [Free disk space used by earlier runs](guide/settings-window.md#free-disk-space-used-by-earlier-runs).

### "Couldn't save the support file."

**Cause:** the **Save to** location could not be written: a folder you may not
write to, a full disk, or a path without a file name.

**Fix:** choose another location and click **Create support file** again.
See: [Make a support file](guide/diagnostics.md#make-a-support-file).

### "Last session crashed" {#previous-session-stopped}

![The crash notice selected in the notification center: "Last session crashed", "Startup · 1 crash report", the message "FocusForge stopped unexpectedly last time." and the buttons Mark as seen and Diagnostics.](assets/manual/notifications/crash-notice.png)

*The crash notice in the notification center.*

> FocusForge stopped unexpectedly last time.

**Cause:** FocusForge stopped unexpectedly last time and left a
[crash report](glossary.md#crash-report). The notice comes back at every
start until you deal with it; reading it is not enough.

**Fix:** click **Diagnostics** to open the settings window and make a
[support file](glossary.md#diagnostics-bundle) for a bug report, or **Mark as
seen** if you do not want to report it.

See: [After a crash](guide/diagnostics.md#after-a-crash) and
[The crash notice](guide/batch-runs.md#the-crash-notice).

### "Crash reports unavailable" or "Couldn't mark it as seen. Try again."

"Crash reports unavailable" means the folder holding the crash reports could
not be read. "Couldn't mark it as seen. Try again." means FocusForge could not
record that you saw the report. In both cases check that the **Crash report
folder** shown under [Storage](guide/settings-window.md#storage) is readable
and writable.
See: [The crash notice](guide/batch-runs.md#the-crash-notice).

## Command line

`focusforge-cli` prints its errors on stderr, starting with `error:`, and
exits with a non-zero status; warnings start with `warning:` and do not stop
the run. Paths in the messages are the ones you typed.

### `no TIFF frames found`

```
error: <path>: no TIFF frames found
```

**Cause:** the folder you passed to `stack` or `info` holds no frames
FocusForge can read. The message says "TIFF" but a folder of camera RAW
files is read too, and so is a folder of JPEG files. Exit status 1; nothing is written.

**Fix:** pass the folder that holds the frames (for a folder with a `frames`
subfolder, the parent works too).
See: [`stack`](reference/cli.md#stack).

### `is not a FocusForge project`

```
error: <path>: is not a FocusForge project
```

**Cause:** the file you passed is not a project file. `history` exits with
status 3 and refuses other damaged projects with their own status: 4 a file
cut short, 6 a missing entry, 7 a damaged entry, 8 a broken link between
checkpoints. `export` prints the same message and exits 1.

**Fix:** pass the right `.ffp` file, or stack the frames again to make a new
project. See [`history`](reference/cli.md#history) and
[Damaged or moved projects](guide/open-and-fuse.md#damaged-or-moved-projects).

### `source frame(s) changed since this project was written`

```
error: N source frame(s) changed since this project was written: #1 <path>, #2 <path> -- pass --accept-changed-sources to proceed anyway; its Z-Map indices would select pixels from frames it was not stacked from
```

**Cause:** the frames at the recorded paths are not the ones the project was
made from (see ["These frames have changed"](#the-source-frames-are-not-the-same)
for the window's version). `history list` and `history delete` refuse with
exit status 9 and name each changed frame.

**Fix:** put the original frames back. If you know the pictures did not
change, add `--accept-changed-sources`; the command then runs and prints a
warning instead, with exit status 0:

```
warning: N source frame(s) changed since this project was written: #1 <path>, #2 <path> -- its Z-Map indices may select pixels from frames it was not stacked from
```

`history compact` never accepts the flag. See
[`history`](reference/cli.md#history).

### `source frame(s) unresolved`

```
warning: N source frame(s) unresolved -- the history and Z-Map are intact; viewing an edited checkpoint's image or re-fusing needs them
```

**Cause:** the project's frames are not at their recorded paths. This is a
warning only: the command runs and exits 0. Fused checkpoints export
normally; a retouched checkpoint needs the frames back.
See: [Damaged or moved projects](guide/open-and-fuse.md#damaged-or-moved-projects).

### Unsupported TIFF layouts

`stack` refuses a frame it cannot decode and exits 1, naming the file:

```
error: <path>: BigTIFF (magic 43) is not supported, only classic TIFF (magic 42)
error: <path>: Compression=7 is not supported by the decoded TIFF reader
```

`info` shows the reason without refusing, for example `Compression=7, only
uncompressed (1) is supported` for a TIFF compressed with JPEG.

**Fix:** export the frames from your raw converter as TIFF (classic, not
BigTIFF; uncompressed, LZW or Deflate), or stack the RAW files directly.
See [Which files can FocusForge read?](#which-files-can-focusforge-read).

### DNG export refusals

`export` writes a DNG for a camera RAW project (`-o out.dng` or
`--format dng`; see [From the command line](guide/export.md#from-the-command-line))
and refuses, before any pixel is rendered and with nothing written, in
these cases:

```
error: <path>: a DNG holds camera RAW data, and this project's sources are not camera RAW
error: <path>: cannot write a DNG: <reason>
error: --format tiff conflicts with out.dng's extension, which names dng
```

**Cause:** the project was stacked from TIFF or JPEG frames; or the first
source frame has no camera colour space to write (a monochrome sensor, no
colour matrix, no as-shot white balance); or `--format` names one format
while the extension of `-o` names another.

**Fix:** export TIFF, PNG or JPEG for a project that is not camera RAW;
otherwise drop `--format` or make it agree with the extension.

### A damaged frame

```
error: <path>: IFD value for tag 273 runs past end of file
```

**Cause:** the named frame's file is cut short or damaged. `stack` exits 1.
**Fix:** copy the frame again from the card or backup, or move it out of the
folder and stack again.

### `no usable GPU adapter`

```
no usable GPU adapter; continuing on the CPU path
```

A notice, not a failure: no usable graphics card was found, so the run
continues on the processor with the same result, only more slowly. The
driver's own message goes to the log. The exit status is that of the run.

**Fix:** nothing is required. To use the graphics card, install or update its
driver. To skip the attempt, pass `--cpu`.
See: [Using the GPU](guide/stacking.md#using-the-gpu).

### The graphics device is lost during a run

If the graphics card stops working partway through a `stack` run (a driver
reset, for example), the rest of the run continues on the processor and the
run completes; the log records the loss. See
[Using the GPU](guide/stacking.md#using-the-gpu) and
[The log](guide/diagnostics.md#what-focusforge-keeps).

### `failed to register and fell back to identity`

```
warning: N frame(s) failed to register and fell back to identity
```

Some frames could not be [aligned](glossary.md#alignment) and were fused
unmoved, the command-line counterpart of the window's **Keep this fused
result?** question. Check the result for doubled edges. Pass `--strict` to
make the run fail instead. See
[A frame that does not line up](guide/alignment.md#a-frame-that-does-not-line-up).

### `--algorithm is required`

```
error: --algorithm is required (or an `algo` key in the preset); known algorithms: depth-map, laplacian, weighted-average
```

`stack` needs a fusion method. `laplacian` is the window's **Details**,
`weighted-average` is **Soft transitions** and `depth-map` is **Focus map**.
See [`stack`](reference/cli.md#stack).

### `is not an existing directory`

```
error: -o names the directory this run's projects are collected into -- <path> is not an existing directory. Point -o at a directory, or omit it to write each project beside its own frames.
```

Create the output folder first, or leave out `-o`.

### `earlier runs crashed`

```
N earlier runs crashed -- run focusforge-cli diagnostics to package the evidence
```

An earlier run of FocusForge left [crash reports](glossary.md#crash-report)
that have not been packaged yet. The current command still runs. Run
`focusforge-cli diagnostics` to package them into a
[support file](glossary.md#diagnostics-bundle); the notice then stops.
See: [`diagnostics`](reference/cli.md#diagnostics) and
[After a crash](guide/diagnostics.md#after-a-crash).

## Frequently asked questions

### Where are my projects and exported images saved?

- **Projects:** a fuse in the window writes nothing next to your frames.
  When you first save a project (`Ctrl+S`), the save dialog proposes
  `<frames folder>/<stack name>.ffp`; you can choose any other place. Later
  saves write back to the same file. See
  [Saving a project](guide/history.md#saving-a-project).
- **Exports:** the save dialog proposes the project's folder (or the frames
  folder for a project not saved yet) and the tab's name followed by the
  stacking algorithm, such as `mantis-512-fused-laplacian.tif`. See
  [Write the file](guide/export.md#write-the-file).
- **Command line:** `stack` writes each project beside its frames, or into
  the folder named with `-o`. See [`stack`](reference/cli.md#stack).
- **Temporary files** (including the alignments kept for fusing again) go to
  the **Working folder** shown under **Storage** in the settings window.

### Why is the result smaller than my frames?

[Auto-crop](glossary.md#auto-crop) is on: alignment moves frames by a few
pixels, so along the edges some frames leave a strip with no picture, and the
crop cuts those strips off. Switch **Auto-crop** off under **Finish** in the
**Settings** tab to keep the full frame; on the command line, pass
`--no-crop` (`--no-align` alone still trims a small border). See
[Finish: trim the edges](guide/stacking.md#finish-trim-the-edges).

### Does FocusForge ever change my original frames?

No. FocusForge only reads your frames. Alignment moves copies in memory,
retouching paints into the project, and every result lives in the project
file and the images you export. Because a project checks its frames'
content, editing a frame afterwards makes the project ask about it (see
["These frames have changed"](#the-source-frames-are-not-the-same)).

### Do the GPU and the processor give the same result?

Yes. The graphics card only makes a fuse faster, and it can fuse with all
three methods. With **Smooth featureless areas** above 0, the fuse runs on the
processor.
See [Use the graphics card](guide/settings-window.md#use-the-graphics-card)
and [Using the GPU](guide/stacking.md#using-the-gpu).

### How many frames can I stack, and how much memory does it need?

There is no practical limit on the number of frames. For stacks up to about 26
megapixels plan on 5 GB of free RAM; with less, FocusForge works more slowly or
tells you what to do. The amounts per kind of frame are in
[How much free RAM a stack needs](free-ram.md). To keep memory free for other
programs, set a lower limit under **Memory (RAM)** (see
[Limit the memory a fuse may use](guide/settings-window.md#limit-the-memory-a-fuse-may-use)).
How many frames a subject needs is worked out in
[Count the frames](stacking/shooting-practice.md#count-the-frames). Plan disk
space too: a 16-bit TIFF from a 45-megapixel camera is about 270 MB.

### Which files can FocusForge read?

| Reads | Does not read |
|---|---|
| 8-bit and 16-bit TIFF (`.tif`, `.tiff`), uncompressed, LZW or Deflate compressed, in strips or tiles, either byte order | 32-bit floating-point TIFF, BigTIFF, TIFF compressed with JPEG |
| JPEG (`.jpg`, `.jpeg`) | PNG (an export format only) |
| Camera RAW files its built-in decoder supports, including DNG and `.cr2`, `.cr3`, `.nef`, `.arw`, `.raf`, `.orf`, `.rw2`, `.pef` | RAW files the decoder does not support (reported by name) |

One stack is always one kind of file: RAW, JPEG and TIFF frames in one folder
become separate stacks. Every frame is read upright by its orientation tag. RAW files are developed with each file's recorded white
balance. Results export as TIFF, PNG or JPEG, and as DNG for a project stacked from camera RAW files. See
[Choose a file format](stacking/shooting-practice.md#choose-a-file-format)
and [Camera RAW, JPEG and compressed TIFF](guide/open-and-fuse.md#camera-raw-jpeg-and-compressed-tiff).

### Can I script FocusForge?

Yes. `focusforge-cli` does everything the window's processing does, without
a window: stack a folder (or a folder of many stacks), list and delete
checkpoints, apply brush strokes from a file, export images and Z-Maps, and
package diagnostics. Start with
[For the command line](getting-started.md#for-the-command-line), then the
[command-line reference](reference/cli.md) and
[Batch runs from the command line](reference/batch-runs.md).
