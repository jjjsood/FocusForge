# The settings file

FocusForge keeps what it remembers between sessions in one text file,
`settings.toml`: recent projects, appearance and language, shortcuts, export
and brush choices, update settings, memory limits and the folders you chose.

| System | Where it is by default |
| --- | --- |
| Linux | `~/.config/focusforge/settings.toml` |
| macOS | `~/Library/Application Support/focusforge/settings.toml` |
| Windows | `%APPDATA%\focusforge\config\settings.toml` |

The **Settings folder** row under
[Storage](guide/settings-window.md#storage) shows where yours is, and lets you
move it.

To go back to all defaults, quit FocusForge and delete the file. A file that
is damaged is never overwritten: FocusForge starts with the defaults and saves
no changes until you repair or delete it.

`focusforge-gui --config-dir <DIR>` uses `<DIR>/focusforge/settings.toml`
instead, for example to try settings without touching your usual ones.

## Change what a mouse gesture does

The [Shortcuts](guide/settings-window.md#shortcuts) section changes keys. To
give a mouse gesture another action, edit the file:

1. Quit FocusForge and open `settings.toml` in a text editor.
2. Find the `[input]` part. The comment at its top lists the accepted actions.
3. Change the `stacking` or `editor` action of a gesture. Delete that line to
   make the gesture do nothing in that mode.
4. Save the file and start FocusForge.

For example, to make Shift + wheel change the brush softness instead of its
size:

```toml
[[input.bindings]]
trigger = "shift+wheel"
stacking = "pan-horizontal"
editor = "brush-softness"
```

Wheel actions work only on a wheel gesture, panning and painting only on a
drag, and the others on a key or a click. You cannot invent new mouse
gestures.

If something in the `[input]` part is wrong, FocusForge uses the default
shortcuts and leaves your file as it is. The **Shortcuts** section shows a red
line naming the file, the line number and the problem, such as an unknown
action or a gesture listed twice. Correct that line and restart.
