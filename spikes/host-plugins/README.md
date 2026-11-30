# Host plug-in probes

Throwaway probes for hand-offs from a photo manager to FocusForge. They call
`focusforge-cli` and `focusforge-gui` unchanged as subprocesses.

- `darktable/run.sh`: starts darktable on a scratch config directory and an
  in-memory library, loads `darktable/host_probe.lua`, and logs every
  observation to `.scratch/host-spike/probe.log`.
- `lua-subset/subset_check.lua`: rules a Lua file keeps to run on Lua 5.1 and
  5.4. Run `lua5.1 spikes/host-plugins/lua-subset/subset_check.lua && lua5.4 spikes/host-plugins/lua-subset/subset_check.lua`
  (Ubuntu packages `lua5.1`, `lua5.4`); the same file loads inside darktable
  through the `subset` scenario.

Run unattended on a virtual display so the desktop stays untouched:
`GDK_BACKEND=x11 xvfb-run -n 91 -s "-screen 0 1800x1100x24" spikes/host-plugins/darktable/run.sh write_image,stack_ok,stack_bad,gui_positional,gui_open,subset,quit`.
In an interactive session `Ctrl+E` runs the export module's storage on the selection.
Cancel from the job bar: start `stack_cancel` on a private display (`Xvfb :94 -screen 0 1800x1100x24 -ac`,
`DISPLAY=:94 GDK_BACKEND=x11`), then click the job's X (331, 811 in the seeded 1700x1000 window) with
`xdotool`. The probe's stop callback sends SIGINT to the child; `probe.log` records `stop_cb.fired`, the raw
`execute` value and the `--status` record.
