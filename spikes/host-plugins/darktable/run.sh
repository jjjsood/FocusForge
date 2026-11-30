#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Starts darktable on a throwaway config directory and an in-memory library with
# the mantis-512 frames imported, and loads host_probe.lua from the config's luarc.

# Usage: spikes/host-plugins/darktable/run.sh [scenario,scenario,...]; no argument is interactive.
#   scenarios: discover write_image storage stack_ok stack_bad stack_cancel gui_positional gui_open subset quit
# Environment: HOST_PROBE_DIR, HOST_PROBE_FRAMES (darktable writes *.xmp beside its
#   inputs: point it at a copy), FF_CLI, FF_GUI, HOST_PROBE_GUI_ARGS, HOST_PROBE_W/H
#   (seeded window size), HOST_PROBE_BPP/COMPRESS (seeded export module), GDK_BACKEND.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
work=${HOST_PROBE_DIR:-$root/.scratch/host-spike}
probe_dir=$root/spikes/host-plugins
mkdir -p "$work"
work=$(cd "$work" && pwd)
rm -rf "$work/dt-config" "$work"/dt-export "$work"/dt-export-storage "$work"/dt-export-write-default "$work"/out-* "$work"/gui-out-*
: > "$work/probe.log"
mkdir -p "$work/dt-config/lua"

ln -s "$probe_dir/darktable/host_probe.lua" "$work/dt-config/lua/host_probe.lua"
echo 'require "host_probe"' > "$work/dt-config/luarc"

# Export module starts at 8-bit deflate TIFF into the probe's storage.
cat > "$work/dt-config/darktablerc" <<EOF
ui/show_welcome_screen=FALSE
ui_last/window_x=0
ui_last/window_y=0
ui_last/window_w=${HOST_PROBE_W:-1700}
ui_last/window_h=${HOST_PROBE_H:-1000}
plugins/lighttable/export/format_name=tiff
plugins/lighttable/export/storage_name=ff_probe
plugins/imageio/format/tiff/bpp=${HOST_PROBE_BPP:-8}
plugins/imageio/format/tiff/compress=${HOST_PROBE_COMPRESS:-1}
EOF

export HOST_PROBE_DIR=$work
# darktable writes *.xmp sidecars next to its inputs: point HOST_PROBE_FRAMES at a copy.
export HOST_PROBE_FRAMES=${HOST_PROBE_FRAMES:-$root/fixtures/mantis-512/frames}
export HOST_PROBE_SUBSET=$probe_dir/lua-subset/subset_check.lua
export HOST_PROBE_APP_HEAD=$(git rev-parse HEAD)
export HOST_PROBE_AUTO=${1:-}
export FF_CLI=${FF_CLI:-$root/target/debug/focusforge-cli}
export FF_GUI=${FF_GUI:-$root/target/debug/focusforge-gui}

exec darktable --configdir "$work/dt-config" --library :memory: "$HOST_PROBE_FRAMES" \
  2> "$work/darktable.stderr"
