# Your first stack

This chapter is the short way from a folder of frames to a finished image:
open, fuse, keep, save, export. It skips every special case. Each step links
to the chapter with the details, for when you need them.

If you have not installed FocusForge yet, start with
[Installing FocusForge](../getting-started.md).

## What you need

- **The frames of one [stack](../glossary.md#stack)** in one folder: the
  photographs you shot at different focus distances, all of the same scene.
  TIFF, JPEG and camera RAW files all work.
- **Two or more frames.** A single frame has nothing to combine with.

FocusForge never changes or moves your frames. Not shot a stack yet? The
[pre-shoot checklist](../stacking/shooting-practice.md) lists what to check
before you press the shutter.

## Open a folder

### From the start page

1. Start FocusForge. The window shows a start page with an **Open…** button.
2. Click **Open…**, go to the folder with your frames and select all of them
   (`Ctrl+A`, or `Cmd+A` on a Mac).
3. Confirm. The frames open in a new tab.

You can also drag the folder from your file manager onto the start page.

![The window right after opening an eight-frame stack: the tab "frames" with an Unsaved chip, the Fuse stack button, the first frame in the left pane, a "Not fused yet" card in the right pane, and the frame list on the right headed Frames 8 with the note 0 excluded.](../assets/manual/first-stack/main-window.png)

*A freshly opened stack, ready to fuse.*

The left pane shows one of your frames, the list on the right shows all of
them, and the right pane waits for the result: "Not fused yet".

More ways to open a stack, folders with several stacks and what to do when a
folder will not open: [Opening and fusing in detail](open-and-fuse.md).

## Fuse the stack

Click **Fuse stack** in the toolbar. The defaults suit most stacks, so there
is nothing to set first.

![The window during a fuse: the toolbar shows Pause and Cancel, the Frame pane shows 00.tif and the Composite pane the aligned frame 02.tif in grey, the frame list is dimmed, and the bottom bar reads Aligning, 2 of 8, with a progress bar.](../assets/manual/first-stack/fuse-running.png)

*A fuse in progress.*

The bottom bar shows how far the run is. The window stays usable while it
works: you can pan, zoom and look at the frames.

What each stage means, and how to pause or cancel:
[Opening and fusing in detail](open-and-fuse.md#what-the-bottom-bar-shows-during-a-fuse).
The settings behind **Fuse stack**: [Stacking settings](stacking.md).

## Keep or discard the result

When every frame lined up, the result is kept straight away: it becomes
the project's first [checkpoint](../glossary.md#checkpoint) and the window
switches to the editor to show it.

![The editor after keeping the result: the fused mantis image in the right pane, the Editor half of the switch selected, and one checkpoint, Details, in the Checkpoints list, with Save checkpoint and Export image side by side beneath it.](../assets/manual/intro/landing.png)

*The kept result, shown in the editor.*

If some frames could not be lined up, FocusForge asks "Keep this fused
result?" first. Look at the result and click **Keep** if it looks fine,
which it often does, or **Discard** to try again. More:
[When some frames could not be aligned](open-and-fuse.md#when-some-frames-could-not-be-aligned).

## Fix a flaw (optional)

Zoom in and look along sharp edges. If you see a pale fringe (a
[halo](../glossary.md#halo)) or a soft spot, you can paint that area from the
frame in which it is sharp. [Example: fix a halo](retouch.md#example-fix-a-halo)
walks you through it.

## Save the project

Your result lives in the tab until you save it; the tab's **Unsaved** chip
reminds you. Press `Ctrl+S` and choose a name. FocusForge writes one project
file (`.ffp`) and the chip goes away. The project lets you come back later
and change your mind. More: [Checkpoints and saving](history.md).
If you close the window first, FocusForge asks whether to save.

## Export the image

1. Click **Export image**, beneath the Checkpoints list next to **Save checkpoint**.
2. Choose a format: **TIFF** to keep every detail for further editing or
   printing, **JPEG** for sharing and the web.
3. Click **Export**, choose the folder and name, and confirm.

![The Export image dialog with TIFF selected: the line "Details" with a date and time, the Format row with TIFF, PNG, JPEG and DNG, TIFF settings with Bit depth 16-bit and Compression None, the switch "Keep EXIF and colour profile" turned on, and the buttons Cancel and Export](../assets/manual/export/export-tiff.png)

*The export dialog with the TIFF settings it starts with.*

That file is your finished image. Every format and setting:
[Exporting an image](export.md).

## Next steps

That is the whole way through. Everything else in this manual is detail for
when you want it:

- [Opening and fusing in detail](open-and-fuse.md): other ways to open, camera
  RAW, several stacks in one folder, pausing, the queue, failed runs.
- [The window](gui.md): every part of the screen, tabs, panes, zoom and the
  overlay that shows which frame each pixel came from.
- [Stacking settings](stacking.md): the settings behind **Fuse stack**, and
  when to change them.
- [Retouching](retouch.md): fix halos and other flaws by painting from the
  right frame.
- [Troubleshooting and FAQ](../troubleshooting.md): what a message means and
  what to do about it.
- [Stack from Lightroom Classic or darktable](../reference/host-integration.md):
  send a selection of photos to FocusForge and get the result back in your
  catalogue.
