-- SPDX-License-Identifier: GPL-3.0-or-later
-- Export service: renders the selection as FocusForge input, whatever preset is saved.

local LrView = import 'LrView'

local FH = require 'FocusForgeHandoff'

return {
  hideSections = {
    "exportLocation", "fileNaming", "fileSettings", "imageSettings", "outputSharpening", "watermarking", "video",
  },
  allowFileFormats = { "TIFF", "ORIGINAL" },
  allowColorSpaces = { "ProPhotoRGB" },
  exportPresetFields = { { key = "focusforgeMode", default = "stack" } },

  sectionsForTopOfDialog = function(f)
    return {
      {
        title = "FocusForge",
        f:row {
          f:static_text { title = "Hand over to:" },
          f:popup_menu {
            value = LrView.bind("focusforgeMode"),
            items = {
              { title = "Stack automatically and add the result", value = "stack" },
              { title = "Open the FocusForge editor", value = "editor" },
            },
          },
        },
      },
    }
  end,

  updateExportSettings = function(exportSettings) FH.force_settings(exportSettings) end,

  processRenderedPhotos = function(_, exportContext) FH.process(exportContext) end,
}
