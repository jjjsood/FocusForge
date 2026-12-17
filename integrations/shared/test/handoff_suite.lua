-- SPDX-License-Identifier: GPL-3.0-only
-- Suite for focusforge_handoff.lua. Usage: lua handoff_suite.lua <focusforge-cli> <scratch dir>
-- Runs from the repository root under Lua 5.1 and 5.4; exits 1 when a group has a failing case.

local cli, scratch = arg[1], arg[2]
assert(cli and scratch, "usage: handoff_suite.lua <focusforge-cli> <scratch dir>")
local here = arg[0]:match("^(.*)/[^/]*$") or "."
local H = dofile(here .. "/../../darktable/focusforge/focusforge_handoff.lua")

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

-- groups file -------------------------------------------------------------

case("groups_toml lists every name as one frames/ entry of one group", function()
  eq(H.groups_toml({ "a.tif" }), '[[group]]\nname = "stack"\nframes = [\n  "frames/a.tif",\n]\n')
  eq(H.groups_toml({ "00.tif", "b b.tif" }),
    '[[group]]\nname = "stack"\nframes = [\n  "frames/00.tif",\n  "frames/b b.tif",\n]\n')
end)

case("groups_toml escapes quote, backslash and control bytes, keeps non-ASCII", function()
  eq(H.groups_toml({ "a\tb\"c\\d\1e\127f\233.tif" }),
    '[[group]]\nname = "stack"\nframes = [\n  "frames/a\\tb\\"c\\\\d\\u0001e\\u007Ff\233.tif",\n]\n')
end)

case("groups_toml refuses an empty list and an unusable name", function()
  for _, bad in ipairs({ {}, { "" }, { "a/b.tif" }, { "a.tif", 7 } }) do
    local text, msg = H.groups_toml(bad)
    eq(text, nil, "text for " .. show(bad))
    contains(msg, "frame", "message for " .. show(bad))
  end
  local text, msg = H.groups_toml(nil)
  eq(text, nil)
  contains(msg, "frame")
end)

group_done("groups file")

-- argv and command strings --------------------------------------------------

local WORK = "/w/it's a \"dir\""

case("paths names every file of the work folder", function()
  eq(H.paths("/w"), {
    frames = "/w/frames", groups = "/w/groups.toml", status = "/w/status.ndjson",
    progress = "/w/progress.ndjson", cancel = "/w/cancel", project = "/w/stack.ffp",
    stack_stderr = "/w/stack.stderr", export_stderr = "/w/export.stderr",
    gui_stderr = "/w/gui.stderr",
  })
end)

case("stack_argv carries the status, progress and cancel files and no -o", function()
  eq(H.stack_argv({ cli = "/bin/ff", work = "/w" }), {
    "/bin/ff", "stack", "/w", "--algorithm", "laplacian", "--groups", "/w/groups.toml",
    "--status", "/w/status.ndjson", "--progress-file", "/w/progress.ndjson",
    "--cancel-file", "/w/cancel", "--no-progress",
  })
  eq(H.stack_argv({ cli = "/bin/ff", work = "/w", algorithm = "depth-map", extra = { "--no-align", "--cpu" } }), {
    "/bin/ff", "stack", "/w", "--algorithm", "depth-map", "--groups", "/w/groups.toml",
    "--status", "/w/status.ndjson", "--progress-file", "/w/progress.ndjson",
    "--cancel-file", "/w/cancel", "--no-progress", "--no-align", "--cpu",
  })
end)

case("export_argv and gui_argv name their folders; no builder emits an editor-mode flag", function()
  eq(H.export_argv({ cli = "/bin/ff", project = "/w/stack.ffp", output = "/w/out.tif" }),
    { "/bin/ff", "export", "/w/stack.ffp", "-o", "/w/out.tif" })
  local gui = H.gui_argv({ gui = "/bin/ffg", work = "/w", save_folder = "/r" })
  eq(gui, { "/bin/ffg", "/w/frames", "--save-folder", "/r" })
  local all = { H.stack_argv({ cli = "c", work = "/w" }), gui,
    H.export_argv({ cli = "c", project = "p", output = "o" }) }
  for _, argv in ipairs(all) do
    for _, arg_ in ipairs(argv) do
      assert(arg_ ~= "--open" and arg_ ~= "--fuse-tabs" and arg_ ~= "--export-active-row", "forbidden flag " .. arg_)
    end
  end
end)

case("argv builders refuse a missing binary, folder or output", function()
  for _, call in ipairs({
    function() return H.stack_argv({ work = "/w" }) end,
    function() return H.stack_argv({ cli = "c" }) end,
    function() return H.export_argv({ cli = "c", project = "p" }) end,
    function() return H.gui_argv({ gui = "g", work = "/w" }) end,
    function() return H.gui_argv(nil) end,
  }) do
    local argv, msg = call()
    eq(argv, nil)
    assert(type(msg) == "string" and msg ~= "", "a refusal names its cause")
  end
end)

case("command quotes for POSIX sh: cd into the folder, single quotes, stderr redirected", function()
  eq(H.command("posix", WORK, { "/opt/my ff/cli", "stack", "a&b$c\"d'e%f\\g\th" }, WORK .. "/stack.stderr"),
    "cd '/w/it'\\''s a \"dir\"' && '/opt/my ff/cli' 'stack' 'a&b$c\"d'\\''e%f\\g\th'"
      .. " 2>'/w/it'\\''s a \"dir\"/stack.stderr'")
end)

case("command quotes for cmd.exe: one outer pair, quoted arguments, each % as \"^%\"", function()
  eq(H.command("windows", "C:\\work dir", { "C:\\FF\\cli.exe", "stack", "a&b^c|d<e>f", "50%" },
      "C:\\work dir\\stack.stderr"),
    '"cd /d "C:\\work dir" && "C:\\FF\\cli.exe" "stack" "a&b^c|d<e>f" "50"^%"" 2>"C:\\work dir\\stack.stderr""')
end)

case("command refuses a Windows argument holding a quote and an unknown platform", function()
  local text, msg = H.command("windows", "C:\\w", { "cli", 'a"b' }, "C:\\w\\e")
  eq(text, nil)
  contains(msg, '"')
  text, msg = H.command("amiga", "/w", { "cli" }, "/w/e")
  eq(text, nil)
  contains(msg, "platform")
end)

case("write_groups writes the file for a list and nothing for an empty one", function()
  local work = scratch .. "/write-groups"
  os.execute("mkdir -p " .. H.quote_posix(work))
  os.remove(H.paths(work).groups)
  local path, msg = H.write_groups(work, {})
  eq(path, nil)
  contains(msg, "no frames")
  eq(io.open(H.paths(work).groups, "rb"), nil, "groups file after an empty list")
  eq(H.write_groups(work, { "a b.tif" }), H.paths(work).groups)
  local f = assert(io.open(H.paths(work).groups, "rb"))
  eq(f:read("*a"), H.groups_toml({ "a b.tif" }))
  f:close()
  local bad, why = H.write_groups(work .. "/missing/deeper", { "a.tif" })
  eq(bad, nil)
  contains(why, "missing")
end)

group_done("argv and command strings")

-- readers and verdicts ------------------------------------------------------

local function write(path, text)
  local f = assert(io.open(path, "wb"))
  f:write(text)
  f:close()
  return path
end

local function folder(name)
  local dir = scratch .. "/readers/" .. name
  os.execute("mkdir -p " .. H.quote_posix(dir))
  for _, f in ipairs({ "status.ndjson", "progress.ndjson", "stack.stderr", "export.stderr", "gui.stderr" }) do
    os.remove(dir .. "/" .. f)
  end
  return dir
end

local function record(outcome, outputs, err)
  local quoted = {}
  for _, o in ipairs(outputs) do quoted[#quoted + 1] = '"' .. o .. '"' end
  return '{"identity":"/w","command":"stack","outcome":"' .. outcome .. '","algorithm":"laplacian","outputs":['
    .. table.concat(quoted, ",") .. '],"wall_seconds":1.5,"error":' .. (err and ('"' .. err .. '"') or "null") .. "}\n"
end

case("exit_code decodes wait statuses, 5.4 triples and Windows exit codes", function()
  eq({ H.exit_code("posix", 0) }, { 0 })
  eq({ H.exit_code("posix", 256) }, { 1 })
  eq({ H.exit_code("posix", 33280) }, { 130 })
  eq({ H.exit_code("posix", 32512) }, { 127 })
  eq({ H.exit_code("posix", 2) }, { 130 }, "a child killed by SIGINT")
  eq({ H.exit_code("posix", true, "exit", 0) }, { 0 })
  eq({ H.exit_code("posix", nil, "exit", 3) }, { 3 })
  eq({ H.exit_code("posix", nil, "signal", 2) }, { 130 })
  eq({ H.exit_code("windows", 0) }, { 0 })
  eq({ H.exit_code("windows", 9009) }, { 9009 })
  eq({ H.exit_code("windows", 130) }, { 130 })
  eq({ H.exit_code("posix", nil) }, {})
  eq({ H.exit_code("posix", "x") }, {})
end)

case("decode reads JSON and answers nil, never an error, for malformed text", function()
  eq(H.decode('{"a":[1,2.5,-3e2],"b":{"c":true,"d":false,"e":null},"f":"x"}'),
    { a = { 1, 2.5, -300 }, b = { c = true, d = false }, f = "x" })
  eq(H.decode('"caf\\u00e9 \\ud83d\\ude00 \\"\\\\\\/\\n"'), 'caf\195\169 \240\159\152\128 "\\/\n')
  eq(H.decode('"\\ud800x"'), "\239\191\189x", "a lone surrogate")
  eq(H.decode('  [ ]  '), {})
  for _, bad in ipairs({ "", "   ", '{"a":', '{"a":1} x', "[1,", '"\\u12"', "nul", "{1:2}", '"abc', "-", "[1 2]",
    string.rep("[", 500) }) do
    eq(H.decode(bad), nil, "decode of " .. show(bad:sub(1, 12)))
  end
end)

case("last_record returns the last complete line that decodes", function()
  local dir = folder("last-record")
  local p = dir .. "/status.ndjson"
  eq(H.last_record(write(p, '{"a":1}\n{"a":2,"unknown":[1]}\n{"a":')), { a = 2, unknown = { 1 } })
  eq(H.last_record(write(p, '{"a":1}\nnot json\n\n')), { a = 1 })
  eq(H.last_record(write(p, '{"a":1}\r\n{"a":3}\r\n')), { a = 3 })
  eq(H.last_record(write(p, '5\n"s"\n')), nil, "non-object lines are no record")
  local rec, msg = H.last_record(write(p, ""))
  eq(rec, nil)
  contains(msg, "status.ndjson")
  rec, msg = H.last_record(dir .. "/absent")
  eq(rec, nil)
  contains(msg, "absent")
end)

case("progress returns the last complete record and 'no progress yet' otherwise", function()
  local dir = folder("progress")
  local p = dir .. "/progress.ndjson"
  local first = '{"stage":"align","done":2,"total":8,"identity":"/w","group":1,"groups":1}\n'
  local fuse = '{"stage":"fuse","done":null,"total":null,"identity":"/w","group":1,"groups":1,"later":true}\n'
  eq(H.progress(write(p, first .. fuse .. '{"stage":"seal","done":3')),
    { stage = "fuse", group = 1, groups = 1 })
  eq(H.progress(write(p, first)), { stage = "align", done = 2, total = 8, group = 1, groups = 1 })
  eq(H.progress(write(p, first .. '{"done":1}\n')), { stage = "align", done = 2, total = 8, group = 1, groups = 1 },
    "a record without a stage is skipped")
  for _, content in ipairs({ "", '{"stage":"fuse"' }) do
    local got, msg = H.progress(write(p, content))
    eq(got, nil)
    eq(msg, "no progress yet")
  end
  local got, msg = H.progress(dir .. "/absent")
  eq(got, nil)
  eq(msg, "no progress yet")
end)

local function stack_case(name, exit, status_text, stderr_text)
  local dir = folder(name)
  if status_text then write(dir .. "/status.ndjson", status_text) end
  if stderr_text then write(dir .. "/stack.stderr", stderr_text) end
  return H.stack_verdict(exit, dir)
end

case("stack_verdict: exit 0 with a completed record is success naming its outputs", function()
  local v = stack_case("ok", 0, (record("completed", { "/w/stack.ffp" }):gsub("}\n$", ',"extra":{"x":1}}\n')))
  eq(v, { kind = "success", paths = { "/w/stack.ffp" } })
  v = stack_case("ok-truncated-tail", 0, record("completed", { "/w/stack.ffp" }) .. '{"identity":"/w","comm')
  eq(v.kind, "success")
  eq(v.paths, { "/w/stack.ffp" })
end)

case("stack_verdict: exit 130 or a cancelled record is cancelled", function()
  eq(stack_case("cancel-record", 130, record("cancelled", {})).kind, "cancelled")
  eq(stack_case("cancel-no-record", 130, nil).kind, "cancelled")
  eq(stack_case("cancel-exit0", 0, record("cancelled", {})).kind, "cancelled")
  eq(stack_case("cancel-paths", 130, record("cancelled", {})).paths, {})
end)

case("stack_verdict: exit 1 is refused with the record's error, else the stderr error line", function()
  local v = stack_case("fail-record", 1, record("failed", {}, "no usable frames"), "error: other\n")
  eq(v, { kind = "refused", paths = {}, message = "no usable frames" })
  v = stack_case("fail-stderr", 1, nil, "note: x\nerror: first\nwarning: y\nerror: the real one\nERROR noise\n")
  eq(v, { kind = "refused", paths = {}, message = "the real one" })
  v = stack_case("fail-nothing", 1, nil, nil)
  eq(v.kind, "refused")
  contains(v.message, "no error text")
end)

case("stack_verdict boundary: every unreadable or unexpected outcome is refused with its cause", function()
  local done = record("completed", { "/w/stack.ffp" })
  local rows = {
    { "missing binary 127", 127, nil, "not found" },
    { "missing binary 9009", 9009, nil, "not found" },
    { "undocumented exit", 7, done, "7" },
    { "unknown exit", nil, done, "exit status" },
    { "exit 0 without a file", 0, nil, "status" },
    { "exit 0 empty file", 0, "", "status" },
    { "exit 0 only a truncated record", 0, record("completed", { "/w/x" }):sub(1, 40), "status" },
    { "exit 0 completed without outputs", 0, record("completed", {}), "no output" },
    { "exit 0 dry-run record", 0, record("dry-run", { "/w/x" }), "dry-run" },
    { "exit 0 failed record", 0, record("failed", {}, "late"), "failed" },
  }
  for _, row in ipairs(rows) do
    local v = stack_case(row[1]:gsub("%W", "-"), row[2], row[3])
    eq(v.kind, "refused", row[1])
    eq(v.paths, {}, row[1] .. " paths")
    contains(v.message, row[4], row[1])
  end
end)

case("verdicts never raise on input of the wrong type", function()
  for _, v in ipairs({ H.stack_verdict(0, nil), H.stack_verdict({}, 5), H.export_verdict(0, nil, nil),
    H.export_verdict(1, {}, 7), H.editor_verdict(0, nil, nil, nil), H.editor_verdict(0, { 1 }, { {} }, {}) }) do
    eq(v.kind, "refused")
    assert(type(v.message) == "string" and v.message ~= "", "a refusal names its cause")
  end
  local got, msg = H.progress(nil)
  eq(got, nil)
  eq(msg, "no progress yet")
  got, msg = H.last_record({})
  eq(got, nil)
  contains(msg, "path")
end)

case("export_verdict: exit 0 needs the output file, exit 1 carries the stderr error", function()
  local dir = folder("export")
  local out = write(dir .. "/out.tif", "II*\0")
  eq(H.export_verdict(0, out, dir .. "/export.stderr"), { kind = "success", paths = { out } })
  local v = H.export_verdict(0, dir .. "/gone.tif", dir .. "/export.stderr")
  eq(v.kind, "refused")
  contains(v.message, "gone.tif")
  write(dir .. "/export.stderr", "2026 ERROR noise\nerror: /w/x.ffp: No such file or directory (os error 2)\n")
  eq(H.export_verdict(1, out, dir .. "/export.stderr"),
    { kind = "refused", paths = {}, message = "/w/x.ffp: No such file or directory (os error 2)" })
  contains(H.export_verdict(127, out, dir .. "/export.stderr").message, "not found")
  contains(H.export_verdict(7, out, dir .. "/export.stderr").message, "7")
  contains(H.export_verdict(nil, out, dir .. "/export.stderr").message, "exit status")
end)

case("editor_verdict: exits 1 and 2 refuse, anything else reads the result folder", function()
  local dir = folder("editor")
  local before = { "/r/a.tif" }
  local after = { "/r/a.tif", "/r/b.tif", "/r/b.tif.partial", "/r/c.ffp", "/r/d.dng" }
  local stderr = write(dir .. "/gui.stderr", "info\nerror: cannot use /r\n")
  eq(H.editor_verdict(0, before, after, stderr), { kind = "success", paths = { "/r/b.tif", "/r/d.dng" } })
  eq(H.editor_verdict(0, before, { "/r/a.tif", "/r/x.partial", "/r/p.ffp" }, stderr),
    { kind = "cancelled", paths = {} })
  eq(H.editor_verdict(2, before, after, stderr), { kind = "refused", paths = {}, message = "cannot use /r" })
  eq(H.editor_verdict(1, before, after, stderr).message, "cannot use /r")
  eq(H.editor_verdict(2, before, after, dir .. "/absent").kind, "refused")
  contains(H.editor_verdict(2, before, after, dir .. "/absent").message, "exit 2")
  for _, code in ipairs({ 3, 7 }) do
    local ok = H.editor_verdict(code, before, after, stderr)
    eq(ok.kind, "success", "exit " .. code)
    eq(ok.paths, { "/r/b.tif", "/r/d.dng" })
    contains(ok.message, "exit " .. code)
    local none = H.editor_verdict(code, before, before, stderr)
    eq(none.kind, "cancelled", "exit " .. code .. " without files")
    contains(none.message, "exit " .. code)
  end
  contains(H.editor_verdict(127, before, after, stderr).message, "not found")
  eq(H.editor_verdict(127, before, after, stderr).kind, "refused")
end)

case("editor_result_name: a single default-named export takes the headless result name", function()
  eq(H.editor_result_name({ "/w/results/frames.tif" }, "/lib/IMG_0001.CR3"), "IMG_0001-stacked.tif")
  eq(H.editor_result_name({ "C:\\w\\results\\frames.png" }, "D:\\shoot\\IMG_0001.CR3"), "IMG_0001-stacked.png")
  eq(H.editor_result_name({ "/w/results/frames.tif" }, "00.tif"), "00-stacked.tif")
  eq(H.editor_result_name({ "/w/results/frames-depth-map.tif" }, "/lib/IMG_0001.CR3"), "IMG_0001-stacked.tif")
  eq(H.editor_result_name({ "C:\\w\\results\\frames-laplacian.png" }, "IMG_0001.CR3"), "IMG_0001-stacked.png")
  for _, paths in ipairs({ { "/r/Frames.tif" }, { "/r/mine.tif" }, { "/r/frames" }, { "/r/frames." },
    { "/r/frames.tif", "/r/frames.png" }, { "/r/Frames-laplacian.tif" }, { "/r/frames-.tif" },
    { "/r/frames-depth-map.tif", "/r/frames.png" }, {} }) do
    eq(H.editor_result_name(paths, "/lib/IMG_0001.CR3"), nil, table.concat(paths, ","))
  end
  eq(H.editor_result_name({ "/r/frames.tif" }, ".hidden"), nil, "no stem")
  eq(H.editor_result_name({ "/r/frames.tif" }, nil), nil, "no first source")
  eq(H.editor_result_name(nil, "/lib/a.tif"), nil)
  eq(H.editor_result_name(5, "/lib/a.tif"), nil)
  eq(H.editor_result_name({ 5 }, "/lib/a.tif"), nil)
  eq(H.editor_result_name({ "/r/frames.tif" }, 5), nil)
end)

group_done("readers and verdicts")

-- selection sizes ---------------------------------------------------------

local function img(name, w, h) return { name = name, width = w, height = h } end

case("size_problem: equal sizes pass, odd images are named with their size and the shared size", function()
  local same = { img("a.tif", 512, 340), img("b.tif", 512, 340), img("c.tif", 512, 340),
    img("d.tif", 512, 340), img("e.tif", 512, 340) }
  eq(H.size_problem(same), nil)
  local one = { same[1], same[2], img("odd.tif", 365, 364), same[3], same[4], same[5] }
  eq(H.size_problem(one),
    "The selected images must all have one size. Most are 512x340, but odd.tif is 365x364. Deselect it and try again.")
  local two = { same[1], same[2], img("odd.tif", 365, 364), same[3], img("turned.tif", 340, 512), same[4] }
  local msg = H.size_problem(two)
  contains(msg, "Most are 512x340")
  contains(msg, "odd.tif is 365x364; turned.tif is 340x512")
  contains(msg, "Deselect them")
end)

case("size_problem: an earlier result is called so and a tie names every image", function()
  local hint = "the result of an earlier FocusForge run"
  local msg = H.size_problem({ img("00-stacked.tif", 365, 364), img("00-stacked-2.tif", 300, 300),
    img("stacked.tif", 200, 200), img("a.tif", 512, 512), img("b.tif", 512, 512), img("c.tif", 512, 512),
    img("d.tif", 512, 512) })
  contains(msg, "00-stacked.tif is 365x364 (" .. hint .. ")")
  contains(msg, "00-stacked-2.tif is 300x300 (" .. hint .. ")")
  contains(msg, "; stacked.tif is 200x200. Deselect them")
  eq(select(2, msg:gsub(hint, "")), 2)
  eq(msg:find("a.tif", 1, true), nil)
  local tie = H.size_problem({ img("a.tif", 512, 340), img("b.tif", 340, 512), img("c.tif", 512, 340),
    img("d.tif", 340, 512) })
  eq(tie, "The selected images must all have one size, but no size is shared by most of them: "
    .. "a.tif is 512x340; b.tif is 340x512; c.tif is 512x340; d.tif is 340x512. "
    .. "Keep only images of one size and try again.")
end)

case("size_problem boundary: unknown sizes are skipped and it never raises", function()
  local nan = math.huge - math.huge
  local bad = { img("m.tif", nil, 5), img("z.tif", 0, 5), img("n.tif", -1, 5), img("s.tif", "512", 5),
    img("nan.tif", nan, 5), img("inf.tif", 5, math.huge), img("f.tif", 512.5, 5), img("h.tif", 5, nil),
    img("hz.tif", 5, 0) }
  eq(H.size_problem(bad), nil)
  local with_bad = { img("a.tif", 512, 340), img("b.tif", 512, 340), img("c.tif", 512, 340) }
  for _, b in ipairs(bad) do with_bad[#with_bad + 1] = b end
  eq(H.size_problem(with_bad), nil)
  eq(H.size_problem({ img("a.tif", 512, 340) }), nil)
  eq(H.size_problem({ img("a.tif", 512, 340), img("b.tif", 0, 0) }), nil)
  eq(H.size_problem(nil), nil)
  eq(H.size_problem({}), nil)
  eq(H.size_problem({ 5 }), nil)
  local anon = H.size_problem({ { name = {}, width = 1, height = 1 }, { width = 2, height = 2 } })
  eq(type(anon), "string")
end)

group_done("selection sizes")

-- the real focusforge-cli on fixtures/mantis-64, through sh -------------------

local function pwd()
  local p = assert(io.popen("pwd"))
  local dir = p:read("*l")
  p:close()
  return dir
end

local function absolute(path)
  return path:sub(1, 1) == "/" and path or (pwd() .. "/" .. path)
end

local function read_all(path)
  local f = assert(io.open(path, "rb"))
  local text = f:read("*a")
  f:close()
  return text
end

-- Runs argv in `work` the way a host does (command string through sh) and
-- returns the decoded exit code. stdout goes to `stdout_file`, default nowhere.
local function run(work, argv, stderr_file, stdout_file)
  local cmd = assert(H.command("posix", work, argv, stderr_file))
  cmd = cmd .. " >" .. H.quote_posix(stdout_file or "/dev/null")
  return H.exit_code("posix", os.execute(cmd))
end

local function count_lines(path)
  local n = 0
  for _ in read_all(path):gmatch("[^\n]+\n") do n = n + 1 end
  return n
end

if package.config:sub(1, 1) == "\\" then
  print("skip end-to-end cases: they run through sh")
  os.exit(failures == 0 and 0 or 1)
end

local CLI = absolute(cli)
local WORK_E2E = absolute(scratch) .. "/it's a \"dir\""
local NAMES = { "a b\"c'd\\e.tif", "f%g&h^i$.tif", "\195\169\tj.tif" }
local SOURCES = { "00.tif", "01.tif", "02.tif" }

local function fresh_work(work)
  os.execute("rm -rf " .. H.quote_posix(work))
  os.execute("mkdir -p " .. H.quote_posix(work .. "/frames"))
end

local function copy_frames(work)
  for i, name in ipairs(NAMES) do
    write(work .. "/frames/" .. name, read_all("fixtures/mantis-64/frames/" .. SOURCES[i]))
  end
end

case("dry-run accepts the groups file as one group of every listed frame", function()
  fresh_work(WORK_E2E)
  copy_frames(WORK_E2E)
  local p = H.paths(WORK_E2E)
  eq(H.write_groups(WORK_E2E, NAMES), p.groups)
  local argv = H.stack_argv({ cli = CLI, work = WORK_E2E, extra = { "--dry-run", "--json", "--no-align", "--cpu" } })
  eq(run(WORK_E2E, argv, p.stack_stderr, WORK_E2E .. "/dry.stdout"), 0, "exit of the dry run")
  local rec = H.last_record(p.status)
  eq(rec.outcome, "dry-run")
  eq(count_lines(p.status), 1, "status records")
  assert(read_all(WORK_E2E .. "/dry.stdout"):find('"frame_count"%s*:%s*3[^%d]'), "frame_count 3 in the report")
end)

case("stack then export through sh: success verdicts name the project and the TIFF", function()
  local p = H.paths(WORK_E2E)
  os.remove(p.status)
  local extra = { "--no-align", "--cpu" }
  local argv = H.stack_argv({ cli = CLI, work = WORK_E2E, extra = extra })
  eq(run(WORK_E2E, argv, p.stack_stderr), 0, "exit of stack")
  eq(H.stack_verdict(0, WORK_E2E), { kind = "success", paths = { p.project } })
  assert(io.open(p.project, "rb"), "the project beside its frames")
  local progress = H.progress(p.progress)
  assert(progress and type(progress.stage) == "string", "the run's progress file has a record")
  eq(progress.groups, 1)
  local out = WORK_E2E .. "/out put.tif"
  eq(run(WORK_E2E, H.export_argv({ cli = CLI, project = p.project, output = out }), p.export_stderr), 0,
    "exit of export")
  eq(H.export_verdict(0, out, p.export_stderr), { kind = "success", paths = { out } })
  local head = read_all(out):sub(1, 2)
  assert(head == "II" or head == "MM", "the export is a TIFF")
end)

case("export of a missing project is refused with the CLI's own error text", function()
  local p = H.paths(WORK_E2E)
  local out = WORK_E2E .. "/never.tif"
  local argv = H.export_argv({ cli = CLI, project = WORK_E2E .. "/missing.ffp", output = out })
  local exit = run(WORK_E2E, argv, p.export_stderr)
  eq(exit, 1)
  local v = H.export_verdict(exit, out, p.export_stderr)
  eq(v.kind, "refused")
  contains(v.message, "missing.ffp")
  contains(read_all(p.export_stderr), "error: " .. v.message)
end)

case("a missing binary exits 127 and is refused as not found", function()
  local work = absolute(scratch) .. "/missing binary"
  fresh_work(work)
  local argv = H.stack_argv({ cli = work .. "/no such cli", work = work })
  local exit = run(work, argv, H.paths(work).stack_stderr)
  eq(exit, 127)
  local v = H.stack_verdict(exit, work)
  eq(v.kind, "refused")
  contains(v.message, "not found")
end)

group_done("end to end")

os.exit(failures == 0 and 0 or 1)
