# FocusForge for Python

Focus stacking from a script or a notebook: folders, files and NumPy arrays in,
the stacked image and its Z-Map out. The package brings the FocusForge
command-line program with it.

```bash
pip install focusforge
```

```python
import focusforge as ff

result = ff.stack("frames/")
result          # in a notebook: shows a preview
result.image    # the stacked image as a NumPy array
```

It needs Python 3.10 or newer. There are wheels for Linux x86_64 (glibc 2.28 or
newer), macOS arm64 and Windows x86_64.

- [Manual](https://jjjsood.github.io/FocusForge/)
- [Source code and desktop application](https://github.com/jjjsood/FocusForge)

FocusForge is free software under the GNU General Public License, version 3.
