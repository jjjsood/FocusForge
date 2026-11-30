-- SPDX-License-Identifier: GPL-3.0-or-later
-- Checks the rules a Lua file keeps to run unchanged on Lua 5.1 (an embedded
-- host) and Lua 5.4 (darktable). A fallback pair such as
-- `table.unpack or unpack` only works when each version finds one of the two,
-- so the file passes under both interpreters only if it keeps to the subset.
-- Raises an error on the first rule that fails; prints the interpreter version.

local unpack = table.unpack or unpack
local load_chunk = loadstring or load

local function check(name, ok)
  if not ok then error("subset rule broken: " .. name, 2) end
end

-- 5.1 has `unpack`, 5.2+ `table.unpack`.
check("unpack", select("#", unpack({ 1, 2, 3 })) == 3)

-- 5.1 compiles strings with `loadstring`; 5.4 has only `load` (5.1's `load` reads a function).
check("load of a string", load_chunk("return 1 + 1")() == 2)

-- No integer subtype: `/` is float division, so a whole number is formatted with
-- %d after math.floor, never through tostring (5.4 prints 5.0 for 10 / 2).
check("float division", 7 / 2 == 3.5)
check("integer text", string.format("%d", math.floor(7 / 2)) == "3")
check("modulo", 7 % 4 == 3)

-- `//` and the bit operators do not parse in 5.1: arithmetic stands in.
check("exit status from a wait status", math.floor(33280 / 256) == 130 and 33280 % 256 == 0)

-- `math.pow` is gone in 5.4 (without compat), `^` exists everywhere.
check("power", 2 ^ 10 == 1024)

-- `goto` is a keyword in 5.4 and an ordinary identifier in 5.1: never use it either way.
local goto_parses = load_chunk("local goto = 1") ~= nil

-- `utf8` and `setfenv` exist in one version each; the shared code touches neither.
check("utf8 and setfenv are exclusive", (utf8 == nil) ~= (setfenv == nil))

-- os.execute reports 768 (5.1) or nil, "exit", 3 (5.4) for `exit 3`: one decoder for both.
local function exit_code(first, how, code)
  if type(first) == "number" then return math.floor(first / 256) end
  return how == "exit" and code or nil
end
check("os.execute status decoded", exit_code(os.execute("exit 3")) == 3)

print(_VERSION, "goto_is_keyword=" .. tostring(not goto_parses),
  "unpack=" .. (table.unpack and "table.unpack" or "unpack"),
  "load=" .. (loadstring and "loadstring" or "load"))
