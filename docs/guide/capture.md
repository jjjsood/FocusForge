# Shooting a stack with a focusing rail

FocusForge can drive a motorized [focusing rail](../glossary.md#focusing-rail),
fire the camera at every step and show the
[stack](../glossary.md#live-stack) building up while the subject is still on the
table. If a slice of the subject comes out soft, it shoots that position again.
You do all of this in the **Live stack** tab.

## What you need

- **A rail** that FocusForge can drive: a WeMacro rail (USB cable or
  Bluetooth), a controller running GRBL, the software of hobby motor boards
  (USB cable), or another device with its own
  [driver program](../reference/capture-driver-protocol.md).
- **A way to fire the camera**: the shutter cable of the rail, or a Canon
  camera on your network with Canon's Camera Control API (CCAPI) switched on.
- **A way for the pictures to reach the computer**, if you want to watch the
  stack while you shoot: a Canon camera over CCAPI, which sends its RAW files,
  or a folder that your camera uploads to (by FTP, Wi-Fi sync or a card
  reader).

Without the last one the rail and camera still shoot the whole stack, and the
pictures stay on the camera's card.

## Open the Live stack tab

Start FocusForge, or click **+** in the tab strip, and click **Take live
stack**. The panel on the right has the rig at the top and the **Images** and
**Settings** tabs under it. A [*rig*](../glossary.md#rig) is your rail, the way
the camera is fired and the way the pictures arrive, saved under one name.

## Set up your rig

You do this once for each setup.

1. Click the rig box at the top right, which reads **No rig**, and choose
   **New profile…**.
2. Type a name (letters, digits, `-` and `_`).
3. Choose your rail in the first column. The **Trigger** and **Frames**
   columns open once the column before them is filled in. Leave them at **From
   the rail** to use what the rail itself offers. A WeMacro or GRBL rail sends
   no pictures, so choose **Frames** if you want to watch the stack.
4. Fill in the fields. Every field is explained in
   [Rig settings](../capture-rig-settings.md).
   For **Canon CCAPI**, enter the **Camera address** and set the camera to
   record RAW. For **Camera upload folder**, choose the **Upload folder** and
   have the camera send one file per shot (RAW, JPEG or TIFF) there.
5. Click **Save**.

![The rig settings for a new profile: its name, the Rail, Trigger and Frames columns, the movement and WeMacro fields, and Cancel and Save.](../assets/manual/capture/capture-rig-editor.png)

*A new profile for a WeMacro rail that is not plugged in yet.*

For a WeMacro or GRBL rail the port or Bluetooth device can stay on **Auto**.
If FocusForge finds none or several, it says so under the field: switch
**Auto** off and pick the device with the search button beside it.

## Connect and test

1. Choose the profile in the rig box and click **Connect**.
2. The first time you use a driver program, FocusForge asks **Run this
   driver?** A driver runs with your rights, so confirm it with **Run and
   connect** only if you trust it.
3. Open the rig box again and choose **Test connection…**. The test moves the
   rail 1 mm, fires the camera, waits for a picture and returns the rail.
   Clear the way for that movement first.

![The connection test: a tick beside Rail info, Move, Position check, Trigger, Frame and Return, and the result Passed underneath.](../assets/manual/capture/capture-connection-test.png)

*A test that passed.*

Each step shows whether it worked. A failed step says why; see
[Capture](../troubleshooting.md#capture). With **Camera upload folder**, the
test also measures how far the camera's clock is from the computer's, so run it
once before your first shoot and again after you set the camera's clock.

## Move the rail and set the range

With the rig connected, a bar for moving the rail floats over the pictures:

- **Back** and **Forward** move one step. Choose a coarse or fine step beside
  them. The Left and Right arrow keys do the same, with Shift for fine steps.
- With the mode on **Set**, move to the nearest sharp point and click
  **Start**, then move to the farthest and click **End**.
- With the mode on **Go to**, **Start** and **End** drive the rail there.
- **Stop**, or `F8`, stops the rail.

![The Live stack tab with the movement bar over the empty pictures and the Settings tab showing Range, Timing and Output.](../assets/manual/capture/capture-live-settings.png)

*The range is typed in and the rig is connected.*

In the **Settings** tab, **Start (mm)**, **End (mm)** and **Step (µm)** hold the
same values, and you can type them. The **Rig** block under the tab then shows
how many frames the run takes and about how long. Two helpers fill them in:

- **[Step calculator](gui.md#plan-a-stack-with-the-step-calculator)**: work out
  the step from your lens and click **Apply values**. On this tab it sets the
  step, and the end as the start plus your depth range.
- **Find range**: enter **From (mm)**, **To (mm)** and a coarse step, and click
  **Search**. The rail sweeps that span and shoots, then proposes a range from
  where the pictures are sharp. Click **Use range** to take it. This needs a
  rig that sends pictures to the computer.

> **Warning:** A WeMacro rail does not know where its ends are. The first time
> you move it, FocusForge shows **This rail does not know its ends**: it cannot
> stop before an end, so watch the carriage. The rail also counts from wherever
> it stands when you connect, so set the range again after reconnecting.

## Shoot

1. Check the folder under **Output folder**. Each capture gets its own
   subfolder named `live-stack-` and the date and time, so nothing is
   overwritten.
2. If the setup still shakes when the camera fires, raise **Wait before shot
   (s)**.
3. Click **Start capture**. While the button is greyed, the text beside it says
   why, for example **Set the range**.

The left pane shows the newest picture, the right pane the stack built from the
pictures so far. The **Images** tab lists each picture with its position on the
rail. With **Align frames** switched on, each picture is lined up first; switch
it off if the preview lags behind.

![A capture in progress: the newest frame on the left, the stack so far on the right and the frame list filling up.](../assets/manual/capture/capture-running.png)

*A capture part way through.*

**Pause** waits after the current shot until you click **Resume**. **Stop** ends
the capture at once. `F8` first asks **Stop the capture?** while the capture
goes on; press `F8` again or click **Stop** to end it. Closing the tab during a
capture, or the window while the rail moves, asks first.

## Focus gaps and re-shoots

A [*focus gap*](../glossary.md#focus-gap) is a part of the subject that no
picture shows sharp. After the last shot, FocusForge looks for gaps, marks them
on the preview, and shoots the positions in between, up to the number set under
**Re-shoot passes**. The **Last run** card says how it ended. If gaps remain,
use a smaller step or a slightly longer range and shoot again.

![The finished capture: the Last run card reads Focus gaps closed, above the list of twelve frames with their rail positions.](../assets/manual/capture/capture-finished.png)

*Nine planned shots, then three more to close the gaps.*

## Continue a stopped capture

A capture you stopped, or one cut short by an error or a crash, can be finished:
connect the rig, open the Live stack tab, choose the same output folder and
click **Resume**, which appears when that folder holds an unfinished capture. Only the missing positions are shot. If several captures are
unfinished, FocusForge asks **Resume which run?**

## Turn the captured pictures into your image

The preview in the Live stack tab is for checking the shoot. It is not saved or
exported. For the finished image, click **+**, then **Open…**, choose the
pictures in the capture's subfolder and [fuse them](first-stack.md). FocusForge
reads `capture-log.ndjson` in that folder and keeps the frames in rail order, so
leave the file beside them.

If your rig does not send pictures, copy them from the camera's card and open
them as usual.

## From the command line

```bash
focusforge-cli capture run --profile myrail --start 0 --end 2 --step 0.1 --out captures
```

Positions and the step are in millimetres. See
[`capture`](../reference/cli.md#capture) in the command-line reference.
