-- SPDX-License-Identifier: GPL-3.0-or-later
-- Plug-in Manager section: where FocusForge is installed and how results are handed back.

local LrDialogs = import 'LrDialogs'
local LrPrefs = import 'LrPrefs'
local LrView = import 'LrView'

local function prefs() return LrPrefs.prefsForPlugin() end

return {
  startDialog = function()
    local p = prefs()
    p.handoffFormat = p.handoffFormat or "tiff"
    p.resultPlacement = p.resultPlacement or "sources"
  end,

  sectionsForTopOfDialog = function(f)
    local function bind(key) return LrView.bind({ key = key, object = prefs() }) end
    return {
      {
        title = "FocusForge",
        f:column {
          f:row {
            f:static_text { title = "Application location:" },
            f:edit_field { value = bind("location"), width_in_chars = 40 },
            f:push_button {
              title = "Browse...",
              action = function()
                local chosen = LrDialogs.runOpenPanel({
                  title = "FocusForge application", canChooseFiles = true, canChooseDirectories = true,
                  allowsMultipleSelection = false,
                })
                if chosen and chosen[1] then prefs().location = chosen[1] end
              end,
            },
          },
          f:row {
            f:static_text { title = "Working folder:" },
            f:edit_field { value = bind("workFolder"), width_in_chars = 40 },
            f:push_button {
              title = "Browse...",
              action = function()
                local chosen = LrDialogs.runOpenPanel({
                  title = "FocusForge working folder", canChooseFiles = false, canChooseDirectories = true,
                  allowsMultipleSelection = false,
                })
                if chosen and chosen[1] then prefs().workFolder = chosen[1] end
              end,
            },
          },
          f:row {
            f:static_text { title = "Hand over:" },
            f:popup_menu {
              value = bind("handoffFormat"),
              items = {
                { title = "Rendered 16-bit TIFF files", value = "tiff" },
                { title = "The original files", value = "original" },
              },
            },
          },
          f:row {
            f:static_text { title = "Add the result:" },
            f:popup_menu {
              value = bind("resultPlacement"),
              items = {
                { title = "Beside the source photos, stacked with the first", value = "sources" },
                { title = "In the FocusForge working folder, not stacked", value = "work" },
              },
            },
          },
        },
      },
    }
  end,
}
