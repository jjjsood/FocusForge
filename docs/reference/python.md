# Use FocusForge from Python

The `focusforge` package stacks folders, files and NumPy arrays from a script or
a notebook. It runs the [command-line program](cli.md#stack) that comes with it,
so its algorithms and settings are the ones listed there. The repository holds
an example notebook, `python/examples/focusforge.ipynb`.

## Install

```bash
pip install focusforge
```

It needs Python 3.10 or newer and installs `numpy` and `tifffile` with it. There
are wheels for Linux x86_64 (glibc 2.28 or newer), macOS arm64 and Windows
x86_64.

## Stacking one stack

```python
import focusforge as ff

result = ff.stack("frames/", "laplacian", auto_crop=False)
result          # in a notebook: shows a preview
result.image    # the stacked image as a NumPy array
```

`stack(images_or_folder, algorithm="laplacian", *, out=None, project_dir=None,
gpu=True, progress=True, args=(), **params)` returns a `StackResult`.

| Parameter | Meaning |
|---|---|
| `images_or_folder` | A folder of frames, a sequence of image file paths, or an iterable of NumPy arrays. A sequence is one stack in the order given. Your files are never written. |
| `algorithm` | An algorithm id from `algorithms()`. It overrides the algorithm of a preset; pass `None` to take the preset's. |
| `out` | A folder to keep the exported image and Z-Map TIFFs in. |
| `project_dir` | A folder to keep the project file in. For a sequence, the frames the project reads are kept there too, in `<name>-frames` (linked where possible, so keep the listed files). |
| `gpu` | `False` forces the CPU path. |
| `progress` | `True` prints progress, `False` leaves it out (other messages still appear). A function is called with each progress record, a dict with `stage`, `done` and `total`, on another thread. |
| `args` | Further `focusforge-cli stack` options, passed as they are, such as `["--preset", "/home/me/macro.toml"]`. Paths in them must be absolute. |
| `**params` | Settings by name, with `_` for `-`: `auto_crop=False` sets `auto-crop`, `weight_exponent=2.0` sets `weight-exponent`. |

Auto-crop is on unless you turn it off, so the result can be a few pixels
smaller than the frames.

## Stacking a folder of stacks

```python
for result in ff.stack_all("session/", out="results/"):
    print(result.identity, result.ok, result.error)
```

`stack_all(folder, algorithm="laplacian", *, out=None, project_dir=None,
gpu=True, progress=True, args=(), **params)` takes a folder, splits it into
stacks as described under
[Batch runs from the command line](batch-runs.md#splitting-a-folder-into-stacks)
and returns one `StackResult` per stack. The other parameters are those of
`stack`. A stack that fails has `ok` set to `False` and says why in `error`.

## Results

A `StackResult` has these attributes.

| Attribute | Content |
|---|---|
| `identity` | The name of the stack: the input folder for a single stack, the stack's own name in a batch, `stack-NNN` for a sequence. |
| `ok` | Whether the stack completed. |
| `error` | Why it failed, else `None`. |
| `image` | The stacked image, `uint16`, shape (H, W, 3) or (H, W). |
| `zmap` | `uint16`, shape (H, W): the index of the frame each pixel came from, or `ff.NO_SOURCE` (65535) where no frame supplied it. |
| `project` | The project file, only with `project_dir=`. |
| `image_path` | The exported image, only with `out=`. |
| `zmap_path` | The exported Z-Map, only with `out=`. |

In a notebook a result displays as an 8-bit preview of at most 512 pixels a
side.

## Algorithms and errors

`algorithms()` returns what `focusforge-cli algorithms --json` prints: every
algorithm with its settings, their ranges and defaults.

A run that FocusForge refuses or fails raises `FocusForgeError` with its
message. In `stack_all`, a single failed stack does not raise; the call raises
when the whole run is refused or a completed stack cannot be exported. `stack`
also raises `ValueError` for a folder that holds several stacks or an unusable
frame, and `FileNotFoundError` for a listed file that does not exist.

Interrupting a run (the stop button of a notebook, or Ctrl+C) cancels it and
raises `KeyboardInterrupt`. Interrupt again to end it at once.

## Environment variables

| Variable | Default | Effect |
|---|---|---|
| `FOCUSFORGE_CLI` | the `focusforge-cli` installed with the package | The path of another `focusforge-cli` to run. `PATH` is never searched. If it names no file, the call raises `FileNotFoundError`: `FOCUSFORGE_CLI points to <path>, which is not a file`. |
| `FOCUSFORGE_CACHE_DIR` | `~/.cache/focusforge` | Where temporary files go, and the folder the program runs in. It is created on first use. |

## Large stacks and speed

Arrays reach the program as temporary files, removed after the run unless
`project_dir=` keeps them beside the project. On Linux the temporary files of a
list of arrays are held in memory (`/dev/shm`) when they take at most half of
the free memory; otherwise they go to the cache folder, with a warning. Other
systems use the cache folder.

For a large stack, pass a generator, so that only a few frames are in memory at
a time. Its frames are staged in the cache folder:

```python
from pathlib import Path

import tifffile

paths = sorted(Path("frames").glob("*.tif"))
result = ff.stack(tifffile.imread(path) for path in paths)
```

Every call starts the program anew, which sets a floor on the time per stack:
with the GPU, a 20-frame stack of 2-megapixel images takes up to about 1.5 s,
and even a tiny one about half a second. For images of a few megapixels, try
`gpu=False`.

## Limits

- Arrays must be `uint8` or `uint16`, of shape (H, W) or (H, W, 3), and all
  frames of a stack alike. They pass through temporary files.
- A batch runs its stacks one after another.
- A run cannot be resumed; start it again.
- The program in the wheel has no camera capture.
- Wheels exist only for Linux x86_64 (glibc 2.28 or newer), macOS arm64 and
  Windows x86_64, for Python 3.10 or newer.
