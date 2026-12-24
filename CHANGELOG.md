# Changelog

This file records user-visible changes. Its structure follows [Keep a
Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.2] - 2026-12-24

### Added

- **Trackpad gestures (Beta)** in Settings, on by default, turns the two-finger pan and the pinch zoom off; a two-finger scroll then acts as the mouse wheel. The Shortcuts section of Settings, where the switch sits above the list, is now called **Input**.
- On macOS, on Linux under X11 (XWayland included) and on Windows with a precision touchpad, pinching over an image zooms it without steps toward the pointer, in the editor and in comparison windows. On Linux, moving the two fingers together while pinching pans the image in the same gesture. The next wheel step or zoom button goes to the next fixed stop.

### Changed

- On macOS, on Linux under X11 (XWayland included) and on Windows with a precision touchpad, a two-finger scroll over an image pans it in any direction instead of zooming or changing the brush size. With Shift, Ctrl or Alt held (on macOS Shift, ⌘ or Option) it does what the mouse wheel does.
- Range projection corrects brightness in a new way, so fusing a stack again with it on gives a different result, and Range projection radius now sets how far brightness is averaged. A run that an earlier version left unfinished with Range projection on has to be started again.
- Range projection now works on the graphics card too, so switching it on no longer moves the fuse to the processor.
- With the brush's Preview setting on, the source shows more strongly inside the brush circle.
- Every Bluetooth search and connect looks for the rail anew, and closing the rig releases it.
- Text fields show the focus outline only when you reach them with the keyboard.

### Fixed

- A capture that starts at an end of the rail now runs instead of stopping on
  the backlash run-up: the run-up is shortened to the travel, or left out on a
  rail that reports none.
- Range projection no longer leaves round patches or hard borders on noisy stacks.
- When the graphics card runs out of memory while the editor shows or retouches an image, FocusForge no longer closes and loses unsaved strokes. A warning names graphics memory and your edits are kept.
- Holding Alt shows the pipette cursor at once, without moving the pointer.
- The first Alt+click on the image picks its frame; it was lost before.
- In a dialog, Tab and Shift+Tab now move between its buttons.
- Stopping the rail just as a move starts now stops it; the whole move could still run.
- The Live stack tab shows the chosen rig profile's wait times for the fields you have not typed in, not the built-in ones.
- The rig profile name field no longer keeps a discarded name after Cancel.
- The zoom readout in the bottom bar keeps its width as the number changes.
- A refused rig profile name is explained in the window's language.
- Choosing another trigger in the rig editor no longer leaves **Save** greyed because of a refused rail trigger value that is no longer shown.

## [0.4.1] - 2026-12-21

### Fixed

- In the editor, clicking a result of a RAW stack under Sources shows it in the left pane, so you can paint from it; it used to show "Cannot show this checkpoint".

## [0.4.0] - 2026-12-17

### Added

- A portable Windows ZIP, `FocusForge-<version>-x86_64-portable.zip`: unpack it anywhere and start FocusForge without installing it or having administrator rights.
- Stable releases are submitted to the winget community repository; once listed there, `winget install --id FocusForge.FocusForge -e` installs FocusForge on Windows for the current user, without administrator rights.
- The new Live stack tab shoots a focus stack with a motorized rail: a WeMacro rail over USB or Bluetooth, a controller running GRBL or your own driver program. You move the rail and set the range there, start, pause and stop the run (`F8` stops the rail), and positions that came out soft are shot again.
- With a Canon camera on your network (CCAPI) or a folder your camera uploads to, the Live stack tab shows the stack building up while you shoot.
- Find range in the Live stack tab proposes where the stack starts and ends from a coarse sweep, and a turntable or second axis shoots one stack per position.
- `focusforge-cli capture` runs a rail from the command line, and `focusforge-cli capture watch` stacks the frames that arrive in a folder.
- The window is available in German, French, Spanish and Italian and follows your system language. Choose English under Settings → Appearance → Language to keep it as before.
- Resting the pointer on a button, an icon or a setting's name says what it does.
- The bottom bar has an overlay menu with Depth and a new Focus Peaking view, which tints the sharp areas of the result; `o` switches the overlay on and off and `Shift+O` changes the view.
- A Range projection setting for Details, off by default, removes the dark ring or bright rim that can appear around a subject against a much darker or brighter background.
- A Smooth featureless areas setting for Details and Focus map, off by default, calms noisy or patchy clear sky and out-of-focus background. Above 0 the fuse runs on the processor and takes longer.
- Settings → Storage lets you choose the folders for settings, logs, crash reports and working files, and a full disk warning takes you there.
- Click the Checkpoints heading to fold the list away and back.
- Each card in the Projects overview shows when its frames were shot and what kind of capture they are, such as a focus bracket with its shot numbers, with a warning mark where FocusForge is unsure. After a folder opens as several projects, the overview opens by itself and a notification says so.
- Drag one project card onto another in the Projects overview to merge the two, for example when one stack was split in two. Only stacks without a result or edits can be merged, and a message says why when a merge cannot happen.
- `focusforge-cli stack <folder> --explain` lists every frame with what the camera recorded and why the folder was split where it was.
- `focusforge-cli stack <folder> --image` writes the stacked picture directly, without a project.
- `focusforge-gui --fuse <folder>` opens a folder and starts stacking it at once.
- The `focusforge` package for Python (`pip install focusforge`) stacks folders, files and NumPy arrays from a script or a notebook.
- Settings → Shortcuts lists the shortcuts by area (General, Stacking, Editor, Live) and lets you rebind them: click a row, press the new key, Apply; a key already in use is refused with the action that holds it. On macOS the key caps show ⌘, ⌥ and ⇧.

### Changed

- The window has a new, flatter look: the right panel and the bars sit flush with the window instead of floating, controls have rounder corners, labels and headings are in sentence case, and orange is kept for the main action, keyboard focus and switches that are on; Save checkpoint and Export image now sit together under the checkpoint list.
- Stacking is faster, most on computers with integrated graphics. The graphics card now fuses with Soft transitions and Focus map as well as Details, and on integrated graphics the first run finds out whether the processor or the graphics card is quicker.
- While a stack fuses, the picture fills in from the middle, so you see the subject first.
- The sharpness card shown while a stack fuses is gone.
- Many settings and messages are worded in everyday language, for example GPU processing is now Use graphics card and Host memory is now Memory (RAM).
- A folder is split into stacks by the camera's own bracket and burst marks, the camera, lens and exposure settings, focus, file numbers and your shooting pace, not only by a pause of more than a minute. In-camera composites and single test shots are grouped on their own.
- `focusforge-cli stack` no longer fuses a group of single test shots or in-camera composites unless you name it with `--only` or give `--groups`.
- The step calculator and `focusforge-cli step-plan` take the overlap in percent instead of as a fraction: write `--set overlap=25` where you wrote `overlap=0.25`.
- The proposed export file name ends with the stacking method, for example `orchid-laplacian.tif`.
- FocusForge's GPL version 3 licence has additional terms: a modified version keeps the author attribution, is marked as modified and does not use the FocusForge name. The About tab and `focusforge-cli --version` show them; `-V` prints the version line only.

### Fixed

- On a Mac the Projects view shows its shortcuts with ⌘ instead of Ctrl.
- A camera RAW frame shot in portrait is read upright, so such a stack comes out upright when you fuse it.
- A stack no longer fails when the graphics card runs out of memory: it carries on with less at once or finishes on the processor, and a notification says so.
- A pause or cancel pressed at the end of alignment is no longer ignored.
- A RAW file that cannot be read no longer leaves a crash report behind.
- After Save project you can go on retouching also when the frames were opened by a relative path, for example from a terminal.
- Tab and Shift+Tab no longer reach controls behind Settings, a dialog or an overlay.
- The source link on the About tab opens the repository page.
- The first result stays centred while FocusForge asks whether to keep it.
- Exported TIFFs of grey with alpha and RGBA stacks no longer make other programs warn about the extra channel.
- A project whose frames have changed shows its result and source frame as soon as you choose Open anyway or Find frames….
- A folder holding both TIFF and JPEG files is proposed as separate stacks instead of one that cannot be fused, and **Open as one project** is not offered for it.

## [0.3.0] - 2026-12-01

### Added

- A plug-in for Lightroom Classic and a script for darktable, in the `integrations` folder of the source code, send the selected photos to FocusForge to stack them or open them in the editor, and bring the result back into the catalogue. The Lightroom Classic plug-in has been run on Windows only.
- The brush has a Mode (Normal, Lighten, Darken or Detail, on keys 1 to 4) and an Opacity setting. Lighten and Darken change only pixels where the source is brighter or darker than the result, and Detail takes only the source's fine detail.
- The editor lists your earlier results in a Results group above the frames: click one to paint from it, for example to bring back an area from a fuse made with another method.
- With the brush's Preview setting on (the `p` key switches it), the brush circle shows what a stroke would put down before you paint it.
- A new Remove sensor defects switch under Prepare, off by default, repairs hot pixels that sit at the same place in most frames, so they no longer survive fusing as fixed specks. Find hot pixels and Hot pixel threshold set what counts as one.
- Analytics shows a SHARPNESS OVERLAP bar that tells how much the sharp areas of each pair of neighbouring frames overlap, so gaps in a stack stand out.
- In stacking mode the Images list shows your results in a Results group: click one to see it in the left pane, as in the editor, while the Composite, export and retouching stay on the checkpoint you selected.
- Clicking a frame's row in Analytics, or its number under the overlap bar, selects that frame, and Analytics marks the selected frame.
- While a stack fuses, the bottom bar shows how many tiles are done, for example `12 of 64 tiles`, next to the stage name; the open project card and the Projects overlay show the same count.
- Deleting a checkpoint that brush strokes are painted from leaves those strokes unchanged: the delete dialog says how many strokes use it, and the checkpoint is hidden and kept in the project.
- `focusforge-cli sharpness-map` writes the focus score of every frame, and of a composite, as `f32` TIFF maps on one scale for the whole stack, so equal values mean equal sharpness in every map.
- `focusforge-cli sharp-areas` reports, for each pair of neighbouring frames, how much their sharp zones overlap, with the `overlap-threshold` parameter that sets what counts as sharp.
- `focusforge-cli stack --raw-precision f32` fuses a RAW stack with its developed frames kept at full precision instead of rounded to half precision (the default, `f16`). The project remembers the choice and `focusforge-cli info` reports it; the editor, retouch, save and export read its RAW frames at that precision. `f32` doubles the space the developed frames take, about 537 MB per 45 MP frame.
- `focusforge-cli hot-pixels` reports the hot pixels of a folder of frames without fusing, and `stack --defect-mask` also repairs the spots painted black in a mask image, widened by the `defect-grow-radius` parameter if you set it.
- `focusforge-cli stack` takes `--cancel-file`, which ends a run when that file appears, and `--progress-file`, which writes the run's progress to a file, for scripts and other programs that start it.
- In the ops file of `focusforge-cli retouch`, a stroke can set `mode` and `opacity` and can name an earlier checkpoint as its source.

### Changed

- Camera RAW projects made with this version, and projects holding a brush stroke with a blend mode, an opacity below 100 % or an earlier result as its source, do not open in 0.2.2 or earlier. Projects saved by 0.2.2 still open.
- In the editor, a Brush chip and a Pipette chip replace the separate controls in the toolbar. Size, Softness, Opacity, Mode and Preview open under the Brush chip, and your brush settings are now remembered after you quit.
- The settings panel lists its sections as Prepare, Align, Fuse, Finish, so Align now comes before Fuse.
- Settings → Input map lists the shortcuts in groups by task, and its scrollbar can be dragged.
- Analytics, the step calculator and Projects slide in and out from the icon bar; with Reduce motion on they appear at once.
- Stacking and export are faster. Unless you set `--tile-size`, the size of the tiles a stack is worked in now follows the available memory, so the tile count can differ between computers; the result does not.
- JPEG and compressed TIFF stacks too large to keep in memory fuse faster, because each frame is read and decoded once.
- The editor responds faster: brush strokes follow the pointer sooner, and panning, zooming and stepping through JPEG frames take less work.
- A result you click in the Results group appears at once and sharpens a moment later, when its full picture has loaded. Results you have already looked at stay ready for a quick revisit, using up to half of the free space of the Scratch folder's disk.
- Switching between RAW source frames in the editor is fast once the frames are developed. The editor develops them in the background into scratch space while the project is open, about 270 MB per 45 MP frame (about 540 MB at `f32`), and warns when the disk has no room for them; switching then develops each frame on the way, as before.
- Scrolling through RAW source frames in the editor stays smooth while the sharp-areas count is running: the count pauses while you scroll and picks up again a moment after you stop, with the same result. The editor also asks the system to load the stored frames you are scrolling towards, so frames that are not in memory yet switch faster.
- When you step to another frame, the previous one stays on screen until the new one is ready.
- Undo, redo, switching checkpoints, opening a retouched checkpoint in the editor and exporting one are faster, most with many brush strokes.
- Source previews appear sooner, most for large camera RAW and linear DNG files, and the loading indicator stays until the previews in view are ready.
- The count of sharp areas in Analytics is faster on large stacks.
- With Equalize brightness on, a TIFF or JPEG stack's progress moves steadily while it prepares, and fusing unchanged frames again does not measure their brightness again.

### Removed

- `focusforge-cli stack --dry-run` and the `--json` reports no longer carry a predicted duration.

### Fixed

- A stack whose graphics device fails partway, while reading results back or while sending data to it, now finishes on the CPU instead of failing near the end.
- Stacking on a laptop with integrated graphics no longer runs the graphics memory out partway through.
- `focusforge-cli stack --json` now says when the graphics device was lost partway through a run, at which stage and how many tiles the CPU finished, and the log no longer repeats validation errors after the loss.
- Blown highlights of camera RAW stacks come out neutral white instead of magenta, in the window, the thumbnails and TIFF, PNG and JPEG exports, also when you export an older project again. DNG export is unchanged.
- The Open images and Add frames dialogs show every supported image at first, so a folder of DNG or JPEG files no longer looks empty.
- After you click a slider in the settings panel, the export dialog or the bottom bar, shortcuts such as Space and Escape work again without clicking the image first.
- A click on a project tab is no longer lost while the tabs refresh.
- Long refusal messages in the export dialog wrap instead of being cut off.
- Closing the window while an export is being written now waits until the file is complete.
- `focusforge-cli export` no longer warns that source frames are unresolved when the files are still where the project recorded them.
- The editor now keeps within the Host memory limit, also when you change the limit while a project is open; a limit too small for one frame brings a message that names it.

## [0.2.2] - 2026-11-16

### Fixed

- Exported DNG files open and edit in Lightroom, Camera Raw and Adobe DNG Converter; before, Adobe software refused them.

## [0.2.1] - 2026-11-13

### Changed

- The Details fusion method (`laplacian`) judges sharpness over a smaller area, so fine detail next to stronger detail is taken from the frame in which it is sharp. Fusing a stack again with Details can give a slightly different result and Z-Map than an earlier version.
- Alignment is faster, most on a processor with several cores: with the default Chain reference policy, several frames are compared with their neighbours at once. An alignment that stops improving now ends as `stalled` before Max Iterations run out, so a frame's position can differ slightly from an earlier version.
- Camera RAW stacks fuse faster, most of all on a computer with little free RAM, and give the same result as before. When the developed frames fit in the memory a fuse may use, they stay in memory and the run writes no temporary files for them.
- Long stacks of compressed TIFF frames that store one row per strip fuse faster.
- With no Host memory limit set, a fuse on a computer with plenty of free RAM may use more of it than before. A camera RAW stack is refused only when the memory a fuse may use cannot hold one of its frames.
- When a frame does not fit in the memory a fuse may use, the message names the file, gives the sizes in MB, says whether free RAM or the Host memory limit is too low, how much more is needed and what to do. With very little free RAM it says how much free RAM the run needs in all.
- The window's bottom bar and the progress lines of `focusforge-cli` no longer show an estimated time remaining.
- Long frame names in the Images panel and in Analytics are shortened at their start, so frames whose names differ only at the end stay apart, and the last row of Analytics and of the notification center no longer sits against the edge.

### Fixed

- On a machine without a hardware GPU (a virtual machine, a Remote Desktop session), stacking runs on the CPU instead of a slow software graphics adapter.
- On large frames, alignment on the graphics card finds the same positions as alignment on the processor; before, it could use up Max Iterations and stop a fraction of a pixel away.
- `focusforge-cli align` reads folders of JPEG and camera RAW frames as `stack` does; before, it found only TIFF frames.

## [0.2.0] - 2026-11-09

### Added

- Frame sets of 8-bit TIFF files open and stack; their samples are widened to the 16-bit
  range.
- JPEG frames (`.jpg`, `.jpeg`) open, import and stack in `focusforge-cli` and the GUI. Their
  EXIF capture time groups a folder, and an export from JPEG frames carries their EXIF.
- A step calculator plans a shoot: from the lens f-stop or the objective's numerical aperture, the magnification, the overlap and the depth range it gives the depth of field, the step between frames, the frame count, the duration and the disk need. It opens from a button in the Stacking window, with or without a project, and runs as `focusforge-cli step-plan`.
- Analytics counts the sharp areas of every frame, in the background and kept per stack. It opens from a button in the Stacking window, also without a stack, and runs as `focusforge-cli sharp-areas`.
- FocusForge checks once at start whether a newer final release exists and shows a notice with the link to the download page. It never downloads or installs anything and fails silently. Settings has the start-up switch (on by default), Check now and Skip this version; `focusforge-cli check-update` runs the same check.
- The Composite pane shows a fusing run live: the frame just aligned, a sharpness heatmap and the result growing tile by tile.
- The app's transitions are animated; Reduce motion in Settings turns the animation off.
- The progress of a RAW stack shows the develop pass as its own stage. A run checks the free space of the scratch and output volumes before it starts and refuses a RAW run whose developed frames do not fit.
- `focusforge-cli export` writes a linear DNG (`.dng` or `--format dng`) of a camera RAW project, in the camera's own colour space with its colour matrices and as-shot white balance, so a raw converter develops it with exposure, white balance and highlight recovery still open.

### Changed

- Equalize brightness is now off by default, in the GUI and in `focusforge-cli stack`. Turn it on with the switch under PREPARE or with `--set equalize=true`; a project opened from an earlier run keeps the setting it was fused with.
- A project saved by a newer FocusForge is refused on open with a message saying so, instead of being read wrongly.
- Every `focusforge-cli` project command exits with one code per class of error, and the line about a GPU that falls back to the CPU is shorter.
- Each memory cap in Settings is one row with a number and a unit that commits on confirm, and the aperture is called f-stop.
- Dialogs, run failures, brightness notices, slider readouts and the help of the alignment and equalization parameters are worded for photographers; the Levels slider shows plain text values.
- TIFF and JPEG frames are read upright by their orientation tag; an export carries
  Orientation 1, and a carried XMP packet's orientation is rewritten to match.
- A RAW project now keeps highlights above white in its saved result instead of clipping them at 16 bits, so a RAW project saved by an earlier version is refused on open and must be stacked from its source frames again.
- The editor now shows and retouches a RAW project's unclipped result: a live stroke blends on the CPU in 32-bit float, and the canvas, the saved view and every export clip the result once, to 16 bits.
- Camera RAW stacks now fuse and align on unclipped 32-bit float samples and clip once, at the fused result, so highlights above the look's white point no longer clip before blending.
- RAW frames are decoded to the camera's linear colour and read through an invertible
  white-balance, colour-matrix and sRGB-curve transform, and brightness equalization of a
  RAW stack corrects exposure in linear light. A highlight that exceeds white after white
  balance now clips per channel instead of desaturating toward white.

### Fixed

- Opening a folder with BigTIFF or unreadable TIFF frames is refused at once with the reason, instead of failing later in the run.
- Files handed to the program when it is launched, for example with Open with, open in the window.
- The Levels slider stops at the deepest level the stack supports, and a stored deeper value is refused instead of failing the run. A GPU run whose device tile limit is too small falls back to the CPU.
- A dry run of `focusforge-cli` writes no run manifest, and the commands no longer fail when stderr is closed.
- The Diagnostics and Input map tabs show what is in effect.
- Keyboard focus returns to the canvas when the notification center or the calculator closes, and keys the image list does not take reach the window's shortcuts.
- A discarded run no longer leaves its stage view in the Composite pane.
- The macOS app in the DMG is ad-hoc signed, so a downloaded copy no longer opens as
  "damaged"; the getting-started guide explains the Gatekeeper prompt of an app that is
  not notarized.
- The Pause, Resume, Cancel, Retry and Fuse stack buttons draw their icons from the app's
  icon set; on Windows they showed a coloured emoji square and a thin bar.
- The GUI starts on machines without a GPU, such as virtual machines and Remote Desktop
  sessions, by rendering on a software adapter, and on Windows shows an error message when it
  cannot start at all.
- On Windows, `focusforge-cli` and `focusforge-gui` start on a machine without the Visual C++
  redistributable.
- On macOS, a crash report names the crashing program when it was started with a small
  environment, such as from the Finder.
- On Windows, `focusforge-gui --help`, `--version` and argument errors print to the
  terminal that started the program.
- Stacking RAW frames no longer hangs when several threads read tiles while a frame is
  being decoded.
- `focusforge-cli` no longer exits with a panic and a crash report when the program
  reading its output closes the pipe early (for example `focusforge-cli algorithms | head -1`);
  the command finishes with its own exit status.
- On macOS, a short drag on the tab strip or on the comparison window's title bar now
  moves the window.

## [0.1.0] - 2026-10-27

### Added

- Focus stacking for TIFF and supported RAW frame sequences, with alignment,
  three fusion methods, a Z-Map, and CPU or GPU processing.
- A desktop editor and command-line tools for stacking, inspecting, exporting,
  retouching, reviewing, and packaging diagnostics.
- Release packaging recipes for Linux AppImage and Debian packages, an Apple silicon
  macOS DMG, and a Windows MSI.
