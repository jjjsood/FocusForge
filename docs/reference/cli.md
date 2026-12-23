# Command-line reference

`focusforge-cli` does from a terminal everything the window does with a
stack. This page lists every command, its options, the settings you can pass
with `--set`, the exit codes and example invocations. Installing the command
line and its shell completion is covered in
[For the command line](../getting-started.md#for-the-command-line); photographers
working in the window can start with [Your first stack](../guide/first-stack.md).

```
focusforge-cli [OPTIONS] <COMMAND>
```

| command | does |
|---|---|
| [`stack`](#stack) | fuses the frames of a folder into one project per stack |
| [`align`](#align) | reports how each frame has to move to line up, without fusing |
| [`export`](#export) | writes a project's image, its source map or a single frame to a file |
| [`retouch`](#retouch) | adds brush strokes from a list file to a project as new checkpoints |
| [`history`](#history) | lists, deletes and compacts a project's checkpoints |
| [`info`](#info) | prints what a project, a frame or a folder of frames contains |
| [`review`](#review) | reports the outcome of every stack in a folder of projects |
| [`algorithms`](#algorithms) | lists the stacking and alignment methods and their settings |
| [`step-plan`](#step-plan) | plans a focus bracket: step, frame count, duration, disk need |
| [`sharp-areas`](#sharp-areas) | counts the sharpest areas per frame |
| [`hot-pixels`](#hot-pixels) | finds pixels that stay out of line with their neighbours across the frames |
| [`sharpness-map`](#sharpness-map) | writes the focus score of each frame, and of a composite, as maps on one scale |
| [`cache`](#cache) | clears the saved alignment and brightness results |
| [`diagnostics`](#diagnostics) | packs logs and crash reports into one ZIP |
| [`check-update`](#check-update) | tells you whether a newer release exists |
| [`capture`](#capture) | plans and runs a capture on a focus rail and stacks frames as they arrive |

`focusforge-cli <command> --help` prints the same options on the terminal.

## Options every command takes

| option | meaning |
|---|---|
| `-v` | more detail on stderr; repeat it for still more |
| `-q, --quiet` | errors only; wins over `-v` |
| `-h, --help` | print help |
| `-V, --version` | print the version: `-V` the version line only, `--version` that line followed by the copyright, additional-terms, licence and no-warranty lines |

Most commands also take `--json`, which prints the result as one JSON
document on stdout instead of readable text.

Every run also writes a log file in your user data folder, whatever `-v` and
`-q` say. If an earlier run crashed, the next run prints a one-line notice
pointing at [`diagnostics`](#diagnostics).

## Exit codes

| code | meaning |
|---|---|
| `0` | success |
| `1` | the command failed or refused to run; the reason is on stderr |
| `2` | wrong usage: unknown option or missing argument |
| `130` | cancelled: a `stack` run with Ctrl-C or a [cancel file](#cancel-pause-resume), a `capture run` or `capture search` with Ctrl-C |

Commands that open a project (`export`, `history`, `info`, `retouch`) refuse a
damaged project by name, with these codes:

| code | meaning |
|---|---|
| `3` | not a FocusForge project |
| `4` | the file is truncated or incomplete |
| `6` | a part the project refers to is missing |
| `7` | a part of the project no longer matches its recorded check value |
| `8` | the checkpoints no longer link up, or the project does not match its recorded source frames |
| `9` | `history list` and `history delete`: a source frame has changed since the project was written; `--accept-changed-sources` goes ahead with a warning |

A project saved by a newer FocusForge, and a RAW project saved by an earlier
version (stack its frames again to open it), exit `1`. A source frame that
cannot be found only prints a warning.

Three more codes are specific: `info` exits `5` after printing a folder report
when some files could not be read, `check-update` exits `3` when a newer
release exists, and [`capture run`](#capture-run) exits `3` when focus gaps
remain or a position has no frame.

## `stack`

```
focusforge-cli stack [OPTIONS] <DIR>
```

Fuses the TIFF, JPEG or camera RAW frames in `<DIR>` and its subfolders into
one project per stack; a folder with a `frames` subfolder is read through that
subfolder alone. It writes projects: use [`export`](#export) for the image, or
pass `--image` to get one image per stack and no project. A stack holds one kind
of frame; TIFF, JPEG and RAW cannot be mixed.

A folder whose `capture-log.ndjson` (written by [`capture run`](#capture-run))
names every frame in it is one stack, taken in rail order however far apart the
capture times are. The project keeps each frame's rail position. A log that
cannot be read, or does not match the folder, prints a `warning:` line and does
not stop the run.

Frames are aligned first and the result is trimmed to the area every frame
covers. When `<DIR>` holds several stacks, `stack` prints the proposed split
before it starts.

RAW, JPEG and compressed TIFF frames are read in full once each, in a
`develop` stage before alignment, and every later step works from that copy.
`--json` reports where the copy was kept (`developed_store`: `memory` or
`scratch_file`) and how often each frame was read (`develop_counts`). A
compressed TIFF stack whose memory limit is too small for that copy skips the
stage and reads each part of a frame as it is needed.

| option | meaning |
|---|---|
| `-o, --output <DIR>` | folder to collect the projects or images in; it must exist. Without it each one is written beside its frames |
| `--image [EXT]` | write each stack's result as an image and keep no project. TIFF without a value; `tif`, `tiff`, `png`, `jpg`, `jpeg` or `dng` picks the format, with [`export`](#export)'s defaults. The file is `<stack>-<method>.<ext>`, without the method when the stack's name already ends in it. `dng` needs a camera RAW stack. An image is never written into a folder the run reads frames from: for frames lying directly in `<DIR>`, name another folder with `-o`. Put the option after `<DIR>` or write `--image=png` |
| `--algorithm <ALGO>` | stacking method; required unless a preset names one. `focusforge-cli algorithms` lists them |
| `--set <KEY=VALUE>` | set a method setting or a [project setting](#project-settings); repeatable, the last value of a key wins |
| `--no-align` | do not align; frames are fused as they are |
| `--no-crop` | keep the full frame instead of trimming to the area all frames cover |
| `--defect-mask <PATH>` | repair the pixels this mask marks in every frame: a grey image the size of the frames in which black pixels mark defects. Needs `--set defect-removal=true` |
| `--strict` | refuse the run when a frame cannot be aligned. Without it such a frame is left where it is and reported |
| `--align-algorithm <ALGO>` | alignment method; the only one available is the default |
| `--align-set <KEY=VALUE>` | set an [alignment setting](#algorithms); repeatable |
| `--groups <PATH>` | split the frames into stacks as this TOML file says |
| `--write-groups <PATH>` | write the proposed split to this file, in the format `--groups` reads, and carry on |
| `--only <NAME>` | run only the named stack; repeatable. The other stacks and their projects are left alone. A run without `--only` or `--groups` does not fuse groups of single shots or of in-camera stacked frames; name one here to fuse it |
| `--preset <PATH>` | read the method and settings from a preset file |
| `--write-preset <PATH>` | write a preset that reproduces this run |
| `--resume` | continue a run of the same stack that was cancelled |
| `--dry-run` | show what would happen and exit without computing or writing anything |
| `--explain` | print one line per frame (capture time, file number, camera sequence, exposure, focus distance, and why it starts a new stack or joins the one before) and exit. Needs no `--algorithm` and writes nothing but a `--write-groups` file; cannot be combined with `--groups`, `--only`, `--resume`, `--dry-run` or `--json` |
| `--json` | print the report as JSON |
| `--status <PATH>` | append one JSON line per stack to this file: its name, outcome, outputs and error |
| `--cancel-file <PATH>` | cancel the run when this file appears, like the first Ctrl-C. The file must not exist when the run starts; the run never creates or deletes it |
| `--progress-file <PATH>` | write progress to this file as JSON lines, one per stage start and at most two per second while a stage counts; the file is emptied when the run starts (see [Progress file](#progress-file)) |
| `--no-progress` | print no progress line |
| `--no-cache` | align and measure brightness afresh and do not store the results for later runs |
| `--cpu` | use the processor only, not the graphics card (only in builds with graphics-card support) |
| `--gpu` | use the graphics card without measuring which is faster, and fail when none is usable; cannot be combined with `--cpu` (only in builds with graphics-card support) |
| `--max-host-memory <SIZE>` | upper limit on the RAM the run may use, for example `8GiB` or `512MiB`; it can only lower what FocusForge would use. It bounds what the stacker plans to hold in flight, not resident memory: memory-mapped TIFF pages are not counted, so peak memory can exceed it; see [How much free RAM a stack needs](../free-ram.md) |
| `--max-vram <SIZE>` | the same limit for graphics-card memory (only in builds with graphics-card support) |
| `--tile-size <PX>` | work on the image in blocks of this many pixels; by default the largest size both memory limits allow, never fewer blocks in flight than the method's usual size |
| `--raw-precision <f16\|f32>` | the sample width a RAW stack's developed frames are kept at: `f16` (the default) rounds them to half precision, `f32` keeps them unrounded and takes twice the space, about 537 MB per 45 MP frame instead of 269 MB. The project remembers the choice and `info` reports it; a TIFF or JPEG stack ignores it |
| `--trace-accounting` | add extra counters to the `--json` report; costs a little time |

With graphics-card support, `laplacian`, `depth-map` and `weighted-average` run
on the graphics card, and alignment runs alongside the fusing. On a computer
whose graphics card shares the processor's memory, `stack` measures which of the
two is faster for that kind of run and remembers the answer: the first run uses
the graphics card and the second measures the processor, and the line `stack`
prints names the choice. `--cpu` and `--gpu` skip the measurement. When the
graphics card runs out of memory, `stack` works on fewer blocks at once, or
lets the processor finish, and prints a notice.

An unknown method, a setting outside its range, a missing `-o` folder and
`--defect-mask` without `defect-removal` are refused before any frame is read.
A mask file that is missing, has another size than the frames or leaves no
pixel to repair from also stops the run, before any frame is developed or
fused. With alignment and trimming on and no area
common to all frames, `stack` stops and names `--no-crop`.

### Project settings

`--set`, and a preset's `[stack]` table, also take these settings of the whole
run:

| id | values | default | meaning |
|---|---|---|---|
| `align` | `true` / `false` | `true` | align the frames before fusing; `--no-align` is the same as `align=false` |
| `auto-crop` | `true` / `false` | `true` | trim the result to the area every frame covers; `--no-crop` is the same as `auto-crop=false` |
| `equalize` | `true` / `false` | `false` | give each frame one brightness gain so that all frames reach the same average |
| `equalize-max-gain` | 1.01 to 2.0 | `1.25` | the largest gain a frame may get |
| `equalize-target` | -0.5 to 0.5 | `0.0` | the shared brightness target in stops from the frames' average |
| `defect-removal` | `true` / `false` | `false` | replace stuck, hot and dead sensor pixels in every frame from their neighbours before alignment; the source files are not changed. The report counts the replaced pixels (`defects=` in the text report, `defects` in `--json`) |
| `hot-pixels` | `true` / `false` | `true` | with `defect-removal` on, find the hot pixels of the frames automatically (see [`hot-pixels`](#hot-pixels)); on a colour RAW stack every pixel found is replaced together with its four direct neighbours, which developing the colour filter array may have tinted, and `detected=` counts them all |
| `hot-pixel-threshold` | 2.0 to 50.0 | `7.0` | how many times its neighbourhood's spread a pixel must differ from the neighbourhood's median to count as a hot pixel; higher finds fewer |
| `defect-grow-radius` | 0 to 16 | `0` | widen every pixel painted in the `--defect-mask` file by this many pixels |

The text report has one defect line: `defects=off` while `defect-removal` is off
(the result is then identical to a run without the feature), otherwise
`defects=on repaired=N detected=D file=F`, with the pixels replaced, the ones
found automatically and the ones the mask file marks (`-` where that source is
not in use).

### Cancel, pause, resume

Ctrl-C stops the run cleanly and prints the command that resumes it; the
process then exits `130`. A second Ctrl-C ends it at once. On Linux and macOS,
`kill -USR1 <pid>` pauses a running `stack` and a second one continues it.

A program that cannot send a signal cancels the same way by creating the file
named by `--cancel-file`: the run ends like the first Ctrl-C, the frames in
flight finish, the resume state is kept, the exit code is `130` and the
`--status` record's outcome is `cancelled`. The file must not exist when the
run starts, and the run never creates or deletes it.

`--resume` continues the cancelled run of the same stack, and refuses when
there is nothing to resume or the inputs differ.

### Progress file

`--progress-file <PATH>` writes one JSON object per line while `stack` runs, so
another program can follow the run without reading the text on stderr. A record
is written when each stage (`develop`, `prepare`, `align`, `fuse`, `seal`)
starts, and at most twice a second while a stage counts. When a counting stage
ends, its last count is written before the next stage's record.

```json
{"stage":"fuse","done":12,"total":64,"identity":"IMG_9801-9802","group":1,"groups":2}
```

| field | meaning |
|---|---|
| `stage` | `develop`, `prepare`, `align`, `fuse` or `seal` |
| `done`, `total` | frames (`develop`, `align`), strips or frames (`prepare`) or tiles (`fuse`) finished and in all; `null` for a stage that counts nothing, such as `seal` |
| `identity` | the stack's name, the same as in its `--status` record |
| `group`, `groups` | this stack's position among the stacks the run processes, from 1, and their number |

The file is emptied once when the run starts, and the records of every stack
follow one another in order. It never holds the outcome: the exit status and
`--status` do. `--dry-run` writes no file. The path is refused before any work
starts when its directory does not exist, when the file cannot be written, or
when it is the same file as `--status` or `--cancel-file`. `--no-progress`
silences stderr only.

### Dry run

`--dry-run` prints the resolved method and settings, the alignment settings and
the projects it would write, then exits `0`:

```
dry run -- resolved only, nothing computed and nothing written
...
would write: .scratch/out/mantis-64.ffp
crop: not computed -- --dry-run stops before alignment
output size: not computed -- it follows from the crop
```

`--dry-run` cannot be combined with `--resume`.

### Examples

```bash
focusforge-cli stack frames/ --algorithm laplacian
focusforge-cli stack frames/ --algorithm weighted-average --set radius=8 -o projects/
focusforge-cli stack sessions/ --algorithm laplacian --write-groups groups.toml --dry-run
focusforge-cli stack frames/ --preset macro.toml --set equalize=true
```

Grouping, presets, re-running one stack and reviewing a batch are on
[Batch runs from the command line](batch-runs.md). When a frame cannot be
aligned, see [A frame that does not line up](../guide/alignment.md#a-frame-that-does-not-line-up).

## `align`

```
focusforge-cli align [OPTIONS] <DIR>
```

Reports, for each frame of `<DIR>`, how far it has to move, scale and turn to
line up with the reference frame, and the area that would be kept. Nothing is
fused.

| option | meaning |
|---|---|
| `--algorithm <ALGO>` | alignment method; the only one available is the default |
| `--set <KEY=VALUE>` | set an [alignment setting](#algorithms); repeatable |
| `--strict` | refuse the run when a frame cannot be aligned |
| `--write-warped <DIR>` | write each frame as moved into this folder, uncropped, for a visual check |
| `--preset <PATH>` | read the alignment method and settings from a preset file |
| `--write-preset <PATH>` | write a preset that reproduces this run |
| `--status <PATH>` | append one JSON line for this run to this file |
| `--json` | print the report as JSON |
| `--no-progress` | print no progress line |
| `--cpu` | as for [`stack`](#stack) |
| `--max-host-memory <SIZE>` | as for [`stack`](#stack) |
| `--max-vram <SIZE>` | as for [`stack`](#stack) |

```bash
focusforge-cli align frames/
focusforge-cli align frames/ --write-warped .scratch/warped/
```

Each frame's row shows its shift (`tx`, `ty`), `scale`, rotation (`rot`), a
status and a match value `rho` between -1 and 1 (higher is better). The
reference frame is marked `(reference)` and a frame left in place is marked
`[fallback]`. The last line is the area that `stack` would keep.

## `export`

```
focusforge-cli export [OPTIONS] <PROJECT>
```

Writes an image from a project.
Give at least one of `-o`, `--zmap` and `--frame`. The output must not be the
project file itself.

| option | meaning |
|---|---|
| `-o, --output <FILE>` | write the image to this file |
| `--zmap <FILE>` | write the source map (which frame each pixel came from) as a TIFF; retouching is not included |
| `--checkpoint <ID>` | the checkpoint to write: an id or a unique start of one; the latest by default |
| `--format <FORMAT>` | `tiff`, `png`, `jpeg` or `dng` (a linear DNG, for RAW projects). Taken from the extension of `-o` when omitted; no extension means TIFF |
| `--tiff-bits <BITS>` | `16` (default) or `8` |
| `--tiff-compression <NAME>` | `none` (default), `lzw` or `deflate` |
| `--png-bits <BITS>` | `16` (default) or `8` |
| `--png-compression <NAME>` | `fast`, `default` (default) or `best` |
| `--jpeg-quality <N>` | 1 to 100, default `95` |
| `--jpeg-subsampling <SPEC>` | `420` (default) or `444` |
| `--exif <on\|off>` | carry over the camera metadata; default `on` |
| `--icc <on\|off>` | embed the colour profile; default `on` |
| `--xmp <on\|off>` | carry over the XMP data; default `off` |
| `--iptc <on\|off>` | carry over the IPTC data; default `off`; never written to PNG |
| `--frame <INDEX>` | write source frame number `INDEX` (counting from 0) as it was fused: aligned and trimmed like the result. Needs `--frame-output` |
| `--frame-output <FILE>` | where to write the frame `--frame` names |
| `--json` | print the report as JSON |

An option for another format than the one written (`--png-bits` with a JPEG)
is refused by name, and so is a value out of range. PNG and JPEG hold grey or
RGB images only.

A retouched checkpoint needs its source frames; when one is missing or has
changed since the project was written, the export refuses and names it, and
nothing is written. `--zmap` alone reads no source frame.

A retouched checkpoint of a RAW project develops each frame its strokes paint
from once, and keeps those frames under `.scratch/` in the working directory
while the command runs. When `.scratch/` cannot be written, the export fails
and writes nothing.

```bash
focusforge-cli export mantis-64.ffp -o out.jpg --jpeg-quality 90
focusforge-cli export mantis-64.ffp -o out.tif --tiff-compression lzw --zmap zmap.tif
focusforge-cli export mantis-64.ffp --checkpoint 5b71 -o out-5b71.png
```

## `retouch`

```
focusforge-cli retouch [OPTIONS] --ops <FILE> <PROJECT>
```

Adds a list of brush strokes to a project. Each stroke becomes a new
checkpoint, each the child of the previous one, under the latest checkpoint or
under `--from`. See [Retouching](../guide/retouch.md) for the stroke list.
Write the result with [`export --checkpoint`](#export).

| option | meaning |
|---|---|
| `--ops <FILE>` | the list of strokes, a JSON file; required. Every stroke is checked before anything is written, and an invalid one is named by its position counting from 0 |
| `--from <ID>` | the checkpoint to add under: an id or a unique start of one; the latest by default |
| `--name <NAME>` | name the last checkpoint added |
| `--json` | print the report as JSON |

A stroke takes its pixels from a source frame, `"source": {"frame": 3}`, or from
a checkpoint's own picture, `"source": {"checkpoint": "5b71"}`: an id or a unique
start of one, naming a visible checkpoint of the same pixel size and sample type
as the checkpoint being edited. `"source_id": 3` reads as frame 3.

A stroke may carry two more fields. `mode` is `normal` (the default), `lighten`,
`darken` or `detail`: `lighten` changes a pixel only where the source's sum over
all samples exceeds the image's there, `darken` only where it is smaller, and
`detail` keeps the image's brightness and takes only the source's fine detail.
`opacity`, `0 < x <= 1` (default `1.0`), scales the stroke's coverage. An
opacity outside that range refuses the run; one too small to register still
records a checkpoint but changes no sample. A project that holds a stroke with
another mode than `normal` or another opacity than `1.0` is refused by builds
that predate those fields.

```bash
focusforge-cli retouch frames.ffp --ops stroke-list.json --name "halo fixed"
```

## `history`

```
focusforge-cli history [OPTIONS] <COMMAND>
```

Reads and changes a project's checkpoints without opening the window. A
checkpoint is given by its id or a unique start of it; an ambiguous start is
refused and names every match.

| option | meaning |
|---|---|
| `-h, --help` | print help |

| subcommand | does |
|---|---|
| [`list`](#history-list) | prints every visible checkpoint, newest first |
| [`delete`](#history-delete) | hides a checkpoint, and removes it from the file once no visible checkpoint builds on it. The last visible checkpoint cannot be deleted |
| [`compact`](#history-compact) | rewrites the project to what is still visible and reports the space freed |

### `history list`

```
focusforge-cli history list [OPTIONS] <PROJECT>
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |
| `--accept-changed-sources` | go ahead with a warning when a source frame has changed since the project was written (see exit code `9`) |

### `history delete`

```
focusforge-cli history delete [OPTIONS] --checkpoint <CHECKPOINT> <PROJECT>
```

| option | meaning |
|---|---|
| `--checkpoint <CHECKPOINT>` | the checkpoint to delete: an id or a unique start of one |
| `--json` | print the result as JSON |
| `--accept-changed-sources` | go ahead with a warning when a source frame has changed since the project was written (see exit code `9`) |

### `history compact`

```
focusforge-cli history compact [OPTIONS] <PROJECT>
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |

### Examples

```bash
focusforge-cli history list mantis-64.ffp
focusforge-cli history delete mantis-64.ffp --checkpoint 5b71
focusforge-cli history compact mantis-64.ffp
```

## `info`

```
focusforge-cli info [OPTIONS] <PATH>
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |
| `--binned-preview <OUT>` | also write a Bayer RAW or linear DNG file's 2x2-binned read as a 16-bit RGB TIFF |

Prints what is stored in a project file, a TIFF, JPEG or RAW frame, or every
frame directly inside a folder (or its `frames` subfolder). Only file headers
are read, so it answers at once even for large stacks. `--json` prints the
report as JSON.

For a project whose frames came from a [`capture run`](#capture-run), the report
has a `rail positions:` line with the lowest and highest position in nanometres;
`--json` gives each source frame's position.

For a folder, the report ends with the number of frames, their total size and
whether all frames share one layout; if not, it names the odd one out. A file
that cannot be read is reported with its reason; the rest of the folder is
still listed and the command exits `5`. A single file that cannot be read
exits `1`; a folder without frames also exits `1`.

`--binned-preview <OUT>` takes a single RAW file and also writes it read
through 2x2 binning: half its width and height, the same levels, crop, white
balance, colour matrix and transfer curve as a full develop, without
developing the frame at full resolution. A Bayer mosaic bins each 2x2 cell into one RGB pixel;
a linear DNG (three samples per pixel) averages each 2x2 block of its RGB
pixels. This is the read the image list's previews use for large Bayer RAW and
linear DNG frames. A folder, a non-RAW file, or a RAW file that cannot be
binned (X-Trans, monochrome, four-colour, a linear DNG with one sample per
pixel, or rotated) is refused with exit `1`.

```bash
focusforge-cli info frames/
focusforge-cli info mantis-64.ffp
focusforge-cli info IMG_0001.dng --binned-preview preview.tif
```

## `review`

```
focusforge-cli review [OPTIONS] <DIR>
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |

Prints one line per stack found in `<DIR>`: the output folder of a `stack` run
or a plain folder of `.ffp` projects. Each line has the stack's name, its
outcome, the sharpness ratio, the number of source frames and a coherence
value of the source map; `--` stands for a value that is not available, as for
a failed stack, whose error is printed instead. A failed stack is a visible
line, not a missing file. A stack written with `--image` is listed as completed
without those values, since there is no project to read. Nothing is written and
no frame is read. `--json` prints the report as JSON.

```bash
focusforge-cli review projects/
```

## `algorithms`

```
focusforge-cli algorithms [OPTIONS] [ID]
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |
| `--set <KEY=VALUE>` | check a setting's value against its range; repeatable, the last value of a key wins |

Without `ID` it lists the methods and the project settings. With an `ID` it
prints that method's settings with range and default. `--json` prints JSON.
`--set <KEY=VALUE>` checks a value against the method's range and names every
value that is out of range.

The window's names for the methods:

| id | window name |
|---|---|
| `laplacian` | Details |
| `weighted-average` | Soft transitions |
| `depth-map` | Focus map |

`pyramidal-ecc` is the alignment method.

`algorithms` also lists test-only methods whose ids start with `dummy-`; they
are not for photographs.

Settings, for `stack --set` and `stack --align-set` (also in a preset's
`[stack]` and `[align]` tables):

| method | id | values | default |
|---|---|---|---|
| `laplacian` | `levels` | 1 to 16 | chosen from the image size |
| `laplacian` | `featureless-smoothing` | 0 to 1 | `0.0` |
| `laplacian` | `range-projection` | `true`, `false` | `false` |
| `laplacian` | `range-projection-radius` | 2 to 8 | `4` |
| `weighted-average` | `radius` | 0 to 16 | `16` |
| `weighted-average` | `weight-exponent` | 1 to 8 | `4.0` |
| `depth-map` | `score-radius` | 0 to 16 | `4` |
| `depth-map` | `smoothing-radius` | 0 to 16 | `8` |
| `depth-map` | `featureless-smoothing` | 0 to 1 | `0.0` |
| `pyramidal-ecc` | `mode` | `translation`, `rotation-scale` | `rotation-scale` |
| `pyramidal-ecc` | `reference-frame` | `first`, `middle`, `last` | `middle` |
| `pyramidal-ecc` | `reference-policy` | `anchor`, `chain` | `chain` |
| `pyramidal-ecc` | `max-iterations` | 1 to 1000 | `400` |
| `pyramidal-ecc` | `epsilon-px` | 0.000000001 to 1 | `0.0001` |
| `pyramidal-ecc` | `pyramid-depth` | 0 to 16 | chosen from the image size |

`featureless-smoothing` above 0 blends the frames where none is clearly sharper
than the others, such as clear sky, out-of-focus background or smooth surfaces,
instead of keeping the noisiest one; `0.3` is a sensible value, and higher
values can soften real detail. With `laplacian` it
runs on the processor, not the graphics card, and `stack` says so.

`range-projection` averages the brightness of the `laplacian` result and of
the source frames over a small neighbourhood. Where the result's average leaves
the range of the frames' averages, such as in the dark ring around a bright
subject, it adds the difference back, so fine detail and grain stay. It makes
the stack slower and uses more memory. `range-projection-radius` is the radius
in pixels over which brightness is averaged; smaller values leave less of a
dark ring, larger values correct more softly but leave more of it. The radius
has an effect only with `range-projection=true`, and `algorithms laplacian`
marks it "used only with range-projection=true".

```bash
focusforge-cli algorithms
focusforge-cli algorithms laplacian
focusforge-cli algorithms weighted-average --set weight-exponent=9
```

The last command reports the value as out of range.

## `step-plan`

```
focusforge-cli step-plan [OPTIONS]
```

Plans a focus bracket from the optics and the depth range you want to cover.

| option | meaning |
|---|---|
| `--set <KEY=VALUE>` | set one of the values below; repeatable, the last value of a key wins |
| `--json` | print the plan as one JSON object |

| id | meaning | default | allowed |
|---|---|---|---|
| `optics` | `lens` or `objective` | `lens` | `lens`, `objective` |
| `magnification` | magnification (×) | `1` | 0.01 to 100 |
| `aperture` | marked f-stop, for a lens | `8` | 0.7 to 64 |
| `na` | numerical aperture, for an objective | `0.25` | 0.01 to 0.95 |
| `overlap` | overlap, in percent of the depth of field | `25` | 0 to 90 |
| `range_mm` | depth range (mm); `0` plans one frame | `5` | 0 to 1000 |
| `frame_seconds` | time per frame (s) | `1` | 0 to 3600 |
| `frame_mb` | size per frame (MB) | `50` | 0 to 2000 |

A value the chosen optics does not use is ignored. A value out of range or an
unknown id is reported on stderr, one line each, and the command exits `1`.

```
$ focusforge-cli step-plan --set magnification=1 --set aperture=8 --set frame_seconds=3
optics:    lens, f/8
NA:        0.031
DOF:       563.2 µm
step:      422.4 µm (422400 nm)
frames:    13
duration:  39 s
disk:      650 MB
```

## `sharp-areas`

```
focusforge-cli sharp-areas [OPTIONS] <DIR>
```

Divides the image into square cells and counts, per frame, in how many cells
that frame is the sharpest. Frames are counted as they are, without
alignment. The text output has one row per frame (index, file name, count),
then one line per neighbouring pair with its overlap in percent, or `no data`.
A pair's overlap is twice the counted cells sharp in both frames, divided by
the sum of the counted cells sharp in each; a frame is sharp in a cell when its
score there is at least `overlap-threshold` times the cell's best.

On a RAW or JPEG folder each frame is developed once before counting. A large
folder may keep temporary frames under `.scratch/` while the command runs;
when the disk or memory has no room for them, the frames are developed as the
cells are read, with the same counts.

| option | meaning |
|---|---|
| `--set <KEY=VALUE>` | set one of the values below; repeatable |
| `--json` | print the counts and the overlaps as one JSON object; an overlap with no data is `null` |
| `--priority <low\|normal>` | `low` reads one frame at a time and leaves the other cores free; the counts are the same. Default `normal` |

| id | meaning | default | allowed |
|---|---|---|---|
| `cell-size` | side of a cell (px) | `64` | 16 to 512 |
| `contrast` | how much sharper the peak must be than the cell's weakest frame | `2` | 1 to 10 |
| `overlap-threshold` | share of the cell's best score at which a frame is sharp there | `0.8` | 0.5 to 1 |

A value out of range, a folder without frames, a frame that cannot be read and
frames of different sizes all exit `1`.

```bash
focusforge-cli sharp-areas frames/ --set cell-size=128
```

## `hot-pixels`

```
focusforge-cli hot-pixels [OPTIONS] <DIR>
```

Finds the hot pixels of a folder's frames: pixels that differ from their
neighbours at the same sensor position in more than half the frames. Frames
are read as they are, without alignment. The text output is the number of hot
pixels found. A pixel counts when it differs from the median of its
neighbourhood by more than `hot-pixel-threshold` times that neighbourhood's
spread.

On a RAW folder the frames are developed the way `stack` develops them, so
the pixels listed are the ones a `stack` run with hot-pixel removal on
detects; on a colour RAW stack the `detected=` count of that run also holds
the four direct neighbours of each, which demosaicing reaches. Developing a
large RAW folder may keep temporary frames under `.scratch/` while the command
runs.

| option | meaning |
|---|---|
| `--set <KEY=VALUE>` | set one of the values below; repeatable |
| `--json` | print the count and the sensor coordinates as one JSON object |

| id | meaning | default | allowed |
|---|---|---|---|
| `hot-pixel-threshold` | how many times its neighbourhood's spread a pixel must differ from the neighbourhood's median to count | `7` | 2 to 50 |

A value out of range, a folder without frames, a frame that cannot be read and
frames of different sizes all exit `1`.

```bash
focusforge-cli hot-pixels frames/ --set hot-pixel-threshold=10 --json
```

## `sharpness-map`

```
focusforge-cli sharpness-map [OPTIONS] --out <OUT> <DIR>
```

Writes, for each frame, a map of its focus score on one scale for the whole
stack, so the same value means the same sharpness in every map. Frames are
read without alignment. A map holds each pixel's focus score divided by the
scale, the 99th percentile of the pixels' peak scores over the frames; a value
above 1 is sharper than the scale. A stack with no detail has scale 0 and maps
of zeros. Each map is an `f32` TIFF of the frames' size,
`<frame>-sharpness.tif`. The text output is the scale, then one row per frame
(index, file name, map) and, with `--composite`, a `composite` row.

| option | meaning |
|---|---|
| `--out <OUT>` | the folder the maps are written to; created if missing; required |
| `--composite <COMPOSITE>` | a composite image of the frames' size, written as `composite-sharpness.tif` on the frames' scale |
| `--json` | print the scale and the written maps as one JSON object |
| `--priority <low\|normal>` | `low` reads one frame at a time and leaves the other cores free; the maps are the same. Default `normal` |

A composite of another size or samples per pixel, a folder without frames, a
frame that cannot be read and an output folder that cannot be created exit `1`;
a failed run leaves no map behind.

```bash
focusforge-cli sharpness-map frames/ --out maps --composite result.tif
```

## `cache`

```
focusforge-cli cache [OPTIONS] <COMMAND>
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |

| subcommand | does |
|---|---|
| [`clear`](#cache-clear) | removes the saved alignment and brightness results |

### `cache clear`

```
focusforge-cli cache clear [OPTIONS]
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |

Removes the saved alignment and brightness results under `.scratch/stage-cache/`. It never
touches a cancelled run that `--resume` can continue, or any project. With
`--json` it prints `{"removed": <count>}`.

```
$ focusforge-cli cache clear
removed 1 stage cache entry
```

## `diagnostics`

```
focusforge-cli diagnostics [OPTIONS]
```

Packs this installation's logs, crash reports, a system summary, the graphics
adapter, the effective configuration and the version into one ZIP. The file
list is printed before the ZIP is written. The home folder and the user name
are removed from every text entry, no image data is included and nothing is
sent anywhere. See [Diagnostics and crash reports](../guide/diagnostics.md).

| option | meaning |
|---|---|
| `-o, --output <FILE>` | where to write the ZIP; without it a dated name in the current folder |
| `--include-minidumps` | include the crash dump files; they cannot be redacted and are marked in the file list |
| `--force` | overwrite the output file if it exists |

The command exits non-zero when the output file exists and `--force` is not
given, or when the ZIP cannot be written.

```bash
focusforge-cli diagnostics -o report.zip
```

## `check-update`

```
focusforge-cli check-update [OPTIONS]
```

| option | meaning |
|---|---|
| `--json` | print the result as JSON |

Asks the release server once whether a newer final release exists. The request
carries only the program version; nothing is downloaded or installed.

| code | meaning |
|---|---|
| `0` | this version is up to date |
| `3` | a newer release exists; its address is printed |
| `1` | the check failed (no network, a timeout, or an unusable answer); the reason is printed on stderr |

```
$ focusforge-cli check-update
FocusForge 0.1.0 is up to date
```

`--json` prints one document with an `outcome` of `up-to-date`, `newer` (with
`version` and `url`) or `failed` (with `reason`).

## `capture`

```
focusforge-cli capture [OPTIONS] <COMMAND>
```

A default build carries the `capture` commands with the `wemacro` (USB and
Bluetooth), `grbl`, `process` and `ccapi` backends; nothing has to be installed
for Bluetooth. The `simulator` backend needs `capture-simulator`. A build with
`--no-default-features` has no `capture` commands.

| option | meaning |
|---|---|
| `-h, --help` | print help |

| subcommand | does |
|---|---|
| [`plan`](#capture-plan) | the same calculator as [`step-plan`](#step-plan) |
| [`watch`](#capture-watch) | stacks the frames that arrive in a folder, one at a time |
| [`run`](#capture-run) | runs a rail capture: moves, settles, shoots and logs every position |
| [`search`](#capture-search) | sweeps a span in coarse steps and proposes the range where the subject is sharp |
| [`status`](#capture-status) | lists the runs in an output folder that did not shoot every position |
| [`devices`](#capture-devices) | lists the serial ports or Bluetooth devices a backend's port or device setting can name |
| [`test`](#capture-test) | moves the rail 1 mm, fires the trigger and waits for a frame |
| [`jog`](#capture-jog) | moves the rail by a step or a fine step |
| [`profile`](#capture-profile) | saves, lists, shows and removes hardware profiles |

### `capture plan`

```
focusforge-cli capture plan [OPTIONS]
```

A second spelling of [`step-plan`](#step-plan): the same settings, the same
output, the same exit codes.

| option | meaning |
|---|---|
| `--set <KEY=VALUE>` | as for [`step-plan`](#step-plan) |
| `--json` | print the plan as one JSON object |

### `capture watch`

```
focusforge-cli capture watch [OPTIONS] --output <FILE> <DIR>
```

Watches `<DIR>` (not its subfolders) for TIFF and RAW frames and folds each
one into a live `depth-map` stack as it arrives. Frames already in the folder
are taken first, in name order.

The live image is a preview: unaligned unless `--align` is given, and not
brightness equalised.

| option | meaning |
|---|---|
| `--set <KEY=VALUE>` | set a `depth-map` setting (see [`algorithms`](#algorithms)); repeatable. `featureless-smoothing` above 0 is refused |
| `--align` | align each frame to the first before folding it in, with the default aligner at `reference-policy=anchor`, `reference-frame=first` and otherwise its default settings; a frame that cannot be registered is folded unaligned |
| `--cpu` | align on the processor only, not the graphics card, as for [`stack`](#stack) (only in builds with graphics-card support) |
| `--frames <N>` | stop after this many accepted frames |
| `--idle-timeout <SECS>` | stop after this many seconds without a new accepted frame |
| `--settle-timeout <SECS>` | reject a file that stays unreadable this many seconds after its size stopped changing; default `10` |
| `-o, --output <FILE>` | write the live image here when the watch stops |
| `--zmap <FILE>` | also write the live source map here |
| `--json` | print one JSON object per line |

A frame is accepted once its size stays the same across two looks at the
folder (every 100 ms) and it can be read. A frame of another format, size or
sample count than the first is rejected with both layouts named, and the
watch goes on.

The watch stops after `--frames`, after `--idle-timeout` or on Ctrl-C, writes
what it has to `--output` (and `--zmap`) and exits `0`. When no frame
arrived, or a frame fails while being folded, it writes nothing and exits
`1`.

While frames arrive, the watch checks that every detailed part of the
subject came out sharp in some frame, in cells of 64 × 64 px. A gap between
two neighbouring frames is printed once on stderr, for example
`step too large between frame 3 and frame 4 (positions unknown): 12 cells, severity 0.62`;
severity runs from 0 to 1. The last report before the `stopped` line counts,
or `no focus gaps`.

With `--align`, a frame whose registration against the first frame fails is
folded as it is, and its human line ends with `diverged(<Reason>)`, for
example `accepted 1 IMG_0002.tif tiles=3 diverged(WeakMatch)`. When the GPU
stops responding during alignment, one line on stderr says so and the watch
aligns the remaining frames on the CPU.

The live image is a preview and is not brightness-matched. Without `--align`
it equals `stack --algorithm depth-map --no-align --no-crop --set equalize=false`
over the same frames. The finished image comes from [`stack`](#stack) over the
folder.

```
$ focusforge-cli capture watch shots --frames 3 -o live.tif
accepted 0 IMG_0001.tif tiles=4
accepted 1 IMG_0002.tif tiles=4
accepted 2 IMG_0003.tif tiles=3
no focus gaps
stopped frames: 3 frames, wrote live.tif
```

With `--json` every line has an `event`: `geometry` (once: `width`, `height`
and the `cells`), `accepted` (`index`, `file`, `tiles_updated`, `update_ms`,
`cells`: the frame's mean focus score per cell; `alignment`: how the frame was
registered, `{"status":"not-aligned"}` without `--align`,
`{"status":"reference"}` for the first frame with it, then the solver's
`{"status":"converged"}`, `"hit-cap"` or `"stalled"`, or
`{"status":"diverged","reason":"<reason>"}` for a frame folded as it is),
`rejected` (`file`,
`reason`) and `stopped` (`reason`: `frames`, `idle` or `interrupted`;
`frames`, `output`, `zmap` and `gaps`).

### `capture run`

```
focusforge-cli capture run [OPTIONS] --out <DIR>
```

`--start`, `--end` and `--step` are required unless `--resume` is given.

Shoots from `--start` to `--end` in steps of `--step`; the last position is
`--end`, so the shot count is the frame count [`step-plan`](#step-plan)
gives for that range. Each shot moves, settles, fires the trigger and waits
for the frame before the rail moves again.

| option | meaning |
|---|---|
| `--backend <NAME>` | the capture backend; `--help` lists the backends in this build. Required unless `--profile` names one |
| `--simulator-frames <DIR>` | source frames of the `simulator` backend, sorted by name |
| `--profile <NAME>` | a saved [hardware profile](#capture-profile); an option given here beats the profile |
| `--confirm-driver` | run the external driver a `process` profile names without asking (see [First-start confirmation](capture-driver-protocol.md#first-start-confirmation)) |
| `--profile-dir <DIR>` | the folder of profiles; default `capture-profiles` in the configuration folder |
| `--start <MM>` | first rail position in millimetres; may be negative; not needed with `--resume` |
| `--end <MM>` | last rail position in millimetres; not needed with `--resume` |
| `--step <MM>` | distance between two shots in millimetres; not needed with `--resume` |
| `-o, --out <DIR>` | the output folder: each run makes its own `live-stack-<date-time>` subfolder here for the frames and `capture-log.ndjson` |
| `--set <KEY=VALUE>` | set one of the values below; repeatable |
| `--resume [<NAME>]` | continue the run that did not finish: shoot only the positions missing from its log, then go on with the re-shoot passes. The run's own range and second-axis plan apply and `--start`, `--end`, `--step` are ignored. With several unfinished runs it lists them and exits `1`; `<NAME>` is a subfolder name from that list |
| `--json` | print the summary as one JSON object |

| id | meaning | default | allowed |
|---|---|---|---|
| `settle_s` | wait after a move before the trigger (s) | `1` | 0 to 60 |
| `prerun_mm` | overshoot against the run direction before the first shot and after a pause, so every position is approached from the same side (mm) | `0.5` | 0 to 20 |
| `post_shot_s` | wait after the trigger when no frame source reports the frame (s) | `1` | 0 to 60 |
| `frame_timeout_s` | how long to wait for a frame before the run stops (s) | `30` | 0.1 to 3600 |
| `reshoot_passes` | most re-shoot passes over focus gaps; `0` only reports them | `3` | 0 to 10 |
| `second_axis_start` | second-axis position of the first stack, in the axis's own unit | `0` | −10¹² to 10¹² |
| `second_axis_step` | second-axis distance between stacks | `0` | −10¹² to 10¹² |
| `second_axis_count` | number of second-axis positions; `0` shoots one stack and leaves the second axis alone | `0` | 0 to 10000 |

Every run makes a new subfolder of `--out` named `live-stack-<date-time>`
(`-2`, `-3`, … is appended when a start falls in the same second as another)
and prints it as `output: <path>`. Nothing already in `--out` is moved,
overwritten or deleted, so one folder can hold any number of runs.

Every shot appends one line to `capture-log.ndjson` in the run folder at once:
target and reported position in nanometres, time and file name. The log stays
valid after a stop or a crash. A run is unfinished while its log holds fewer
main-pass shots than positions, and for a second-axis run while a position is
missing; a stopped, a failed and a crashed run look the same. `--resume` finds
the unfinished runs in `--out` and its direct subfolders (a log directly in
`--out` counts as that folder's own run), and takes the only one;
[`capture status`](#capture-status) lists them. A step below the rail's minimum
step, or a position outside its travel, is refused before the rail moves.

When the rig delivers frames, they are then checked for focus gaps in rail
order. Each pass shoots once more at the middle of every remaining gap, up
to `reshoot_passes` passes; a gap narrower than twice the rail's minimum step
is not shot. A shot whose frame never arrived, from a frame source that ties
files to shots (the `folder` part below), is re-shot in the same passes; its
shot line ends `no frame arrived (<why>)`. Each frame scored prints
`checking sharpness: frame <k> of <N>` on stderr; Ctrl-C ends the check after
the frame being scored. A run stopped once its main pass is complete is not
unfinished, so it prints no resume command.

With `second_axis_count` above 0 and a backend with a second axis, such as a
turntable, the run shoots one full stack per second-axis position into its
own folder `position-<index>-<value>-<unit>`, each with its own log, so
[`stack`](#stack) over the output folder finds one stack per position.

| code | meaning |
|---|---|
| `0` | no focus gap remains and every position has a frame |
| `3` | focus gaps remain, each printed with its rail interval, or positions are still without a frame, printed as `still without a frame: <positions> mm` |
| `1` | a refusal, or a rail, trigger or frame failure; an unfinished run's failure prints the command that resumes, ending in `--resume <run folder name>` |
| `130` | cancelled with Ctrl-C; the rail stops at once and, for an unfinished run, the command that resumes is printed |

On Linux and macOS `kill -USR1 <pid>` pauses at the next shot and a second
one continues.

```
$ focusforge-cli capture run --profile macro-rail \
    --start 0 --end 2 --step 0.1 -o shots --json
{"status":"completed","shots":21,"taken":21,"total":21,"log":"shots/live-stack-2026-12-02-140509/capture-log.ndjson","output":"shots/live-stack-2026-12-02-140509"}
```

### `capture search`

```
focusforge-cli capture search [OPTIONS] --from <MM> --to <MM> --step <MM> --out <DIR>
```

Finds the range to capture when the subject's depth is not known: sweeps
from `--from` to `--to` in coarse steps, shooting at each position, and
proposes the range where the subject is sharp. The rig needs a frame source.

| option | meaning |
|---|---|
| `--backend <NAME>` | as for [`capture run`](#capture-run) |
| `--simulator-frames <DIR>` | as for [`capture run`](#capture-run) |
| `--profile <NAME>` | as for [`capture run`](#capture-run) |
| `--confirm-driver` | as for [`capture run`](#capture-run) |
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |
| `--from <MM>` | first position of the sweep in millimetres; may be negative |
| `--to <MM>` | last position of the sweep in millimetres |
| `--step <MM>` | distance between two sweep positions in millimetres |
| `-o, --out <DIR>` | the output folder: each sweep makes its own `search-<date-time>` subfolder here for the sweep frames and their log |
| `--set <KEY=VALUE>` | set `settle_s`, `prerun_mm`, `post_shot_s` or `frame_timeout_s` (see [`capture run`](#capture-run)); repeatable |

It prints one line per position with the number of subject cells sharpest
there, then the range, widened by one step on each side:

```
$ focusforge-cli capture search --profile macro-rail \
    --from 0 --to 7 --step 0.5 -o sweep
0 mm  0 subject cells  frame-0000.tif
...
2.5 mm  8 subject cells  frame-0005.tif
...
proposed range: --start 1 --end 3
```

Pass the range to [`capture run`](#capture-run) with the step from
[`step-plan`](#step-plan), into another folder: the sweep frames are not part
of the capture. When no subject is found, or the subject runs past the span,
no range is proposed and the command exits `1`. Every sweep goes into its own
`search-<date-time>` subfolder of `--out`, printed as `output: <path>`; a
second sweep is never refused and nothing in `--out` is touched. A sweep is not
listed as an unfinished run. After the sweep each frame scored prints
`checking sharpness: frame <k> of <N>` on stderr. Ctrl-C stops the rail, or
ends the scoring after the frame being scored, and exits `130`.

### `capture status`

```
focusforge-cli capture status [OPTIONS] --out <DIR>
```

Lists the runs in `--out` that did not shoot every position, newest first, as
[`capture run --resume`](#capture-run) finds them. It opens no rig and writes
nothing.

| option | meaning |
|---|---|
| `-o, --out <DIR>` | the output folder to look in |
| `--json` | print the runs as one JSON object |

One line per run: the folder name, then `<done> of <total> shots`; a folder
without an unfinished run prints `no unfinished run` and exits `0`.

```
$ focusforge-cli capture status -o shots
live-stack-2026-12-02-140731  8 of 21 shots
live-stack-2026-12-02-140509  1 of 21 shots
```

With `--json` the object is `{"unfinished":[{"folder","done","total","started_unix_ms"}]}`,
in the same order.

### `capture devices`

```
focusforge-cli capture devices [OPTIONS] <BACKEND>
```

Lists the devices that the port or device setting of `<BACKEND>` can name:
`wemacro` and `grbl`. It reads the system's serial port table, or with
`--transport bluetooth` scans for Bluetooth LE devices for about 10 s. It opens
no port and connects to nothing.

| option | meaning |
|---|---|
| `--transport <usb\|bluetooth>` | how the rail is reached, for a backend that has a transport; `usb` is the default |

One line per device: the value to set, then what the system says of it
(`vid:pid`, and the product and manufacturer where it gives them). The device a
left-out setting picks ends in `(automatic)`. When none is picked, the last
line is `no automatic choice:` and the reason; an empty list prints `no device
found`. `grbl` has no automatic choice, so it lists its ports alone. The command
exits `0` when it could list. An unknown backend, or one without a device
setting, is refused with the backends that have one; `--transport` on a backend
without it is refused with that backend's own unknown-setting text.

```
$ focusforge-cli capture devices wemacro
/dev/ttyUSB0  0403:6001 · FT232R USB UART · FTDI  (automatic)
/dev/ttyUSB1  1a86:7523 · USB Serial
```

### `capture test`

```
focusforge-cli capture test [OPTIONS]
```

Checks the connection: reads the rail's position, moves it 1 mm, reads it
back, fires the trigger, waits for one frame and returns the rail to where it
started. It prints one line per step, then `result: <sentence>` saying in
words how the test ended and why, then `outcome: <id>` as the last line, and
exits `0` for `ok`, otherwise `1`.

| option | meaning |
|---|---|
| `--backend <NAME>` | as for [`capture run`](#capture-run) |
| `--simulator-frames <DIR>` | as for [`capture run`](#capture-run) |
| `--profile <NAME>` | as for [`capture run`](#capture-run) |
| `--confirm-driver` | as for [`capture run`](#capture-run) |
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |
| `-o, --out <DIR>` | where the test frame lands; by default a temporary folder, removed afterwards |
| `--set <KEY=VALUE>` | set `frame_timeout_s` |
| `--json` | print the steps, the result sentence (`summary`) and the outcome as one JSON object |

When the frame carries a capture time, the `frame` step ends with the camera
clock's offset from this computer (`camera clock +3600.412 s from this
computer`) and the JSON gains `clock_offset_s`. With `--profile` naming a
profile whose frames part is `folder`, an `ok` test also stores that offset,
rounded to milliseconds, as `clock_offset_s` in the profile's frames settings
(`saved clock_offset_s = <x> in profile <name>`, JSON `saved_to`) and leaves
every other key as it was; nothing is stored without `--profile` or after a
test that did not end `ok`. A file the frame source refused while the test
waited is printed as `rejected <file>: <reason>`.

A rig without a frame source passes: its `frame` step reads
`not checked: no frame source`, the result line says the frame was not
checked, and the outcome is `ok`. A trigger the backend cannot fire leaves the
`fire` and `frame` steps not checked, with the backend's reason on the `fire`
step, and ends `capability-missing`.

| outcome | meaning |
|---|---|
| `ok` | every step passed, or only the frame step was not checked because the rig has no frame source |
| `backend-not-available` | this build lacks the backend; the message lists the ones it has |
| `device-not-found` | the device could not be opened |
| `device-not-responding` | the device stopped answering, or a call timed out |
| `axis-did-not-move` | the rail refused the move or ended off the target |
| `trigger-failed` | the trigger reported a failure |
| `no-frame-arrived` | no frame arrived within `frame_timeout_s` |
| `capability-missing` | the trigger cannot fire, or a step failed because the backend does not support it |
| `driver-protocol-error` | an external driver broke the [driver protocol](capture-driver-protocol.md) |
| `stopped` | the test was stopped before it finished |

### `capture jog`

```
focusforge-cli capture jog [OPTIONS] --by <N>
```

Moves the rail by `N` steps and prints the new position read back from the
rail. A step below the rail's minimum step is raised to it, with a note. A
jog that would leave the rail's travel exits `1` and the rail stays.

| option | meaning |
|---|---|
| `--backend <NAME>` | as for [`capture run`](#capture-run) |
| `--simulator-frames <DIR>` | as for [`capture run`](#capture-run) |
| `--profile <NAME>` | as for [`capture run`](#capture-run) |
| `--confirm-driver` | as for [`capture run`](#capture-run) |
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |
| `--by <N>` | number of steps; negative moves toward the low end |
| `--fine` | use the fine step |
| `--set <KEY=VALUE>` | set one of the values below |

| id | meaning | default | allowed |
|---|---|---|---|
| `jog_step_um` | one step (µm) | `100` | 1 to 10000 |
| `fine_jog_step_um` | one fine step (µm) | `2` | 0.1 to 100 |

### `capture profile`

```
focusforge-cli capture profile [OPTIONS] <COMMAND>
```

A profile is a TOML file `<NAME>.toml` in the profile folder. It names a
backend with its own settings and holds the `capture run` and `capture jog`
values above, except `reshoot_passes` and the `second_axis_*` values. It may
name another backend that fires the camera (`[trigger]`) or delivers the
frames (`[frames]`) while the first one moves the rail. A name uses letters,
digits, `-` and `_`.

```
backend = "wemacro"

[backend-settings]
port = "/dev/ttyUSB0"
pulses_per_mm = 6400

[frames]
backend = "ccapi"

[frames.settings]
host = "192.168.1.20"

[mechanics]
settle_s = 1.5
```

| option | meaning |
|---|---|
| `-h, --help` | print help |

| subcommand | does |
|---|---|
| [`save`](#capture-profile-save) | saves a profile, replacing one of the same name |
| [`list`](#capture-profile-list) | lists the saved profiles |
| [`show`](#capture-profile-show) | prints a profile's file |
| [`remove`](#capture-profile-remove) | deletes a profile |

The backends and their settings:

| backend | feature | settings |
|---|---|---|
| `simulator` | `capture-simulator` | `frames`, a folder of source frames (required); `fault`, to make the rig fail the way a [`capture test`](#capture-test) outcome names; `turntable_degrees = [low, high]` adds a second axis in whole degrees; `frames_span_mm = [low, high]` lays the frames over that rail range; `defocus_after = N` blurs the shots numbered `N` or higher; `frame_source = false` leaves the rig without a frame source, so [`capture test`](#capture-test) passes with the frame step not checked; `report_travel = false` makes the axis report no travel; `provenance = "read"` makes it report a read position instead of a counted one |
| `wemacro` | `capture-wemacro` | `transport`, `usb` (default) or `bluetooth`; `port`, the serial device for USB; `device`, the controller's Bluetooth address; `pulses_per_mm` and `speed_mm_s`, the rail's calibration. The controller reports no position, so the position is counted from the pulses sent; a move ends on the controller's end-of-move status, under a watchdog |
| `grbl` | `capture-grbl` | a GRBL controller over a serial line: `port` (required), `baud` (default `115200`), `axis` (`X`, `Y` or `Z`, default `Z`), `trigger_output` (`none`, the default, `coolant` or `spindle`, to fire the camera), `pulse_ms` (default `100`), `banner_timeout_s`, `motion_timeout_s` and `home_on_connect` |
| `ccapi` | `capture-ccapi` | a Canon camera over its own network through Camera Control API, only as `[trigger]` or `[frames]`; `host` (required), `https` (default `true`), `port` (default `443` with HTTPS, `8080` without), `certificate`, the pinned `sha256:` fingerprint of the camera's certificate (HTTPS only), `fire_timeout_s`, default `10`. Linux, macOS and Windows |
| `folder` | `capture-folder` | frames from a camera's drop folder, only as `[frames]`; `dir` (required), `match_by_time` (default `true`), `clock_offset_s`, `tolerance_s` (default `1.5`), `poll_s` (default `0.1`), `settle_s` (default `10`). Linux, macOS and Windows |
| `process` | `capture-process` | an external driver program: `command`, `args` and its timeouts; see the [driver protocol](capture-driver-protocol.md) |

The `folder` part (feature `capture-folder`, on by default) takes frames from a
local folder that a camera's own upload (FTP to your server, Wi-Fi sync, a card
reader) writes into. It delivers frames only: name it as `[frames]`, never as
`[trigger]`. Its settings are `dir` (required), `match_by_time` (default `true`),
`clock_offset_s` (the camera's
clock minus this computer's, any number; absent until measured), `tolerance_s`
(default `1.5`), `poll_s` (default `0.1`) and `settle_s` (default `10`). A
file is used only once it is fully written and its EXIF capture time (with
sub-seconds where the camera writes them) lies within `tolerance_s` plus the
file's own exposure time of the fired shot's time plus the offset. The file is
copied into the run folder; the drop folder is only read. Every other file is
reported as `rejected <file>: <reason>`, in JSON as a `rejected` event, as soon
as it is seen, also while a shot still waits for its file, and is never stacked.
Files already in the folder when the run starts are never used;
one line, `note: N files were already in the folder and are ignored (<folder>)`,
counts them. A shot whose file does not arrive within
`frame_timeout_s` is logged without a frame, naming the rejected files seen
meanwhile; the run goes on and the re-shoot passes shoot that position again.
[`capture test`](#capture-test) measures the offset; run
it once before the first run and again after a clock or time-zone change.

With `match_by_time = false` the time check is off: every file that appears in
the folder after the run starts is a new frame, with no offset, tolerance, late
or duplicate check. The files that appear together go to the shots in order of
their EXIF capture time (the file's modified time when it has none), one file
per shot; a shot with no new file ends the run with `no frame arrived`. Files
already in the folder are still ignored and counted in the one note. The
offset and tolerance are not used, and `capture test` measures and stores no
offset; its `frame` step says so.

The `ccapi` backend needs the camera set up from its own menu first: turn on
Camera Control API in the communication settings, choose HTTP or HTTPS and
their ports, leave user authentication off, and join the camera to a Wi-Fi
network the computer is on (or the computer to the camera's own access
point). The camera's screen shows its address; that is `host`.

Over HTTPS the camera presents a certificate it signed itself, so the backend
trusts exactly one certificate: the one whose SHA-256 fingerprint the profile
pins as `certificate`. Without a pin, the first connect refuses, and its error
shows the fingerprint the camera presents and the setting to save. Compare it
with the one `openssl s_client -connect <host>:443 </dev/null | openssl x509
-noout -fingerprint -sha256` prints, then save it with
`--trigger-set certificate=sha256:<hex>` and
`--frames-set certificate=sha256:<hex>`. Case and `:` separators in the hex
digits do not matter. A camera presenting another certificate later is
refused as a changed certificate until the profile pins the new one; nothing
writes the pin for you. With `https = false` the camera talks plain HTTP and
`certificate` is refused.

Each fire presses the shutter over the network and returns once the shutter
time and the self-timer the camera reports have passed. Every new RAW or TIFF
file the camera reports is downloaded into the session folder, whoever fired
it, so `frames = ccapi` alone also delivers the shots a rail fires through its
cable. Of a RAW+JPEG pair only the RAW file arrives; a body set to JPEG or
HEIF only delivers nothing. `frame_timeout_s` must cover the exposure, the
download and, with long-exposure noise reduction on, a dark frame as long as
the exposure. A camera that stays off the network for more than 20 seconds
ends the run; [`capture run --resume`](#capture-run) picks it up again.

#### `capture profile save`

```
focusforge-cli capture profile save [OPTIONS] --backend <ID> <NAME>
```

| option | meaning |
|---|---|
| `--backend <ID>` | the backend |
| `--backend-set <KEY=VALUE>` | a setting of the backend; repeatable. A value that reads as a TOML number, boolean or array is stored as one, anything else as text |
| `--trigger <ID>` | the backend that fires the camera |
| `--trigger-set <KEY=VALUE>` | a setting of the trigger backend; repeatable; needs `--trigger` |
| `--frames <ID>` | the backend that delivers the frames |
| `--frames-set <KEY=VALUE>` | a setting of the frames backend; repeatable; needs `--frames` |
| `--set <KEY=VALUE>` | a `capture run` or `capture jog` value; repeatable |
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |

Prints the path of the written file.

#### `capture profile list`

```
focusforge-cli capture profile list [OPTIONS]
```

| option | meaning |
|---|---|
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |

#### `capture profile show`

```
focusforge-cli capture profile show [OPTIONS] <NAME>
```

| option | meaning |
|---|---|
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |

#### `capture profile remove`

```
focusforge-cli capture profile remove [OPTIONS] <NAME>
```

| option | meaning |
|---|---|
| `--profile-dir <DIR>` | as for [`capture run`](#capture-run) |
