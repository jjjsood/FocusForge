# Projects, notifications and quitting

FocusForge keeps every [stack](../glossary.md#stack) you open as a [project](../glossary.md#project)
in a tab of its own, so you can work on several at once. This chapter shows
how to keep track of them in the **Projects** overview, what happens when you
open a folder that holds several stacks, how to merge two projects, how to
fuse several projects one after another, what the cards of a failed or cancelled run mean, where the
window keeps its messages, and what it asks before you close a project or quit
with unsaved work.

## The Projects overview

The overview lists every open project as a card and holds the file actions:
new, open, save and close.

![The Projects overview with two cards: a saved project "mantis-512-fused" with one checkpoint, and an unsaved folder "frames" marked manual, Unsaved and Current. The rail on the left lists New project, Open project…, Save project and Close project, and under Recent one entry.](../assets/manual/projects/overview.png)

*The Projects overview: one card per open project, the file actions and the recent list on the left.*

### Open and close the overview

1. Click **Projects**, the square-grid button at the left end of the tab strip.
   The overview covers everything below the tab strip.
2. To close it, click **Projects** again or press Escape. The header shows
   "Esc closes".

While the overview is open, the toolbar, the canvas and the dock are hidden
behind it. The tab strip stays usable: you can still select or close a tab.
The overview does not open while a dialog, such as the
**Keep this fused result?** question, is waiting for an answer.

### Read a project card

Each card shows a picture of the project, its name, a second line with the
number of frames and [checkpoints](../glossary.md#checkpoint), for example
"8 frames · 1 checkpoint" or "8 frames · no checkpoint yet", and a third line
with the time the frames were shot. While the project is fusing, the second
line names the stage instead, such as "8 frames · aligning, 6 of 8", and a thin
progress bar runs along the bottom of the picture.

The third line shows the first and last capture time ("10:00:00 – 10:02:30"),
a single time when both are the same, and the dates too when the frames run
over two days. It is empty when the frames record no capture time.

A project opened from a folder also shows the kind of capture beside its name,
for example **focus bracket 1-15**, where the numbers are the camera's own shot
numbers. The other kinds are **burst**, **Pro Capture**, **exposure bracket**,
**in-camera stacked**, **singles** and **manual** (no camera sequence
recorded). A warning mark beside the kind means FocusForge is
[unsure](open-and-fuse.md#how-sure-focusforge-is) about this stack. The kind is
shown only while the project holds exactly the frames FocusForge proposed: add
or remove a frame, or merge another project into it, and it goes. Projects
opened from files you picked, with **Open as one project** or from a project
file have none.

Two more labels can appear:

| Label | Meaning |
|---|---|
| **Unsaved** | The project has no project file yet, or holds work that is not in its file: a checkpoint, brush strokes or a deletion you have not saved. A folder you have just opened always carries it. The tab shows the same label. |
| **Current** | This is the project of the selected tab. |

Above the cards, the heading reads "Open projects", followed by the number
of cards. Once a folder could not be opened as a project at all (see
[Cards that need attention](#cards-that-need-attention)), the heading reads
"Projects", and a note at its right end counts the folders that failed, for
example "1 did not open".

### Switch to another project

Click a project's card. FocusForge selects its tab and closes the overview.
Clicking a tab in the tab strip does the same without the overview.

### Close a project from its card

Rest the pointer on a card: a close button (**Close**, an ×) appears at its
top-right corner. Click it to close that project. **Close project** in the
rail closes the current project the same way. The overview stays open, so you
can close several projects in a row.

A project that would lose work asks first, with the question described in
[Close a project](#close-a-project); anything else closes at once. When the
last project is closed, the overview reads "No projects open", and the window
behind it shows "No project open" with an **Open…** button.

### New, open, save and close

The rail on the left of the overview holds four file actions. Their shortcuts
work anywhere in the window, also while the overview is closed:

| Action | Shortcut | What it does |
|---|---|---|
| **New project** | Ctrl+N | Asks for a folder of frames and opens it as a new project. A folder that holds several stacks asks how to split it first. |
| **Open project…** | Ctrl+O | Asks for a saved project file (`.ffp`) and opens it in a new tab. |
| **Save project** | Ctrl+S | Saves the current project. Dimmed while the current project has nothing to write. See [Saving a project](history.md#saving-a-project) for where a first save goes. |
| **Close project** | Ctrl+W | Closes the current project, asking first if it would lose work. |

These four shortcuts are fixed: they are not part of the keyboard shortcuts you
can change in the settings window (see
[Default shortcuts](settings-window.md#default-shortcuts)), and they do nothing while a question or the
settings window is open.

### Reopen a recent project

Under **Recent**, the rail lists the last five projects you saved or opened
from a project file, newest first. Each row shows the project's name, when you
last used it ("Today", "Yesterday" or a date such as "21 Aug") and its
folder. Click a row to open that project, or to switch to its tab if it is
already open; the overview closes. The list is kept between sessions.

## Cards that need attention

A card that could not do its job shows a coloured headline, a short reason and,
where there is something to do, a button.

![Three cards that need attention: "Stacking failed" with "Failed while aligning", the error and a Run again button, "Frames missing" with a Find frames… button, and "Not a project" for a subfolder named notes, beside an ordinary project card.](../assets/manual/projects/failure-cards.png)

*A failed run, a project whose frames moved, and a subfolder that holds no stack.*

| Headline | Second line on the card | What happened | Button |
|---|---|---|---|
| Stacking failed | Failed while aligning (or the stage it failed in) | The last fuse of this project failed. The card shows the error. | **Run again** |
| Cancelled | Stopped while fusing (or the stage you stopped in) | You cancelled the fuse: "Nothing was saved." | **Run again** |
| Frames missing | none | The saved project cannot find its frames: "3 of 3 frames are missing." | **Find frames…** |
| Not a project | none | A folder that holds no stack, such as a subfolder with notes in it: "No stack images in this folder." | none |

"Stacking failed", "Cancelled" and "Frames missing" belong to an open project:
the card still switches to its tab when you click it. A "Not a project" card
has no project behind it; clicking it does nothing, and it disappears once the
same folder opens successfully.

**Find frames…** asks for the folder where the frames are now and checks
that they are the same frames before the project uses them; see
[Find frames…](open-and-fuse.md#find-frames) in *Opening and fusing in detail*.

### Run a stack again

**Run again** on a "Stacking failed" or "Cancelled" card starts that project's
fuse again, from the beginning, with the frames and settings of the run that
stopped. It does not continue where the earlier run stopped, but alignment already worked out for the same frames is reused, so the second
run is often quicker. When it finishes, the usual **Keep this fused result?**
question appears.

- **Run again** does nothing while any fuse is running, in this project or
  another one. Wait for that run to end, or cancel it, then click again.
- If the project holds brush strokes that are not in a checkpoint yet, the
  window first asks "Save your edits first?" with **Save and fuse** and
  **Fuse anyway**, because a new fuse would lose them (see
  [Fusing again](history.md#fusing-again-save-your-edits-first)).
- The card keeps its headline until a run of this project succeeds.

## Several stacks at once

### A folder with several stacks

When you open a folder that holds more than one stack, the window asks how to
split it, for example "This folder holds 2 stacks of 15 frames each." The
question and its answers are explained in
[A folder with several stacks](open-and-fuse.md#a-folder-with-several-stacks).

If you answer **Open as 2 projects** (the number follows your folder), each
stack opens as a project of its own: one tab and one card per stack. The
overview then opens by itself, so you can check the split. A line above the
cards reads, for example, "om-two-brackets-same-second holds 2 stacks, each
opened as its own project. Drag a card onto another to merge them.", and goes
when you close the overview. The same text is kept as a notification titled
"Opened as 2 projects". **Open as one project** keeps every frame in a single
project instead; it is not offered when the folder mixes RAW, JPEG or TIFF files.

![Two project cards, P5140001-5140015 marked Current and P5140016-5140030, each labelled focus bracket 1-15 and Unsaved, with the lines "15 frames · no checkpoint yet" and "10:00:00".](../assets/manual/projects/two-stacks.png)

*One folder, two focus brackets: each opens as its own project.*

You can also open several folders one after another. Each becomes a tab of its
own, and the last one you opened is the current one.

### Merge two projects

When two cards belong to one stack, drag one onto the other. Only fresh
stacks can be merged: projects without a result or edits. Excluding or
reordering frames keeps a stack fresh, so merge before you fuse.

1. Open the Projects overview.
2. Press on the card whose frames you want to move, drag it onto the card that
   should receive them (that card lights up) and let go. Both must be open
   projects.
3. The window asks "Merge these projects?" and names both, with their number of
   frames and capture times. Click **Merge**, or **Cancel** to leave everything
   as it is.

![The question "Merge these projects?" asking to merge "P5140016-5140030" (15 frames, 10:00:00) into "P5140001-5140015" (15 frames, 10:00:00), with the buttons Cancel and Merge.](../assets/manual/projects/merge-question.png)

*Merging the second focus bracket into the first.*

The project you dropped onto becomes the current tab, and the frames of the
dragged project are added to it, as with
[Add frames](images-panel.md#add-frames). The dragged project's tab closes once
its frames are in. Frames you had excluded in it stay behind (the files stay
where they are).

One more question can follow: "Replace 1 existing image?" (or a higher
number), when a frame being added is identical to one already there. Its
answers are explained in [Add frames](images-panel.md#add-frames), and
**Cancel** leaves both projects as they were. While a question is open, you
cannot drag another card.

Dropping a card on itself or on empty space does nothing. When a merge cannot
happen, a message titled "Cannot merge these projects" opens over the overview
and says why. Click **OK** to close it (the × at its top right and Escape do the
same). Nothing is added to the notification center.

| Message | Why |
|---|---|
| "P5140001-5140015" was already modified. Only fresh stacks can be merged. (it names the project) | One of the two has a checkpoint, saved or not, or a fused result still waiting for **Keep** or **Discard**. |
| "Adding images waits for the run to finish" | One of the two projects is fusing. |
| "Merging waits for the save to finish" | The dragged project is still being saved. |
| "Still checking the last images added" | Frames added a moment ago are still being read. |
| "Switch to Stacking to add images" | The window is not in Stacking mode. |
| "Cannot mix camera RAW and TIFF in one stack" (it names the kinds the two hold) | The two projects hold different kinds of file. |
| "No TIFF, JPEG or RAW images to add" | Every frame of the dragged project is excluded. |
| "Only open projects can be merged" | You dropped the card on a "Not a project" card. |

### Fuse several projects one after another

Only one fuse runs at a time. While one project is fusing, **Fuse stack** on
any other tab reads **Queued**: click it and that project waits in line, with
its place shown in the bottom bar ("Queued (2)"). The tab strip marks the
fusing tab with a small play triangle and a waiting tab with three dots. How
the line works, and how to take a project out of it, is explained in
[Fuse several stacks: the queue](open-and-fuse.md#fuse-several-stacks-the-queue).

Each project asks its own **Keep this fused result?** question when its fuse
ends, and only while its tab is selected, so you can let several projects fuse
one after another and answer the questions afterwards, in any order. Use the
overview to see which projects are done: a card that gained a checkpoint reads
"1 checkpoint" once you have kept its result.

### Stop a run: the Cancelled card

**Cancel** in the toolbar stops a running fuse (see
[Pause, resume and cancel](open-and-fuse.md#pause-resume-and-cancel)). Nothing is
written and the project stays as it was before the run. Its card in the
overview then reads "Cancelled", with the stage you stopped in and a
**Run again** button.

![A Cancelled card: "Stopped while fusing", "Nothing was saved." and a Run again button above the project name "frames", 8 frames, no checkpoint yet.](../assets/manual/projects/cancelled.png)

*A fuse cancelled while fusing. **Run again** starts it again.*

## Notifications

Anything the window has to tell you outside a dialog is kept as a
notification: a failed fuse ("Setup failed", "Alignment failed",
"Preparing failed", "Fusing failed", "Developing failed" or "Writing failed")
or a failed save ("Save failed"), a notice from a run such as
"Brightness not fully matched" for each frame whose brightness could not be fully
matched, "3 frames not aligned" when you keep a result with frames that could not
be aligned, "Some images were skipped" when an opened folder held something
else, "A frame could not be aligned" the first time a capture's live
preview cannot line up a frame (the Live stack tab marks each such frame in its
list), "Preview is slower now" when the graphics card stops
responding during a capture's live alignment, and the crash notice described
below. Notifications last for the
session; closing the window clears them.

### The bell and its number

The bell sits at the bottom of the narrow icon bar on the left edge of the
window, just above the **Settings** gear. A number on the bell counts the
notifications that arrived since you last opened the notification center; it
disappears once you open the center.

### Read the notification center

1. Click the bell (**Notifications**). The notification center slides in beside
   the icon bar and lists every notification of the session, newest first.
2. Click a row to select it. The selected row has a raised background and shows
   the full message; the other rows show only their title and context line.
3. To close the center, click the bell again, click the × at its top right
   (**Close notifications**), or press Escape.

Each row has an icon for its kind (information, warning, failure or crash), a
title, the time, and a line below the title saying where it came from
("Import", "Save" or "Startup"; nothing for a fuse), with the project and the
frame or file it concerns, for example "Startup · 1 crash report".

![The notification center with two rows: a selected "Alignment failed" row for the project open-rejected showing its full error message, and a "Some images were skipped" row from Import.](../assets/manual/notifications/center.png)

*The notification center, newest first, with the selected row showing its full message.*

Opening the center marks every notification as read. Reopening it keeps the
row you selected last. With no notifications yet, it reads "No notifications
yet".

You can also use the keyboard once you have clicked a row: Up and Down move the
selection, Return or Space shows or hides the selected row's message, and
Escape closes the center. The bell and the center work with no project open.

The center and the Projects overview do not show together: opening the
overview closes the center, and clicking the bell while the overview is open
closes the overview and opens the center.

### Pop-up messages

When a new notification arrives while the window is in front and neither the
center nor the overview is open, it also appears as a pop-up message at the top left
of the canvas, under the toolbar:

- Pop-up messages appear one at a time, oldest first. Each stays 6 seconds, a
  crash notice 10 seconds. Resting the pointer on one keeps it up.
- Click the pop-up message to open the center with that notification selected.
- Click the × (**Dismiss notification**) to close only the pop-up; the
  notification stays in the center and on the bell's number.

While the center or the overview is open, no pop-up message appears. What arrives
meanwhile is counted on the bell and is not shown as a pop-up later.

### The update notice

Once per start, in the background, FocusForge asks whether a newer release
exists (see [Updates](settings-window.md#updates)). A newer one adds a
notification titled "FocusForge `<version>` is available", marked "Startup",
whose message is the link to the download page. It also appears as a pop-up
message with the link **Open download page**:

![The pop-up message "FocusForge 0.4.0 is available" with an information icon, the link Open download page and a close icon](../assets/manual/notifications/update-notice.png)

*The update notice as a pop-up message.*

Click **Open download page** (or the pop-up) to open the release page in your
browser; the pop-up then closes and the notification stays in the center. The
notice appears at most once per start and never when the check finds nothing
newer, fails or is switched off.

### Banners while the window is in the background

When every FocusForge window is behind other applications, a new notification
appears once as a banner from your operating system instead of a pop-up message. The
banner carries only the title and a short context line; the full message stays
in the center. Moving between the main window and a detached image window does
not count as leaving, and no banner is shown while the Projects overview is
open. Dismissing a banner changes nothing in FocusForge.

On Linux the banners go through the desktop's notification service. They are
credited to FocusForge when `assets/focusforge.desktop` is installed as
`~/.local/share/applications/focusforge.desktop`. Without a notification
service there are no banners, and everything else works as usual.

### The crash notice

If FocusForge stopped unexpectedly last time and left a
[crash report](../glossary.md#crash-report), the next start adds a notification
titled "Last session crashed", with the context line
"Startup · 1 crash report". Select it to read the message and its two buttons.

![The crash notice selected in the notification center: "Last session crashed", "Startup · 1 crash report", the message "FocusForge stopped unexpectedly last time." and the buttons Mark as seen and Diagnostics.](../assets/manual/notifications/crash-notice.png)

*The crash notice. Reading it does not mark the report as dealt with; the two buttons do.*

| Button | What it does |
|---|---|
| **Mark as seen** | Marks the crash report as dealt with, so the notice does not come back at the next start. The row then reads "Seen" and the button is dimmed. |
| **Diagnostics** | Marks the report as seen the same way and opens the settings window on its Diagnostics section, where you can package a [support file](../glossary.md#diagnostics-bundle) to send with a bug report. See [After a crash](diagnostics.md#after-a-crash). |

Reading the notice, letting its pop-up run out or closing the center does not
mark it as seen. Until you do, the notice returns at every start.

If the report cannot be marked, the row says "Couldn't mark it as seen. Try again." If the folder with
the crash reports cannot be read at all, the notice is titled
"Crash reports unavailable", and **Diagnostics** still works.

## Close a project

You can close a project in four ways: the × on its tab, the × on its card in
the overview, **Close project** in the overview's rail, or Ctrl+W for the
current project.

A project that would lose nothing closes at once. That includes a folder you
opened but never fused (its frames stay where they are) and a project with
nothing changed since you last saved it.

A project with work that is not in a project file asks "Save this state
first?". The dialog names the project ("Closing frames") and what would be
lost, for example "1 unsaved checkpoint." or "2 unsaved brush strokes".

![The close question: "Save this state first?", "Closing frames", "1 unsaved checkpoint." and the buttons Cancel, Save and close, and Close anyway.](../assets/manual/close-and-quit/close-tab.png)

*Closing a fused project that has not been saved yet.*

| Button | What it does |
|---|---|
| **Cancel** | Keeps the project open with everything in it. |
| **Save and close** | Saves the project, asking where for a first save, then closes it. If you cancel the file dialog, the project stays open. |
| **Close anyway** | Closes the project. Everything that was not saved is gone. |

The × at the dialog's top-right corner (**Close dialog**) and the Escape key
do the same as **Cancel**. While the question is open, the rest of the window
does not respond.

## Quit FocusForge

Quit with the × (**Close**) at the right end of the tab strip, or the way your desktop
closes windows (for example Alt+F4). If no project would lose work, the window
closes at once.

Otherwise FocusForge asks "Quit without saving?" ("Quitting FocusForge") and
says how many projects would lose work, for example "2 projects have unsaved
work." A project counts when it holds an unsaved
checkpoint, brush strokes, an unsaved deletion, or a fused result still
waiting for your **Keep** or **Discard**.

![The quit question: "Quit without saving?", "Quitting FocusForge", "2 projects have unsaved work." and the buttons Cancel, Save all and quit, and Quit without saving.](../assets/manual/close-and-quit/quit-question.png)

*Quitting with two projects that hold unsaved work.*

| Button | What it does |
|---|---|
| **Cancel** | Keeps the window and every project open. |
| **Save all and quit** | Asks where to save each project that has never been saved, then saves every project with unsaved work in turn; a project opened from a file is saved back to that file. The window closes after the last save. If you cancel a file dialog or a save fails, quitting is called off and what was already saved stays saved. |
| **Quit without saving** | Closes the window. Everything that was not saved is lost. |

> **Warning:** **Quit without saving** cannot be undone. A fused result you
> have not kept and saved is gone, and so are unsaved brush strokes.

As with the close question, the corner × (**Close dialog**) and Escape act as
**Cancel**.

> **Tip:** Before a long break, open the Projects overview: every card that
> carries **Unsaved** after you have fused or retouched it holds work that
> only exists in memory. Save it with **Save project** (Ctrl+S).

## From the command line

`focusforge-cli stack` can fuse a whole folder of stacks in one go, with
presets, re-runs of single stacks, resuming and a review of the results. That
material is in the appendix:
[Batch runs from the command line](../reference/batch-runs.md).

### Presets

Bundling the algorithm and its parameter values into a TOML file for
`--preset`: see [Presets](../reference/batch-runs.md#presets).

### The stage cache

How alignment results are kept and reused between command-line runs: see
[The stage cache](../reference/batch-runs.md#the-stage-cache).

### Reviewing the results

Reading the outcome of every stack in a batch with `focusforge-cli review`:
see [Reviewing the results](../reference/batch-runs.md#reviewing-the-results).
