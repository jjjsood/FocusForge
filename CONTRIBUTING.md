# Contributing

## Repository layout

```
crates/core/   TIFF and RAW I/O, tiles, stacking and alignment algorithms, the
               Z-Map, the retouch op log, its brush-stroke blend and the
               brush-circle preview, the overlay blend (rainbow palette and
               focus-peaking weight), the job
               engine (pause/resume/cancel over tile-sized work units), the
               stage cache, grouping proposals, the `.ffp` project container
               and its checkpoint history (op log, render from the stored
               composite, image export in TIFF, PNG and JPEG), the update
               check (`update`: version comparison and one HTTPS GET through
               `ureq`; tests and `FOCUSFORGE_RELEASE_URL` point it at a local
               server)
crates/gpu/    the shared wgpu device, WGSL fusion/warp/blend, brush-preview
               and sharpness (scale, map tiles, sharp-area and overlap
               scoring) kernels, each with a CPU twin, and the tile-scheduler
               pipeline that runs them, behind the `gpu` feature (on by
               default). An allocate-and-back-off probe at startup discovers
               the device's usable VRAM budget, mirroring `crates/core`'s own
               host-memory budget one crate over
crates/cli/    focusforge-cli, the headless interface: every algorithm,
               every batch-run control (grouping, presets, resume, review,
               the stage cache), the retouch op list, `history` and `export`
               are reachable here
crates/diagnostics/ the shared `tracing` subscriber (stderr sink, rotating
               JSON Lines file), the panic hook and its in-memory flight
               recorder, the native-crash monitor process and the
               diagnostics bundle writer -- linked only by `crates/cli` and
               `crates/gui`, never by `crates/core` or `crates/gpu`
crates/capture/ the hardware-neutral half of capture: the axis, trigger and
               frame-source contracts, their capabilities and errors, the run
               sequencer, range search, gap re-shoot, hardware profiles,
               folder watching and a simulator -- no hardware I/O crate
crates/capture-backends/ one cargo feature per capture backend (`simulator`,
               `wemacro` for USB and Bluetooth, `grbl`, `process`, `ccapi`,
               `folder`); `crates/cli` and `crates/gui` forward each as
               `capture-<name>`, all on by default except `capture-simulator`
crates/ui/     focusforge-ui: the main window's `.slint` sources and their
               generated Rust bindings (and the test-theme probe), compiled
               once and depending on nothing but `slint`
crates/ui-comparison/   focusforge-ui-comparison: the detached comparison
               window, generated in its own crate
crates/ui-theme-sheet/  focusforge-ui-theme-sheet: the developer theme sheet,
               compiled only behind `focusforge-gui`'s `theme-sheet` feature
crates/gui/    focusforge-gui: a Slint window shell (function bar, dock, tab
               strip, projects overlay, settings modal), a wgpu-backed canvas
               that renders a composite/Z-Map pair and, in editor mode, a
               brush and pipette over live strokes blended on the GPU with a
               CPU fallback, a fuse worker that drives `crates/core`'s own job
               engine on a background thread, a load worker that walks a
               folder, reads frame metadata and decodes thumbnails off the
               event-loop thread, and a keyboard/mouse binding table read from
               `settings.toml`
integrations/  optional host plug-ins: `lightroom/focusforge.lrplugin/` is the
               Lightroom Classic plug-in and `darktable/focusforge/` the darktable
               script; the host-free Lua core, `focusforge_handoff.lua`, ships in
               both folders, byte-identical; `shared/test/` holds its suite
python/        the `focusforge` Python package, which runs `focusforge-cli`; its
               tests and example notebook. `pyproject.toml` at the root builds
               it with maturin, bundling a CLI without camera capture
spikes/        standalone, workspace-excluded feasibility spikes
fixtures/      small checked-in TIFF crops, a RAW frame, folders that open
               or are refused, and `.ffp` projects (valid, corrupt, mismatched,
               missing frames) used by the test suite and the UI journeys;
               `stack-detection/` holds one folder per capture scenario with the
               split expected of it
tests/ui/      end-to-end window journeys written as numbered steps
docs/          the user manual, an mdBook (`book.toml` at the root); its
               images live in `docs/assets/manual/`
```

## Tech stack

- Rust, edition 2024, toolchain pinned to `1.95.0` (`rust-toolchain.toml`).
- The Windows programs link the C runtime statically (`.cargo/config.toml`),
  and the macOS app bundle is signed ad hoc by `tools/package-macos.sh`.
- `focusforge-core`: `memmap2`, `thiserror`, `rayon`, `serde`/`serde_json`,
  `blake3` (project-file hashing), `zstd` (compressed blobs in the `.ffp`
  project file), `sysinfo` (host memory for the adaptive tile-scheduler
  budget), `rawler` for RAW metadata and development, and `png` and
  `jpeg-encoder` (image export).
- `focusforge-gpu`: `wgpu = "30.0.2"`, gated behind its own `gpu` Cargo
  feature, on by default on both `focusforge-gpu` and `focusforge-cli`;
  `--no-default-features` excludes it, so
  `cargo build --workspace --no-default-features` never needs a GPU or a
  Vulkan/Metal/DX12-capable driver. That build also leaves out the capture
  backends: `stack` runs on the CPU and `focusforge-cli` has no `--cpu` flag
  and no `capture` command. `vendor/wgpu-hal` is a patched `wgpu-hal` 30.0.2
  that Cargo uses in place of the registry copy; it keeps Intel's Windows
  Vulkan driver from crashing at device creation.
- `focusforge-cli`: `clap`, `serde`/`serde_json`, `toml`, `signal-hook`
  (SIGINT/SIGUSR1 handling for `stack`'s pause/resume/cancel controls;
  `--cancel-file` is polled beside it), `png` (a test dependency: the export
  tests read it back), and the same `gpu` feature forwarded to enable `--cpu`
  and the automatic GPU path on `stack`/`align`.
- `focusforge-gui`: `slint = "~1.19"` (`default-features = false`, features
  `std`, `compat-1-2`, `backend-winit`, `renderer-femtovg-wgpu`,
  `unstable-wgpu-30` pinned to the same wgpu major `focusforge-gpu` declares,
  and `unstable-winit-030`; `focusforge-ui` declares the same line plus
  `slint-build` as its build dependency), `i-slint-backend-testing` (dev
  dependency), `clap`, `rfd` (native folder/file picker),
  `toml`/`toml_edit`/`serde` (`settings.toml`'s `[recent]`, `[appearance]`,
  `[input]` and `[export]` tables), `notify-rust` (desktop banners while the
  window is in the background), `directories` (per-platform data/config
  paths), `png` (`--screenshot`), `tracing`. Inter ships bundled under
  `assets/fonts/`; the icon set is vendored from Lucide under `assets/icons/`.
  Trackpad gestures come from `winit` on macOS, from `x11rb` (XInput pinch
  events) on Linux X11 and from DirectManipulation through `windows` on
  Windows.
- `focusforge-diagnostics`: `tracing`/`tracing-subscriber` (with the
  `tracing-log` bridge, so `log`-crate records from `wgpu`/`naga` land in
  the same sinks), `directories`, `crash-handler`/`minidumper` (the
  native-crash sidecar), `jiff`, `thiserror`, `zip` (diagnostics bundle).
  `tracing-chrome` is pulled in only behind its own `trace` Cargo feature,
  which `focusforge-cli` and `focusforge-gui` forward.
- `focusforge-capture`: `focusforge-core`, `jiff`, `serde`/`serde_json`,
  `thiserror`, `toml`; `tempfile` in its tests. No serial, USB, Bluetooth or
  camera crate may appear in its dependencies.
- `focusforge-capture-backends`: `focusforge-capture`, `thiserror`, `toml`;
  each backend's own dependencies (`serialport`, `btleplug`/`tokio`/`futures`
  and a vendored `libdbus-sys` on Linux, `serde`/`serde_json`/`blake3`,
  `ureq`/`rustls`/`ring`) come in only behind that backend's feature.
- Every dependency's license is checked against an allowlist in
  `deny.toml` with `cargo deny check licenses` (install with `cargo install
  cargo-deny --locked`).
- `NOTICE` opens with the GPLv3 section 7 additional terms and records the
  default CLI and GUI runtime dependency union for Linux, Windows, and both
  macOS release targets, plus bundled fonts and icons. Run
  `tools/check-notice.sh --write` after a locked dependency or
  asset-attribution change; ordinary checks only compare. It needs Cargo's
  offline metadata and package cache, and intentionally excludes dev, build,
  proc-macro, and inactive-feature dependencies.
- Prerequisites: **`libfontconfig1-dev`** (Debian/Ubuntu naming) — Slint's
  `renderer-femtovg-wgpu` renderer needs fontconfig. **numpy** (`python3 -m
  pip install numpy`) — needed for the synthetic-alignment gate stage
  (`spikes/synthetic-ground-truth/synth_stack.py --warp`).

## Tests

`cargo test --workspace` covers TIFF header parsing (byte order, tag handling,
truncation and out-of-bounds errors), tile reads against both byte-order and
strip-height variants, the writer's round trip back through the reader, the
tile scheduler's memory budget, the Z-Map reader and writer, each stacking
algorithm's fusion output, the pyramidal ECC solver and its warp and auto-crop
stages, the job engine's pause/resume/cancel control loop, the stage cache,
grouping proposals and the `.ffp` project container's read/write round trip,
the retouch op log (brush strokes with their blend mode and opacity, the
rainbow overlay palette) and the render of a checkpoint's state, the
checkpoint history (append-only saves, branching, delete and import
validation, the export formats), and the
`focusforge-cli stack`/`align`/`algorithms`/`export`/`retouch`/`history`/`review`/`cache`/`diagnostics`
commands end to end -- including a forced panic, a forced native crash and the
crash notice on the next start, each driven by spawning the built binary as a
child process so a deliberate crash never takes down the test runner -- plus
the fixture manifest. `crates/gui` has its own suite — the theme tokens, the
plain-Rust shell and canvas state, the viewport arithmetic, the input-binding
table and its `settings.toml` file format, classifying a folder, a dropped set
of frames or a saved project into tabs, the `Images` and `Settings` dock
panels, editor mode's brush, pipette, undo/redo and overlay controls and its
dual-pane cursor mirroring, the checkpoint panel and export dialog, the
settings file, the projects overlay's gallery and failure cards, and the fuse
worker's pause/resume/cancel/retry states all run headlessly through
`i-slint-backend-testing`, with no real window; a separate windowed suite
launches the real binary and needs a compositor and a GPU adapter, skipping
itself with a printed line on a host with neither. Fixtures under
`fixtures/mantis-64` and `fixtures/mantis-512` are small, checksummed crops of
a 61-frame macro stack, generated rather than hand-edited. Regenerating them,
and the `#[ignore]`d tests that exercise the full stack, read its location
from `FOCUSFORGE_REFERENCE_STACK`; unset, they skip. RAW metadata, directory
grouping and decoding are covered with synthetic DNG fixtures.
`crates/diagnostics` has its own suite covering the subscriber's per-target
filters, the rotating log file, the `log`-crate bridge, the panic hook's
report and flight recording, and the crash-notice bookkeeping and diagnostics
bundle's redaction and manifest, each writing into its own temporary directory
rather than a shared one.

The Python tests run against the installed package, from the repository root in
a virtual environment:

```
pip install . pytest
python -I -m pytest python/tests
```

`cargo test` and `tools/check-all.sh` do not run them; the gate checks only how
the package finds its CLI (`tools/python-locator-selftest.py`). The `PyPI`
workflow (`.github/workflows/pypi.yml`) runs them against each built wheel.

The capture crates and the `capture` commands are tested against a simulated rig
and scripted devices. The suites that need the non-default `capture-simulator`
feature run in the `capture backends` stage of `tools/check-all.sh`, which
`--quick` skips.

The integration tests of `core`, `cli`, `gui` and `capture` build into one
test binary per crate, `tests/it/`: a new test file goes there, with a `mod`
line in `tests/it/main.rs`, and is addressed as
`cargo test -p <crate> --test it <file>::`. A test file stays a binary of its
own under `tests/` only when it needs that: its own global allocator (the
peak-memory and allocation-count tests), a `required-features` target, or a
feature stage of `tools/check-all.sh` that runs it alone. One file per binary
relinked every test binary on each change; with one binary per crate, a change
to `core` rebuilds the tests in a fraction of the time. nextest still runs
each test in its own process.

Under `cargo nextest` (`.config/nextest.toml`) the default profile kills each
test after 15 minutes (30 for `stack_cli`) and reports a named TIMEOUT. The
`quick` profile, used by `tools/check-all.sh --quick`, skips three memory
binaries and the reference-cache tests and kills any test after 180 s. The
`hit_cap_behaviour` tests are `measurement:` ignores, run by hand with
`--ignored`. The peak-memory binaries (`tile_scheduler_memory`,
`checkpoint_render_memory`, `align_parallel_memory`) run each test with
nothing beside it, because a loaded host lowers the peaks they read, and start
after all other tests, since each of them waits for the whole pool to drain.
The two sharpness `device_lost` tests re-run themselves in a child process of
their test binary with `FF_FORCE_DEVICE_LOST=3`, since the GPU operation count
it arms is process-wide.

`tests/ui/` holds 34 journeys, each one whole path through the window as
numbered clicks, keys and hovers with an `Expect:` line per step, plus
`features/` files listing which journey covers which feature. They are run by
hand or by a script against `focusforge-gui`; `tests/ui/README.md` gives the
step format and how to launch one, including `--save-folder` so saves and
exports skip the file chooser. They are not part of `cargo test`.

`tools/check-host-lua.sh` runs the host-integration suites
(`integrations/shared/test/` and `integrations/lightroom/test/`, the latter
against stubs of the Lightroom API) on the built CLI, and checks that the
Lightroom copy of the core matches the darktable copy, which is the one the
hand-off suite loads. It needs `lua5.1`, `lua5.4`, `luac5.1` and `luac5.4`
(missing on Linux it fails, elsewhere it skips) and runs as the
`host Lua core` stage of `tools/check-all.sh`. With
`FOCUSFORGE_WITHOUT_LIGHTROOM=1`, or without `integrations/lightroom/`, it
skips every Lightroom check under a `SKIP` line and `lua5.1` and `luac5.1` are
not needed; the darktable checks and the shared suite still run.
`tools/check-host-lua-selftest.sh` proves both paths against a synthetic tree.

`crates/gpu`'s WGSL fusion and warp kernels, and the pipeline in
`focusforge-cli` that dispatches them, sit behind the `gpu` Cargo feature — on
by default, so a plain `cargo build --workspace` or `cargo test --workspace`
compiles and, where a test drives the `laplacian`, `depth-map` or
`weighted-average` algorithm or `align --write-warped`, runs them.
`--no-default-features` excludes the GPU path entirely and still compiles, test
targets included; that build's one behavioural check
(`cargo test -p focusforge-cli --no-default-features --test it cli::no_gpu_flag_absent_without_the_feature`)
is run by hand, not in the standing gate.
`cargo clippy --workspace --all-targets -- -D warnings` lints the default
feature set on every gate pass; the gate also lints the `gpu-tests` trees
(`--features focusforge-gpu/gpu-tests,focusforge-gui/gpu-tests,focusforge-cli/gpu-tests`)
without running them. Clippy denies `#[ignore]` without a reason
(`ignore_without_reason`), so every ignored test states why. The device tests
that need a real GPU adapter sit behind a separate, non-default `gpu-tests`
feature and run as
`cargo test --workspace --features gpu-tests -- --test-threads=1` — run by
hand, deliberately, once per change to that code, never inside the default
gate. `--test-threads=1` is required: `parity_pipeline`'s
`warp_to_fusion_never_reads_back` asserts on a process-global readback counter
that only holds under serial execution. Those tests assert each kernel matches
its CPU twin to within 1 LSB at 16-bit, and that a whole GPU `stack` run
matches the equivalent CPU run on `fixtures/mantis-512`.

## Profiling

`--features trace` hangs a profiling layer on the spans the log file
already carries — no new instrumentation, and nothing of the profiler is
compiled or even resolved without the feature.

```
cargo build -p focusforge-cli --features trace
FOCUSFORGE_TRACE_FILE=trace.json target/debug/focusforge-cli stack fixtures/mantis-512
```

`FOCUSFORGE_TRACE_FILE` names the Chrome-trace file the run writes; unset,
no file is opened and the layer costs nothing. Load the result in a trace
viewer (`ui.perfetto.dev`, or Chrome's own `chrome://tracing`): the stage
spans nest inside the stack span, and each tile span sits on the pool
thread that ran it. A path that cannot be opened is one warning on stderr,
not a failed run.

The trace ends in a `timing_summary` span whose fields are run totals: bytes
uploaded, read back and copied, buffer and pipeline creations, and nanosecond
counters. `prepare_equalize_ns` is the time spent measuring the sources and
fixing the per-frame brightness gains before alignment. `seal_read_hash_ns` is
the time a project seal or append spends reading plane bands and hashing them,
`seal_compress_write_ns` the time it spends compressing and writing them into
the container. On the GPU tile path, nine `gpu_tile_*_ns` counters (`read`,
`warp`, `upload`, `pyramid`, `select`, `reconstruct`, `readback`, `wait`,
`other`) split each tile's time so the stages sum to the tile's time; they are
thread-seconds summed over concurrent tiles and stay 0 on a CPU run.
`upload_bytes` counts every host-to-device buffer write the tile path makes,
parameters included.

### Profiling the window

`focusforge-gui` takes the same feature and reads the same variable. Its
trace covers the window's own activity — input, redraws, canvas
publication, saves and stroke renders — beside the processing spans of any
fuse run in the same session:

```
cargo build --release -p focusforge-gui --features trace
FOCUSFORGE_TRACE_FILE=gui-trace.json target/release/focusforge-gui
```

The window's `gui_`-prefixed spans draw on their own admission budget, so a
long session cannot starve the processing spans of a fuse running in the
same process. The closing `timing_summary` span records each budget, how
many spans it admitted and how many it refused.

To see Slint's own frame timing as well, set
`SLINT_DEBUG_PERFORMANCE=refresh_lazy,console` in the same environment. Slint
collects and prints refresh statistics when a frame is rendered;
`refresh_lazy` does not force frames while the window is idle.

### Logging input events

With `FOCUSFORGE_INPUT_LOG=1`, `focusforge-gui` records every scroll and
pinch event of its windows, as `winit` delivers it, in the log file
(`logs/focusforge.jsonl` in the data directory), under the target
`focusforge_gui::input_log`. No other value switches it on.

```
FOCUSFORGE_INPUT_LOG=1 target/release/focusforge-gui
```

## The user manual

`docs/` is an mdBook: `docs/SUMMARY.md` is its table of contents and
`book.toml` at the repository root configures it. The `book` workflow builds it
with a pinned mdBook on every push and pull request and publishes it to GitHub
Pages from `main`. To build it locally, fetch the same mdBook release the
workflow pins (checking its SHA-256), install gettext and the translation
helpers (`cargo install --locked mdbook-i18n-helpers --version 0.4.0`, which
`mdbook serve` needs too) and run `tools/build-manual.sh` from the repository
root. It builds the English book into `book/` and one per catalog in `po/` into
`book-i18n/`, and checks them all; only the English book is published.

Each feature file in `tests/ui/features/` has a `Book:` line naming the manual
sections that show the feature; `python3 tools/check-manual-coverage.py` fails
when one is missing, has no image, or points at a renamed heading.

Every image in `docs/assets/manual/` is generated, never hand-taken:

- Window screenshots: `python3 tools/manual-screenshots.py run` drives the
  real window over Slint's MCP server for every entry in
  `tools/manual-screenshots/*.toml`, each launch on its own Xvfb display at
  1280x800, scale 1, with scratch config, data and save folders under
  `.scratch/` and a free port. It needs the GUI built with
  `cargo build -p focusforge-gui --features mcp`, Xvfb and Pillow; without a
  GPU, Mesa's software Vulkan driver is enough. `--only NAME` redoes one shot;
  `start`/`tree`/`click-id`/`shot` explore a state before you add an entry.
  `--selftest` checks the shot lists without a display.
- Part I example crops: `python3 -I tools/manual-examples.py` (needs Pillow,
  through `focusforge-cli`; `--check` compares decoded pixels).
- The fusion-method comparison: `python3 -I tools/manual-fusion-compare.py`.

## Translations

The window's texts live in `.slint` files as `@tr()` calls. Their gettext catalogs are in `crates/ui/translations/`: the template `focusforge-ui.pot` and one `<lang>/LC_MESSAGES/focusforge-ui.po` for `de`, `fr`, `es` and `it`. `qps` is a generated pseudo-language of accented, lengthened English that shows untranslated and clipped texts; never edit it by hand.

```bash
tools/update-translations.sh              # re-extract the texts, merge them into every catalog, rebuild qps
python3 -I tools/check-translations.py    # catalogs, template, untranslated literals, tooltips
```

`update-translations.sh` needs `slint-tr-extractor` 1.19.1, the gettext tools and `python3`; building the app needs none of them. `check-translations.py` is a stage of `tools/check-all.sh`. The window tests in `crates/gui/tests/it/window_language.rs` walk every window in each language, `qps` included, and fail on a text that does not fit. The window language is chosen at start from the saved Settings choice, then the system language, then English; `focusforge-gui --language <code>` overrides it for one run (a hidden flag).

## Building the UI

The Slint UI is generated in three crates so no single compiler process holds
all of it: `focusforge-ui`, `focusforge-ui-comparison` and
`focusforge-ui-theme-sheet`. Each is `[lib] test/doctest/bench = false`, and
the workspace dev profile sets `debug = false` and `incremental = false` on
all three. A cold `cargo build --workspace --tests` at 24 jobs peaks near 6 GB
and takes about two minutes.

Slint's per-element debug info is emitted only behind the UI crates'
`element-debug-info` feature. `focusforge-gui`'s `mcp` feature and its
dev-dependencies turn it on; a default build leaves it off.

The theme sheet is built with `cargo build -p focusforge-gui --features
theme-sheet`. A default build given `--theme-sheet` exits with code 2 and a
message naming the feature.

## Before you send a change

Branch from `develop` and open the pull request against `develop`. `main`
holds released versions only; a pull request from `develop` to `main` is a
release.

Every contribution needs your agreement to the [Contributor License
Agreement](CLA.md), given once with your first pull request. You keep the
copyright. You grant the maintainer a licence that includes the right to
license your contribution under other terms as well, including proprietary
ones. Everything accepted into this repository stays available here under
GPLv3. A pull request without that agreement cannot be merged.

`tools/check-all.sh` runs every gate (formatting, licenses, SPDX headers,
NOTICE, fixtures, build, clippy, tests, rustdoc, advisories, and the
synthetic-ground-truth alignment check) in one command; `--static` is the fast
subset a pre-commit hook runs, including `tools/check-test-bodies.py`, which
flags tests without an assertion (exempt one with
`// assertion-free: <reason>`) and tests that write the fixed workspace
`.scratch` path. `--quick` swaps the full test run for the nextest `quick`
profile and skips the trace and advisories stages, a working check while
editing; `--log-dir DIR` writes the gate logs to `DIR` instead of
`.logs/gate/`. A building run takes the build lock once, before its first
stage, and holds it to the summary (exit 3: lock refused, 4: wait timed out);
do not wrap the script in `tools/with-lock.sh`. With `--static`, the tooling
selftests run only when a staged path is under `tools/`, `.githooks/`,
`.github/` or `.config/`. Run this local gate before acceptance and merge.
GitHub Actions calls the same gate on Linux, macOS and Windows as additional
evidence; a green hosted run does not replace a required local run. Cargo's
jobs are capped at min(24, cores) in the gate script itself unless
`CARGO_BUILD_JOBS` is set. A full run also builds, lints and tests the theme
sheet (`theme sheet feature` stage) and checks the size of each generated
Slint source (`generated UI size` stage, `tools/check-ui-size.py`, which holds
a byte budget per generated file: 30 MB main window, 1.4 MB comparison
window, 40.5 MB theme sheet). The sheet is built, tested and checked only when
a path under `crates/ui*/` or `crates/gui/`, or the root `Cargo.toml`,
`Cargo.lock` or `rust-toolchain.toml`, changed since the merge base, and
always in CI or when no base resolves; otherwise the stage prints `SKIP`, and
the skipped full run is cached as `full-partial`, which answers later
`--quick` and `--static` runs but not a later full run. The
no-default-features stage (`check (no default features)`) is a `cargo check`.
Raise a budget on purpose by editing its line in the `BUDGETS` table in that
script. Read `tools/README.md` for what each script does before running cargo
commands by hand.

For user-visible changes, add an entry under `Unreleased` in
[CHANGELOG.md](CHANGELOG.md). New Rust, Slint, WGSL, shell, Python, PowerShell,
and hook files need the SPDX header checked by `tools/check-headers.sh`, as do
Lua in `integrations/`, TOML in `packaging/`, `.config/`, and `book.toml`,
workflows in `.github/workflows/`, and CSS and JavaScript in `theme/`.

Read [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), [SECURITY.md](SECURITY.md), and
[CHANGELOG.md](CHANGELOG.md) before contributing or reporting a problem.
The maintainer website is [somestrangedays.dev](https://www.somestrangedays.dev/).

`crates/core` never links a UI crate, and no reader or writer API returns a
whole frame — the reference stack this project targets does not fit in
memory, so tiling is the default path everywhere, not a fallback.

## Releases

A release is a pull request from `develop` to `main`. Candidate tags go on the
`develop` snapshot and the final tag on the promoted `main`. A human starts a
build by pushing a version tag such as `v0.1.0`;
`.github/workflows/release.yml` builds the Linux, macOS and Windows packages
and creates the release only after its same-commit checks pass. The release
holds the installers (AppImage, `.deb`, DMG, MSI), one command-line archive
per platform and a single `SHA256SUMS`; the release text puts the changelog
entries above a download table. `tools/release-assets.py` decides that file
list and fails on any extra or missing file. Before creating or pushing a tag,
run the documented Linux package recipe and inspect its two artifacts locally.

The same tag starts `.github/workflows/pypi.yml`, which builds Python wheels for
Linux x86_64, macOS arm64 and Windows x86_64, tests each one installed and
publishes them to TestPyPI; a final version goes on to PyPI through the `pypi`
environment.

Pull requests run the same package jobs and assemble the release files without
creating a release. macOS produces an Apple silicon (arm64) DMG and Windows
produces one combined MSI; their target runners validate the installed package
before uploading it for the assemble job.

The assemble job also writes a winget manifest for the portable ZIP
(`tools/release-assets.py winget-manifest`) and uploads it as the
`winget-manifest` workflow artifact; it is not a release file. The `winget` job,
on pull requests and tags alike, runs `winget validate` on it, installs the ZIP
with `winget install --manifest` and starts both programs through their command
aliases. On a stable tag, after the release is published and that job is green,
`winget-submit` sends the manifest to `microsoft/winget-pkgs` with
`wingetcreate`. A pre-release tag submits nothing.

The maintainer sets this up once:

- a repository environment named `winget`;
- in it, the secret `WINGET_CREATE_GITHUB_TOKEN`: a classic personal access
  token with the `public_repo` scope only, from an account used for nothing
  else (the scope can write to every public repository of its owner).

The first stable submission opens a new-package pull request in
`microsoft/winget-pkgs`, which its moderators review before `winget` offers the
package.

The macOS and Windows targets are type-checked natively: the macOS and Windows
legs of the check workflow each run `tools/check-all.sh`, which builds the
workspace on its own OS. A Linux cross check (`rustup target add
aarch64-apple-darwin x86_64-pc-windows-msvc`, then `cargo check -p
focusforge-gui --target …` or `cargo xwin check`) is unsupported: the `blake3`
and `zstd-sys` build scripts need the target's C toolchain and SDK. Windows
toasts are attributed through the AppUserModelID `org.focusforge.FocusForge`,
which the installed Start-menu shortcut registers; a build run outside the MSI
install may show no toast, or one under another application
(https://github.com/hoodie/notify-rust/issues/219).

The macOS package script sizes the disk image from the built app, retries
`hdiutil create` up to three times with more headroom each time, and writes
disk-space and `hdiutil` output to `.scratch/package-macos-diagnostics/`, which
the package workflow uploads as an artifact. The hosted check job is bounded
at 240 minutes.

### Release smoke checklist

Run `tools/check-package-linux.sh .scratch/package-linux` after producing the
Linux artifacts. It runs `tools/smoke-release.sh` once against the extracted
AppImage CLI and once against the installed Debian CLI at
`/usr/bin/focusforge-cli`; each receipt records the installed CLI hash,
version, commands, output and exit status. On macOS the package check runs the
same helper while the DMG is mounted, using
`FocusForge.app/Contents/MacOS/focusforge-cli`. On Windows it runs through Git
Bash before MSI uninstall, using
`$env:ProgramFiles\FocusForge\focusforge-cli.exe`. Keep each native job log
and the helper receipt with the checked artifact; record its source OS,
candidate artifact SHA-256 and native-run URL.

The helper uses only copied `mantis-64` and `mantis-512` frames, forces CPU
fusion and disables alignment. It checks the grouping proposal, two completed
projects, one readable TIFF export, and a mixed corrupt run whose failed record
survives in the manifest, status stream and `review --json` output.

For each artifact, also launch the installed GUI with `--exit-after 3000
--screenshot PATH` on its own operating system and retain its exit result and
nonempty PNG. A working display and graphics driver are required. That launch
does not prove the interactive journey: on Linux X11 and Wayland, macOS and
Windows, import one stack, choose Fuse, save and reopen, select a source, paint
a visible stroke, export TIFF, and record the artifact identity, session type,
observations and screenshot.

Release builds use line tables to create a same-build native debug archive and
Breakpad store for both GUI and CLI. Preserve the platform symbol archive and
its SHA-256 file with each installer; diagnose a retained minidump locally with
`python3 tools/symbolicate.py MINIDUMP SYMBOL_ARCHIVE`. The command downloads
only its pinned stackwalker and never contacts a symbol server. Pinned-tool
downloads in `package-symbols.py` and the check and book workflows go through
`curl --fail --location --retry 8 --retry-all-errors` and are checked against
their pinned SHA-256 before anything is extracted.

The symbol archives (`FocusForge-<version>-x86_64-unknown-linux-gnu-symbols.tar.gz`,
`FocusForge-<version>-aarch64-apple-darwin-symbols.tar.gz` and
`FocusForge-<version>-x86_64-pc-windows-msvc-symbols.tar.gz`) are not release
assets. Each release run keeps them for 90 days as the workflow artifacts
`symbols-linux` and `symbols-native`; download them from the run's page and file
each with the installer it belongs to. `package-symbols.py`
requires Python 3.10+ and verifies dump_syms 2.3.9 (MIT OR Apache-2.0) and
minidump-stackwalk 0.27.0 (MIT) before execution. It only supports local
archives and stores; it does not fetch symbols for a dump.

`line-tables-only` supports function and source-line diagnosis; it does not
promise native type, local-variable, or deeper inline-debugging detail, and a
stripped published binary cannot restore debug data that was not archived.

Before tagging, move the `Unreleased` entries into a heading such as
`## [0.1.0] - YYYY-MM-DD`, add a fresh `Unreleased` heading, and commit the
result. The release notes take that version heading (a candidate takes
`Unreleased`); tag only after that commit is ready.

When the CLI parser or workspace version changes, regenerate its packaged
manuals and shell completions before running the package checks:

```sh
FOCUSFORGE_REGENERATE_CLI_ASSETS=1 cargo test -p focusforge-cli --bin focusforge-cli tests::regenerate_cli_assets -- --exact
```
