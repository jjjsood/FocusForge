# The Images panel

The **Images** panel is the frame list in the lower half of the dock. It
shows every frame of the [stack](../glossary.md#stack) in the order FocusForge fuses them, and it is
where you decide which frames take part: look at a frame, leave it out of
the next fuse, remove it, sort or reorder the list, and add more frames.

To see it, click **Stacking** at the top of the dock (if the window is in
the editor) and then the **Images** tab. The rest of the dock is described
in [The window](gui.md#the-dock).

## The frame list

![The Images panel in the Compact presentation: the header Frames 8 with the note 1 excluded and two small icons at its right, then eight rows 00.tif to 07.tif, each with a coloured circle and a dash at the right. The row 03.tif is dimmed and shows a crossed-out eye and a red trash can.](../assets/manual/images-panel/images-list.png)

*The Compact presentation, with 03.tif excluded from the next fuse.*

At the top, the header shows the number of frames and, as a note, how many of them are excluded,
for example "Frames 8" with the note "1 excluded". At its
right end are two small icons: **Add images** (a folder with a plus) and
**Sort** (two arrows, up and down).

Each row below stands for one frame:

- **A colour.** Every frame gets its own colour, running through the
  rainbow from the first frame to the last. The same colours mark the frames
  in the [Z-Map overlay](gui.md#see-where-each-pixel-came-from) and in the
  editor, so you can tell at a glance which frame a part of the result came
  from.
- **The file name**, for example `00.tif`. A name too long for the row is cut
  short; rest the pointer on it to read the whole name.
- **The capture time** recorded by the camera, as a time of day. Frames
  without a recorded time show "—".

The frames are listed in fuse order: the top one is the first frame
FocusForge fuses. Once the project has a
[checkpoint](../glossary.md#checkpoint), a **Results** group appears above
them (see [Look at an earlier result](#look-at-an-earlier-result)).

> **Note:** A row whose file is no longer on disk is greyed out and cannot
> be selected. With thumbnails or large previews it reads "File missing".
> See [Checkpoints and saving](history.md) for finding moved frames.

## Look at a frame

Click a row. The **Frame** pane on the left of the canvas shows that frame,
and its label changes to the file name. The selected row is tinted in its
own colour.

Other ways to step through the list, results included:

- With the list focused (click a row first), press **Up** or **Down**.
- Scroll the mouse wheel over a row of the list.
- Over the canvas, **Ctrl + scroll wheel** steps to the previous or next
  row.

## Look at an earlier result

The **Results** group lists your checkpoints that line up pixel for pixel with
the current one, with the same [labels and "hidden" line](retouch.md#paint-from-an-earlier-result)
as in the editor.

1. Click a result, or step onto it with **Up** or **Down**. The **Frame**
   pane on the left shows it, and its label reads "Checkpoint · " with the
   method and the time. Resting the pointer on the row reads "Show on the
   left".
2. To see a frame again, click a frame.

![The window in stacking: the left pane, labelled Checkpoint · Details and a time, shows an earlier result; the Composite pane on the right shows the retouched checkpoint selected in Checkpoints, with a painted stroke the left picture lacks. In the dock the second of two rows under Results is outlined and marked Fusion, with the tooltip Show on the left; the first row is marked Base and Unsaved.](../assets/manual/images-panel/images-stacking-result.png)

*An earlier result on the left, the selected checkpoint on the right.*

A result often appears soft first and turns sharp a moment later, when its
full picture has loaded; your zoom and position stay as they are. Sometimes,
for example just after you open a project, the pane is empty for a moment
instead. Results you have already looked at stay ready for a quick revisit
while the project's tab is open. FocusForge keeps temporary files for them in
the [Working folder](settings-window.md#storage). If the pane reads "Cannot
show this checkpoint:" instead, see
[Troubleshooting](../troubleshooting.md#cannot-show-this-checkpoint).

This only changes what you see. The **Composite** pane keeps showing the
checkpoint selected in **Checkpoints**, and **Export image** and the editor
keep working on it. A click in **Checkpoints** leaves the result on the left.
To work on the other result, click it in **Checkpoints** (see
[Go back to a checkpoint](history.md#go-back-to-a-checkpoint)).

The result stays on the left in the editor, where the brush paints from it
(see [Paint from an earlier result](retouch.md#paint-from-an-earlier-result)).

Click the **Results** heading, or the frames heading below it, to fold or
unfold that group.

## Leave a frame out of the next fuse

A frame that is shaken, overexposed or simply not needed can be excluded.
It stays in the list, so you can bring it back at any time.

1. Rest the pointer on the row, or click it. In place of the capture time, two
   icons appear: an eye ("Leave this image out of the stack") and a red trash can (**Remove**).
2. Click the eye. The row's name and colour are dimmed, the icon becomes a
   crossed-out eye, and the header counts one more excluded frame.
3. To bring the frame back, click the crossed-out eye ("Use this image in the stack").

The next **Fuse stack** on this tab leaves excluded frames out. Excluding
never asks a question, not even when the [project](../glossary.md#project) already has checkpoints:
it changes nothing until you fuse again.

## Remove a frame

Removing takes a frame out of the project entirely. The file on disk is not
touched.

1. Rest the pointer on the row, or click it.
2. Click the red trash can (**Remove**).

Before the project's first [checkpoint](../glossary.md#checkpoint) the frame
is removed at once, without a question.

### When the project already has a checkpoint

Once you have kept a fuse, the project's checkpoints were made from the
current frames. Removing a frame then means fusing the whole stack again, so
FocusForge asks first:

![The dialog Remove and fuse again? It says: The stack is fused again from the start. Your 1 checkpoint stays. The buttons are Cancel, New project instead, Exclude instead and Remove and fuse again.](../assets/manual/images-panel/images-remove-warning.png)

*Removing a frame from a project that already holds a checkpoint.*

| Button | What happens |
|---|---|
| **Cancel** (or the **x** at the top right, or Escape) | Nothing changes. The frame stays. |
| **New project instead** | This project stays exactly as it was and a new tab opens with the same frames and settings but no checkpoints; remove the frame there. |
| **Exclude instead** | The frame stays in the list but is excluded from the next fuse. No new fuse starts. |
| **Remove and fuse again** | The frame is removed and the whole stack is fused again from scratch. When the run ends you get the usual **Keep** or **Discard** question; keeping adds a new checkpoint. Your earlier checkpoints all stay. |

> **Tip:** If you only want to try the stack without a frame, **Exclude
> instead** is the quick, reversible choice.

Sorting, reordering and adding frames ask the same kind of question once a
checkpoint exists; see below.

## Sort the frames

Click **Sort** (the up and down arrows) in the header. A small menu opens:

![The sort menu open under the header, with the lines Name, ticked, and Capture time](../assets/manual/images-panel/images-sort-menu.png)

*The sort menu after sorting by name.*

- **Name** sorts the frames by file name.
- **Capture time** sorts them by the time the camera recorded. Frames without
  a capture time go to the end, in their current order.

The line you chose last carries a check mark (✓). Click **Sort** again to
close the menu without choosing.

## Reorder by dragging

You can put the frames in any order by hand.

1. Press on a row's file name; in the presentations with pictures you can
   also press on the picture.
2. Drag the row up or down. A line between the rows shows where it will land.
   Near the top or bottom edge, the list scrolls by itself.
3. Release. The frame moves to its new place.

A manual reorder clears the check mark in the sort menu, because the list is
no longer sorted by name or time. Choose **Name** again to restore the file
name order.

> **Tip:** The colours follow the list order, from red for the first frame
> to magenta for the last. With the frames in focus order, nearest to
> farthest, the Z-Map overlay reads like a depth map of your subject. Sorting
> by **Name** or **Capture time** usually gives that order; drag only to fix
> a frame that is out of place.

## Add frames

There are two ways to add frames to the project in the active tab:

- Click **Add images** (the folder with a plus) in the header. Your system's
  file dialog opens, titled "Add frames"; choose one or more TIFF, JPEG or
  camera RAW frames and confirm.
- Drop a folder or a set of TIFF, JPEG or camera RAW frames onto the window
  while the tab is open. They are added to this project rather than opened as a new one.

New frames are added at the end of the list, and the sort check mark is
cleared. An empty list reads "No images", with an **Add
images** button.

FocusForge compares the files' contents with the frames already in the
project. When a new file is identical to a frame that is already there, it
asks "Replace 1 existing image?" (or "Replace 3 existing images?"), names
those frames and notes "New images are added either way.":

| Button | What happens |
|---|---|
| **Cancel** | Nothing is added. |
| **Keep existing** | The new, different frames are added; the existing ones stay as they are. |
| **Replace** | The new frames are added, and each matching frame is replaced by the new file. |

If the project already holds a checkpoint, the add then asks the question in
the next section.
If the add cannot happen, a notification says why: "No TIFF, JPEG or RAW
images to add", "Cannot mix camera RAW and TIFF in one stack" (the kinds named are the ones the tab and your files
hold), "Switch to Stacking to add images", "Adding images waits for the run to
finish" or "Still checking the last images added".

## Sorting, reordering or adding after a checkpoint

Like removing, these change the frames that the project's checkpoints were
fused from. With at least one checkpoint, each asks first:

| You did | Title | Buttons |
|---|---|---|
| Chose an entry in the sort menu | "Sort by name and fuse again?" or "Sort by capture time and fuse again?", after the entry you chose | **Cancel**, **New project instead**, **Sort and fuse again** |
| Dragged a row | "Reorder and fuse again?" | **Cancel**, **New project instead**, **Move and fuse again** |
| Added frames | "Add frames and fuse again?" | **Cancel**, **New project instead**, **Add and fuse again** |

The confirming button applies the change and fuses the whole stack again;
your earlier checkpoints stay. **New project instead** leaves this project
exactly as it was and opens a new tab, named after it with " copy" added,
holding the same frames and the same settings but no checkpoints. Make your
change there.

## Choose how the list looks

The panel has three presentations. They show the same frames and work the
same way; they differ in how much of each frame you see.

| Compact | With thumbnails | Large previews |
|---|---|---|
| ![The Compact list: compact one-line rows with a coloured circle, the file name and a dash at the right.](../assets/manual/images-panel/images-list.png) | ![The list with thumbnails: each row has a preview picture on the left and, to its right, a colour bar with the file name above the frame number (Frame 1, Frame 2 and so on).](../assets/manual/images-panel/images-image-list.png) | ![The list with large previews: each row is a wide preview picture with a coloured circle and the file name below it and a dash at the right.](../assets/manual/images-panel/images-large.png) |

*Compact, With thumbnails and Large previews.*

- **Compact** shows one line per frame: colour, name and time. Many
  frames fit without scrolling.
- **With thumbnails** (the default) adds a small preview of each frame on the
  left, with a colour bar above the name.
- **Large previews** shows each frame as a wide picture, with the colour,
  name and time on a line below it. Good for spotting a blurred or
  misframed shot.

While a preview is being made, its row reads "Loading…" or "Loading
preview…"; a frame that cannot be shown reads "No preview".

To switch, open the settings window with the gear at the bottom left, go to
**Appearance** and pick **Compact**, **With thumbnails** or **Large previews** under
**Show images as**. The choice is remembered for the next start, and the
editor's frame list follows it too. See
[The settings window](settings-window.md#appearance).

## In the editor

![The dock in the editor: the Sources tab, the Results group with one row, Details with the Base label, then the Frames group with the eight frames, each with its number 1 to 8 at the right end; 04.tif is outlined. At the bottom the Checkpoints list with one row, and Save checkpoint and Export image side by side beneath it.](../assets/manual/images-panel/images-editor-legend.png)

*In the editor the list becomes a legend with a Results group above it.*

When you switch to **Editor**, the **Images** and **Settings** tabs give way
to a version of the list for choosing what the brush paints from:

- The **Results** group comes first. It lists the earlier results that line up
  with the one you are editing, as rows of method and time. Clicking one shows
  it on the left and picks it as the brush source; it does not change the
  checkpoint you are editing. See
  [Paint from an earlier result](retouch.md#paint-from-an-earlier-result).
- The frames follow under a header with the number of frames, for example
  "Frames 8".
- Each frame row shows the frame's number in the stack (1, 2, 3 …) instead of
  its capture time. The colours match the Z-Map, so this list doubles as the
  legend for the overlay and the brush.
- Clicking a frame row selects that frame: it becomes the frame the brush
  paints from. See [Retouching](retouch.md).
- There is no **Add images**, no **Sort**, no eye and no trash can, and rows
  cannot be dragged.

Click **Stacking** to edit the frame list again.

## While a stack is being fused

![The dock during a run: the frame list is dimmed, its header shows Frames 8 and the note 0 excluded with no icons beside it, and the Editor half of the switch is dimmed too.](../assets/manual/images-panel/images-running.png)

*During a run the panel is dimmed and its add and sort icons are gone.*

While this tab's own stack is being fused, the panel is dimmed and the
**Add images** and **Sort** icons are not shown at all. Rows show no eye or
trash can and cannot be dragged. You can still click a row to look at a
frame. Everything comes back when the run is over.
