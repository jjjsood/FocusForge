-- SPDX-License-Identifier: GPL-3.0-or-later
-- Suite for the Lightroom plug-in, run against the stub modules of lr_stubs.lua.
-- Usage: lua5.1 plugin_suite.lua <focusforge-cli> <scratch dir>
-- Runs from the repository root; exits 1 when a group has a failing case.

local cli, scratch = arg[1], arg[2]
assert(cli and scratch, "usage: plugin_suite.lua <focusforge-cli> <scratch dir>")
local here = arg[0]:match("^(.*)/[^/]*$") or "."

local function pwd()
  local p = assert(io.popen("pwd"))
  local dir = p:read("*l")
  p:close()
  return dir
end

local function absolute(path)
  return path:sub(1, 1) == "/" and path or (pwd() .. "/" .. path)
end

local S = dofile(here .. "/lr_stubs.lua")
local PLUGIN = absolute(here .. "/../focusforge.lrplugin")
local SCRATCH = absolute(scratch)
local CLI = absolute(cli)
S.install(PLUGIN, SCRATCH)
-- The core as the plug-in carries it, for building the commands the plug-in must run.
local H = dofile(PLUGIN .. "/focusforge_handoff.lua")

local failures = 0

local function show(v)
  if type(v) == "number" then return string.format("%.14g", v) end
  if type(v) ~= "table" then return type(v) == "string" and string.format("%q", v) or tostring(v) end
  local parts = {}
  for _, x in ipairs(v) do parts[#parts + 1] = show(x) end
  local keys = {}
  for k in pairs(v) do
    if type(k) ~= "number" then keys[#keys + 1] = tostring(k) end
  end
  table.sort(keys)
  for _, k in ipairs(keys) do parts[#parts + 1] = k .. "=" .. show(v[k]) end
  return "{" .. table.concat(parts, ", ") .. "}"
end

local function eq(actual, expected, label)
  if show(actual) ~= show(expected) then
    error((label or "value") .. ": expected " .. show(expected) .. ", got " .. show(actual), 2)
  end
end

local function contains(text, fragment, label)
  if not (type(text) == "string" and text:find(fragment, 1, true)) then
    error((label or "text") .. ": expected it to contain " .. show(fragment) .. ", got " .. show(text), 2)
  end
end

local function case(name, fn)
  local ok, err = pcall(fn)
  print((ok and "ok   " or "FAIL ") .. name .. (ok and "" or ": " .. tostring(err)))
  if not ok then failures = failures + 1 end
end

local function group_done(name)
  if failures > 0 then
    print("FAILED in group " .. name .. ": " .. failures .. " case(s)")
    os.exit(1)
  end
end

local function quote(s) return H.quote_posix(s) end

local function mkdir(path) assert(os.execute("mkdir -p " .. quote(path)) == 0) end

local function write(path, text)
  local f = assert(io.open(path, "wb"))
  f:write(text)
  f:close()
end

local function read_all(path)
  local f = assert(io.open(path, "rb"))
  local text = f:read("*a")
  f:close()
  return text
end

local function exists(path)
  local f = io.open(path, "rb")
  if f then f:close() end
  return f ~= nil
end

-- A fresh stub state and an empty folder for one case; returns the folder.
local function fresh(name)
  S.reset()
  local dir = SCRATCH .. "/" .. name
  assert(os.execute("rm -rf " .. quote(dir)) == 0)
  mkdir(dir)
  S.pictures = dir .. "/pictures"
  return dir
end

-- The plug-in's modules, loaded through the stubbed require.
local function plugin(name) return require(name) end

-- render settings ---------------------------------------------------------------

local FORCED = {
  LR_format = "TIFF", LR_export_bitDepth = 16, LRtiff_compressionMethod = "compressionMethod_None",
  LR_export_colorSpace = "ProPhotoRGB", LR_size_doConstrain = false, LR_outputSharpeningOn = false,
  LR_useWatermark = false,
}

local VARIANTS = {
  { LR_export_bitDepth = 8 },
  { LRtiff_compressionMethod = "compressionMethod_LZW" },
  { LRtiff_compressionMethod = "compressionMethod_ZIP" },
  { LR_format = "JPEG" },
  { LR_export_colorSpace = "sRGB" },
  { LR_size_doConstrain = true },
  { LR_outputSharpeningOn = true },
  { LR_useWatermark = true },
}

local function forced_subset(settings, expected)
  local got = {}
  for key in pairs(expected) do got[key] = settings[key] end
  eq(got, expected)
end

local function with_format(expected, format)
  local out = {}
  for k, v in pairs(expected) do out[k] = v end
  out.LR_format = format
  return out
end

case("updateExportSettings forces the render settings over every saved variant", function()
  fresh("force-dialog")
  local provider = plugin("ExportServiceProvider")
  for i, variant in ipairs(VARIANTS) do
    local saved = {}
    for k, v in pairs(variant) do saved[k] = v end
    provider.updateExportSettings(saved)
    local ok, err = pcall(forced_subset, saved, FORCED)
    assert(ok, "variant " .. i .. ": " .. tostring(err))
  end
end)

case("the Plug-in Extras session builder forces the render settings", function()
  fresh("force-menu")
  local FH = plugin("FocusForgeHandoff")
  local settings = FH.session_settings("/w")
  forced_subset(settings, FORCED)
  eq(settings.LR_export_destinationType, "specificFolder")
  eq(settings.LR_export_destinationPathPrefix, "/w")
  eq(settings.LR_export_useSubfolder, true)
  eq(settings.LR_export_destinationPathSuffix, "frames")
  eq(settings.LR_collisionHandling, "rename")
end)

case("the originals hand-off sets LR_format ORIGINAL through both paths", function()
  fresh("force-original")
  S.prefs.handoffFormat = "original"
  local provider = plugin("ExportServiceProvider")
  local FH = plugin("FocusForgeHandoff")
  local saved = { LR_format = "JPEG", LR_export_bitDepth = 8 }
  provider.updateExportSettings(saved)
  forced_subset(saved, with_format(FORCED, "ORIGINAL"))
  forced_subset(FH.session_settings("/w"), with_format(FORCED, "ORIGINAL"))
end)

case("the provider hides the render sections and offers only TIFF, original and ProPhoto", function()
  fresh("provider")
  local provider = plugin("ExportServiceProvider")
  eq(provider.hideSections, {
    "exportLocation", "fileNaming", "fileSettings", "imageSettings", "outputSharpening", "watermarking", "video",
  })
  eq(provider.allowFileFormats, { "TIFF", "ORIGINAL" })
  eq(provider.allowColorSpaces, { "ProPhotoRGB" })
  eq(provider.exportPresetFields, { { key = "focusforgeMode", default = "stack" } })
end)

group_done("render settings")

-- binaries -------------------------------------------------------------------------

case("binaries come from the location preference, per platform", function()
  fresh("binaries")
  local FH = plugin("FocusForgeHandoff")
  local cli_path, gui_path = FH.binaries("/loc")
  eq({ cli_path, gui_path }, { "/loc/focusforge-cli", "/loc/focusforge-gui" })
  _G.MAC_ENV = true
  cli_path, gui_path = FH.binaries("/loc/FocusForge.app")
  eq({ cli_path, gui_path }, {
    "/loc/FocusForge.app/Contents/MacOS/focusforge-cli", "/loc/FocusForge.app/Contents/MacOS/focusforge-gui",
  })
  _G.MAC_ENV, _G.WIN_ENV = false, true
  cli_path, gui_path = FH.binaries("C:\\ff")
  eq({ cli_path, gui_path }, { "C:\\ff\\focusforge-cli.exe", "C:\\ff\\focusforge-gui.exe" })
end)

group_done("binaries")

-- headless mode --------------------------------------------------------------------

local NAMES = { "a b\"c'd\\e.tif", "f%g&h^i$.tif", "\195\169\tj.tif" }
local MANTIS = { "00.tif", "01.tif", "02.tif" }

-- One headless run's world: three selected photos in <dir>/lib/shoot, one rendition per
-- name in <dir>/render, the CLI's folder as the application location and a new work folder.
local function world(name, frame_names, contents)
  local dir = fresh(name)
  local FH = plugin("FocusForgeHandoff")
  FH.stack_extra = {}
  S.prefs.location = CLI:match("^(.*)/[^/]*$")
  local src_dir, render = dir .. "/lib/shoot", dir .. "/render"
  mkdir(src_dir)
  mkdir(render)
  local photos, list = {}, {}
  for i, leaf in ipairs(frame_names) do
    local src = src_dir .. "/IMG_000" .. i .. ".tif"
    write(src, "source")
    photos[i] = S.photo(src)
    local path = render .. "/" .. leaf
    write(path, contents and contents[i] or "frame " .. i)
    list[i] = S.rendition(photos[i], path)
  end
  local work = FH.new_work()
  local scope = S.new_scope()
  local w = { FH = FH, dir = dir, src_dir = src_dir, render = render, photos = photos, list = list, work = work,
    scope = scope, p = H.paths(work) }
  function w.opts(mode)
    return { mode = mode or "stack", work = work, renditions = S.iterate(list), scope = scope, photos = photos }
  end
  return w
end

-- The output path of an `export` command string.
local function export_target(cmd)
  return cmd:match("'%-o' '([^']*)'")
end

-- The work folder a recorded command string runs in.
local function work_of(cmd)
  return cmd:match("^cd '([^']*)'")
end

-- An execute that plays a successful `stack` and `export` without running either.
local function scripted_success()
  return function(cmd)
    local p = H.paths(work_of(cmd))
    if cmd:find("'stack'", 1, true) then
      write(p.status, '{"outcome":"completed","outputs":["' .. p.project .. '"]}\n')
      write(p.project, "project")
      return 0
    end
    write(export_target(cmd), "II*\0")
    return 0
  end
end

case("headless mode stacks and exports hostile-named renditions through the real CLI and adds one stacked result", function()
  local mantis = {}
  for i, f in ipairs(MANTIS) do mantis[i] = read_all("fixtures/mantis-64/frames/" .. f) end
  local w = world("headless-e2e", NAMES, mantis)
  w.FH.stack_extra = { "--no-align", "--cpu" }
  w.FH.run(w.opts())
  print("     work folder: " .. w.work)
  for _, name in ipairs(NAMES) do
    assert(exists(w.p.frames .. "/" .. name), "frame moved into frames: " .. name)
    assert(not exists(w.render .. "/" .. name), "frame left the render folder: " .. name)
  end
  eq(read_all(w.p.groups), H.groups_toml(NAMES), "groups file")
  eq(#S.commands, 2, "commands run (stack, export)")
  eq(S.dialogs, {}, "dialogs")
  eq(#S.adds, 1, "addPhoto calls")
  local add = S.adds[1]
  eq(add.inside, true, "addPhoto inside withWriteAccessDo")
  assert(rawequal(add.stack_with, w.photos[1]), "stacked with the first selected photo")
  eq(add.position, "above")
  eq(add.path, w.src_dir .. "/IMG_0001-stacked.tif")
  local head = read_all(add.path):sub(1, 2)
  assert(head == "II" or head == "MM", "the result is a TIFF")
  -- the project references the rendered frames, so the work folder stays
  assert(exists(w.p.project), "stack.ffp kept")
  assert(exists(w.work), "work folder kept")
end)

case("a result name that is taken gets a different unique name", function()
  local w = world("headless-collision", { "a.tif", "b.tif" })
  write(w.src_dir .. "/IMG_0001-stacked.tif", "earlier result")
  S.execute_fn = scripted_success()
  w.FH.run(w.opts())
  eq(#S.adds, 1)
  eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked-2.tif")
  eq(read_all(w.src_dir .. "/IMG_0001-stacked.tif"), "earlier result", "the earlier file")
end)

case("placement working folder keeps the result in the work folder, unstacked, with a message", function()
  local w = world("headless-work-placement", { "a.tif", "b.tif" })
  S.prefs.resultPlacement = "work"
  S.execute_fn = scripted_success()
  w.FH.run(w.opts())
  eq(#S.adds, 1)
  eq(S.adds[1].path, w.work .. "/IMG_0001-stacked.tif")
  eq(S.adds[1].stack_with, nil, "stackWithPhoto")
  eq(S.adds[1].inside, true)
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "not stacked")
end)

case("the result extension is dng for original raw frames and tif for original tif frames", function()
  for _, row in ipairs({
    { { "a.NEF", "b.NEF" }, "dng" }, { { "a.tif", "b.tif" }, "tif" }, { { "a.jpg", "b.jpg" }, "tif" },
  }) do
    local w = world("headless-ext-" .. row[2] .. row[1][1], row[1])
    S.prefs.handoffFormat = "original"
    S.execute_fn = scripted_success()
    w.FH.run(w.opts())
    eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked." .. row[2], "result of " .. row[1][1])
  end
end)

case("progress reaches the scope and cancelling the scope writes the cancel file once", function()
  local w = world("headless-cancel", { "a.tif", "b.tif" })
  S.execute_fn = function(cmd, n)
    eq(n, 1, "no command after the stack")
    write(w.p.progress, '{"stage":"align","done":2,"total":8,"group":"stack","groups":1}\n')
    S.run_tasks()
    eq(S.portions()[1], { 2, 8 }, "first portion")
    assert(not exists(w.p.cancel), "no cancel file before the scope is cancelled")
    w.scope:cancel()
    for _ = 1, 3 do S.run_tasks() end
    assert(exists(w.p.cancel), "cancel file after the scope is cancelled")
    os.remove(w.p.cancel)
    S.run_tasks()
    S.run_tasks()
    assert(not exists(w.p.cancel), "the cancel file is written once")
    write(w.p.status, '{"outcome":"cancelled"}\n')
    return 130 * 256
  end
  w.FH.run(w.opts())
  eq(#S.commands, 1, "commands run")
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "cancelled")
  eq(#S.adds, 0, "addPhoto calls")
end)

group_done("headless mode")

-- editor mode ----------------------------------------------------------------------

-- A world whose application location holds a gui binary (never run: execute is scripted).
local function editor_world(name, frame_names)
  local w = world(name, frame_names or { "a.tif", "b.tif" })
  S.prefs.location = w.dir .. "/app"
  mkdir(S.prefs.location)
  write(S.prefs.location .. "/focusforge-gui", "gui")
  w.results = w.work .. "/results"
  w.gui_command = H.command("posix", w.work,
    { S.prefs.location .. "/focusforge-gui", w.p.frames, "--save-folder", w.results }, w.p.gui_stderr)
  return w
end

-- Runs the editor with a scripted gui that drops `spec.drop` into the result folder, writes
-- `spec.stderr` and ends with `spec.exit`; returns the world.
local function editor_run(name, spec)
  local w = editor_world(name)
  S.prefs.resultPlacement = spec.placement
  for _, f in ipairs(spec.pre or {}) do write(w.src_dir .. "/" .. f, "earlier " .. f) end
  S.execute_fn = function()
    assert(exists(w.results), "result folder exists when the gui starts")
    for _, f in ipairs(spec.drop or {}) do write(w.results .. "/" .. f, "result " .. f) end
    if spec.stderr then write(w.p.gui_stderr, spec.stderr) end
    return (spec.exit or 0) * 256
  end
  w.FH.run(w.opts("editor"))
  return w
end

case("editor mode runs the gui once on the frames folder; no result means a dialog and nothing added", function()
  local w = editor_run("editor-none", {})
  eq(S.commands, { w.gui_command }, "commands")
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "nothing was exported")
  eq(#S.adds, 0, "addPhoto calls")
  for _, flag in ipairs({ "--open", "--fuse-tabs", "--export-active-row" }) do
    assert(not S.commands[1]:find(flag, 1, true), "no " .. flag)
  end
  eq(S.scope_calls[1][1], "setIndeterminate", "the scope waits indeterminate")
  assert(exists(w.p.frames .. "/a.tif") and exists(w.p.frames .. "/b.tif"), "frames moved into frames")
end)

case("editor mode copies each new result beside the first source and adds it stacked above", function()
  local w = editor_run("editor-two", { drop = { "x.tif", "y.tif", "x.ffp", "y.tif.partial" }, pre = { "x.tif" } })
  eq(S.commands, { w.gui_command }, "commands")
  eq(S.dialogs, {}, "dialogs")
  eq(#S.adds, 2, "addPhoto calls")
  eq(S.adds[1].path, w.src_dir .. "/x-2.tif", "the taken name gets a unique one")
  eq(S.adds[2].path, w.src_dir .. "/y.tif")
  eq(read_all(w.src_dir .. "/x-2.tif"), "result x.tif", "the copy")
  eq(read_all(w.src_dir .. "/x.tif"), "earlier x.tif", "the earlier file")
  for i, add in ipairs(S.adds) do
    assert(rawequal(add.stack_with, w.photos[1]), "result " .. i .. " stacks with the first photo")
    eq({ add.position, add.inside }, { "above", true }, "result " .. i)
  end
  assert(exists(w.results .. "/x.tif"), "the result stays in the result folder")
end)

case("editor exit 7 keeps the exported file and names the exit in one dialog", function()
  local w = editor_run("editor-exit7", { drop = { "x.tif" }, exit = 7 })
  eq(#S.adds, 1, "addPhoto calls")
  eq(S.adds[1].path, w.src_dir .. "/x.tif")
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "exit 7")
end)

case("editor exit 2 is a refusal with the gui's last stderr line and adds nothing", function()
  editor_run("editor-exit2", { exit = 2, stderr = "warning: first\nerror: the save folder is not writable\n" })
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "the save folder is not writable")
  eq(#S.adds, 0, "addPhoto calls")
end)

case("editor mode with placement working folder imports the result in place, unstacked", function()
  local w = editor_world("editor-work-placement")
  S.prefs.resultPlacement = "work"
  S.execute_fn = function()
    write(w.results .. "/x.tif", "result")
    return 0
  end
  w.FH.run(w.opts("editor"))
  eq(#S.adds, 1)
  eq(S.adds[1].path, w.results .. "/x.tif")
  eq(S.adds[1].stack_with, nil, "stackWithPhoto")
  contains(S.dialog_text(1), "not stacked")
end)

case("editor mode imports a default-named export under the headless result name", function()
  local w = editor_run("editor-rename", { drop = { "frames.tif" } })
  eq(#S.adds, 1, "addPhoto calls")
  eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked.tif")
  eq({ S.adds[1].position, S.adds[1].inside }, { "above", true })
  assert(rawequal(S.adds[1].stack_with, w.photos[1]), "stacks with the first photo")
  eq(read_all(w.src_dir .. "/IMG_0001-stacked.tif"), "result frames.tif", "the copy")
  w = editor_run("editor-rename-taken", { drop = { "frames.tif" }, pre = { "IMG_0001-stacked.tif" } })
  eq(S.adds[#S.adds].path, w.src_dir .. "/IMG_0001-stacked-2.tif", "a taken name gets a unique one")
  eq(read_all(w.src_dir .. "/IMG_0001-stacked.tif"), "earlier IMG_0001-stacked.tif", "the earlier file")
  w = editor_run("editor-rename-png", { drop = { "frames.png" } })
  eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked.png")
  local added = S.adds[1].path
  local problem = H.size_problem({
    { name = added:match("[^/]*$"), width = 365, height = 364 },
    { name = "a.tif", width = 512, height = 512 }, { name = "b.tif", width = 512, height = 512 },
  })
  contains(problem, "the result of an earlier FocusForge run")
end)

case("editor mode with placement working folder renames a default-named export in the results folder", function()
  local w = editor_run("editor-rename-work", { drop = { "frames.tif" }, placement = "work" })
  eq(#S.adds, 1, "addPhoto calls")
  eq(S.adds[1].path, w.results .. "/IMG_0001-stacked.tif")
  eq(S.adds[1].stack_with, nil, "stackWithPhoto")
  assert(not exists(w.results .. "/frames.tif"), "the exported name is gone")
  eq(read_all(w.results .. "/IMG_0001-stacked.tif"), "result frames.tif", "the renamed file")
end)

case("editor mode keeps a user-named or multi-file export as exported", function()
  for _, row in ipairs({ { "mine.tif" }, { "Frames.tif" }, { "frames.tif", "frames.png" } }) do
    local w = editor_run("editor-keep-" .. table.concat(row, "-"), { drop = row })
    eq(#S.adds, #row, "addPhoto calls for " .. table.concat(row, ","))
    local added = {}
    for _, add in ipairs(S.adds) do added[add.path] = true end
    for _, leaf in ipairs(row) do
      assert(added[w.src_dir .. "/" .. leaf], "added under its own name: " .. leaf)
    end
    S.reset()
  end
end)

group_done("editor mode")

-- cancel cleanup ---------------------------------------------------------------------

-- Cancels the scope of a headless world before `run`, so frames are never rendered; the
-- stubbed delete fails as `delete_fail` says.
local function collect_cancel(name, delete_fail)
  local w = world(name, { "a.tif", "b.tif" })
  S.delete_fail = delete_fail
  w.scope:cancel()
  w.FH.run(w.opts())
  return w
end

case("a headless run cancelled while rendering or stacking removes its run folder", function()
  local w = collect_cancel("cancel-removes-collect")
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "cancelled")
  eq(S.deleted, { w.work }, "deleted")
  assert(not exists(w.work), "run folder gone")
  eq(#S.adds, 0, "addPhoto calls")
  w = world("cancel-removes-stack", { "a.tif", "b.tif" })
  S.execute_fn = function()
    write(w.p.status, '{"outcome":"cancelled"}\n')
    return 130 * 256
  end
  w.FH.run(w.opts())
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "cancelled")
  eq(S.deleted, { w.work }, "deleted")
  assert(not exists(w.work), "run folder gone")
end)

case("an empty editor exit, a refusal and a success keep their run folder", function()
  local function kept(w, label)
    assert(exists(w.work), label .. ": run folder kept")
    eq(S.deleted, {}, label .. ": nothing deleted")
  end
  local w = editor_world("keep-editor-empty")
  S.execute_fn = function() return 0 end
  w.FH.run(w.opts("editor"))
  contains(S.dialog_text(1), "nothing was exported")
  kept(w, "empty editor exit")
  w = editor_world("keep-editor-cancel")
  w.scope:cancel()
  w.FH.run(w.opts("editor"))
  kept(w, "editor cancelled while rendering")
  w = world("keep-refusal", { "a.tif", "b.tif" })
  S.execute_fn = function()
    write(w.p.status, '{"outcome":"failed","error":"no usable frames in the work folder"}\n')
    return 256
  end
  w.FH.run(w.opts())
  kept(w, "stack refusal")
  w = world("keep-success", { "a.tif", "b.tif" })
  S.execute_fn = scripted_success()
  w.FH.run(w.opts())
  kept(w, "success")
end)

case("a failing delete after a cancel still shows only the cancel dialog", function()
  for _, mode in ipairs({ "return", "raise" }) do
    local w = collect_cancel("cancel-delete-" .. mode, mode)
    eq(#S.dialogs, 1, "dialogs for " .. mode)
    contains(S.dialog_text(1), "cancelled")
    eq(S.deleted, { w.work }, "delete attempted for " .. mode)
    assert(exists(w.work), "run folder stays for " .. mode)
  end
end)

group_done("cancel cleanup")

-- refusals ---------------------------------------------------------------------------

-- Asserts one dialog holding `fragment`, `commands` commands run, no rendition waited on
-- when `waited` is 0, and nothing added.
local function refused_with(fragment, commands, waited)
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), fragment, "dialog")
  eq(#S.commands, commands, "commands run")
  eq(#S.waited, waited, "renditions waited on")
  eq(#S.adds, 0, "addPhoto calls")
end

case("an unset application location shows one dialog and runs nothing, in both modes", function()
  for _, mode in ipairs({ "stack", "editor" }) do
    local w = world("refuse-unset-" .. mode, { "a.tif", "b.tif" })
    S.prefs.location = nil
    w.FH.run(w.opts(mode))
    refused_with("Plug-in Manager", 0, 0)
    S.reset()
  end
end)

case("a location without the binaries names the missing binary and runs nothing", function()
  for _, row in ipairs({ { "stack", "/focusforge-cli" }, { "editor", "/focusforge-gui" } }) do
    local w = world("refuse-missing-" .. row[1], { "a.tif", "b.tif" })
    S.prefs.location = w.dir .. "/empty"
    mkdir(S.prefs.location)
    w.FH.run(w.opts(row[1]))
    refused_with(S.prefs.location .. row[2], 0, 0)
    S.reset()
  end
end)

case("a stack refusal shows the CLI's error text and runs no export", function()
  local w = world("refuse-stack", { "a.tif", "b.tif" })
  S.execute_fn = function()
    write(w.p.status, '{"outcome":"failed","error":"no usable frames in the work folder"}\n')
    return 256
  end
  w.FH.run(w.opts())
  refused_with("no usable frames in the work folder", 1, 2)
end)

case("an export refusal shows the CLI's stderr text and adds nothing", function()
  local w = world("refuse-export", { "a.tif", "b.tif" })
  local ok = scripted_success()
  S.execute_fn = function(cmd, n)
    if n == 1 then return ok(cmd) end
    write(w.p.export_stderr, "error: cannot write the output: Permission denied (os error 13)\n")
    return 256
  end
  w.FH.run(w.opts())
  refused_with("Permission denied", 2, 2)
end)

group_done("refusals")

-- platforms --------------------------------------------------------------------------

-- Runs one headless refusal with `location` and returns the command it recorded.
local function recorded_stack_command(w)
  S.execute_fn = function()
    write(w.p.status, '{"outcome":"failed","error":"stopped by the suite"}\n')
    return 256
  end
  w.FH.run(w.opts())
  return S.commands[1]
end

case("the first argument of the recorded command is the binary of the platform", function()
  -- posix
  local w = world("platform-posix", { "a.tif" })
  S.prefs.location = w.dir .. "/posix"
  mkdir(S.prefs.location)
  write(S.prefs.location .. "/focusforge-cli", "cli")
  local argv = H.stack_argv({ cli = S.prefs.location .. "/focusforge-cli", work = w.work })
  eq(recorded_stack_command(w), H.command("posix", w.work, argv, w.p.stack_stderr), "posix stack command")
  -- macOS, editor: the binary inside the bundle
  w = editor_world("platform-mac")
  _G.MAC_ENV = true
  S.prefs.location = w.dir .. "/FocusForge.app"
  mkdir(S.prefs.location .. "/Contents/MacOS")
  local gui = S.prefs.location .. "/Contents/MacOS/focusforge-gui"
  write(gui, "gui")
  S.execute_fn = function() return 0 end
  w.FH.run(w.opts("editor"))
  eq(S.commands[1], H.command("posix", w.work, { gui, w.p.frames, "--save-folder", w.results }, w.p.gui_stderr),
    "macOS editor command")
  -- Windows: <location>\focusforge-cli.exe inside a command built for cmd.exe
  w = world("platform-windows", { "a.tif" })
  _G.WIN_ENV = true
  S.prefs.location = w.dir .. "/win"
  write(S.prefs.location .. "\\focusforge-cli.exe", "cli")
  argv = H.stack_argv({ cli = S.prefs.location .. "\\focusforge-cli.exe", work = w.work })
  eq(recorded_stack_command(w), H.command("windows", w.work, argv, w.p.stack_stderr), "Windows stack command")
  contains(S.commands[1], '"cd /d ', "cmd.exe wrapper")
end)

group_done("platforms")

-- entry points -------------------------------------------------------------------------

case("the export dialog path runs headless mode on the renditions Lightroom renders", function()
  local w = world("dialog-stack", { "a.tif", "b.tif" })
  S.execute_fn = scripted_success()
  plugin("ExportServiceProvider").processRenderedPhotos(nil, S.export_context(w.photos, w.list, w.scope, "stack"))
  eq(#S.commands, 2, "commands run")
  eq(S.dialogs, {}, "dialogs")
  eq(#S.adds, 1, "addPhoto calls")
  eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked.tif")
  assert(rawequal(S.adds[1].stack_with, w.photos[1]), "stacked with the first photo")
end)

case("the export dialog path runs the editor when the dialog says so", function()
  local w = editor_world("dialog-editor")
  S.execute_fn = function() return 0 end
  plugin("ExportServiceProvider").processRenderedPhotos(nil, S.export_context(w.photos, w.list, w.scope, "editor"))
  eq(#S.commands, 1, "commands run")
  contains(S.commands[1], "focusforge-gui")
  contains(S.dialog_text(1), "nothing was exported")
end)

case("the Plug-in Extras stack entry renders into a work folder and runs headless mode", function()
  local w = world("menu-stack", { "a.tif", "b.tif" })
  S.target_photos = w.photos
  S.execute_fn = scripted_success()
  dofile(PLUGIN .. "/StackMenuItem.lua")
  eq(#S.sessions, 1, "export sessions")
  local session = S.sessions[1]
  assert(rawequal(session.photosToExport[1], w.photos[1]), "the selected photos are exported")
  forced_subset(session.exportSettings, FORCED)
  local prefix = session.exportSettings.LR_export_destinationPathPrefix
  eq(prefix:sub(1, #S.pictures), S.pictures, "work folder under the Pictures folder")
  eq(#S.commands, 2, "commands run")
  eq(S.adds[1].path, w.src_dir .. "/IMG_0001-stacked.tif")
  eq(S.adds[1].inside, true)
  assert(exists(prefix .. "/frames/IMG_0001.tif"), "rendered frames sit in the work folder")
end)

case("the Plug-in Extras editor entry runs the editor", function()
  local w = editor_world("menu-editor")
  S.target_photos = w.photos
  S.execute_fn = function() return 0 end
  dofile(PLUGIN .. "/EditorMenuItem.lua")
  eq(#S.commands, 1, "commands run")
  contains(S.commands[1], "focusforge-gui")
  contains(S.dialog_text(1), "nothing was exported")
end)

case("a Plug-in Extras entry with no photo shows a dialog and renders nothing", function()
  fresh("menu-empty")
  S.target_photos = {}
  dofile(PLUGIN .. "/StackMenuItem.lua")
  eq(#S.sessions, 0, "export sessions")
  contains(S.dialog_text(1), "photo")
end)

case("the working-folder setting places the run folder there; empty keeps the Pictures folder", function()
  local dir = fresh("workfolder-set")
  local FH = plugin("FocusForgeHandoff")
  S.prefs.workFolder = dir .. "/elsewhere"
  local work = FH.new_work()
  eq(work:sub(1, #S.prefs.workFolder + 1), S.prefs.workFolder .. "/", "run folder under the setting")
  assert(exists(H.paths(work).frames), "the frames folder exists")
  eq(exists(S.pictures), false, "no Pictures folder")
  for _, value in ipairs({ "", false }) do
    S.prefs.workFolder = value or nil
    work = FH.new_work()
    eq(work:sub(1, #S.pictures + 1), S.pictures .. "/", "run folder under the Pictures folder for " .. tostring(value))
  end
end)

case("an uncreatable working folder refuses with one dialog naming it and the setting", function()
  local dir = fresh("workfolder-refuse")
  write(dir .. "/file", "not a folder")
  S.prefs.workFolder = dir .. "/file/sub"
  S.target_photos = { S.photo(dir .. "/a.tif"), S.photo(dir .. "/b.tif") }
  dofile(PLUGIN .. "/StackMenuItem.lua")
  eq(#S.dialogs, 1, "dialogs (menu)")
  contains(S.dialog_text(1), S.prefs.workFolder, "dialog names the folder")
  contains(S.dialog_text(1), "Plug-in Manager", "dialog names the setting")
  eq({ #S.sessions, #S.waited, #S.commands }, { 0, 0, 0 }, "nothing started (menu)")
  S.reset()
  S.prefs.workFolder = dir .. "/file/sub"
  local photos = { S.photo(dir .. "/a.tif"), S.photo(dir .. "/b.tif") }
  local list = {}
  for i, photo in ipairs(photos) do list[i] = S.rendition(photo, dir .. "/render/" .. i .. ".tif") end
  plugin("ExportServiceProvider").processRenderedPhotos(nil, S.export_context(photos, list, S.new_scope(), "stack"))
  eq(#S.dialogs, 1, "dialogs (dialog path)")
  contains(S.dialog_text(1), S.prefs.workFolder, "dialog names the folder")
  contains(S.dialog_text(1), "Plug-in Manager", "dialog names the setting")
  eq({ #S.sessions, #S.waited, #S.commands }, { 0, 0, 0 }, "nothing started (dialog path)")
end)

-- A selection in <dir>/lib whose second photo is an earlier result of another size; `cropped`
-- sets the other photos' cropped size when it differs from their file size.
local function mixed_photos(dir, cropped)
  mkdir(dir .. "/lib")
  local photos = {}
  for i, leaf in ipairs({ "a.tif", "00-stacked.tif", "b.tif" }) do
    local path = dir .. "/lib/" .. leaf
    write(path, "source")
    local size = i == 2 and { width = 365, height = 364 } or { width = 512, height = 512 }
    photos[i] = S.photo(path, size, cropped and i ~= 2 and cropped or nil)
  end
  return photos
end

-- Asserts one dialog naming the odd photo and nothing started: no work folder, export session,
-- rendition wait or command.
local function mixed_refusal()
  eq(#S.dialogs, 1, "dialogs")
  contains(S.dialog_text(1), "00-stacked.tif")
  contains(S.dialog_text(1), "365x364")
  eq(#S.sessions, 0, "export sessions")
  eq(#S.waited, 0, "renditions waited on")
  eq(#S.commands, 0, "commands run")
  eq(exists(S.pictures), false, "work folder")
end

case("a mixed-size selection refuses in the Plug-in Extras stack entry before any work folder", function()
  local dir = fresh("mixed-menu-stack")
  S.target_photos = mixed_photos(dir)
  dofile(PLUGIN .. "/StackMenuItem.lua")
  mixed_refusal()
end)

case("a mixed-size selection refuses in the Plug-in Extras editor entry before any work folder", function()
  local dir = fresh("mixed-menu-editor")
  S.target_photos = mixed_photos(dir)
  dofile(PLUGIN .. "/EditorMenuItem.lua")
  mixed_refusal()
end)

case("a mixed-size selection refuses in the export dialog before any rendition is waited on", function()
  for _, mode in ipairs({ "stack", "editor" }) do
    local dir = fresh("mixed-dialog-" .. mode)
    local photos = mixed_photos(dir)
    local list = {}
    for i, photo in ipairs(photos) do list[i] = S.rendition(photo, dir .. "/render/" .. i .. ".tif") end
    plugin("ExportServiceProvider").processRenderedPhotos(nil, S.export_context(photos, list, S.new_scope(), mode))
    mixed_refusal()
  end
end)

case("the hand-off compares cropped sizes for a rendered TIFF and file sizes for originals", function()
  local dir = fresh("mixed-format")
  local photos = mixed_photos(dir)
  photos[2].dims, photos[2].cropped = { width = 512, height = 512 }, { width = 365, height = 364 }
  S.target_photos = photos
  dofile(PLUGIN .. "/StackMenuItem.lua")
  mixed_refusal()
  S.reset()
  S.pictures = dir .. "/pictures"
  S.prefs.handoffFormat = "original"
  S.target_photos = photos
  dofile(PLUGIN .. "/StackMenuItem.lua")
  eq(#S.sessions, 1, "export sessions")
  eq(S.dialog_text(1) and S.dialog_text(1):find("365x364", 1, true), nil, "no size refusal for originals")
end)

case("an equal-size selection still renders and stacks", function()
  local w = world("menu-equal-sizes", { "a.tif", "b.tif" })
  for i, photo in ipairs(w.photos) do
    S.target_photos[i] = S.photo(photo.path, { width = 512, height = 512 })
  end
  S.execute_fn = scripted_success()
  dofile(PLUGIN .. "/StackMenuItem.lua")
  eq(#S.sessions, 1, "export sessions")
  eq(#S.commands, 2, "commands run")
  eq(#S.adds, 1, "addPhoto calls")
end)

-- Every table bound to a key in `view`, as { key, object } pairs, and every view of `kind`.
local function walk(view, found)
  found = found or { bound = {}, kinds = {} }
  if type(view) ~= "table" then return found end
  if view.kind then found.kinds[#found.kinds + 1] = view end
  if view.bound then found.bound[#found.bound + 1] = { view.bound.key, view.bound.object } end
  for k, v in pairs(view) do
    if k ~= "bound" then walk(v, found) end
  end
  return found
end

local function popup_values(found, key)
  for _, v in ipairs(found.kinds) do
    if v.kind == "popup_menu" and v.value and v.value.bound.key == key then
      local values = {}
      for _, item in ipairs(v.items) do values[#values + 1] = item.value end
      return values
    end
  end
end

case("the export dialog offers the mode as a popup bound to its preset field", function()
  fresh("dialog-sections")
  local props = {}
  local found = walk(plugin("ExportServiceProvider").sectionsForTopOfDialog(import("LrView").osFactory(), props))
  eq(popup_values(found, "focusforgeMode"), { "stack", "editor" })
end)

case("the Plug-in Manager section binds the location, the working folder and both choices to the plug-in preferences", function()
  fresh("manager")
  local info = plugin("PluginInfoProvider")
  info.startDialog({})
  eq({ S.prefs.handoffFormat, S.prefs.resultPlacement }, { "tiff", "sources" }, "defaults")
  eq(S.prefs.workFolder, nil, "no default working folder")
  local found = walk(info.sectionsForTopOfDialog(import("LrView").osFactory(), {}))
  local keys = {}
  for _, pair in ipairs(found.bound) do
    assert(rawequal(pair[2], S.prefs), "bound to the plug-in preferences: " .. tostring(pair[1]))
    keys[#keys + 1] = pair[1]
  end
  table.sort(keys)
  eq(keys, { "handoffFormat", "location", "resultPlacement", "workFolder" })
  eq(popup_values(found, "handoffFormat"), { "tiff", "original" })
  eq(popup_values(found, "resultPlacement"), { "sources", "work" })
  S.open_panel_result = { "/chosen/place" }
  for _, v in ipairs(found.kinds) do
    if v.kind == "push_button" then v.action() end
  end
  eq(S.prefs.location, "/chosen/place", "the browse button sets the location")
  eq(S.prefs.workFolder, "/chosen/place", "the browse button sets the working folder")
  local folders_only = 0
  for _, panel in ipairs(S.open_panels) do
    if panel.canChooseFiles == false and panel.canChooseDirectories == true then folders_only = folders_only + 1 end
  end
  eq({ #S.open_panels, folders_only }, { 2, 1 }, "open panels, of which folders only")
end)

case("Info.lua names the plug-in files and they exist", function()
  local info = dofile(PLUGIN .. "/Info.lua")
  eq(info.LrToolkitIdentifier, "org.focusforge.lightroom")
  eq(#info.LrExportMenuItems, 2, "menu entries")
  local files = { info.LrPluginInfoProvider, info.LrExportServiceProvider.file }
  for _, item in ipairs(info.LrExportMenuItems) do
    eq(item.enabledWhen, "photosSelected")
    files[#files + 1] = item.file
  end
  eq(files, { "PluginInfoProvider.lua", "ExportServiceProvider.lua", "StackMenuItem.lua", "EditorMenuItem.lua" })
  for _, f in ipairs(files) do assert(exists(PLUGIN .. "/" .. f), f .. " exists") end
end)

group_done("entry points")

print(failures == 0 and "all cases passed" or ("FAILED: " .. failures .. " case(s)"))
os.exit(failures == 0 and 0 or 1)
