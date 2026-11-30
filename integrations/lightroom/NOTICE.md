# Notice for developers of the Lightroom Classic plug-in

This plug-in is GPL-3.0-or-later and independent of Adobe. It was written from Adobe's public SDK documentation and contains no Adobe code: no SDK files, no sample code or sample text, no Lua compiler, no Adobe images. Keep it that way.

- Do not copy or adapt SDK sample plug-ins or SDK text into this folder. API module names and manifest keys fixed by the API are fine.
- Do not add SDK files or Adobe's `luac` to the repository. Checks use the distribution's Lua.
- Keep Adobe product names out of the plug-in's name, identifier and icon. "Lightroom Classic" may appear in text to say which program the plug-in works with.
- Adobe's Developer Terms of Use (version of 2024-06-18, section 6.6) forbid combining the SDK with other software only where that would force Adobe's software to be disclosed, licensed for derivative works or given away. A GPL licence on our own files does not. Re-read the current terms before changing this folder's licence or what it ships.
- The terms also let Adobe restrict unapproved distribution and end a developer's rights at any time (sections 5.1, 5.2, 14.2). Adobe may therefore ask for this plug-in to be withdrawn from public distribution.

This is a plain-language note, not legal advice.
