<p align="center">
  <img src="assets/wordmark-horizontal.svg" alt="FocusForge" width="420">
</p>

<h1 align="center">FocusForge</h1>

<p align="center">A cross-platform focus stacking application with a full retouching editor and focus rail capture.</p>

<p align="center">
  <a href="LICENSE"><img alt="License: GPL v3" src="https://img.shields.io/badge/license-GPLv3-blue.svg"></a>
  <img alt="Rust edition 2024" src="https://img.shields.io/badge/rust-edition%202024-orange.svg">
  <a href="https://github.com/jjjsood/FocusForge/actions/workflows/check.yml"><img alt="CI" src="https://github.com/jjjsood/FocusForge/actions/workflows/check.yml/badge.svg"></a>
  <a href="https://github.com/jjjsood/FocusForge/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/jjjsood/FocusForge"></a>
</p>

<p align="center">
  <img src="docs/assets/readme-hero.png" alt="FocusForge showing a real Mantis source frame and its stacked composite" width="100%">
</p>

<p align="center">
  <a href="https://youtu.be/IZVMKWWpyYw"><img src="https://img.youtube.com/vi/IZVMKWWpyYw/hqdefault.jpg" alt="Watch the FocusForge promo video on YouTube" width="480"></a>
  <br>
  <a href="https://youtu.be/IZVMKWWpyYw">Watch the promo video</a>
</p>

## Features

**Shooting the stack**
- Drive a motorised focus rail from the Live stack tab or with `focusforge-cli capture run`: every position is moved to, shot and logged, and an unfinished run resumes
- Use a WeMacro rail over USB or Bluetooth, a GRBL controller, a Canon camera over its network, a camera's upload folder or your own driver program
- Subject depth unknown? A coarse sweep proposes start and end (Find range, or `focusforge-cli capture search`)
- Watch the stack build as frames arrive, and have gaps between focus steps shot again; `focusforge-cli capture watch` also stacks a folder with no rail at all

**From shoot to sharp image**
- Drop in a focus bracket straight from the camera, camera RAW, TIFF or JPEG, and get one image sharp from front to back
- Shot several subjects in one session? FocusForge sorts the card into separate stacks from what the camera recorded; check the split before it runs, see why with `focusforge-cli stack --explain`, or drag one project card onto another to merge two
- Long brackets of high-resolution frames run on an ordinary computer: the whole stack never has to fit in memory, only one frame's working memory does (see [What your computer needs](#what-your-computer-needs))
- Shot handheld, or your lens breathes while focusing? Frames are lined up first, the edges trimmed to what every shot covers and flicker between shots evened out
- Defective sensor pixels are replaced from their neighbours before stacking: hot pixels are found automatically, any other pixel through a mask file; `focusforge-cli hot-pixels` lists the hot ones
- Three methods to choose from: Details as the all-rounder, Soft transitions for gentler blends between frames, Focus map for the most coherent source map to pick from; Details and Focus map can also blend clear sky smoothly
- Plan a bracket before shooting: the step calculator turns lens or objective, magnification, overlap and depth range into a focus step, frame count, duration and disk need, in the window or with `focusforge-cli step-plan`
- See which frames hold the sharpest areas: the Analytics overlay and `focusforge-cli sharp-areas` count them per image; the command also reports how far neighbouring frames overlap, so a gap between focus steps shows; the Analytics overlay draws the same overlap as a bar
- Write a sharpness map per frame, and for a finished image, on one scale with `focusforge-cli sharpness-map`, to compare how sharp each is
- Fast on a graphics card, the same result without one; where the graphics share the computer's memory, FocusForge measures which is faster and remembers it; the window also starts where only a software renderer is available
- RAW stacks keep highlights above white until the final image is written

**Fixing what the stack got wrong**
- Halos, ghosting or a misplaced bristle? Brush in the right frame by hand with a soft brush
- The function bar holds Brush and Pipette; each opens a flyout with its settings, kept between sessions, and a preview shows the stroke before you paint it
- An overlay on the result shows which shot every part came from (Depth), so you know where to paint from, or where the image is sharp (Focus Peaking); `o` switches it, `Shift+o` changes the mode
- Unlimited undo, and every version of the edit kept: go back, try another direction, export any of them

**Working through a whole session**
- Use the desktop app, or script the same steps from the command line
- Pan with two fingers and pinch to zoom on a macOS trackpad, a Windows precision touchpad or under Linux X11; **Settings → Input** turns the gestures off
- The window speaks English, German, French, Spanish and Italian: pick one under **Settings → Appearance → Language** (the default follows your system language, English where it has none); the change applies after a restart
- Stack folders, files and NumPy arrays from a Python script or notebook (see [Use FocusForge from Python](docs/reference/python.md))
- Pause, cancel and pick up long runs later without starting over; a program can cancel a run with a file and follow its progress in another
- Stack or edit the selected photos straight from Lightroom Classic or darktable and get the result back in the catalogue; the plug-ins are in [`integrations/`](integrations/), not in the installers or archives (see [the setup steps](docs/reference/host-integration.md))
- Check a run before it starts: `focusforge-cli stack --dry-run` shows the resolved settings and the projects it would write
- Get a picture straight from a folder: `focusforge-cli stack --image png` writes one image per stack and no project
- Start the window on a folder with `focusforge-gui --open <folder>`, or fuse it at once with `--fuse <folder>` and `--algorithm` and `--set` to choose the method and its settings
- Save your favourite settings as presets; re-run only the one stack you want to tweak
- A summary after each batch shows which stacks worked, so nothing goes missing quietly
- Problems and notices collect in one place, and reach you as a system notification while you're in another app

**Delivering the result**
- Export TIFF, PNG or JPEG with your camera metadata, colour profile and keywords intact; the file name carries the stacking method
- Hand a RAW stack's result to a raw converter as a linear DNG, with exposure and white balance adjustable there
- If something breaks, FocusForge packs a privacy-safe report you can send in

## Install

Linux: install the matching `.deb` or run its AppImage from [Releases](https://github.com/jjjsood/FocusForge/releases), or build from source.
macOS: open the matching `.dmg` from [Releases](https://github.com/jjjsood/FocusForge/releases) and drag it to Applications, or build from source.
Windows: run the matching `.msi` from [Releases](https://github.com/jjjsood/FocusForge/releases), or unpack the portable `.zip` anywhere without installing it or needing administrator rights (a `focusforge-data` folder beside the programs keeps settings and logs with them), or build from source; no Visual C++ redistributable is needed. See [getting started](docs/getting-started.md) for paths and `winget`.

## What your computer needs

It is the **free** RAM that counts, not the RAM installed. For stacks up to about 26 megapixels plan on 5 GB free; larger frames and more frames need more. The least that works for each kind of frame is in [How much free RAM a stack needs](docs/free-ram.md). A graphics card is optional and the result is the same without one.

The [installation chapter](docs/getting-started.md#what-your-computer-needs) lists what else a computer needs.

## Quick start

### Build

Rust `1.95.0`, pinned in `rust-toolchain.toml` and picked up by `rustup`.

```bash
sudo apt install libfontconfig1-dev   # Debian/Ubuntu-family hosts
cargo build --release
```

Produces `target/release/focusforge-cli` and `target/release/focusforge-gui`,
with GPU acceleration built in.

### Stack a folder

```bash
target/release/focusforge-cli stack path/to/frames/ --algorithm laplacian --image
```

Writes one TIFF per detected stack, beside the frames or in the folder `-o` names. To keep
a project you can retouch, leave `--image` out and export from it:

```bash
target/release/focusforge-cli stack path/to/frames/ --algorithm laplacian
target/release/focusforge-cli export path/to/frames/frames.ffp -o out.tif --zmap zmap.tif
```

`stack` aligns, auto-crops and fuses the frames into one `.ffp` project per
detected stack; `export` renders it into `out.tif` (or `.png`, `.jpg`) and writes
its per-pixel source map `zmap.tif`. See [stacking](docs/guide/stacking.md) for the
other algorithms and [batch runs](docs/reference/batch-runs.md) for a folder
that holds more than one stack.

The Mantis photographs and derived comparison image are used only within this
project; see [their image rights notice](docs/assets/README.md).

## Network use

FocusForge makes one request over the internet: at start, in the background, it asks
the release server whether a newer final release exists. The request is a
single HTTPS GET that waits at most 5 seconds and carries only the client
name `FocusForge/<version>`: no identifier, setting or file data. Nothing is
downloaded or installed, and a failed check stays silent. Turn it off with
**Settings → About → Check for updates at start**; with it off no request is
made. **Check now** and `focusforge-cli check-update` run the same check on
demand. A capture set up with a Canon camera also talks to that camera, at the
address you give.

## Documentation

[Read the manual online](https://jjjsood.github.io/FocusForge/); its mdBook source
is in [`docs/`](docs/README.md). It covers focus stacking and shooting practice,
[getting started](docs/getting-started.md), the window, stacking, alignment,
retouching, checkpoints, export and settings, troubleshooting and a glossary.
The appendix has the reference for every `focusforge-cli` subcommand.

## Help others find FocusForge

FocusForge is free and grows by word of mouth. When you share an image you
stacked with it, one line under the picture helps the next photographer find it:

```text
Focus stacked with FocusForge · github.com/jjjsood/FocusForge
```

Thank you for passing it on.

## Contributing

Open pull requests against `develop`. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for layout, tests and the contribution gate;
[Code of Conduct](CODE_OF_CONDUCT.md), [Security policy](SECURITY.md) and [changelog](CHANGELOG.md) set community standards.

## License

GPL version 3 only (`GPL-3.0-only`). See [LICENSE](LICENSE). FocusForge is
GPLv3 because Slint is used under its GPLv3 licensing option, which is what
makes the whole application GPLv3 rather than a more permissive license;
dependency licenses are held to a compatible allowlist and enforced by `cargo
deny check licenses`.

Additional terms under GPLv3 section 7 apply, and [NOTICE](NOTICE) holds their
binding wording. In short: under §7(b), every copy and every modified version
keeps the attribution "Copyright © 2026 Johannes Sood" in the Appropriate Legal
Notices it displays; under §7(c), a modified version is marked in reasonable
ways as changed, with a visible statement that it is modified and by whom; under
§7(e), the license grants no right to use the name "FocusForge" or its logos, wordmark or app icon
as the name or identity of a modified version, which may not present itself as
the official FocusForge but may state that it is based on FocusForge.
[TRADEMARKS.md](TRADEMARKS.md) explains the name policy.

`focusforge-cli --version` prints the legal notice; in the window it is under
**Settings → About**.

This software is based in part on the work of the Independent JPEG Group,
carried by the `jpeg-encoder` crate's JPEG export path.
