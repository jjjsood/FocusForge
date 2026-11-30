-- SPDX-License-Identifier: GPL-3.0-or-later
-- Stand-ins for the Lightroom Classic modules and globals the plug-in uses, for the
-- headless suite only. Each stub carries a line naming the SDK entry it mirrors; only
-- what the plug-in calls is implemented. Everything the plug-in does to Lightroom is
-- recorded in the fields of the returned table, which the suite asserts on.

local S = { prefs = {}, scratch = ".", plugin_dir = "." }

local function sh(s)
  return "'" .. s:gsub("'", "'\\''") .. "'"
end

local function shell(cmd)
  return os.execute(cmd)
end

local function read_lines(cmd)
  local p = assert(io.popen(cmd))
  local lines = {}
  for line in p:lines() do lines[#lines + 1] = line end
  p:close()
  return lines
end

local function kind_of(path)
  local f = io.open(path, "rb")
  if not f then return false end
  local byte, _, code = f:read(1)
  f:close()
  -- Reading a directory fails with EISDIR (21); a regular file reads or is empty.
  if byte == nil and code == 21 then return "directory" end
  return "file"
end

-- iterates a list the way the SDK's iterators do: for i, item in iter do
local function iterate(list)
  local i = 0
  return function()
    i = i + 1
    if list[i] ~= nil then return i, list[i] end
  end
end

-- iterates a list yielding one value per step: for photo in iter do
local function iterate_items(list)
  local i = 0
  return function()
    i = i + 1
    return list[i]
  end
end

S.iterate = iterate

local mods = {}

-- Tasks -------------------------------------------------------------------------

local current
local function resume(task)
  local prev = current
  current = task
  local ok, err = coroutine.resume(task.co)
  current = prev
  if not ok then error(err, 0) end
end

-- Mirrors LrTasks.startAsyncTask: runs at once until its first sleep or yield.
-- Mirrors LrTasks.sleep and LrTasks.yield: they suspend a task and return at top level.
-- Mirrors LrTasks.execute: S.execute_fn(cmd, n) answers when set, else the shell does.
mods.LrTasks = {
  startAsyncTask = function(fn)
    local task = { co = coroutine.create(fn) }
    S.tasks[#S.tasks + 1] = task
    resume(task)
  end,
  sleep = function()
    if current then coroutine.yield() end
  end,
  yield = function()
    if current then coroutine.yield() end
  end,
  execute = function(cmd)
    S.commands[#S.commands + 1] = cmd
    if S.execute_fn then return S.execute_fn(cmd, #S.commands) end
    return shell(cmd .. " >/dev/null")
  end,
  pcall = pcall,
}

--- Resumes every suspended task once, tasks started meanwhile included.
function S.run_tasks()
  local i = 1
  while i <= #S.tasks do
    local task = S.tasks[i]
    if coroutine.status(task.co) == "suspended" then resume(task) end
    i = i + 1
  end
end

-- Dialogs, preferences ---------------------------------------------------------

-- Mirrors LrDialogs.message(message, info, style) and LrDialogs.runOpenPanel(args), which
-- records its argument table in S.open_panels.
mods.LrDialogs = {
  message = function(message, info, style)
    S.dialogs[#S.dialogs + 1] = { message = message, info = info, style = style }
  end,
  runOpenPanel = function(args)
    S.open_panels[#S.open_panels + 1] = args
    return S.open_panel_result
  end,
}

--- The text of dialog `i`: its message and info joined.
function S.dialog_text(i)
  local d = S.dialogs[i]
  return d and (tostring(d.message) .. "\n" .. tostring(d.info or "")) or nil
end

-- Mirrors LrPrefs.prefsForPlugin(pluginId): one table that outlives the plug-in's modules.
mods.LrPrefs = { prefsForPlugin = function() return S.prefs end }

-- Progress ----------------------------------------------------------------------

-- Mirrors the LrProgressScope constructor and its setPortionComplete, setCaption,
-- setIndeterminate, setCancelable, isCanceled, cancel and done methods.
local scope_methods = {}
for _, name in ipairs({ "setPortionComplete", "setCaption", "setIndeterminate", "setCancelable", "done" }) do
  scope_methods[name] = function(self, a, b)
    S.scope_calls[#S.scope_calls + 1] = { name, a, b }
    if name == "done" then self.finished = true end
  end
end
function scope_methods.isCanceled(self) return self.canceled == true end
function scope_methods.cancel(self) self.canceled = true end

mods.LrProgressScope = setmetatable({}, {
  __call = function(_, args)
    local scope = setmetatable({ args = args }, { __index = scope_methods })
    S.scopes[#S.scopes + 1] = scope
    return scope
  end,
})

--- A progress scope not tied to a function context, as the suite hands to `run`.
function S.new_scope()
  return mods.LrProgressScope({ title = "suite" })
end

--- The `{ done, total }` pairs of every setPortionComplete call so far.
function S.portions()
  local out = {}
  for _, c in ipairs(S.scope_calls) do
    if c[1] == "setPortionComplete" then out[#out + 1] = { c[2], c[3] } end
  end
  return out
end

-- Mirrors LrFunctionContext.postAsyncTaskWithContext(name, func) and callWithContext.
mods.LrFunctionContext = {
  postAsyncTaskWithContext = function(_, fn)
    mods.LrTasks.startAsyncTask(function() fn({ addCleanupHandler = function() end }) end)
  end,
  callWithContext = function(_, fn) return fn({ addCleanupHandler = function() end }) end,
}

-- Paths and files --------------------------------------------------------------

-- Mirrors LrPathUtils.child, parent, leafName, extension, removeExtension,
-- standardizePath and getStandardFilePath (pictures only), with "/" separators.
mods.LrPathUtils = {
  child = function(path, name) return path .. "/" .. name end,
  parent = function(path) return path:match("^(.*)/[^/]*$") or "" end,
  leafName = function(path) return path:match("([^/]*)$") end,
  extension = function(path) return path:match("%.([^./]*)$") or "" end,
  removeExtension = function(path) return (path:gsub("%.[^./]*$", "")) end,
  standardizePath = function(path) return (path:gsub("/+$", "")) end,
  getStandardFilePath = function(which)
    assert(which == "pictures", "the suite stubs only the pictures folder")
    return S.pictures
  end,
}

-- Mirrors LrFileUtils: exists answers 'file', 'directory' or false; move and copy return a
-- boolean and fail when the destination's folder is missing or the name is taken;
-- createAllDirectories makes parents; files lists the files of one folder (full paths);
-- chooseUniqueFileName appends -2, -3 and so on before the extension; delete records its
-- path in S.deleted, then raises when S.delete_fail is "raise", returns false when it is
-- "return" and removes the path otherwise.
mods.LrFileUtils = {
  exists = kind_of,
  createAllDirectories = function(path) return shell("mkdir -p " .. sh(path)) == 0 end,
  move = function(from, to)
    local parent = mods.LrPathUtils.parent(to)
    if kind_of(parent) ~= "directory" or kind_of(to) then return false end
    return shell("mv " .. sh(from) .. " " .. sh(to)) == 0
  end,
  copy = function(from, to)
    local parent = mods.LrPathUtils.parent(to)
    if kind_of(parent) ~= "directory" or kind_of(to) then return false end
    return shell("cp " .. sh(from) .. " " .. sh(to)) == 0
  end,
  delete = function(path)
    S.deleted[#S.deleted + 1] = path
    if S.delete_fail == "raise" then error("the stub delete raises") end
    if S.delete_fail == "return" then return false end
    return shell("rm -rf " .. sh(path)) == 0
  end,
  files = function(folder)
    local names = kind_of(folder) == "directory"
      and read_lines("find " .. sh(folder) .. " -maxdepth 1 -type f | sort") or {}
    return iterate_items(names)
  end,
  chooseUniqueFileName = function(path)
    if not kind_of(path) then return path end
    local stem, ext = path:match("^(.*)(%.[^./]*)$")
    stem, ext = stem or path, ext or ""
    local n = 2
    while kind_of(stem .. "-" .. n .. ext) do n = n + 1 end
    return stem .. "-" .. n .. ext
  end,
}

-- Catalog and export -------------------------------------------------------------

local catalog = {
  hasWriteAccess = false,
  getTargetPhotos = function() return S.target_photos end,
}
-- Mirrors catalog:withWriteAccessDo(actionName, func) and catalog:addPhoto(path, stackWithPhoto, position).
function catalog:withWriteAccessDo(_, fn)
  self.hasWriteAccess = true
  local ok, err = pcall(fn)
  self.hasWriteAccess = false
  if not ok then error(err, 0) end
end
function catalog:addPhoto(path, stack_with, position)
  S.adds[#S.adds + 1] = { path = path, stack_with = stack_with, position = position, inside = self.hasWriteAccess }
end

-- Mirrors LrApplication.activeCatalog().
mods.LrApplication = { activeCatalog = function() return catalog end }

--- An LrPhoto whose getRawMetadata('path') answers `path`, 'dimensions' answers `dims` and
--- 'croppedDimensions' answers `cropped` (default `dims`); both are `{ width, height }` or nil.
function S.photo(path, dims, cropped)
  return {
    path = path,
    dims = dims,
    cropped = cropped or dims,
    getRawMetadata = function(self, key)
      if key == "path" then return self.path end
      if key == "dimensions" then return self.dims end
      if key == "croppedDimensions" then return self.cropped end
    end,
  }
end

--- A rendition at `dest`: waitForRender answers `ok` (default true) and records the wait.
function S.rendition(photo, dest, ok, message)
  return {
    photo = photo,
    destinationPath = dest,
    waitForRender = function()
      S.waited[#S.waited + 1] = dest
      if ok == false then return false, message end
      return true
    end,
  }
end

-- Mirrors LrExportSession{ photosToExport, exportSettings } and session:renditions().
-- S.render_fn(args) answers with the renditions when set; otherwise each photo's file is
-- copied into the session's destination folder and rendered there.
mods.LrExportSession = setmetatable({}, {
  __call = function(_, args)
    S.sessions[#S.sessions + 1] = args
    local session = {}
    function session:renditions()
      local list
      if S.render_fn then
        list = S.render_fn(args)
      else
        local s = args.exportSettings
        local dir = s.LR_export_destinationPathPrefix
        if s.LR_export_useSubfolder then dir = dir .. "/" .. s.LR_export_destinationPathSuffix end
        shell("mkdir -p " .. sh(dir))
        list = {}
        for _, photo in ipairs(args.photosToExport) do
          local dest = dir .. "/" .. mods.LrPathUtils.leafName(photo.path)
          shell("cp " .. sh(photo.path) .. " " .. sh(dest))
          list[#list + 1] = S.rendition(photo, dest)
        end
      end
      return iterate(list)
    end
    return session
  end,
})

--- The export context Lightroom hands to processRenderedPhotos: configureProgress answers
--- `scope`, renditions iterates `list`, exportSession:photosToExport iterates `photos`.
function S.export_context(photos, list, scope, mode)
  local configured = false
  return {
    propertyTable = { focusforgeMode = mode },
    exportSession = { photosToExport = function() return iterate_items(photos) end },
    configureProgress = function()
      configured = true
      return scope
    end,
    renditions = function()
      assert(configured, "renditions() called before configureProgress()")
      return iterate(list)
    end,
  }
end

-- View factory ---------------------------------------------------------------------

-- Mirrors LrView.osFactory() and LrView.bind(args): every factory call returns its
-- argument table tagged with the call name.
mods.LrView = {
  bind = function(args)
    if type(args) == "string" then args = { key = args } end
    return { bound = args }
  end,
  osFactory = function()
    return setmetatable({}, {
      __index = function(_, name)
        return function(_, args)
          args = args or {}
          args.kind = name
          return args
        end
      end,
    })
  end,
}

-- State ------------------------------------------------------------------------------

--- Forgets everything recorded and every per-case function; keeps the module cache.
function S.reset()
  S.dialogs, S.adds, S.commands, S.scope_calls, S.sessions = {}, {}, {}, {}, {}
  S.scopes, S.tasks, S.waited, S.open_panels, S.deleted, S.delete_fail = {}, {}, {}, {}, {}, nil
  S.execute_fn, S.render_fn, S.open_panel_result, S.target_photos = nil, nil, nil, {}
  for k in pairs(S.prefs) do S.prefs[k] = nil end
  S.pictures = S.scratch .. "/pictures"
  _G.WIN_ENV, _G.MAC_ENV = false, false
end

--- Sets the globals the plug-in expects from Lightroom; `plugin_dir` is the folder `require` loads from.
function S.install(plugin_dir, scratch)
  S.plugin_dir, S.scratch = plugin_dir, scratch
  _G._PLUGIN = { id = "org.focusforge.lightroom", path = plugin_dir }
  _G.import = function(name)
    return assert(mods[name], "no stub for " .. tostring(name))
  end
  local cache = {}
  _G.require = function(name)
    if cache[name] == nil then
      local chunk = assert(loadfile(S.plugin_dir .. "/" .. name .. ".lua"))
      cache[name] = chunk() or true
    end
    return cache[name]
  end
  S.reset()
end

return S
