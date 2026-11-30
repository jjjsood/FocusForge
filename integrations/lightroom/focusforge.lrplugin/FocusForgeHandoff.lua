-- SPDX-License-Identifier: GPL-3.0-or-later
-- The Lightroom side of the hand-off to FocusForge: the render settings, the binary
-- locations, the run of either mode and the catalog import. Command lines, quoting, the
-- groups file and every verdict come from focusforge_handoff.lua.

local LrApplication = import 'LrApplication'
local LrDialogs = import 'LrDialogs'
local LrExportSession = import 'LrExportSession'
local LrFileUtils = import 'LrFileUtils'
local LrFunctionContext = import 'LrFunctionContext'
local LrPathUtils = import 'LrPathUtils'
local LrPrefs = import 'LrPrefs'
local LrProgressScope = import 'LrProgressScope'
local LrTasks = import 'LrTasks'

local H = require 'focusforge_handoff'

local M = {}

--- Arguments appended to every `stack` command line.
M.stack_extra = {}

local FORCED = {
  LR_export_bitDepth = 16,
  LRtiff_compressionMethod = "compressionMethod_None",
  LR_export_colorSpace = "ProPhotoRGB",
  LR_size_doConstrain = false,
  LR_outputSharpeningOn = false,
  LR_useWatermark = false,
}

local CANCELLED = "FocusForge was cancelled. Nothing was added to the catalog."
local NOT_STACKED = "The result was added but not stacked: Lightroom stacks only photos of one folder, "
  .. "and the result stays in the FocusForge working folder."

local function prefs() return LrPrefs.prefsForPlugin() end

local function say(text, style)
  LrDialogs.message("FocusForge", text, style or "info")
end

local function platform() return WIN_ENV and "windows" or "posix" end

--- Overwrites the render settings in `settings`: 16-bit uncompressed ProPhoto RGB TIFF at
--- full size without sharpening or watermark, or the original files when the plug-in
--- preference `handoffFormat` is "original". Returns `settings`.
function M.force_settings(settings)
  for key, value in pairs(FORCED) do settings[key] = value end
  settings.LR_format = prefs().handoffFormat == "original" and "ORIGINAL" or "TIFF"
  return settings
end

--- The export settings of a Plug-in Extras run: the forced render settings, rendered into
--- `<work>/frames`.
function M.session_settings(work)
  return M.force_settings({
    LR_export_destinationType = "specificFolder",
    LR_export_destinationPathPrefix = work,
    LR_export_useSubfolder = true,
    LR_export_destinationPathSuffix = "frames",
    LR_collisionHandling = "rename",
  })
end

--- The paths of focusforge-cli and focusforge-gui under the application `location`.
function M.binaries(location)
  if MAC_ENV then
    return location .. "/Contents/MacOS/focusforge-cli", location .. "/Contents/MacOS/focusforge-gui"
  end
  if WIN_ENV then
    return location .. "\\focusforge-cli.exe", location .. "\\focusforge-gui.exe"
  end
  return location .. "/focusforge-cli", location .. "/focusforge-gui"
end

--- Creates a new work folder with its `frames` folder under the working folder setting, or
--- under `<Pictures>/FocusForge` when it is empty, and returns it; or nil and a message. A
--- headless run the user cancels removes its folder; every other run keeps it, because a
--- project refers to the frames in it.
function M.new_work()
  local setting = prefs().workFolder
  local custom = type(setting) == "string" and setting ~= ""
  local base = custom and setting or LrPathUtils.child(LrPathUtils.getStandardFilePath("pictures"), "FocusForge")
  local work = LrFileUtils.chooseUniqueFileName(LrPathUtils.child(base, os.date("%Y-%m-%d %H-%M-%S")))
  local frames = H.paths(work).frames
  local ok, err = LrFileUtils.createAllDirectories(frames)
  if not ok and custom then
    return nil, "FocusForge could not create a folder in " .. base .. ". Choose a working folder you can write to"
      .. " under Working folder in the Plug-in Manager, or leave it empty to use the Pictures folder."
  end
  if not ok then return nil, "Could not create " .. frames .. ": " .. tostring(err) end
  return work
end

-- The binary `mode` runs, or nil and a message.
local function locate(mode)
  local location = prefs().location
  if type(location) ~= "string" or location == "" then
    return nil, "Set the FocusForge application location in the Plug-in Manager first."
  end
  local cli, gui = M.binaries(location)
  local path = mode == "editor" and gui or cli
  if not LrFileUtils.exists(path) then
    return nil, "FocusForge was not found at " .. path .. ". Check the application location in the Plug-in Manager."
  end
  return path
end

-- Waits for every rendition and moves it into `<work>/frames`. Returns the leaf names, or
-- nil, a message and whether the run was cancelled.
local function collect(opts, p)
  local names = {}
  for _, rendition in opts.renditions do
    if opts.scope:isCanceled() then return nil, CANCELLED, true end
    local ok, message = rendition:waitForRender()
    if ok == false then return nil, message or "Lightroom could not render a photo." end
    local source = rendition.destinationPath
    local dest = LrPathUtils.child(p.frames, LrPathUtils.leafName(source))
    if LrPathUtils.standardizePath(LrPathUtils.parent(source)) ~= LrPathUtils.standardizePath(p.frames) then
      dest = LrFileUtils.chooseUniqueFileName(dest)
      if not LrFileUtils.move(source, dest) then
        return nil, "Could not move " .. source .. " to " .. dest .. "."
      end
    end
    names[#names + 1] = LrPathUtils.leafName(dest)
  end
  if opts.scope:isCanceled() then return nil, CANCELLED, true end
  if #names == 0 then return nil, "No photo was rendered." end
  return names
end

local RENDERED = { tif = true, tiff = true, jpg = true, jpeg = true }

-- `tif`, or `dng` for original frames the CLI reads as raw.
local function result_extension(first_leaf)
  if prefs().handoffFormat ~= "original" then return "tif" end
  return RENDERED[LrPathUtils.extension(first_leaf):lower()] and "tif" or "dng"
end

local function result_target(opts, first_source, ext)
  local name = LrPathUtils.removeExtension(LrPathUtils.leafName(first_source)) .. "-stacked." .. ext
  local folder = prefs().resultPlacement == "work" and opts.work or LrPathUtils.parent(first_source)
  return LrFileUtils.chooseUniqueFileName(LrPathUtils.child(folder, name))
end

--- Adds each of `paths` to the catalog. Stacked 'above' `first_photo` unless the placement
--- preference keeps the results in the working folder. Returns true when the results were
--- stacked.
function M.add_to_catalog(paths, first_photo)
  local stacked = prefs().resultPlacement ~= "work"
  local catalog = LrApplication.activeCatalog()
  catalog:withWriteAccessDo("Add FocusForge result", function()
    for _, path in ipairs(paths) do
      if stacked then catalog:addPhoto(path, first_photo, "above") else catalog:addPhoto(path) end
    end
  end)
  return stacked
end

-- Reads the progress file into the scope and writes the cancel file when the scope is
-- cancelled, until the returned state says `finished`.
local function watch(scope, p)
  local state = { finished = false }
  LrTasks.startAsyncTask(function()
    local cancel_sent = false
    while not state.finished do
      local progress = H.progress(p.progress)
      if progress then
        scope:setCaption(progress.stage)
        if progress.done and progress.total then scope:setPortionComplete(progress.done, progress.total) end
      end
      if not cancel_sent and scope:isCanceled() then
        cancel_sent = true
        local file = io.open(p.cancel, "wb")
        if file then file:close() end
      end
      LrTasks.sleep(0.5)
    end
  end)
  return state
end

-- Runs `argv` in `work` and returns its exit code, or nil and a message.
local function execute(opts, argv, stderr_file)
  local cmd, err = H.command(platform(), opts.work, argv, stderr_file)
  if not cmd then return nil, err end
  return H.exit_code(platform(), LrTasks.execute(cmd))
end

-- Headless mode: `stack` then `export`. Returns a verdict.
local function stack_and_export(opts, p, cli, names, first_source)
  local written, err = H.write_groups(opts.work, names)
  if not written then return { kind = "refused", message = err } end
  local argv = H.stack_argv({ cli = cli, work = opts.work, extra = M.stack_extra })
  local state = watch(opts.scope, p)
  local exit, message = execute(opts, argv, p.stack_stderr)
  state.finished = true
  if not exit then return { kind = "refused", message = message } end
  local stacked = H.stack_verdict(exit, opts.work)
  if stacked.kind ~= "success" then return stacked end
  local output = result_target(opts, first_source, result_extension(names[1]))
  argv = H.export_argv({ cli = cli, project = stacked.paths[1], output = output })
  exit, message = execute(opts, argv, p.export_stderr)
  if not exit then return { kind = "refused", message = message } end
  return H.export_verdict(exit, output, p.export_stderr)
end

local function list_files(folder)
  local files = {}
  for path in LrFileUtils.files(folder) do files[#files + 1] = path end
  return files
end

-- Editor mode: waits for the editor to close, then takes the files it exported into
-- `<work>/results`, copied beside the first source unless the placement keeps them in the
-- working folder. A single export under the editor's default name takes the headless result
-- name. Returns a verdict.
local function editor(opts, p, gui, _, first_source)
  local results = LrPathUtils.child(opts.work, "results")
  local ok, err = LrFileUtils.createAllDirectories(results)
  if not ok then return { kind = "refused", message = "Could not create " .. results .. ": " .. tostring(err) } end
  local before = list_files(results)
  opts.scope:setIndeterminate()
  local exit, message = execute(opts, H.gui_argv({ gui = gui, work = opts.work, save_folder = results }), p.gui_stderr)
  if not exit then return { kind = "refused", message = message } end
  local verdict = H.editor_verdict(exit, before, list_files(results), p.gui_stderr)
  if verdict.kind == "cancelled" then
    verdict.text = "The editor closed and nothing was exported, so nothing was added to the catalog."
      .. (verdict.message and " " .. verdict.message .. "." or "")
  end
  if verdict.kind ~= "success" then return verdict end
  local rename = H.editor_result_name(verdict.paths, first_source)
  if prefs().resultPlacement == "work" then
    if rename then
      local target = LrFileUtils.chooseUniqueFileName(LrPathUtils.child(results, rename))
      if LrFileUtils.move(verdict.paths[1], target) then verdict.paths = { target } end
    end
    return verdict
  end
  local copies = {}
  for _, path in ipairs(verdict.paths) do
    local target = LrFileUtils.chooseUniqueFileName(
      LrPathUtils.child(LrPathUtils.parent(first_source), rename or LrPathUtils.leafName(path)))
    if not LrFileUtils.copy(path, target) then
      return { kind = "refused", message = "Could not copy " .. path .. " to " .. target
        .. ". Is the folder of the first photo writable?" }
    end
    copies[#copies + 1] = target
  end
  verdict.paths = copies
  return verdict
end

local RUNNERS = { stack = stack_and_export, editor = editor }

-- Removes the work folder of a headless run the user cancelled: it has no project. An
-- editor run keeps its folder, and a folder that cannot be removed stays.
local function discard(opts)
  if opts.mode == "stack" and type(opts.work) == "string" and opts.work ~= "" then
    pcall(LrFileUtils.delete, opts.work)
  end
end

--- Runs one hand-off. `opts`: `mode` ("stack"), `work` (from `new_work`), `renditions` (the
--- iterator of an export context or session), `scope` (a progress scope) and `photos` (the
--- selected photos, the first one being the source the result stacks with). Shows one
--- dialog for a refusal or a cancel and adds nothing then. Returns true when results were
--- added to the catalog.
function M.run(opts)
  local runner = assert(RUNNERS[opts.mode], "unknown mode " .. tostring(opts.mode))
  local binary, problem = locate(opts.mode)
  if not binary then
    say(problem, "critical")
    return false
  end
  local p = H.paths(opts.work)
  local names, message, cancelled = collect(opts, p)
  if not names then
    if cancelled then discard(opts) end
    say(message, cancelled and "info" or "critical")
    return false
  end
  local first_source = opts.photos[1]:getRawMetadata("path")
  local verdict = runner(opts, p, binary, names, first_source)
  if verdict.kind == "cancelled" then
    discard(opts)
    say(verdict.text or CANCELLED)
    return false
  end
  if verdict.kind ~= "success" then
    say(verdict.message, "critical")
    return false
  end
  local notes = {}
  if not M.add_to_catalog(verdict.paths, opts.photos[1]) then notes[#notes + 1] = NOT_STACKED end
  if verdict.message then notes[#notes + 1] = verdict.message .. "." end
  if #notes > 0 then say(table.concat(notes, " ")) end
  return true
end

-- The message of the size check over `photos`, or nil: the cropped size of a rendered TIFF
-- and the file's own size for the originals, the sizes the hand-off will carry.
local function size_problem(photos)
  local key = prefs().handoffFormat == "original" and "dimensions" or "croppedDimensions"
  local list = {}
  for i, photo in ipairs(photos) do
    local size = photo:getRawMetadata(key)
    if type(size) ~= "table" then size = {} end
    list[i] = { name = LrPathUtils.leafName(photo:getRawMetadata("path")), width = size.width, height = size.height }
  end
  return H.size_problem(list)
end

--- The body of the export service's `processRenderedPhotos`: hands the dialog's renditions
--- to `run` in the mode the dialog chose.
function M.process(exportContext)
  local photos = {}
  for photo in exportContext.exportSession:photosToExport() do photos[#photos + 1] = photo end
  local problem = size_problem(photos)
  if problem then
    say(problem, "critical")
    return
  end
  local work, err = M.new_work()
  if not work then
    say(err, "critical")
    return
  end
  local scope = exportContext:configureProgress({ title = "FocusForge" })
  M.run({
    mode = exportContext.propertyTable.focusforgeMode or "stack",
    work = work,
    renditions = exportContext:renditions({ stopIfCanceled = true }),
    scope = scope,
    photos = photos,
  })
end

--- The body of a Plug-in Extras entry: renders the target photos into a new work folder
--- and hands them to `run`, on a task of its own.
function M.menu(mode)
  LrFunctionContext.postAsyncTaskWithContext("FocusForge", function(context)
    local photos = LrApplication.activeCatalog():getTargetPhotos()
    if #photos == 0 then
      say("Select at least one photo first.")
      return
    end
    local problem = size_problem(photos)
    if problem then
      say(problem, "critical")
      return
    end
    local work, err = M.new_work()
    if not work then
      say(err, "critical")
      return
    end
    local scope = LrProgressScope({ title = "FocusForge", functionContext = context })
    scope:setCancelable(true)
    local session = LrExportSession({ photosToExport = photos, exportSettings = M.session_settings(work) })
    M.run({ mode = mode, work = work, renditions = session:renditions(), scope = scope, photos = photos })
    scope:done()
  end)
end

return M
