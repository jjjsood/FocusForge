-- SPDX-License-Identifier: GPL-3.0-or-later
return {
  LrSdkVersion = 6.0,
  LrSdkMinimumVersion = 3.0,

  LrToolkitIdentifier = 'org.focusforge.lightroom',
  LrPluginName = 'FocusForge',

  LrPluginInfoProvider = 'PluginInfoProvider.lua',

  LrExportServiceProvider = {
    title = 'FocusForge',
    file = 'ExportServiceProvider.lua',
  },

  LrExportMenuItems = {
    { title = 'Stack with FocusForge', file = 'StackMenuItem.lua', enabledWhen = 'photosSelected' },
    { title = 'Edit in FocusForge', file = 'EditorMenuItem.lua', enabledWhen = 'photosSelected' },
  },
}
