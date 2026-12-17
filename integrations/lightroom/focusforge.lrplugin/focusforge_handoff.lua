-- SPDX-License-Identifier: GPL-3.0-only
-- Builds the files and command lines that hand a selection of frames to
-- focusforge-cli and focusforge-gui, and reads what they leave behind. No host
-- API is used; it runs unchanged under Lua 5.1 and 5.4.
--
-- Work folder layout (the host picks an absolute folder per run):
--   <work>/frames/    the selection's frames, one file per frame
--   <work>/groups.toml, status.ndjson, progress.ndjson, cancel, *.stderr

local M = {}

local SHORT_ESCAPES = { ["\b"] = "\\b", ["\t"] = "\\t", ["\n"] = "\\n", ["\f"] = "\\f", ["\r"] = "\\r" }

local function toml_string(s)
  s = s:gsub('[%c"\\\127]', function(c)
    if c == '"' then return '\\"' end
    if c == "\\" then return "\\\\" end
    return SHORT_ESCAPES[c] or string.format("\\u%04X", c:byte())
  end)
  return '"' .. s .. '"'
end

--- The `--groups` file text: one group named `stack` holding every name as
--- `frames/<name>`. Returns nil and a message for an empty list or a name that
--- is not a plain file name.
function M.groups_toml(names)
  if type(names) ~= "table" or #names == 0 then return nil, "no frames selected" end
  local lines = { "[[group]]", 'name = "stack"', "frames = [" }
  for i, name in ipairs(names) do
    if type(name) ~= "string" or name == "" or name:find("/", 1, true) or name:find("\0", 1, true) then
      return nil, "frame " .. i .. " is not a file name"
    end
    lines[#lines + 1] = "  " .. toml_string("frames/" .. name) .. ","
  end
  lines[#lines + 1] = "]"
  return table.concat(lines, "\n") .. "\n"
end

--- Every file of the work folder `work` (an absolute path).
function M.paths(work)
  return {
    frames = work .. "/frames", groups = work .. "/groups.toml", status = work .. "/status.ndjson",
    progress = work .. "/progress.ndjson", cancel = work .. "/cancel", project = work .. "/stack.ffp",
    stack_stderr = work .. "/stack.stderr", export_stderr = work .. "/export.stderr",
    gui_stderr = work .. "/gui.stderr",
  }
end

--- Writes the groups file into `work`; returns its path, or nil and a message.
function M.write_groups(work, names)
  local text, msg = M.groups_toml(names)
  if not text then return nil, msg end
  local path = M.paths(work).groups
  local file, err = io.open(path, "wb")
  if not file then return nil, err end
  local ok, werr = file:write(text)
  file:close()
  if not ok then return nil, werr end
  return path
end

local function need(opts, ...)
  if type(opts) ~= "table" then return "options are missing" end
  for _, key in ipairs({ ... }) do
    if type(opts[key]) ~= "string" or opts[key] == "" then return key .. " is missing" end
  end
end

--- argv of `focusforge-cli stack` over the work folder: `cli`, `work`, optional
--- `algorithm` (default `laplacian`) and `extra` arguments appended last.
function M.stack_argv(opts)
  local missing = need(opts, "cli", "work")
  if missing then return nil, missing end
  local p = M.paths(opts.work)
  local argv = {
    opts.cli, "stack", opts.work, "--algorithm", opts.algorithm or "laplacian", "--groups", p.groups,
    "--status", p.status, "--progress-file", p.progress, "--cancel-file", p.cancel, "--no-progress",
  }
  for _, a in ipairs(opts.extra or {}) do argv[#argv + 1] = a end
  return argv
end

--- argv of `focusforge-cli export` from `project` into the file `output`.
function M.export_argv(opts)
  local missing = need(opts, "cli", "project", "output")
  if missing then return nil, missing end
  return { opts.cli, "export", opts.project, "-o", opts.output }
end

--- argv of `focusforge-gui` opening the frames folder of `work` as one stack,
--- saving every export and project into `save_folder`.
function M.gui_argv(opts)
  local missing = need(opts, "gui", "work", "save_folder")
  if missing then return nil, missing end
  return { opts.gui, M.paths(opts.work).frames, "--save-folder", opts.save_folder }
end

--- Quotes one argument for POSIX `sh`.
function M.quote_posix(s)
  return "'" .. s:gsub("'", "'\\''") .. "'"
end

local function quote_windows(s)
  if s:find('"', 1, true) then return nil, 'argument holds a double quote: ' .. s end
  return '"' .. s:gsub("%%", function() return '"^%"' end) .. '"'
end

--- The one place an argv becomes a command string: change into `work`, run
--- `argv`, redirect its stderr to `stderr_file`. `platform` is "posix" (for
--- `sh`) or "windows" (for `cmd.exe /c`). Returns nil and a message for an
--- argument cmd.exe cannot carry.
function M.command(platform, work, argv, stderr_file)
  local quote = platform == "posix" and M.quote_posix or platform == "windows" and quote_windows
  if not quote then return nil, "unknown platform " .. tostring(platform) end
  local parts = {}
  for i, a in ipairs(argv) do
    local q, err = quote(a)
    if not q then return nil, err end
    parts[i] = q
  end
  local qwork, werr = quote(work)
  local qerr, eerr = quote(stderr_file)
  if not (qwork and qerr) then return nil, werr or eerr end
  if platform == "posix" then
    return "cd " .. qwork .. " && " .. table.concat(parts, " ") .. " 2>" .. qerr
  end
  return '"cd /d ' .. qwork .. " && " .. table.concat(parts, " ") .. " 2>" .. qerr .. '"'
end

-- Readers ---------------------------------------------------------------

--- The exit code of a finished command from what the host's runner returned:
--- `first` is the first result of `os.execute` / `dt.control.execute` /
--- `LrTasks.execute`; `how` and `code` are the second and third results of
--- Lua 5.4's `os.execute`. A POSIX wait status and a signal death are folded
--- into the shell's 128 + signal convention; a Windows number is the code.
--- Returns nil when nothing can be decoded.
function M.exit_code(platform, first, how, code)
  if how == "exit" and type(code) == "number" then return code end
  if how == "signal" and type(code) == "number" then return 128 + code end
  if type(first) ~= "number" then return nil end
  if platform ~= "posix" then return first end
  if first % 256 == 0 then return math.floor(first / 256) end
  return 128 + first % 128
end

local function utf8_char(c)
  if c < 0x80 then return string.char(c) end
  if c < 0x800 then return string.char(0xC0 + math.floor(c / 64), 0x80 + c % 64) end
  if c < 0x10000 then
    return string.char(0xE0 + math.floor(c / 4096), 0x80 + math.floor(c / 64) % 64, 0x80 + c % 64)
  end
  return string.char(0xF0 + math.floor(c / 262144), 0x80 + math.floor(c / 4096) % 64,
    0x80 + math.floor(c / 64) % 64, 0x80 + c % 64)
end

local ESCAPES = { b = "\b", f = "\f", n = "\n", r = "\r", t = "\t", ['"'] = '"', ["\\"] = "\\", ["/"] = "/" }

local function skip_space(s, i)
  return s:find("[^ \t\r\n]", i) or #s + 1
end

local decode_value

local function decode_string(s, i)
  local out, pos = {}, i + 1
  while true do
    local j = s:find('["\\]', pos)
    if not j then error("unterminated string") end
    out[#out + 1] = s:sub(pos, j - 1)
    if s:sub(j, j) == '"' then return table.concat(out), j + 1 end
    local e = s:sub(j + 1, j + 1)
    if e == "u" then
      local hex = s:match("^%x%x%x%x", j + 2)
      if not hex then error("bad \\u escape") end
      local c = tonumber(hex, 16)
      pos = j + 6
      if c >= 0xD800 and c < 0xDC00 then
        local low = s:match("^\\u(%x%x%x%x)", pos)
        low = low and tonumber(low, 16)
        if low and low >= 0xDC00 and low < 0xE000 then
          c = 0x10000 + (c - 0xD800) * 1024 + (low - 0xDC00)
          pos = pos + 6
        else
          c = 0xFFFD
        end
      elseif c >= 0xDC00 and c < 0xE000 then
        c = 0xFFFD
      end
      out[#out + 1] = utf8_char(c)
    else
      if not ESCAPES[e] then error("bad escape") end
      out[#out + 1] = ESCAPES[e]
      pos = j + 2
    end
  end
end

local function decode_list(s, i, depth, close, one)
  local i2 = skip_space(s, i + 1)
  if s:sub(i2, i2) == close then return i2 + 1 end
  while true do
    i2 = one(s, skip_space(s, i2), depth)
    i2 = skip_space(s, i2)
    local c = s:sub(i2, i2)
    if c == close then return i2 + 1 end
    if c ~= "," then error("expected , or " .. close) end
    i2 = i2 + 1
  end
end

function decode_value(s, i, depth)
  if depth > 64 then error("nested too deep") end
  local c = s:sub(i, i)
  if c == "{" then
    local obj = {}
    local nexti = decode_list(s, i, depth, "}", function(str, at, d)
      if str:sub(at, at) ~= '"' then error("object key expected") end
      local key, after = decode_string(str, at)
      after = skip_space(str, after)
      if str:sub(after, after) ~= ":" then error("':' expected") end
      local value, vend = decode_value(str, skip_space(str, after + 1), d + 1)
      obj[key] = value
      return vend
    end)
    return obj, nexti
  elseif c == "[" then
    local list = {}
    local nexti = decode_list(s, i, depth, "]", function(str, at, d)
      local value, vend = decode_value(str, at, d + 1)
      list[#list + 1] = value
      return vend
    end)
    return list, nexti
  elseif c == '"' then
    return decode_string(s, i)
  end
  for word, value in pairs({ ["true"] = true, ["false"] = false }) do
    if s:sub(i, i + #word - 1) == word then return value, i + #word end
  end
  if s:sub(i, i + 3) == "null" then return nil, i + 4 end
  local number = s:match("^-?%d+%.?%d*[eE]?[+-]?%d*", i)
  local value = number and tonumber(number)
  if not value then error("value expected") end
  return value, i + #number
end

--- Decodes one JSON document. Returns the value (nil for `null`), or nil and a
--- message for malformed text; never raises.
function M.decode(text)
  local ok, value = pcall(function()
    local v, i = decode_value(text, skip_space(text, 1), 0)
    if skip_space(text, i) <= #text then error("text after the value") end
    return v
  end)
  if ok then return value end
  return nil, "malformed JSON: " .. tostring(value)
end

local function read_file(path)
  local file = type(path) == "string" and io.open(path, "rb")
  if not file then return nil end
  local text = file:read("*a")
  file:close()
  return text
end

--- The last newline-terminated line of the file at `path` that decodes to an
--- object (and passes `accept`, when given); a partially written last line is
--- skipped. Returns the object, or nil and a message.
function M.last_record(path, accept)
  if type(path) ~= "string" then return nil, "cannot read a record from a non-path" end
  local text = read_file(path)
  if not text then return nil, "cannot read " .. path end
  local found
  for line in text:gmatch("([^\n]*)\n") do
    local rec = M.decode(line)
    if type(rec) == "table" and (not accept or accept(rec)) then found = rec end
  end
  if not found then return nil, "no record in " .. path end
  return found
end

--- The last progress record as `{stage, done, total, group, groups}` (`done`
--- and `total` are nil for a stage that counts nothing), or nil and
--- "no progress yet".
function M.progress(path)
  local rec = M.last_record(path, function(r) return type(r.stage) == "string" end)
  if not rec then return nil, "no progress yet" end
  return { stage = rec.stage, done = rec.done, total = rec.total, group = rec.group, groups = rec.groups }
end

-- Selection sizes ---------------------------------------------------------

local function known_size(v)
  return type(v) == "number" and v > 0 and v < math.huge and v == math.floor(v)
end

local function size_message(images)
  local known, counts = {}, {}
  for _, image in ipairs(images) do
    if type(image) == "table" and known_size(image.width) and known_size(image.height) then
      local key = string.format("%dx%d", image.width, image.height)
      known[#known + 1] = { name = tostring(image.name), key = key }
      counts[key] = (counts[key] or 0) + 1
    end
  end
  local top, leaders, distinct = 0, 0, 0
  for _, n in pairs(counts) do
    distinct = distinct + 1
    if n > top then top, leaders = n, 0 end
    if n == top then leaders = leaders + 1 end
  end
  if #known < 2 or distinct < 2 then return nil end
  local shared
  for key, n in pairs(counts) do
    if n == top and leaders == 1 then shared = key end
  end
  local parts = {}
  for _, image in ipairs(known) do
    if image.key ~= shared then
      local earlier = image.name:find("-stacked", 2, true) and " (the result of an earlier FocusForge run)" or ""
      parts[#parts + 1] = image.name .. " is " .. image.key .. earlier
    end
  end
  local list = table.concat(parts, "; ")
  if not shared then
    return "The selected images must all have one size, but no size is shared by most of them: " .. list
      .. ". Keep only images of one size and try again."
  end
  return "The selected images must all have one size. Most are " .. shared .. ", but " .. list
    .. ". Deselect " .. (#parts == 1 and "it" or "them") .. " and try again."
end

--- A message naming every image whose size differs from the one most of the
--- selection shares, or nil when the known sizes agree. `images` is a list of
--- `{name, width, height}`; an image without a whole positive width and height is
--- left out. Never raises: an internal error answers nil.
function M.size_problem(images)
  local ok, message = pcall(size_message, images)
  if ok then return message end
end

-- Editor results ----------------------------------------------------------

local function result_name(paths, first_source)
  if type(paths) ~= "table" or #paths ~= 1 or type(paths[1]) ~= "string" or type(first_source) ~= "string" then
    return nil
  end
  local frames = M.paths("").frames:match("[^/\\]*$")
  local leaf = paths[1]:match("[^/\\]*$")
  local extension = leaf:match("^" .. frames .. "%.(.+)$")
    or leaf:match("^" .. frames .. "%-[%l%d][%l%d%-]*%.(.+)$")
  local stem = first_source:match("[^/\\]*$"):match("^(.*)%.[^.]*$") or first_source:match("[^/\\]*$")
  if not extension or stem == "" then return nil end
  return stem .. "-stacked." .. extension
end

--- The name the editor's single, untouched default export (`frames-<algorithm>.<ext>`
--- or `frames.<ext>`) is imported under, `<first source stem>-stacked.<ext>` as headless
--- mode names its result; nil keeps every exported file as exported. `paths`: the
--- exported files; `first_source`: the first source's path or leaf. Never raises: an
--- internal error answers nil.
function M.editor_result_name(paths, first_source)
  local ok, name = pcall(result_name, paths, first_source)
  if ok then return name end
end

-- Verdicts ----------------------------------------------------------------

local function refused(message)
  return { kind = "refused", paths = {}, message = message }
end

-- The last `error: ` line of a command's stderr file; with `any_line`, the
-- last non-empty line when none starts so.
local function stderr_text(path, any_line)
  local text = read_file(path)
  if not text then return nil end
  local last_error, last_line
  for line in (text .. "\n"):gmatch("([^\n]*)\n") do
    line = line:gsub("\r$", "")
    if line ~= "" then last_line = line end
    last_error = line:match("^error: (.*)$") or last_error
  end
  return last_error or (any_line and last_line) or nil
end

-- A refusal for an exit that says the command never ran, or nil.
local function not_run(exit, what)
  if type(exit) ~= "number" then return refused(what .. ": exit status unknown") end
  if exit == 127 or exit == 9009 then return refused(what .. " not found (exit " .. exit .. ")") end
end

-- Public readers never raise: a failure inside one becomes a refusal.
local function guarded(f)
  return function(...)
    local ok, verdict = pcall(f, ...)
    if ok then return verdict end
    return refused("internal error: " .. tostring(verdict))
  end
end

--- Verdict of `focusforge-cli stack` run over `work` that ended with `exit`:
--- `{kind = "success" | "refused" | "cancelled", paths, message}`.
M.stack_verdict = guarded(function(exit, work)
  local what = "focusforge-cli stack"
  local p = M.paths(work)
  local rec = M.last_record(p.status, function(r) return type(r.outcome) == "string" end)
  if exit == 130 or (rec and rec.outcome == "cancelled") then
    return { kind = "cancelled", paths = {} }
  end
  local missing = not_run(exit, what)
  if missing then return missing end
  if exit == 1 then
    local text = rec and type(rec.error) == "string" and rec.error ~= "" and rec.error
    return refused(text or stderr_text(p.stack_stderr) or what .. " failed with no error text")
  end
  if exit ~= 0 then return refused(what .. " ended with unexpected exit code " .. exit) end
  if not rec then return refused(what .. " exited 0 but wrote no status record to " .. p.status) end
  if rec.outcome ~= "completed" then return refused(what .. " recorded outcome " .. rec.outcome) end
  local paths = {}
  for _, out in ipairs(type(rec.outputs) == "table" and rec.outputs or {}) do
    if type(out) == "string" then paths[#paths + 1] = out end
  end
  if #paths == 0 then return refused(what .. " completed with no output") end
  return { kind = "success", paths = paths }
end)

--- Verdict of `focusforge-cli export` that wrote (or failed to write) `output`.
M.export_verdict = guarded(function(exit, output, stderr_file)
  local what = "focusforge-cli export"
  local missing = not_run(exit, what)
  if missing then return missing end
  if exit == 1 then return refused(stderr_text(stderr_file) or what .. " failed with no error text") end
  if exit ~= 0 then return refused(what .. " ended with unexpected exit code " .. exit) end
  if not read_file(output) then return refused(what .. " exited 0 but " .. output .. " is missing") end
  return { kind = "success", paths = { output } }
end)

--- Verdict of an editor session from the result folder's file lists before
--- and after it: new files other than `*.partial` and `*.ffp` are the results.
--- Exits 1 and 2 are launch refusals; any other exit keeps what was exported.
M.editor_verdict = guarded(function(exit, before, after, stderr_file)
  local what = "focusforge-gui"
  local missing = not_run(exit, what)
  if missing then return missing end
  if exit == 1 or exit == 2 then
    return refused(stderr_text(stderr_file, true) or what .. " refused to start (exit " .. exit .. ")")
  end
  local known = {}
  for _, name in ipairs(before) do known[name] = true end
  local paths = {}
  for _, name in ipairs(after) do
    if not known[name] and not name:match("%.partial$") and not name:match("%.ffp$") then
      paths[#paths + 1] = name
    end
  end
  local message = exit ~= 0 and what .. " ended with exit " .. exit or nil
  return { kind = #paths > 0 and "success" or "cancelled", paths = paths, message = message }
end)

return M
