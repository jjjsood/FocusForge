# Diagnostics and crash reports

FocusForge keeps a record of what it does, and if it ever crashes, it keeps
evidence of that too. All of it stays on your own computer: nothing is sent
anywhere, ever. When you ask someone for help, for example in a bug report,
you pack that record into one ZIP file, the
[support file](../glossary.md#diagnostics-bundle), and attach it
yourself.

## What FocusForge keeps

- **The log**, `focusforge.jsonl`: what FocusForge did, including every
  warning. Old logs are removed so it stays small.
- **Crash reports**: what happened when FocusForge closed unexpectedly. Some
  crashes also leave a memory dump, a copy of what was in the program's memory
  at that moment.

They are in the **Log folder** and **Crash report folder** shown under
[Storage](settings-window.md#storage).

## After a crash

The next time you start the window after a crash, the notification
**Last session crashed** reads "FocusForge stopped unexpectedly last time." It
has two buttons (see [Notifications](batch-runs.md#notifications)):

- **Mark as seen** marks the crash as dealt with, so the notice does not come
  back.
- **Diagnostics** does the same and opens the settings window on the
  **Diagnostics** section, ready to make a support file.

Reading or closing the notice marks nothing: it comes back at the next start.
If the crash folder cannot be read, the notice is titled
**Crash reports unavailable**; you can still make a support file.

`focusforge-cli` prints a one-line reminder before doing anything else
instead, for example:

```
1 earlier run crashed -- run focusforge-cli diagnostics to package the evidence
```

## Make a support file

1. Click **Settings** (the gear at the bottom of the icon bar on the left
   edge of the window), then **Diagnostics**.
2. Wait until the file list has filled in ("Collecting…" while it does).
3. Leave **Include crash memory dumps** off unless the person helping you asks
   for them.
4. Check the **Save to** path. Type another one if you like, for example on
   your desktop.
5. Click **Create support file**. The button reads **Writing…** while the file
   is written.
6. When the line under **Save to** reads "Saved.", attach the ZIP file to your
   bug report or e-mail.

![The Diagnostics section of the settings window: a list of the files that go into the support file with their sizes, the Include crash memory dumps switch off, the Save to path ending in a dated ZIP name, and the Create support file button](../assets/manual/settings-window/settings-diagnostics.png)

*The Diagnostics section once the file list has been gathered.*

**Save to** proposes a new name with the date and time, such as
`focusforge-diagnostics-20261104T093015Z.zip`. If the path already exists, the
line under it reads "Replaces the existing file." and the button becomes
**Replace**: click it, or change the path to keep the old file.

![The Diagnostics section with a Save to path that already exists, the amber line "Replaces the existing file." and the button Replace](../assets/manual/settings-window/settings-bundle-overwrite.png)

*A path that already exists: the button changes to **Replace**.*

If it reads "Couldn't save the support file.", the path cannot be written (a
folder you may not write to, a full disk, a path without a file name). Choose
another path and click **Create support file** again.

Creating a support file marks the crashes it contains as dealt with.

## What the support file holds

The list in the section shows exactly what goes in:

| Entry | What it holds |
| --- | --- |
| `adapter.json` | your graphics card |
| `configuration.json` | the settings in use and where each came from |
| `system.json` | operating system, processor and memory |
| `version.json` | the FocusForge version and any files left out |
| `logs/…` | the logs |
| `crashes/…` | crash reports, if there are any |

No image data is ever included. In every text file your home folder's path is
replaced by `[home]` and your user name by `[user]`.

### Crash memory dumps

A memory dump can hold file names and fragments of whatever FocusForge was
working on, and it cannot be cleaned of them. That is why dumps are left out
unless you switch **Include crash memory dumps** on. The list then marks each
one "· private data", and a note reads "May contain private data."

![The Diagnostics section with the Include crash memory dumps switch on: the file list marks a crash file "· private data" and the note "May contain private data." stands under the switch](../assets/manual/settings-window/settings-minidumps.png)

*With the switch on, every memory dump is marked "private data".*

## From the command line

`focusforge-cli diagnostics` makes the same file without the window:

```
focusforge-cli diagnostics [-o out.zip] [--include-minidumps] [--force]
```

See the [command-line reference](../reference/cli.md#diagnostics).
