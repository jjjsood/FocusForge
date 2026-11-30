-- SPDX-License-Identifier: GPL-3.0-or-later
-- darktable lighttable panel with two buttons for the selected images. One has focusforge-cli
-- stack them and imports the result; the other opens focusforge-gui on them and imports what
-- is exported there once it closes. Results are grouped with the first image. Command lines,
-- quoting, the groups file and every verdict come from focusforge_handoff.lua.

local dt = require "darktable"
local H = require((...):match("^(.-)[^/]*$") .. "focusforge_handoff")

local SCRIPT = "focusforge"
local NEEDED_API = "9.7.0"
local RENDERED = "rendered 16-bit TIFF"
local ORIGINALS = "original files"
local BESIDE = "beside the sources"
local WORK_FOLDER = "working folder"
local CANCELLED = "FocusForge was cancelled. Nothing was imported."
local READ_AS_TIF = { tif = true, tiff = true, jpg = true, jpeg = true }

local function platform()
  return dt.configuration.running_os == "windows" and "windows" or "posix"
end

local label = dt.new_widget("label") { label = "" }

-- Breaks `text` at spaces into lines of at most `width` characters; the panel label does
-- not wrap and cuts a long line short.
local function wrap(text, width)
  local lines, line = {}, ""
  for word in text:gmatch("%S+") do
    if line ~= "" and #line + 1 + #word > width then
      lines[#lines + 1] = line
      line = word
    else
      line = line == "" and word or (line .. " " .. word)
    end
  end
  lines[#lines + 1] = line
  return table.concat(lines, "\n")
end

-- Every message goes to darktable's toast and to the panel.
local function say(text)
  dt.print(text)
  label.label = wrap(text, 36)
end

local function pref(name, kind)
  return dt.preferences.read(SCRIPT, name, kind)
end

local function api_problem()
  local cfg = dt.configuration
  local major, minor = cfg.api_version_major, cfg.api_version_minor
  if major > 9 or (major == 9 and minor >= 7) then return nil end
  return string.format("FocusForge needs the darktable Lua API %s or newer; this darktable has %d.%d.%d.",
    NEEDED_API, major, minor, cfg.api_version_patch)
end

local function register_preferences()
  local home = os.getenv(platform() == "windows" and "USERPROFILE" or "HOME")
  dt.preferences.register(SCRIPT, "cli", "file", "FocusForge: focusforge-cli",
    "Location of focusforge-cli. The bare name is looked up on the PATH.", "focusforge-cli")
  dt.preferences.register(SCRIPT, "gui", "file", "FocusForge: focusforge-gui",
    "Location of focusforge-gui. The bare name is looked up on the PATH.", "focusforge-gui")
  dt.preferences.register(SCRIPT, "algorithm", "string", "FocusForge: stacking algorithm",
    "Algorithm id passed to focusforge-cli stack.", "laplacian")
  dt.preferences.register(SCRIPT, "handoff", "enum", "FocusForge: hand-off format",
    "What FocusForge receives: the selection rendered as 16-bit TIFF, or the original files.",
    RENDERED, RENDERED, ORIGINALS)
  dt.preferences.register(SCRIPT, "placement", "enum", "FocusForge: where the result is imported from",
    "Beside the first selected image, or in the run's folder under the working folder.",
    BESIDE, BESIDE, WORK_FOLDER)
  dt.preferences.register(SCRIPT, "work", "directory", "FocusForge: working folder",
    "Each run keeps its frames, project and files in a folder of its own here; they are never deleted.",
    home and (home .. "/Pictures/FocusForge") or "")
end

-- The selection in file-name order, which is the order the stack reads its frames in.
local function selected_images()
  local list = {}
  for _, img in ipairs(dt.gui.action_images) do list[#list + 1] = img end
  table.sort(list, function(a, b)
    if a.filename ~= b.filename then return a.filename < b.filename end
    return a.id < b.id
  end)
  return list
end

-- True when `s` is well-formed UTF-8; the groups file cannot carry anything else.
local function valid_utf8(s)
  local i, n = 1, #s
  while i <= n do
    local c = s:byte(i)
    local len, low, high = 1, 0x80, 0xBF
    if c >= 0xC2 and c <= 0xDF then
      len = 2
    elseif c >= 0xE0 and c <= 0xEF then
      len = 3
      if c == 0xE0 then low = 0xA0 elseif c == 0xED then high = 0x9F end
    elseif c >= 0xF0 and c <= 0xF4 then
      len = 4
      if c == 0xF0 then low = 0x90 elseif c == 0xF4 then high = 0x8F end
    elseif c >= 0x80 then
      return false
    end
    for k = 1, len - 1 do
      local b = s:byte(i + k)
      if not b or b < low or b > high then return false end
      low, high = 0x80, 0xBF
    end
    i = i + len
  end
  return true
end

local function split_name(name)
  local stem, ext = name:match("^(.+)(%.[^.]*)$")
  if stem then return stem, ext end
  return name, ""
end

-- The file name each image gets in `<run>/frames`: its stem plus `.tif` when rendered, its
-- own name for the originals, `-2`, `-3` ... on a repeat (duplicates share a file name).
-- Returns the names, or nil and a message.
local function frame_names(images, originals)
  local names, used = {}, {}
  for i, img in ipairs(images) do
    if not valid_utf8(img.filename) then
      return nil, string.format("The file name of image %d (%s) is not valid UTF-8; FocusForge cannot take it.",
        i, (img.filename:gsub("[\128-\255]", "?")))
    end
    local stem, ext = split_name(img.filename)
    if not originals then ext = ".tif" end
    local name, n = stem .. ext, 1
    while used[name:lower()] do
      n = n + 1
      name = stem .. "-" .. n .. ext
    end
    used[name:lower()] = true
    names[i] = name
  end
  return names
end

local last_stamp, repeats = nil, 0

-- A new folder path `<work>/<date and time>`, suffixed `-n` for a second run in one second.
local function run_folder(work)
  local stamp = os.date("%Y-%m-%d %H-%M-%S")
  repeats = stamp == last_stamp and repeats + 1 or 0
  last_stamp = stamp
  return work:gsub("[/\\]+$", "") .. "/" .. stamp .. (repeats > 0 and "-" .. (repeats + 1) or "")
end

local function exists(path)
  local f = io.open(path, "rb")
  if f then f:close() end
  return f ~= nil
end

-- `path` with `-2`, `-3` ... before its extension until no file of that name exists.
local function unique_path(path)
  local stem, ext = path:match("^(.*)(%.[^./\\]*)$")
  if not stem then stem, ext = path, "" end
  local candidate, n = path, 1
  while exists(candidate) do
    n = n + 1
    candidate = stem .. "-" .. n .. ext
  end
  return candidate
end

-- Imports each of `paths` and groups it with `first`. Returns the imported file names and
-- the first grouping error, if any.
local function import_grouped(paths, first)
  local names, gerr = {}, nil
  for _, path in ipairs(paths) do
    local image = dt.database.import(path)
    names[#names + 1] = path:match("[^/\\]*$")
    local grouped, err = pcall(function() image:group_with(first) end)
    if not grouped and not gerr then gerr = tostring(err) end
  end
  return names, gerr
end

local function make_dir(path)
  local cmd
  if platform() == "windows" then
    cmd = 'mkdir "' .. (path:gsub("/", "\\")) .. '"'
  else
    cmd = "mkdir -p " .. H.quote_posix(path)
  end
  if H.exit_code(platform(), dt.control.execute(cmd)) ~= 0 then
    return nil, "Could not create " .. path .. "."
  end
  return true
end

-- Removes the folder `path` and everything in it; a failure leaves it.
local function remove_dir(path)
  local cmd
  if platform() == "windows" then
    cmd = 'rmdir /s /q "' .. (path:gsub("/", "\\")) .. '"'
  else
    cmd = "rm -rf " .. H.quote_posix(path)
  end
  pcall(dt.control.execute, cmd)
end

-- The full paths of the files in `folder`, read inside the dispatched function only.
local function list_files(folder)
  local windows = platform() == "windows"
  local cmd = windows and ('dir /b /a-d "' .. (folder:gsub("/", "\\")) .. '"')
      or ("ls -1Ap " .. H.quote_posix(folder))
  local list, pipe = {}, io.popen(cmd)
  if not pipe then return list end
  for line in pipe:lines() do
    line = line:gsub("\r$", "")
    if line ~= "" and line:sub(-1) ~= "/" then list[#list + 1] = folder .. "/" .. line end
  end
  pipe:close()
  return list
end

local function copy_file(from, to)
  local input, err = io.open(from, "rb")
  if not input then return nil, err end
  local output, oerr = io.open(to, "wb")
  if not output then
    input:close()
    return nil, oerr
  end
  local ok, werr = true, nil
  while true do
    local chunk = input:read(1048576)
    if not chunk then break end
    ok, werr = output:write(chunk)
    if not ok then break end
  end
  input:close()
  output:close()
  if not ok then return nil, werr end
  return true
end

-- Puts the frames in `<run>/frames`: darktable's own 16-bit TIFF render of each image, or a
-- byte copy of the original. Returns true, or nil and a message.
local function hand_over(r)
  local fmt
  if not r.originals then
    fmt = dt.new_format("tiff")
    fmt.bpp = 16
    fmt.max_width = 0
    fmt.max_height = 0
  end
  for i, img in ipairs(r.images) do
    if r.state.cancelled then return nil, CANCELLED end
    say(string.format("FocusForge: preparing frame %d of %d.", i, #r.images))
    local dest = r.p.frames .. "/" .. r.names[i]
    if r.originals then
      local ok, err = copy_file(img.path .. "/" .. img.filename, dest)
      if not ok then return nil, "Could not copy " .. img.filename .. ": " .. tostring(err) end
    else
      -- write_image's return value means the opposite in some darktable releases.
      fmt:write_image(img, dest)
      local f = io.open(dest, "rb")
      local size = f and f:seek("end") or 0
      if f then f:close() end
      if size == 0 then return nil, "darktable did not write " .. dest .. "." end
    end
  end
  return true
end

-- Reads the progress file into the job and tells the user once that a cancel was sent,
-- until the run ends.
local function watch(r)
  local told = false
  while r.state.running and not dt.control.ending do
    local progress = H.progress(r.p.progress)
    if progress and progress.done and progress.total and progress.total > 0 then
      local fraction = math.min(progress.done / progress.total, 1)
      if fraction > r.job.percent then r.job.percent = fraction end
    end
    if r.state.cancelled and not told then
      told = true
      say("FocusForge: cancel sent; it stops once the frames in flight finish.")
    end
    dt.control.sleep(500)
  end
end

-- The `<name>-stacked.<ext>` path for the result: `tif`, or `dng` for original frames the
-- CLI reads as raw; in the first image's folder or the run folder, unique by a `-n` suffix.
local function result_target(r)
  local stem = split_name(r.images[1].filename)
  local _, first_ext = split_name(r.names[1])
  local ext = (not r.originals or READ_AS_TIF[first_ext:sub(2):lower()]) and "tif" or "dng"
  local folder = r.placement == WORK_FOLDER and r.run or r.images[1].path
  return unique_path(folder .. "/" .. stem .. "-stacked." .. ext)
end

-- One hand-off after the job exists: frames, `stack`, `export`, import. Returns the final
-- message; imports only on success.
local function run(r)
  local plat, p = platform(), r.p
  local ok, err = make_dir(p.frames)
  if not ok then return err end
  ok, err = hand_over(r)
  if not ok then return err end
  local written, werr = H.write_groups(r.run, r.names)
  if not written then return "FocusForge refused the selection: " .. tostring(werr) end

  if r.state.cancelled then return CANCELLED end
  local argv = H.stack_argv({ cli = r.bin, work = r.run, algorithm = r.algorithm })
  local cmd, cerr = H.command(plat, r.run, argv, p.stack_stderr)
  if not cmd then return "FocusForge refused: " .. cerr end
  say("FocusForge: stacking.")
  local exit = H.exit_code(plat, dt.control.execute(cmd))
  local stacked = H.stack_verdict(exit, r.run)
  if dt.control.ending then return CANCELLED end
  if stacked.kind == "cancelled" or (stacked.kind == "success" and r.state.cancelled) then return CANCELLED end
  if stacked.kind ~= "success" then
    local hint = stacked.message:find("not found", 1, true)
        and " Set the focusforge-cli location in the darktable preferences (lua options)." or ""
    return stacked.message .. hint
  end

  local target = result_target(r)
  local probe = io.open(target, "wb")
  if not probe then
    return "Could not write " .. target .. ". Is the folder of the first image writable? "
      .. "The result can be kept in the working folder instead (FocusForge preferences)."
  end
  probe:close()
  os.remove(target)
  say("FocusForge: exporting the result.")
  argv = H.export_argv({ cli = r.bin, project = stacked.paths[1], output = target })
  cmd, cerr = H.command(plat, r.run, argv, p.export_stderr)
  if not cmd then return "FocusForge refused: " .. cerr end
  local exported = H.export_verdict(H.exit_code(plat, dt.control.execute(cmd)), target, p.export_stderr)
  if dt.control.ending or r.state.cancelled then return CANCELLED end
  if exported.kind ~= "success" then return exported.message end

  local names, gerr = import_grouped({ target }, r.images[1])
  local text = "FocusForge stacked " .. #r.images .. " images; imported " .. names[1]
  if gerr then return text .. ", but could not group it: " .. gerr end
  return text .. ", grouped with " .. r.images[1].filename .. "."
end

-- One editor hand-off after the job exists: frames, the editor until its window closes, then
-- the files exported into `<run>/results`. Returns the final message; imports only files
-- the editor wrote there.
local function run_editor(r)
  local plat, p = platform(), r.p
  local results = r.run .. "/results"
  local ok, err = make_dir(p.frames)
  if ok then ok, err = make_dir(results) end
  if ok then ok, err = hand_over(r) end
  if not ok then return err end
  local argv, aerr = H.gui_argv({ gui = r.bin, work = r.run, save_folder = results })
  if not argv then return "FocusForge refused: " .. aerr end
  local cmd, cerr = H.command(plat, r.run, argv, p.gui_stderr)
  if not cmd then return "FocusForge refused: " .. cerr end
  say("FocusForge: the editor is open. Close its window when you have exported.")
  local exit = H.exit_code(plat, dt.control.execute(cmd))
  if dt.control.ending then return CANCELLED end

  local verdict = H.editor_verdict(exit, {}, list_files(results), p.gui_stderr)
  local status = verdict.message and (" " .. verdict.message .. ".") or ""
  if verdict.kind == "refused" then
    local hint = verdict.message:find("not found", 1, true)
        and " Set the focusforge-gui location in the darktable preferences (lua options)." or ""
    return verdict.message .. hint
  end
  if verdict.kind == "cancelled" then
    return "FocusForge closed with nothing exported, so nothing was imported. It looks for exports in "
      .. results .. "." .. status
  end

  local paths = verdict.paths
  local rename = H.editor_result_name(paths, r.images[1].filename)
  if r.placement == BESIDE then
    paths = {}
    for i, path in ipairs(verdict.paths) do
      local target = unique_path(r.images[1].path .. "/" .. (rename or path:match("[^/\\]*$")))
      local copied = copy_file(path, target)
      if not copied then
        os.remove(target)
        return "Could not copy " .. path .. " to " .. target .. ". Is the folder of the first image writable?"
      end
      paths[i] = target
    end
  elseif r.placement == WORK_FOLDER and rename then
    local target = unique_path(results .. "/" .. rename)
    if os.rename(paths[1], target) then paths = { target } end
  end
  local names, gerr = import_grouped(paths, r.images[1])
  local text = "FocusForge: imported " .. table.concat(names, ", ")
  if gerr then return text .. ", but could not group: " .. gerr .. "." .. status end
  return text .. ", grouped with " .. r.images[1].filename .. "." .. status
end

local busy = false

-- `mode` is "stack" (focusforge-cli) or "editor" (focusforge-gui).
local function start(mode)
  local editor = mode == "editor"
  local binary = editor and "focusforge-gui" or "focusforge-cli"
  if busy then return say("A FocusForge run is already in progress.") end
  local images = selected_images()
  if #images == 0 then return say(editor and "Select the images to open first." or "Select the images to stack first.") end
  local sizes = {}
  for i, image in ipairs(images) do sizes[i] = { name = image.filename, width = image.width, height = image.height } end
  local problem = H.size_problem(sizes)
  if problem then return say(problem) end
  local bin, work = pref(editor and "gui" or "cli", "file"), pref("work", "directory")
  if bin == "" then return say("Set the " .. binary .. " location in the darktable preferences (lua options).") end
  if work == "" then return say("Set the FocusForge working folder in the darktable preferences (lua options).") end
  local originals = pref("handoff", "enum") == ORIGINALS
  local names, err = frame_names(images, originals)
  if not names then return say(err) end

  local folder = run_folder(work)
  local r = {
    images = images, names = names, originals = originals, bin = bin, run = folder,
    algorithm = pref("algorithm", "string"), placement = pref("placement", "enum"),
    p = H.paths(folder), state = { running = true, cancelled = false },
  }
  if editor then
    r.job = dt.gui.create_job("FocusForge editor", false)
  else
    r.job = dt.gui.create_job("FocusForge", true, function()
      r.state.cancelled = true
      local f = io.open(r.p.cancel, "wb")
      if f then f:close() end
    end)
  end
  busy = true
  dt.control.dispatch(function()
    local ok, result = pcall(editor and run_editor or run, r)
    r.state.running = false
    r.job.valid = false
    if not editor and ok and result == CANCELLED and r.state.cancelled and not dt.control.ending then
      remove_dir(r.run)
    end
    busy = false
    say(ok and result or ("FocusForge failed: " .. tostring(result)))
  end)
  if not editor then dt.control.dispatch(function() watch(r) end) end
end

local problem = api_problem()
if problem then
  dt.print(problem)
  dt.print_error(problem)
else
  register_preferences()
  dt.register_lib("focusforge", "FocusForge", true, false,
    { [dt.gui.views.lighttable] = { "DT_UI_CONTAINER_PANEL_RIGHT_CENTER", 90 } },
    dt.new_widget("box") {
      orientation = "vertical",
      dt.new_widget("button") {
        label = "stack the selected images",
        tooltip = "Stack the selected images with FocusForge and import the result",
        clicked_callback = function() start("stack") end,
      },
      dt.new_widget("button") {
        label = "open the selected images in FocusForge",
        tooltip = "Open the selected images in the FocusForge editor and import what you export there when it closes",
        clicked_callback = function() start("editor") end,
      },
      label,
    })
end
