# Capture driver protocol

A capture driver is a program that moves a rail, fires a camera and reports
frames for FocusForge. It can be written in any language and needs no
FocusForge rebuild: FocusForge starts it and talks to it over its standard
input and output. This page is for driver authors. The `process` backend
([`capture`](cli.md#capture), feature `capture-process`) is the host side.

## Running a driver

A hardware profile selects the backend `process` and names the program in its
backend settings:

```
focusforge-cli capture profile save mydevice --backend process \
  --backend-set command=/opt/mydevice/driver \
  --backend-set 'args=["--port", "/dev/ttyUSB0"]'
```

| setting | meaning | default |
|---|---|---|
| `command` | the driver program; required | |
| `args` | arguments, an array of text | none |
| `working_dir` | the driver's working folder; a relative `command` that holds a separator is relative to it | FocusForge's own |
| `description` | the driver's description file, when it is not the one beside the program; see [Description file](#description-file) | `<command>.settings.json` |
| `driver` | a table of the driver's own settings, passed to it as arguments; see [Description file](#description-file) | none |
| `handshake_timeout_s` | wait for the driver's `hello` | 5 |
| `reply_timeout_s` | wait for a `position`, `frames_start` or `frames_stop` reply | 5 |
| `move_timeout_s` | wait for a `move_to` reply | 120 |
| `fire_timeout_s` | wait for a `fire` reply | 30 |
| `stop_timeout_s` | wait for a `stop` reply before the driver is killed | 2 |
| `quit_grace_s` | wait for the driver to exit after `quit` before it is killed | 1 |

Timeouts are numbers of seconds above zero. An unknown setting or a missing
`command` is refused with the setting's name. A bare `command` is searched
through `PATH`.

The command must be the driver process itself. A wrapper that starts the real
driver as its own child (`sh -c`, `npx`, a launcher script that does not
`exec`) breaks the kill guarantee below, because FocusForge can only end the
process it started. A shell script that launches the driver ends with
`exec driver ...`. On Windows a `.bat` or `.cmd` file is refused as not executable; name the
interpreter as the `command` and the script in `args`.

## Messages

One JSON object per line, UTF-8, ended by `\n`, in each direction. Every
object has a `type`. A field a message does not define is ignored, so a later
version can add fields. A line that is not JSON, or has a `type` this version
does not know, ends the session as a protocol error. Write nothing but
protocol lines to standard output; standard error is free for diagnostics.

Requests carry an `id`, a number the host chooses, and the reply carries the
same `id`. Under version 2, `move_to`, `position` and `stop` also carry `axis`,
which is `"second"` for the second axis and absent for the focus axis.
Requests can overlap: `stop` arrives while a `move_to` is still waiting for its
reply, so the driver reads requests while it works.

### Host to driver

| message | fields | meaning |
|---|---|---|
| `hello` | `versions`, `out_dir`, `span_nm` | the first message: the protocol versions the host speaks, the folder where a driver that writes frames should put them, and the lowest and highest rail position of the session in nanometres, when known |
| `move_to` | `id`, `target_nm`, `axis` | move the axis to the position in nanometres and reply when it has arrived |
| `position` | `id`, `axis` | reply with the current position |
| `stop` | `id`, `axis` | halt the axis at once; reply when it has halted |
| `fire` | `id` | fire the trigger; reply when it has fired |
| `frames_start` | `id` | start delivering `frame` messages |
| `frames_stop` | `id` | stop delivering `frame` messages |
| `quit` | | exit; there is no reply |

### Driver to host

| message | fields | meaning |
|---|---|---|
| `hello` | `version`, `name`, `axis`, `second_axis`, `trigger`, `frame_source` | the answer to the host's `hello`, sent before anything else: the protocol version chosen, a name for messages, and the capabilities |
| `ok` | `id`, `position_nm` | the request succeeded; `position_nm` is required in the reply to `position` and ignored elsewhere |
| `error` | `id`, `code`, `detail` | the request failed with an error code and free text |
| `frame` | `path`, `captured_at_ms` | a frame arrived: the file's path and, when the driver knows it, the capture time in Unix milliseconds |
| `log` | `text` | a line for FocusForge's error messages |

The capabilities a driver reports are what FocusForge may rely on. One it
leaves out counts as not reported:

- `axis`: `unit` (text, default nanometres), `resolution_pm` (picometres),
  `min_step_nm`, `speed_range_nm_per_s` (`[low, high]`), `backlash_nm`,
  `travel_nm` (`[low, high]`), `burst` (boolean) and `provenance` (`"read"`
  for a position the device reports, `"counted"` for one the driver tracks).
- `second_axis`: a second axis, such as a turntable, in the same fields as
  `axis`; leave it out when the driver has none. Its `unit` names what its
  positions count, such as `degrees`. Version 2 only.
- `trigger`: `min_interval_ms` and `exposure_end_known` (boolean).
- `frame_source`: `reports_capture_time` and `can_request_capture` (booleans).
  Leave the whole object out when the driver delivers no frames; the backend
  then has no frame source, and the `frame` step of `capture test` is not
  checked.

`frame` messages count only between `frames_start` and `frames_stop`. The
`path` is used as sent, so it must be a path FocusForge can read. A `frame`
may arrive before or after the `ok` of the `fire` that caused it, and each
frame is sent once.

An `error` without an `id` is fatal: FocusForge ends the session and kills the
driver, reporting the code. A reply whose request already timed out is dropped.
A reply with an `id` FocusForge never sent is a protocol error.

### Example exchange

`>` is the host's line, `<` the driver's:

```
> {"type":"hello","versions":[1,2],"out_dir":"/tmp/shots","span_nm":[0,2000000]}
< {"type":"hello","version":2,"name":"my-rail","axis":{"travel_nm":[0,50000000],"min_step_nm":1000},"second_axis":{"unit":"degrees","travel_nm":[0,360],"min_step_nm":1},"trigger":{},"frame_source":{"reports_capture_time":true}}
> {"type":"frames_start","id":0}
< {"type":"ok","id":0}
> {"type":"move_to","id":1,"target_nm":1000000}
< {"type":"ok","id":1}
> {"type":"position","id":2}
< {"type":"ok","id":2,"position_nm":1000000}
> {"type":"fire","id":3}
< {"type":"ok","id":3}
< {"type":"frame","path":"/tmp/shots/0001.tif","captured_at_ms":1767225600123}
> {"type":"move_to","id":4,"target_nm":9000000000}
< {"type":"error","id":4,"code":"out_of_travel","detail":"beyond the 50 mm rail"}
> {"type":"move_to","id":5,"target_nm":90,"axis":"second"}
< {"type":"ok","id":5}
> {"type":"quit"}
```

## Version rule

The host's `hello` lists the versions it speaks, `[1, 2]` for this page. The
driver answers with one of them. A driver that chooses a version outside the
list is refused as a protocol error naming both sets.

- Version 1 has the focus axis only. FocusForge never sends `axis` to a driver
  that chose version 1 and ignores a `second_axis` in its `hello`.
- Version 2 adds the optional `second_axis` in the driver's `hello` and the
  `axis` field on `move_to`, `position` and `stop`. A request without `axis`
  addresses the focus axis. A request for an axis the driver did not announce
  is answered with an `unsupported` error. An axis of the driver's own device,
  such as a turntable, is announced in the driver's `hello` and nowhere else;
  it stays the same for the session.

A driver that serves both chooses the highest version in the host's list. A
change that keeps old drivers working adds fields or messages a driver may
ignore, and keeps the version; a change that does not bumps it, and a host
that speaks both lists both.

## Errors

An `error` reply carries one `code`. The code names the failure kind, and the
kind decides the outcome of `capture test`:

| code | after connecting | while connecting | meaning |
|---|---|---|---|
| `not_connected` | `device-not-responding` | `device-not-found` | the device is not there or went away |
| `timeout` | `device-not-responding` | `device-not-responding` | the device did not answer in time |
| `refused_move` | `axis-did-not-move` | `axis-did-not-move` | the axis refused the move |
| `out_of_travel` | `axis-did-not-move` | `axis-did-not-move` | the target is outside the travel; the position stays |
| `trigger_failed` | `trigger-failed` | `trigger-failed` | the trigger did not fire |
| `no_frame_arrived` | `no-frame-arrived` | `no-frame-arrived` | the camera delivered no frame |
| `stopped` | `stopped` | `stopped` | the request ended because of a `stop` |
| `unsupported` | `capability-missing` | `capability-missing` | the device cannot do this |
| `protocol` | `driver-protocol-error` | `driver-protocol-error` | the device or driver broke the protocol |

Failures FocusForge finds itself, with the code kind it gives them:

| case | kind | outcome |
|---|---|---|
| the command does not exist or is not executable | `not_connected` | `device-not-found` |
| the driver exits before its `hello` | `not_connected` | `device-not-found` |
| no `hello` within `handshake_timeout_s` | `timeout` | `device-not-responding` |
| no common protocol version | `protocol` | `driver-protocol-error` |
| the driver exits, or closes its output, while a request waits | `not_connected` | `device-not-responding` |
| no reply within the request's timeout | `timeout` | `device-not-responding` |
| a line that is not JSON | `protocol` | `driver-protocol-error` |
| a `type` FocusForge does not know | `protocol` | `driver-protocol-error` |
| a reply with an unknown `id` | `protocol` | `driver-protocol-error` |

The detail text of each case says which one it is, and carries the last
4 KiB of the driver's standard error and `log` text. After a failure that
ends the session every later call fails as not connected; connecting again
starts a new driver.

## Stop and kill

Panic stop sends `stop` and waits `stop_timeout_s` for its reply. A driver
that does not reply in time is killed and reaped, and the position is then
unknown: every later call fails as not connected until FocusForge opens the
profile again. A driver should therefore halt the axis the moment `stop`
arrives, even in the middle of a `move_to`, which then answers `error` with
`stopped`.

When FocusForge closes the session it sends `quit`, waits `quit_grace_s` for
the driver to exit, then kills it. A driver that exits on its own, or whose
output closes, is reaped. Only the process FocusForge started is killed, which
is why the command must be the driver itself.

## First-start confirmation

FocusForge starts a driver only after the user confirmed it. A driver is
identified by the absolute path its `command` resolves to and the BLAKE3 hash
of that file, so a changed file, or the same bytes at another path, is asked
about again. The question shows the path and hash; `capture run`, `test`,
`jog` and `search` ask on a terminal and otherwise refuse, naming
`--confirm-driver`, which confirms without asking. Confirmed drivers are kept
per user in `capture-drivers.toml` in the configuration folder
(`FOCUSFORGE_CONFIG_DIR` moves it).

A confirmed driver runs with the user's rights, with no sandbox and no
signature check: confirm only programs you trust.

## Description file

A driver can tell FocusForge which settings it takes, so a profile editor can
show them without running the driver. The description is a JSON file named
`<driver file>.settings.json`, beside the program `command` resolves to
(through `working_dir` and `PATH`, as the start resolves it). A driver started
through an interpreter (`command = "python3"`, the script in `args`) names its
file in the `description` setting instead, relative to `working_dir`. A file
that is not there describes nothing. A file that cannot be read, repeats an
id, uses the name of one of the backend's own settings (`command`, `args`,
`working_dir`, a timeout and so on) or holds a default its own kind refuses is shown as one error under
`description` naming the file.

The file holds the driver's readable `name` and its `settings`. Each entry is
the parameter object `focusforge-cli algorithms --json` prints: `id`, `label`
(a unit trails it as ` (unit)`), `help`, `kind`, `default` and `advanced`.
`kind` is an object whose own `kind` is `float` (with `min`, `max`, `step`,
`logarithmic`), `int` (`min`, `max`), `bool`, `enum` (`variants`, each with an
`id` and a `label`) or `text` (`required`).

```json
{
  "name": "My rail driver",
  "settings": [
    {
      "id": "gain",
      "label": "Gain",
      "help": "How strongly the rail is driven.",
      "kind": { "kind": "float", "min": 0.0, "max": 10.0, "step": 0.1, "logarithmic": false },
      "default": 1.0,
      "advanced": false
    }
  ]
}
```

The values go in the `driver` table of the `process` settings. The driver
receives one `--<id>=<value>` argument per entry, after `args`, sorted by id;
the example above with `gain = 2.5` starts the driver with `--gain=2.5`. When a
description file exists, a value outside its row's range, or an id the file
does not describe, is refused under that id before the driver starts. Without
a description file the entries are passed as they are.

## Trying the protocol

`focusforge-cli capture simulator-driver` serves the simulator backend over
this protocol, in builds with `capture-simulator` and `capture-process`. Its
arguments are simulator settings as `key=value`, such as
`frames=fixtures/mantis-512/frames`:

```
focusforge-cli capture profile save simproc --backend process \
  --backend-set command=focusforge-cli \
  --backend-set 'args=["capture", "simulator-driver", "frames=fixtures/mantis-512/frames"]'
focusforge-cli capture test --profile simproc --confirm-driver
```

Adding `turntable_degrees=[0,360]` to the arguments gives the driver a second
axis, a turntable in whole degrees, which `capture run` shoots one focus stack
per position of.
