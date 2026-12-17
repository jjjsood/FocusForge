
using namespace System.Management.Automation
using namespace System.Management.Automation.Language

Register-ArgumentCompleter -Native -CommandName 'focusforge-cli' -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)

    $commandElements = $commandAst.CommandElements
    $command = @(
        'focusforge-cli'
        for ($i = 1; $i -lt $commandElements.Count; $i++) {
            $element = $commandElements[$i]
            if ($element -isnot [StringConstantExpressionAst] -or
                $element.StringConstantType -ne [StringConstantType]::BareWord -or
                $element.Value.StartsWith('-') -or
                $element.Value -eq $wordToComplete) {
                break
        }
        $element.Value
    }) -join ';'

    $completions = @(switch ($command) {
        'focusforge-cli' {
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('-V', '-V ', [CompletionResultType]::ParameterName, 'Print version')
            [CompletionResult]::new('--version', '--version', [CompletionResultType]::ParameterName, 'Print version')
            [CompletionResult]::new('info', 'info', [CompletionResultType]::ParameterValue, 'Print project, TIFF, JPEG or RAW metadata for a file, or for every frame in a directory')
            [CompletionResult]::new('algorithms', 'algorithms', [CompletionResultType]::ParameterValue, 'List every registered algorithm, or print one named algorithm''s full parameter schema')
            [CompletionResult]::new('step-plan', 'step-plan', [CompletionResultType]::ParameterValue, 'Compute the focus step, frame count, duration and disk need of a focus stack')
            [CompletionResult]::new('sharp-areas', 'sharp-areas', [CompletionResultType]::ParameterValue, 'Count the areas of the image that are sharpest in each frame of a stack')
            [CompletionResult]::new('hot-pixels', 'hot-pixels', [CompletionResultType]::ParameterValue, 'Find hot pixels: pixels that differ from their neighbours at the same sensor position in more than half the frames. Frames are read as they are, without alignment')
            [CompletionResult]::new('sharpness-map', 'sharpness-map', [CompletionResultType]::ParameterValue, 'Write the focus score of every frame of a stack, and of a composite, as maps on one scale')
            [CompletionResult]::new('stack', 'stack', [CompletionResultType]::ParameterValue, 'Fuse supported TIFF, JPEG or RAW frames of a directory into one **project** per detected stack, through a registered stacking algorithm; with `--image`, into one image per stack instead')
            [CompletionResult]::new('export', 'export', [CompletionResultType]::ParameterValue, 'Turn a project into an image file: the image with `-o`, the Z-Map with `--zmap`, either or both in one invocation. At least one of the two is required')
            [CompletionResult]::new('retouch', 'retouch', [CompletionResultType]::ParameterValue, 'Append an op list to a project as new states, one per op, each the previous one''s child: on the current head, or on `--from` as a branch. `export --checkpoint` writes any of them')
            [CompletionResult]::new('history', 'history', [CompletionResultType]::ParameterValue, 'List, delete or compact a project''s checkpoints. Every history operation is reachable through this command, headless')
            [CompletionResult]::new('align', 'align', [CompletionResultType]::ParameterValue, 'Compute and report the per-frame transforms for a stack: readable text by default, a `--json` document on request, and an optional per-frame warped-TIFF dump for a visual check')
            [CompletionResult]::new('review', 'review', [CompletionResultType]::ParameterValue, 'Report one record per result found under a directory of projects, or a batch run''s output directory: identity, outcome, sharpness ratio and Z-Map spread, with a failed stack a visible record rather than a missing file. Reads a run manifest when one is present, otherwise a non-recursive listing of `*.ffp` files; never groups frames itself and writes nothing')
            [CompletionResult]::new('cache', 'cache', [CompletionResultType]::ParameterValue, 'Remove every entry from the stage cache under `.scratch/stage-cache/`. Never touches `.scratch/resume/` or any project')
            [CompletionResult]::new('diagnostics', 'diagnostics', [CompletionResultType]::ParameterValue, 'Package this installation''s logs, crash reports, system summary, graphics adapter record, effective configuration and version into one ZIP, listing every file before writing it. The home directory and the user name are redacted out of every text entry, image data is never included, and nothing is sent anywhere')
            [CompletionResult]::new('capture', 'capture', [CompletionResultType]::ParameterValue, 'Plan a focus-stack capture, run the rail, or stack the frames arriving in a folder')
            [CompletionResult]::new('check-update', 'check-update', [CompletionResultType]::ParameterValue, 'Ask the release server whether a newer FocusForge release exists')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;info' {
            [CompletionResult]::new('--binned-preview', '--binned-preview', [CompletionResultType]::ParameterName, 'Also write a RAW file''s 2x2-binned read, half its width and height, as a 16-bit RGB TIFF to this path. Reads Bayer RAW and linear DNG frames; refuses X-Trans, monochrome, four-colour and rotated frames')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON document instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;algorithms' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON document instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;step-plan' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the plan as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;sharp-areas' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--priority', '--priority', [CompletionResultType]::ParameterName, 'How many frames are read at once; the counts are the same at either value')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the counts as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;hot-pixels' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the count and the sensor coordinates as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;sharpness-map' {
            [CompletionResult]::new('--out', '--out', [CompletionResultType]::ParameterName, 'Directory the maps are written to; created if missing')
            [CompletionResult]::new('--composite', '--composite', [CompletionResultType]::ParameterName, 'A composite image of the frames'' size to map on the frames'' scale')
            [CompletionResult]::new('--priority', '--priority', [CompletionResultType]::ParameterName, 'How many frames are read at once; the maps are the same at either value')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the scale and the written maps as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;stack' {
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'Directory to collect this run''s projects or images into. Omit to write each one beside its own frames')
            [CompletionResult]::new('--output', '--output', [CompletionResultType]::ParameterName, 'Directory to collect this run''s projects or images into. Omit to write each one beside its own frames')
            [CompletionResult]::new('--image', '--image', [CompletionResultType]::ParameterName, 'Write each stack''s result as an image and keep no project: TIFF when no extension is given, else EXT (tif, tiff, png, jpg, jpeg or dng) with `export`''s defaults, named `<group>-<algorithm>.<ext>`. Frames lying directly in DIR need `-o <another folder>`. Put this after the folder or write `--image=png`')
            [CompletionResult]::new('--algorithm', '--algorithm', [CompletionResultType]::ParameterName, 'Registered stacking algorithm id (`focusforge-cli algorithms` lists them). Required unless a `--preset` supplies `algo`')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--groups', '--groups', [CompletionResultType]::ParameterName, 'Group the frames as this TOML file says instead of proposing a grouping: one `[[group]]` block per stack, each with a `name` and a `frames` array of paths relative to `<dir>`. Every frame found under `<dir>` must appear in exactly one group')
            [CompletionResult]::new('--write-groups', '--write-groups', [CompletionResultType]::ParameterName, 'Write the proposed grouping to this path, in exactly the format `--groups` reads, then carry on with the run. Edit it and feed it back with `--groups` to override the proposal')
            [CompletionResult]::new('--only', '--only', [CompletionResultType]::ParameterName, 'Run only the named result(s), repeatable: matches a group''s identity (what `review --json`''s `identity` field prints, and what this run''s own `--status` stream uses) or its plain name. Every unselected group is skipped -- named on stderr, not re-run -- and its project on disk is left untouched. Combine with `--set`/`--align-set` to cheaply re-run a subset after changing a fusion or alignment parameter. A run without `--only` or `--groups` leaves out groups of single shots and of in-camera stacked frames; name one here to fuse it')
            [CompletionResult]::new('--defect-mask', '--defect-mask', [CompletionResultType]::ParameterName, 'A painted defect mask to repair in every frame: a grey image the size of the frames in which black pixels mark defects. Needs `--set defect-removal=true`; `defect-grow-radius` widens the painted spots')
            [CompletionResult]::new('--align-algorithm', '--align-algorithm', [CompletionResultType]::ParameterName, 'Alignment algorithm id. Optional: defaults to the sole registered alignment algorithm, refusing (and listing the choices) when more than one is registered')
            [CompletionResult]::new('--align-set', '--align-set', [CompletionResultType]::ParameterName, 'Set an alignment parameter: `--align-set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--tile-size', '--tile-size', [CompletionResultType]::ParameterName, 'Override the scheduler''s outer tile size, in pixels. Omit to use the largest size both memory budgets allow without fewer tiles in flight than the method''s default size. On a GPU, a size whose tile the device cannot take is lowered to the largest it can, with a notice')
            [CompletionResult]::new('--raw-precision', '--raw-precision', [CompletionResultType]::ParameterName, 'The sample width a RAW stack''s developed frames are stored and read at: `f16` (the default) or `f32`. `f32` keeps the develop unrounded and doubles the developed-frame store, about 537 MB per 45 MP frame instead of 269 MB. The project records it; a TIFF or JPEG stack ignores it')
            [CompletionResult]::new('--max-host-memory', '--max-host-memory', [CompletionResultType]::ParameterName, 'A **ceiling only** on the adaptive host-memory budget: it can lower the budget the host-derived estimate resolved to, and can never raise it. Nobody has to pass this to get the machine''s own concurrency -- omit it entirely and the budget is derived from the host. Accepts suffixed sizes (`8GiB`, `512MiB`, `4096`)')
            [CompletionResult]::new('--max-vram', '--max-vram', [CompletionResultType]::ParameterName, 'A **ceiling only** on the adaptive device (VRAM) budget: it can lower the budget the startup probe settled on, and can never raise it. Omit it entirely to get the probed value. Accepts the same suffixed sizes as `--max-host-memory`. Only present when the `gpu` feature is compiled in')
            [CompletionResult]::new('--preset', '--preset', [CompletionResultType]::ParameterName, 'Read parameter values from a TOML preset: the `algo` and `align-algo` keys plus the `[stack]` and `[align]` value tables. A flag always beats the file -- `--set`/`--align-set` override the tables, `--algorithm`/`--align-algorithm` override the keys')
            [CompletionResult]::new('--write-preset', '--write-preset', [CompletionResultType]::ParameterName, 'Write the preset that reproduces this run to this path: the algorithm ids plus the values you actually chose. Values left to an `auto` closure stay live and are never frozen into the file')
            [CompletionResult]::new('--status', '--status', [CompletionResultType]::ParameterName, 'Append one NDJSON status record for this stack to this path: identity, outcome, outputs and the error, if any. Every terminal path writes exactly one record')
            [CompletionResult]::new('--cancel-file', '--cancel-file', [CompletionResultType]::ParameterName, 'Cancel the run when this file appears: it ends like the first Ctrl-C (work in flight finishes first, the resume state is kept, exit 130), for hosts that cannot send a signal. The file must not exist when the run starts; the run only watches it and never creates or deletes it')
            [CompletionResult]::new('--progress-file', '--progress-file', [CompletionResultType]::ParameterName, 'Write progress to this file as JSON lines: one when each stage starts and at most two per second while a stage counts, each with `stage`, `done` and `total` (null when the stage counts nothing), `identity`, `group` and `groups`. The file is emptied when the run starts. It never holds the outcome: `--status` does')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('--no-align', '--no-align', [CompletionResultType]::ParameterName, 'Skip alignment: frames are fused as read and the output keeps the full frame')
            [CompletionResult]::new('--no-crop', '--no-crop', [CompletionResultType]::ParameterName, 'Skip the auto-crop: the output keeps the full frame extent even when alignment is on')
            [CompletionResult]::new('--strict', '--strict', [CompletionResultType]::ParameterName, 'Refuse the run when an alignment fails. Meaningless with `--no-align`')
            [CompletionResult]::new('--resume', '--resume', [CompletionResultType]::ParameterName, 'Resume a previously cancelled run of this same stack, found by stack fingerprint under `.scratch/resume/` -- no argument. Refuses at exit 1 when no matching scratch state exists or it disagrees with this invocation''s inputs')
            [CompletionResult]::new('--no-progress', '--no-progress', [CompletionResultType]::ParameterName, 'Print no stage progress')
            [CompletionResult]::new('--dry-run', '--dry-run', [CompletionResultType]::ParameterName, 'Resolve everything, print what would happen -- parameters with their provenance, tile geometry, output paths -- and exit 0 without computing or writing anything. Stops *before* alignment, so it reports no crop rect and no output extent')
            [CompletionResult]::new('--explain', '--explain', [CompletionResultType]::ParameterName, 'Print one line per frame -- what its header says and why it starts a new stack or joins the one before -- then exit. Needs no `--algorithm` and writes nothing, except the file `--write-groups` names')
            [CompletionResult]::new('--cpu', '--cpu', [CompletionResultType]::ParameterName, 'Force the CPU path even when a usable GPU adapter is available. Only in builds with GPU support')
            [CompletionResult]::new('--gpu', '--gpu', [CompletionResultType]::ParameterName, 'Run on the GPU without measuring it against the CPU; fails when no usable adapter exists. Only in builds with GPU support')
            [CompletionResult]::new('--no-cache', '--no-cache', [CompletionResultType]::ParameterName, 'Skip the stage cache: recompute the alignment even when a valid entry exists, and store no new entry')
            [CompletionResult]::new('--trace-accounting', '--trace-accounting', [CompletionResultType]::ParameterName, 'Count bytes read and converted, cache hits, worker peaks and each fused tile''s duration during the run, and add them to the --json report as `trace_accounting` and `fuse_tiles`. Off by default; it costs a little time when on')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;export' {
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'Write the image to this path')
            [CompletionResult]::new('--output', '--output', [CompletionResultType]::ParameterName, 'Write the image to this path')
            [CompletionResult]::new('--zmap', '--zmap', [CompletionResultType]::ParameterName, 'Write the Z-Map to this path')
            [CompletionResult]::new('--checkpoint', '--checkpoint', [CompletionResultType]::ParameterName, 'A checkpoint id or unique id prefix. Defaults to the head. An unedited image export needs no source frames; an edited one re-reads and verifies the nearest fused ancestor''s. `--zmap` alone needs none')
            [CompletionResult]::new('--format', '--format', [CompletionResultType]::ParameterName, 'The image format to write: `tiff`, `png`, `jpeg` or `dng` (a linear DNG of a RAW project). Inferred from `-o`''s extension when omitted (`.tif`/`.tiff` -> tiff, `.png` -> png, `.jpg`/`.jpeg` -> jpeg, `.dng` -> dng, no extension -> tiff, the default); refused if it names a format other than a recognised extension''s')
            [CompletionResult]::new('--tiff-bits', '--tiff-bits', [CompletionResultType]::ParameterName, 'TIFF bit depth: `16` (default) or `8`. TIFF only')
            [CompletionResult]::new('--tiff-compression', '--tiff-compression', [CompletionResultType]::ParameterName, 'TIFF strip compression: `none` (default), `lzw` or `deflate`. TIFF only')
            [CompletionResult]::new('--png-bits', '--png-bits', [CompletionResultType]::ParameterName, 'PNG bit depth: `16` (default) or `8`. PNG only')
            [CompletionResult]::new('--png-compression', '--png-compression', [CompletionResultType]::ParameterName, 'PNG compression effort: `fast`, `default` (default) or `best`. PNG only')
            [CompletionResult]::new('--jpeg-quality', '--jpeg-quality', [CompletionResultType]::ParameterName, 'JPEG quality, 1-100, default 95. JPEG only')
            [CompletionResult]::new('--jpeg-subsampling', '--jpeg-subsampling', [CompletionResultType]::ParameterName, 'JPEG chroma subsampling: `420` (default) or `444`. JPEG only')
            [CompletionResult]::new('--exif', '--exif', [CompletionResultType]::ParameterName, 'Carry the alignment reference frame''s EXIF: `on` (default) or `off`')
            [CompletionResult]::new('--icc', '--icc', [CompletionResultType]::ParameterName, 'Embed an ICC profile: `on` (default) or `off`. Has no effect on a DNG, whose colour is defined by its camera matrices')
            [CompletionResult]::new('--xmp', '--xmp', [CompletionResultType]::ParameterName, 'Carry the source frame''s XMP packet, with any `tiff:Orientation` set to 1: `on` or `off` (default)')
            [CompletionResult]::new('--iptc', '--iptc', [CompletionResultType]::ParameterName, 'Carry the source frame''s IPTC block verbatim: `on` or `off` (default). Never written to PNG')
            [CompletionResult]::new('--frame', '--frame', [CompletionResultType]::ParameterName, 'Write this source frame "as fused" -- warped by its recorded transform and offset by the applied crop, at the resolved checkpoint''s own composite width and height. Requires `--frame-output`')
            [CompletionResult]::new('--frame-output', '--frame-output', [CompletionResultType]::ParameterName, 'Where to write the frame `--frame` names')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;retouch' {
            [CompletionResult]::new('--ops', '--ops', [CompletionResultType]::ParameterName, 'The op list: a JSON array of ops in the persisted `Op` shape. The source of a brush stroke is `"source": {"frame": n}`, a source frame, or `"source": {"checkpoint": "<id prefix>"}`, a checkpoint''s own render; `"source_id": n` reads as frame n. A checkpoint is named by any unique prefix of a visible checkpoint''s id, is stored as its full id, and must share the edited state''s pixel grid and sample type. A brush stroke blends its source over the image along its path: fully within `radius * (1 - softness)`, fading linearly to nothing at `radius`. A stroke may also carry `mode` (`normal`, `lighten`, `darken` or `detail`; default `normal`) and `opacity` (0 < x ≤ 1; default 1.0). An opacity too small to register still records a state but changes no sample. `lighten` changes a pixel only where the source''s sum over all its samples is greater than the image''s there, `darken` only where it is smaller; either then blends every sample by the same amount. `detail` keeps the image''s own brightness and takes only the source''s fine detail, over a reach about the brush radius. Every op is checked before anything is written; positions in error messages count from 0 in list order')
            [CompletionResult]::new('--from', '--from', [CompletionResultType]::ParameterName, 'The state to append under -- any unique prefix of its id. Defaults to the project''s current head')
            [CompletionResult]::new('--name', '--name', [CompletionResultType]::ParameterName, 'Name the last appended state')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;history' {
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List every visible checkpoint, newest first')
            [CompletionResult]::new('delete', 'delete', [CompletionResultType]::ParameterValue, 'Delete one checkpoint: it is hidden, and dropped from the project once no visible checkpoint is built on it and no stroke paints from it (a checkpoint a stroke paints from stays stored); its space is reclaimed by `history compact`. Refuses the last visible checkpoint')
            [CompletionResult]::new('compact', 'compact', [CompletionResultType]::ParameterValue, 'Rewrite the project to its live checkpoints only and report the bytes reclaimed')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;history;list' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON document instead of human-readable text')
            [CompletionResult]::new('--accept-changed-sources', '--accept-changed-sources', [CompletionResultType]::ParameterName, 'Accept changed source frames, printing their warning instead of refusing')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;history;delete' {
            [CompletionResult]::new('--checkpoint', '--checkpoint', [CompletionResultType]::ParameterName, 'The checkpoint to delete -- any unique prefix of its id')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('--accept-changed-sources', '--accept-changed-sources', [CompletionResultType]::ParameterName, 'Accept changed source frames, printing their warning instead of refusing')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;history;compact' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;history;help' {
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List every visible checkpoint, newest first')
            [CompletionResult]::new('delete', 'delete', [CompletionResultType]::ParameterValue, 'Delete one checkpoint: it is hidden, and dropped from the project once no visible checkpoint is built on it and no stroke paints from it (a checkpoint a stroke paints from stays stored); its space is reclaimed by `history compact`. Refuses the last visible checkpoint')
            [CompletionResult]::new('compact', 'compact', [CompletionResultType]::ParameterValue, 'Rewrite the project to its live checkpoints only and report the bytes reclaimed')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;history;help;list' {
            break
        }
        'focusforge-cli;history;help;delete' {
            break
        }
        'focusforge-cli;history;help;compact' {
            break
        }
        'focusforge-cli;history;help;help' {
            break
        }
        'focusforge-cli;align' {
            [CompletionResult]::new('--algorithm', '--algorithm', [CompletionResultType]::ParameterName, 'Registered alignment algorithm id. Optional: defaults to the sole registered alignment algorithm')
            [CompletionResult]::new('--write-warped', '--write-warped', [CompletionResultType]::ParameterName, 'Write one warped TIFF per frame into this directory, at source dimensions, uncropped')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--max-host-memory', '--max-host-memory', [CompletionResultType]::ParameterName, 'A **ceiling only** on the adaptive host-memory budget the alignment workers are sized from: it can lower the budget the host-derived estimate resolved to, and can never raise it. Omit it entirely and the budget is derived from the host. Accepts suffixed sizes (`8GiB`, `512MiB`, `4096`)')
            [CompletionResult]::new('--max-vram', '--max-vram', [CompletionResultType]::ParameterName, 'A **ceiling only** on the adaptive device (VRAM) budget, for the alignment''s GPU levels and the `--write-warped` fuse backend: it can lower the budget the startup probe settled on, and can never raise it. Accepts the same suffixed sizes as `--max-host-memory`. Only present when the `gpu` feature is compiled in')
            [CompletionResult]::new('--preset', '--preset', [CompletionResultType]::ParameterName, 'Read parameter values from a TOML preset. `align` uses only `align-algo` and the `[align]` table; a non-empty `[stack]` table or `algo` key is unused here and says so on stderr, so one preset file serves both subcommands')
            [CompletionResult]::new('--write-preset', '--write-preset', [CompletionResultType]::ParameterName, 'Write the preset that reproduces this run to this path: `align-algo` plus the `[align]` values you actually chose')
            [CompletionResult]::new('--status', '--status', [CompletionResultType]::ParameterName, 'Append one NDJSON status record for this run to this path')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('--strict', '--strict', [CompletionResultType]::ParameterName, 'Refuse the run when an alignment fails')
            [CompletionResult]::new('--no-progress', '--no-progress', [CompletionResultType]::ParameterName, 'Print no progress at all. `align` has no fuse-tile units to count: this suppresses only the one stage line `align` otherwise prints')
            [CompletionResult]::new('--cpu', '--cpu', [CompletionResultType]::ParameterName, 'Force the CPU path even when a usable GPU adapter is available: the alignment''s large levels and the `--write-warped` fuse backend both stay on the CPU. Only present when the `gpu` feature is compiled in')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;review' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit one wrapped JSON document instead of a human-readable table')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;cache' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('clear', 'clear', [CompletionResultType]::ParameterValue, 'Remove every entry from the stage cache')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;cache;clear' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;cache;help' {
            [CompletionResult]::new('clear', 'clear', [CompletionResultType]::ParameterValue, 'Remove every entry from the stage cache')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;cache;help;clear' {
            break
        }
        'focusforge-cli;cache;help;help' {
            break
        }
        'focusforge-cli;diagnostics' {
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'Where to write the ZIP. Omit for a dated name in the current directory')
            [CompletionResult]::new('--output', '--output', [CompletionResultType]::ParameterName, 'Where to write the ZIP. Omit for a dated name in the current directory')
            [CompletionResult]::new('--include-minidumps', '--include-minidumps', [CompletionResultType]::ParameterName, 'Include the minidump binaries. They cannot be redacted')
            [CompletionResult]::new('--force', '--force', [CompletionResultType]::ParameterName, 'Overwrite the output path when it already exists')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;capture' {
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('plan', 'plan', [CompletionResultType]::ParameterValue, 'Compute the focus step, frame count, duration and disk need of a capture')
            [CompletionResult]::new('watch', 'watch', [CompletionResultType]::ParameterValue, 'Stack the frames that arrive in a folder, one at a time')
            [CompletionResult]::new('run', 'run', [CompletionResultType]::ParameterValue, 'Run a rail capture: move, settle, shoot and log every position')
            [CompletionResult]::new('search', 'search', [CompletionResultType]::ParameterValue, 'Find the capture range from the sharpness of a coarse sweep')
            [CompletionResult]::new('status', 'status', [CompletionResultType]::ParameterValue, 'List the runs in an output folder that did not shoot every position')
            [CompletionResult]::new('devices', 'devices', [CompletionResultType]::ParameterValue, 'List the devices a backend''s port or device setting can name')
            [CompletionResult]::new('test', 'test', [CompletionResultType]::ParameterValue, 'Test the connection: move the rail 1 mm, fire the trigger, wait for a frame')
            [CompletionResult]::new('jog', 'jog', [CompletionResultType]::ParameterValue, 'Move the rail by a step, or a fine step, and print the new position')
            [CompletionResult]::new('profile', 'profile', [CompletionResultType]::ParameterValue, 'Save, list, show and remove hardware profiles')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;capture;plan' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the plan as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;watch' {
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--frames', '--frames', [CompletionResultType]::ParameterName, 'Stop after this many accepted frames')
            [CompletionResult]::new('--idle-timeout', '--idle-timeout', [CompletionResultType]::ParameterName, 'Stop after this many seconds without a new accepted frame')
            [CompletionResult]::new('--settle-timeout', '--settle-timeout', [CompletionResultType]::ParameterName, 'Report a file that stays unreadable this many seconds after its size stopped changing')
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'Write the live composite here when the watch stops')
            [CompletionResult]::new('--output', '--output', [CompletionResultType]::ParameterName, 'Write the live composite here when the watch stops')
            [CompletionResult]::new('--zmap', '--zmap', [CompletionResultType]::ParameterName, 'Also write the live Z-Map here')
            [CompletionResult]::new('--align', '--align', [CompletionResultType]::ParameterName, 'Align each frame to the first before folding it in')
            [CompletionResult]::new('--cpu', '--cpu', [CompletionResultType]::ParameterName, 'Align on the CPU even when a usable GPU adapter is available. Only in builds with GPU support')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Report one JSON object per line')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;run' {
            [CompletionResult]::new('--backend', '--backend', [CompletionResultType]::ParameterName, 'The capture backend; beats the profile''s')
            [CompletionResult]::new('--simulator-frames', '--simulator-frames', [CompletionResultType]::ParameterName, 'Source frames of the simulator backend, sorted by name; beats the profile''s `frames` setting')
            [CompletionResult]::new('--profile', '--profile', [CompletionResultType]::ParameterName, 'A saved hardware profile')
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('--start', '--start', [CompletionResultType]::ParameterName, 'First rail position in millimetres; not needed with `--resume`')
            [CompletionResult]::new('--end', '--end', [CompletionResultType]::ParameterName, 'Last rail position in millimetres; not needed with `--resume`')
            [CompletionResult]::new('--step', '--step', [CompletionResultType]::ParameterName, 'Distance between two shots in millimetres; not needed with `--resume`')
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'The output folder: each run makes its own `live-stack-<date-time>` subfolder here for the frames and `capture-log.ndjson`')
            [CompletionResult]::new('--out', '--out', [CompletionResultType]::ParameterName, 'The output folder: each run makes its own `live-stack-<date-time>` subfolder here for the frames and `capture-log.ndjson`')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--resume', '--resume', [CompletionResultType]::ParameterName, 'Continue the run that did not finish, found in the output folder or its subfolders, shooting only the positions missing from its log and then its re-shoot passes. The run''s own range and second-axis plan apply. With several unfinished runs, `NAME` (a subfolder name) picks one')
            [CompletionResult]::new('--confirm-driver', '--confirm-driver', [CompletionResultType]::ParameterName, 'Run the external driver a `process` profile names without asking, and remember it by path and content')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the summary as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;search' {
            [CompletionResult]::new('--backend', '--backend', [CompletionResultType]::ParameterName, 'The capture backend; beats the profile''s')
            [CompletionResult]::new('--simulator-frames', '--simulator-frames', [CompletionResultType]::ParameterName, 'Source frames of the simulator backend, sorted by name; beats the profile''s `frames` setting')
            [CompletionResult]::new('--profile', '--profile', [CompletionResultType]::ParameterName, 'A saved hardware profile')
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('--from', '--from', [CompletionResultType]::ParameterName, 'First rail position of the sweep in millimetres')
            [CompletionResult]::new('--to', '--to', [CompletionResultType]::ParameterName, 'Last rail position of the sweep in millimetres')
            [CompletionResult]::new('--step', '--step', [CompletionResultType]::ParameterName, 'Distance between two sweep positions in millimetres')
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'The output folder: each sweep makes its own `search-<date-time>` subfolder here for the frames and `capture-log.ndjson`')
            [CompletionResult]::new('--out', '--out', [CompletionResultType]::ParameterName, 'The output folder: each sweep makes its own `search-<date-time>` subfolder here for the frames and `capture-log.ndjson`')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--confirm-driver', '--confirm-driver', [CompletionResultType]::ParameterName, 'Run the external driver a `process` profile names without asking, and remember it by path and content')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;status' {
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'The output folder to look in')
            [CompletionResult]::new('--out', '--out', [CompletionResultType]::ParameterName, 'The output folder to look in')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the runs as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;devices' {
            [CompletionResult]::new('--transport', '--transport', [CompletionResultType]::ParameterName, 'How the rail is reached, for a backend that has a transport: `usb` (the default) or `bluetooth`')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;test' {
            [CompletionResult]::new('--backend', '--backend', [CompletionResultType]::ParameterName, 'The capture backend; beats the profile''s')
            [CompletionResult]::new('--simulator-frames', '--simulator-frames', [CompletionResultType]::ParameterName, 'Source frames of the simulator backend, sorted by name; beats the profile''s `frames` setting')
            [CompletionResult]::new('--profile', '--profile', [CompletionResultType]::ParameterName, 'A saved hardware profile')
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('-o', '-o', [CompletionResultType]::ParameterName, 'Where the test''s frame lands; default: a temporary folder, removed afterwards')
            [CompletionResult]::new('--out', '--out', [CompletionResultType]::ParameterName, 'Where the test''s frame lands; default: a temporary folder, removed afterwards')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--confirm-driver', '--confirm-driver', [CompletionResultType]::ParameterName, 'Run the external driver a `process` profile names without asking, and remember it by path and content')
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Print the steps, the result sentence (`summary`) and the outcome as one JSON object')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;jog' {
            [CompletionResult]::new('--backend', '--backend', [CompletionResultType]::ParameterName, 'The capture backend; beats the profile''s')
            [CompletionResult]::new('--simulator-frames', '--simulator-frames', [CompletionResultType]::ParameterName, 'Source frames of the simulator backend, sorted by name; beats the profile''s `frames` setting')
            [CompletionResult]::new('--profile', '--profile', [CompletionResultType]::ParameterName, 'A saved hardware profile')
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('--by', '--by', [CompletionResultType]::ParameterName, 'Number of steps; negative moves toward the low end')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--confirm-driver', '--confirm-driver', [CompletionResultType]::ParameterName, 'Run the external driver a `process` profile names without asking, and remember it by path and content')
            [CompletionResult]::new('--fine', '--fine', [CompletionResultType]::ParameterName, 'Use the fine step')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;profile' {
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('save', 'save', [CompletionResultType]::ParameterValue, 'Save a profile, replacing one of the same name')
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List the saved profiles')
            [CompletionResult]::new('show', 'show', [CompletionResultType]::ParameterValue, 'Print a profile''s file')
            [CompletionResult]::new('remove', 'remove', [CompletionResultType]::ParameterValue, 'Delete a profile')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;capture;profile;save' {
            [CompletionResult]::new('--backend', '--backend', [CompletionResultType]::ParameterName, 'The backend id; whether this build has it is checked when the profile is used')
            [CompletionResult]::new('--backend-set', '--backend-set', [CompletionResultType]::ParameterName, 'A setting of the backend: `--backend-set KEY=VALUE`, repeatable')
            [CompletionResult]::new('--trigger', '--trigger', [CompletionResultType]::ParameterName, 'The backend that fires the camera instead of the backend''s own trigger')
            [CompletionResult]::new('--trigger-set', '--trigger-set', [CompletionResultType]::ParameterName, 'A setting of the trigger backend: `--trigger-set KEY=VALUE`, repeatable')
            [CompletionResult]::new('--frames', '--frames', [CompletionResultType]::ParameterName, 'The backend that delivers the frames instead of the backend''s own frame source')
            [CompletionResult]::new('--frames-set', '--frames-set', [CompletionResultType]::ParameterName, 'A setting of the frame-source backend: `--frames-set KEY=VALUE`, repeatable')
            [CompletionResult]::new('--set', '--set', [CompletionResultType]::ParameterName, 'Set a parameter: `--set key=value`, repeatable. A repeated key is last-wins')
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;capture;profile;list' {
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;capture;profile;show' {
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;capture;profile;remove' {
            [CompletionResult]::new('--profile-dir', '--profile-dir', [CompletionResultType]::ParameterName, 'The folder of profiles; default: `capture-profiles` in the per-user configuration folder')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help')
            break
        }
        'focusforge-cli;capture;profile;help' {
            [CompletionResult]::new('save', 'save', [CompletionResultType]::ParameterValue, 'Save a profile, replacing one of the same name')
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List the saved profiles')
            [CompletionResult]::new('show', 'show', [CompletionResultType]::ParameterValue, 'Print a profile''s file')
            [CompletionResult]::new('remove', 'remove', [CompletionResultType]::ParameterValue, 'Delete a profile')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;capture;profile;help;save' {
            break
        }
        'focusforge-cli;capture;profile;help;list' {
            break
        }
        'focusforge-cli;capture;profile;help;show' {
            break
        }
        'focusforge-cli;capture;profile;help;remove' {
            break
        }
        'focusforge-cli;capture;profile;help;help' {
            break
        }
        'focusforge-cli;capture;help' {
            [CompletionResult]::new('plan', 'plan', [CompletionResultType]::ParameterValue, 'Compute the focus step, frame count, duration and disk need of a capture')
            [CompletionResult]::new('watch', 'watch', [CompletionResultType]::ParameterValue, 'Stack the frames that arrive in a folder, one at a time')
            [CompletionResult]::new('run', 'run', [CompletionResultType]::ParameterValue, 'Run a rail capture: move, settle, shoot and log every position')
            [CompletionResult]::new('search', 'search', [CompletionResultType]::ParameterValue, 'Find the capture range from the sharpness of a coarse sweep')
            [CompletionResult]::new('status', 'status', [CompletionResultType]::ParameterValue, 'List the runs in an output folder that did not shoot every position')
            [CompletionResult]::new('devices', 'devices', [CompletionResultType]::ParameterValue, 'List the devices a backend''s port or device setting can name')
            [CompletionResult]::new('test', 'test', [CompletionResultType]::ParameterValue, 'Test the connection: move the rail 1 mm, fire the trigger, wait for a frame')
            [CompletionResult]::new('jog', 'jog', [CompletionResultType]::ParameterValue, 'Move the rail by a step, or a fine step, and print the new position')
            [CompletionResult]::new('profile', 'profile', [CompletionResultType]::ParameterValue, 'Save, list, show and remove hardware profiles')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;capture;help;plan' {
            break
        }
        'focusforge-cli;capture;help;watch' {
            break
        }
        'focusforge-cli;capture;help;run' {
            break
        }
        'focusforge-cli;capture;help;search' {
            break
        }
        'focusforge-cli;capture;help;status' {
            break
        }
        'focusforge-cli;capture;help;devices' {
            break
        }
        'focusforge-cli;capture;help;test' {
            break
        }
        'focusforge-cli;capture;help;jog' {
            break
        }
        'focusforge-cli;capture;help;profile' {
            [CompletionResult]::new('save', 'save', [CompletionResultType]::ParameterValue, 'Save a profile, replacing one of the same name')
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List the saved profiles')
            [CompletionResult]::new('show', 'show', [CompletionResultType]::ParameterValue, 'Print a profile''s file')
            [CompletionResult]::new('remove', 'remove', [CompletionResultType]::ParameterValue, 'Delete a profile')
            break
        }
        'focusforge-cli;capture;help;profile;save' {
            break
        }
        'focusforge-cli;capture;help;profile;list' {
            break
        }
        'focusforge-cli;capture;help;profile;show' {
            break
        }
        'focusforge-cli;capture;help;profile;remove' {
            break
        }
        'focusforge-cli;capture;help;help' {
            break
        }
        'focusforge-cli;check-update' {
            [CompletionResult]::new('--json', '--json', [CompletionResultType]::ParameterName, 'Emit the JSON report instead of human-readable text')
            [CompletionResult]::new('-v', '-v', [CompletionResultType]::ParameterName, 'Increase log detail (repeatable)')
            [CompletionResult]::new('-q', '-q', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('--quiet', '--quiet', [CompletionResultType]::ParameterName, 'Log errors only')
            [CompletionResult]::new('-h', '-h', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            [CompletionResult]::new('--help', '--help', [CompletionResultType]::ParameterName, 'Print help (see more with ''--help'')')
            break
        }
        'focusforge-cli;help' {
            [CompletionResult]::new('info', 'info', [CompletionResultType]::ParameterValue, 'Print project, TIFF, JPEG or RAW metadata for a file, or for every frame in a directory')
            [CompletionResult]::new('algorithms', 'algorithms', [CompletionResultType]::ParameterValue, 'List every registered algorithm, or print one named algorithm''s full parameter schema')
            [CompletionResult]::new('step-plan', 'step-plan', [CompletionResultType]::ParameterValue, 'Compute the focus step, frame count, duration and disk need of a focus stack')
            [CompletionResult]::new('sharp-areas', 'sharp-areas', [CompletionResultType]::ParameterValue, 'Count the areas of the image that are sharpest in each frame of a stack')
            [CompletionResult]::new('hot-pixels', 'hot-pixels', [CompletionResultType]::ParameterValue, 'Find hot pixels: pixels that differ from their neighbours at the same sensor position in more than half the frames. Frames are read as they are, without alignment')
            [CompletionResult]::new('sharpness-map', 'sharpness-map', [CompletionResultType]::ParameterValue, 'Write the focus score of every frame of a stack, and of a composite, as maps on one scale')
            [CompletionResult]::new('stack', 'stack', [CompletionResultType]::ParameterValue, 'Fuse supported TIFF, JPEG or RAW frames of a directory into one **project** per detected stack, through a registered stacking algorithm; with `--image`, into one image per stack instead')
            [CompletionResult]::new('export', 'export', [CompletionResultType]::ParameterValue, 'Turn a project into an image file: the image with `-o`, the Z-Map with `--zmap`, either or both in one invocation. At least one of the two is required')
            [CompletionResult]::new('retouch', 'retouch', [CompletionResultType]::ParameterValue, 'Append an op list to a project as new states, one per op, each the previous one''s child: on the current head, or on `--from` as a branch. `export --checkpoint` writes any of them')
            [CompletionResult]::new('history', 'history', [CompletionResultType]::ParameterValue, 'List, delete or compact a project''s checkpoints. Every history operation is reachable through this command, headless')
            [CompletionResult]::new('align', 'align', [CompletionResultType]::ParameterValue, 'Compute and report the per-frame transforms for a stack: readable text by default, a `--json` document on request, and an optional per-frame warped-TIFF dump for a visual check')
            [CompletionResult]::new('review', 'review', [CompletionResultType]::ParameterValue, 'Report one record per result found under a directory of projects, or a batch run''s output directory: identity, outcome, sharpness ratio and Z-Map spread, with a failed stack a visible record rather than a missing file. Reads a run manifest when one is present, otherwise a non-recursive listing of `*.ffp` files; never groups frames itself and writes nothing')
            [CompletionResult]::new('cache', 'cache', [CompletionResultType]::ParameterValue, 'Remove every entry from the stage cache under `.scratch/stage-cache/`. Never touches `.scratch/resume/` or any project')
            [CompletionResult]::new('diagnostics', 'diagnostics', [CompletionResultType]::ParameterValue, 'Package this installation''s logs, crash reports, system summary, graphics adapter record, effective configuration and version into one ZIP, listing every file before writing it. The home directory and the user name are redacted out of every text entry, image data is never included, and nothing is sent anywhere')
            [CompletionResult]::new('capture', 'capture', [CompletionResultType]::ParameterValue, 'Plan a focus-stack capture, run the rail, or stack the frames arriving in a folder')
            [CompletionResult]::new('check-update', 'check-update', [CompletionResultType]::ParameterValue, 'Ask the release server whether a newer FocusForge release exists')
            [CompletionResult]::new('help', 'help', [CompletionResultType]::ParameterValue, 'Print this message or the help of the given subcommand(s)')
            break
        }
        'focusforge-cli;help;info' {
            break
        }
        'focusforge-cli;help;algorithms' {
            break
        }
        'focusforge-cli;help;step-plan' {
            break
        }
        'focusforge-cli;help;sharp-areas' {
            break
        }
        'focusforge-cli;help;hot-pixels' {
            break
        }
        'focusforge-cli;help;sharpness-map' {
            break
        }
        'focusforge-cli;help;stack' {
            break
        }
        'focusforge-cli;help;export' {
            break
        }
        'focusforge-cli;help;retouch' {
            break
        }
        'focusforge-cli;help;history' {
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List every visible checkpoint, newest first')
            [CompletionResult]::new('delete', 'delete', [CompletionResultType]::ParameterValue, 'Delete one checkpoint: it is hidden, and dropped from the project once no visible checkpoint is built on it and no stroke paints from it (a checkpoint a stroke paints from stays stored); its space is reclaimed by `history compact`. Refuses the last visible checkpoint')
            [CompletionResult]::new('compact', 'compact', [CompletionResultType]::ParameterValue, 'Rewrite the project to its live checkpoints only and report the bytes reclaimed')
            break
        }
        'focusforge-cli;help;history;list' {
            break
        }
        'focusforge-cli;help;history;delete' {
            break
        }
        'focusforge-cli;help;history;compact' {
            break
        }
        'focusforge-cli;help;align' {
            break
        }
        'focusforge-cli;help;review' {
            break
        }
        'focusforge-cli;help;cache' {
            [CompletionResult]::new('clear', 'clear', [CompletionResultType]::ParameterValue, 'Remove every entry from the stage cache')
            break
        }
        'focusforge-cli;help;cache;clear' {
            break
        }
        'focusforge-cli;help;diagnostics' {
            break
        }
        'focusforge-cli;help;capture' {
            [CompletionResult]::new('plan', 'plan', [CompletionResultType]::ParameterValue, 'Compute the focus step, frame count, duration and disk need of a capture')
            [CompletionResult]::new('watch', 'watch', [CompletionResultType]::ParameterValue, 'Stack the frames that arrive in a folder, one at a time')
            [CompletionResult]::new('run', 'run', [CompletionResultType]::ParameterValue, 'Run a rail capture: move, settle, shoot and log every position')
            [CompletionResult]::new('search', 'search', [CompletionResultType]::ParameterValue, 'Find the capture range from the sharpness of a coarse sweep')
            [CompletionResult]::new('status', 'status', [CompletionResultType]::ParameterValue, 'List the runs in an output folder that did not shoot every position')
            [CompletionResult]::new('devices', 'devices', [CompletionResultType]::ParameterValue, 'List the devices a backend''s port or device setting can name')
            [CompletionResult]::new('test', 'test', [CompletionResultType]::ParameterValue, 'Test the connection: move the rail 1 mm, fire the trigger, wait for a frame')
            [CompletionResult]::new('jog', 'jog', [CompletionResultType]::ParameterValue, 'Move the rail by a step, or a fine step, and print the new position')
            [CompletionResult]::new('profile', 'profile', [CompletionResultType]::ParameterValue, 'Save, list, show and remove hardware profiles')
            break
        }
        'focusforge-cli;help;capture;plan' {
            break
        }
        'focusforge-cli;help;capture;watch' {
            break
        }
        'focusforge-cli;help;capture;run' {
            break
        }
        'focusforge-cli;help;capture;search' {
            break
        }
        'focusforge-cli;help;capture;status' {
            break
        }
        'focusforge-cli;help;capture;devices' {
            break
        }
        'focusforge-cli;help;capture;test' {
            break
        }
        'focusforge-cli;help;capture;jog' {
            break
        }
        'focusforge-cli;help;capture;profile' {
            [CompletionResult]::new('save', 'save', [CompletionResultType]::ParameterValue, 'Save a profile, replacing one of the same name')
            [CompletionResult]::new('list', 'list', [CompletionResultType]::ParameterValue, 'List the saved profiles')
            [CompletionResult]::new('show', 'show', [CompletionResultType]::ParameterValue, 'Print a profile''s file')
            [CompletionResult]::new('remove', 'remove', [CompletionResultType]::ParameterValue, 'Delete a profile')
            break
        }
        'focusforge-cli;help;capture;profile;save' {
            break
        }
        'focusforge-cli;help;capture;profile;list' {
            break
        }
        'focusforge-cli;help;capture;profile;show' {
            break
        }
        'focusforge-cli;help;capture;profile;remove' {
            break
        }
        'focusforge-cli;help;check-update' {
            break
        }
        'focusforge-cli;help;help' {
            break
        }
    })

    $completions.Where{ $_.CompletionText -like "$wordToComplete*" } |
        Sort-Object -Property ListItemText
}
