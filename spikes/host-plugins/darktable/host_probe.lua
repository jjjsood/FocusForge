-- SPDX-License-Identifier: GPL-3.0-or-later
-- Throwaway probe: what darktable's Lua API can carry for a FocusForge hand-off.
-- Loaded from the luarc run.sh writes into a scratch config directory. Every
-- observation is appended to $HOST_PROBE_DIR/probe.log as
-- "<epoch seconds>\t<event>\t<values...>".
--
-- Environment: HOST_PROBE_DIR (work dir), HOST_PROBE_FRAMES (frames dir),
-- FF_CLI, FF_GUI (binaries), HOST_PROBE_AUTO (comma list of scenarios to run
-- unattended after the import has finished), HOST_PROBE_SUBSET (path of the
-- Lua subset check), HOST_PROBE_GUI_ARGS (extra focusforge-gui arguments),
-- HOST_PROBE_APP_HEAD (commit the binaries were built from).

local dt = require "darktable"

local dir = assert(os.getenv("HOST_PROBE_DIR"), "HOST_PROBE_DIR unset")
local frames_dir = assert(os.getenv("HOST_PROBE_FRAMES"), "HOST_PROBE_FRAMES unset")
local cli = assert(os.getenv("FF_CLI"), "FF_CLI unset")
local gui = assert(os.getenv("FF_GUI"), "FF_GUI unset")
local auto = os.getenv("HOST_PROBE_AUTO") or ""
local export_dir = dir .. "/dt-export"
local storage_dir = dir .. "/dt-export-storage"

local function now()
  local p = io.popen("date +%s.%N")
  local s = p:read("*l")
  p:close()
  return s
end

local function log(event, ...)
  local parts = {}
  for i = 1, select("#", ...) do
    parts[i] = tostring((select(i, ...)))
  end
  local f = assert(io.open(dir .. "/probe.log", "a"))
  f:write(now(), "\t", event, "\t", table.concat(parts, "\t"), "\n")
  f:close()
end

local function sh(cmd)
  local p = io.popen(cmd .. " 2>&1")
  local s = p:read("*a")
  p:close()
  return (s:gsub("%s+$", ""))
end

local function stem(name)
  return (name:gsub("%.[^.]*$", ""))
end

local function sorted_images(images)
  local list = {}
  for _, img in ipairs(images) do
    list[#list + 1] = img
  end
  table.sort(list, function(a, b) return a.filename < b.filename end)
  return list
end

-- baseline ------------------------------------------------------------------
log("baseline.api_version", dt.configuration.api_version_string)
log("baseline.lua", _VERSION)
log("baseline.darktable", dt.configuration.version)
log("baseline.running_os", dt.configuration.running_os)
log("baseline.config_dir", dt.configuration.config_dir)
log("baseline.os_release", sh("grep PRETTY_NAME /etc/os-release"))
log("baseline.session", os.getenv("XDG_SESSION_TYPE"), os.getenv("GDK_BACKEND"))
log("baseline.app_head", os.getenv("HOST_PROBE_APP_HEAD"))

-- storage hook --------------------------------------------------------------
-- `supported` keeps the format list to TIFF; `initialize` forces 16 bit before
-- darktable renders; `store` receives each rendered temporary file.
local function storage_supported(_, format)
  log("storage.supported", format.plugin_name)
  return format.plugin_name == "tiff"
end

local function storage_initialize(_, format, images, high_quality)
  log("storage.initialize", format.plugin_name, "images", #images, "hq", high_quality,
    "bpp_before", format.bpp)
  format.bpp = 16
  log("storage.initialize.after", "bpp", format.bpp)
end

local function storage_store(_, image, format, filename, number, total)
  local out = storage_dir .. "/" .. stem(image.filename) .. ".tif"
  os.execute("mkdir -p " .. storage_dir)
  local ok = os.execute("cp " .. filename .. " " .. out)
  log("storage.store", image.id, filename, number .. "/" .. total, "bpp", format.bpp, "copied", tostring(ok))
end

local function storage_finalize(_, image_table)
  local n = 0
  for _ in pairs(image_table) do n = n + 1 end
  log("storage.finalize", n)
end

dt.register_storage("ff_probe", "FocusForge probe", storage_store, storage_finalize,
  storage_supported, storage_initialize)

-- lib scenarios -------------------------------------------------------------
local function selected()
  return sorted_images(dt.gui.action_images)
end

-- Exports through a Lua-created TIFF format object, without touching the export module.
local function export_with_write_image(images, force_bpp, outdir)
  outdir = outdir or export_dir
  os.execute("mkdir -p " .. outdir)
  local fmt = dt.new_format("tiff")
  log("write_image.format", fmt.plugin_name, "bpp_default", fmt.bpp)
  if force_bpp then fmt.bpp = force_bpp end
  fmt.max_width = 0
  fmt.max_height = 0
  for _, img in ipairs(images) do
    local out = outdir .. "/" .. stem(img.filename) .. ".tif"
    local ok = fmt:write_image(img, out)
    log("write_image", img.id, out, "returned", tostring(ok))
  end
end

local function write_groups(images)
  local names = {}
  for _, img in ipairs(images) do
    names[#names + 1] = string.format("%q", stem(img.filename) .. ".tif")
  end
  local f = assert(io.open(dir .. "/groups.toml", "w"))
  f:write("[[group]]\nname = \"probe\"\nframes = [", table.concat(names, ", "), "]\n")
  f:close()
end

local function import_and_group(path, source)
  local img = dt.database.import(path)
  img:group_with(source)
  local members = img:get_group_members()
  log("import", path, "id", img.id, "group_leader", img.group_leader.id, "members", #members,
    "film", img.film.path)
  return img
end

-- Headless: `stack` with a job-bar cancel, `export`, then import and group.
local function run_headless(images, variant)
  export_with_write_image(images, 16)
  write_groups(images)
  local pidfile = dir .. "/stack-" .. variant .. ".pid"
  local status = dir .. "/status-" .. variant .. ".ndjson"
  local out = dir .. "/out-" .. variant
  os.execute("mkdir -p " .. out)
  os.remove(status)
  local algorithm = variant == "bad" and "nonexistent" or "laplacian"

  local job
  job = dt.gui.create_job("FocusForge probe: stack " .. variant, true, function()
    log("stop_cb.fired", variant)
    local r = os.execute("kill -INT $(cat " .. pidfile .. ")")
    log("stop_cb.kill", tostring(r))
  end)
  log("job.created", "percent", tostring(job.percent), "valid", tostring(job.valid))

  local running = true
  dt.control.dispatch(function()
    local n = 0
    while running and not dt.control.ending do
      n = n + 1
      local set = pcall(function() job.percent = math.min(0.95, n / 100) end)
      log("tick", variant, n, "percent_set", tostring(set), "percent", tostring(job.percent))
      dt.control.sleep(250)
    end
    log("tick.end", variant, n)
  end)

  local cmd = string.format(
    "echo $$ > %s; exec %s stack %s --algorithm %s --groups %s -o %s --status %s --json --no-progress > %s 2> %s",
    pidfile, cli, export_dir, algorithm, dir .. "/groups.toml", out, status,
    out .. "/stdout.json", out .. "/stderr.txt")
  log("execute.begin", variant, cmd)
  local rc = dt.control.execute(cmd)
  running = false
  log("execute.returned", variant, "raw", tostring(rc), "type", type(rc),
    "div256", tostring(rc and math.floor(rc / 256)), "mod256", tostring(rc and rc % 256))
  log("status.record", variant, sh("tail -n 1 " .. status))
  job.valid = false
  log("job.destroyed", variant)

  if rc == 0 then
    local ffp = sh("ls " .. out .. "/*.ffp | head -n 1")
    local result = out .. "/result.tif"
    local erc = dt.control.execute(string.format("%s export %s -o %s --json > %s 2> %s",
      cli, ffp, result, out .. "/export.json", out .. "/export.stderr"))
    log("export.returned", "raw", tostring(erc))
    if erc == 0 then import_and_group(result, images[1]) end
  end
end

-- Editor: the GUI child, waited on while a ticker runs; `form` is "positional" or "open".
local function run_editor(images, form)
  export_with_write_image(images, 16)
  local files = {}
  for _, img in ipairs(images) do
    files[#files + 1] = export_dir .. "/" .. stem(img.filename) .. ".tif"
  end
  local save = dir .. "/gui-out-" .. form
  os.execute("mkdir -p " .. save)
  local args = {}
  if form == "positional" then
    for _, f in ipairs(files) do args[#args + 1] = f end
  else
    for _, f in ipairs(files) do args[#args + 1] = "--open " .. f end
  end
  local extra = os.getenv("HOST_PROBE_GUI_ARGS") or ""
  local running = true
  dt.control.dispatch(function()
    local n = 0
    while running and not dt.control.ending do
      n = n + 1
      log("tick", "gui-" .. form, n)
      dt.control.sleep(250)
    end
  end)
  local cmd = string.format("%s %s --save-folder %s --screenshot %s %s > %s 2> %s", gui,
    table.concat(args, " "), save, dir .. "/gui-" .. form .. ".png", extra,
    dir .. "/gui-" .. form .. ".stdout", dir .. "/gui-" .. form .. ".stderr")
  log("execute.begin", "gui-" .. form, cmd)
  local rc = dt.control.execute(cmd)
  running = false
  log("execute.returned", "gui-" .. form, "raw", tostring(rc))
  local ffp = sh("ls " .. save .. "/*.tif 2>/dev/null | head -n 1")
  log("gui.saved", form, ffp == "" and "nothing saved" or ffp)
end

local function widgets()
  local function button(label, fn)
    return dt.new_widget("button") { label = label, clicked_callback = fn }
  end
  return {
    button("write_image 16-bit", function() export_with_write_image(selected(), 16) end),
    button("headless stack", function() run_headless(selected(), "ok") end),
    button("editor", function() run_editor(selected(), "positional") end),
  }
end

dt.register_lib("ff_probe_lib", "FocusForge probe", true, false,
  { [dt.gui.views.lighttable] = { "DT_UI_CONTAINER_PANEL_RIGHT_CENTER", 90 } },
  dt.new_widget("box") { orientation = "vertical", table.unpack(widgets()) })
log("register.lib_and_storage", "ok")

-- unattended scenarios -------------------------------------------------------
local scenarios = {}

function scenarios.discover()
  local lib = dt.gui.libs.export
  for _, key in ipairs({ "storage", "format" }) do
    local ok, v = pcall(function() return lib[key] end)
    log("export_lib." .. key, tostring(ok), tostring(v))
  end
end

function scenarios.write_image()
  export_with_write_image(selected(), nil, dir .. "/dt-export-write-default")
  export_with_write_image(selected(), 16)
end

function scenarios.storage()
  local ok, res = pcall(dt.gui.action, "lib/export/export", "", "activate", 1)
  log("action.export", tostring(ok), tostring(res))
end

function scenarios.wait() dt.control.sleep(8000) end

function scenarios.stack_ok() run_headless(selected(), "ok") end
function scenarios.stack_bad() run_headless(selected(), "bad") end
function scenarios.stack_cancel() run_headless(selected(), "cancel") end
function scenarios.gui_positional() run_editor(selected(), "positional") end
function scenarios.gui_open() run_editor(selected(), "open") end

function scenarios.subset()
  local path = os.getenv("HOST_PROBE_SUBSET")
  local ok, err = pcall(dofile, path)
  log("subset", tostring(ok), tostring(err), _VERSION)
end

function scenarios.quit()
  log("quit", tostring(pcall(dt.gui.action, "global/quit", 0, "", "activate", 1)))
end

if auto ~= "" then
  dt.control.dispatch(function()
    local waited = 0
    while #dt.database == 0 and waited < 60 and not dt.control.ending do
      dt.control.sleep(500)
      waited = waited + 0.5
    end
    log("auto.images", #dt.database, "waited", waited)
    log("auto.sleep.begin")
    dt.control.sleep(2000)
    log("auto.sleep.end")
    local all = {}
    for _, img in ipairs(dt.database) do all[#all + 1] = img end
    log("auto.collected", #all)
    dt.gui.selection(all)
    log("auto.selected", #dt.gui.action_images)
    for name in auto:gmatch("[^,]+") do
      log("auto.begin", name)
      local ok, err = pcall(scenarios[name])
      log("auto.end", name, tostring(ok), tostring(err))
    end
  end)
end
