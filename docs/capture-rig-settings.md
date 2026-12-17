# Rig settings

The fields of a rig profile. To edit or delete a profile, choose it in the
rig box of the [Live stack tab](guide/capture.md#set-up-your-rig) and choose
**Edit profile…**. **Add setting** enters a setting that has no field yet.

## Rail

| Rail | Field | What to enter |
|---|---|---|
| WeMacro | **Connection** | **USB** or **Bluetooth** |
| | **Port** (USB) or **Device** (Bluetooth) | Leave on **Auto**, or pick the device |
| | **Motor steps per mm** | Change it only if a move does not measure as set |
| | **Speed** | How fast your rail moves |
| GRBL | **Port** | Leave on **Auto**, or pick the device |
| | **Baud rate**, **Axis** | As your controller is set up |
| External driver | **Driver program** | The program file that came with the device |
| | **Working folder** | Only if the driver's instructions ask for one |

## Movement

| Field | Meaning |
|---|---|
| **Backlash prerun** | How far the rail backs up before the first shot, to take up the play in its thread |
| **Coarse step** and **Fine step** | The two step sizes of **Back** and **Forward** |

## Trigger

**From the rail** fires the camera through the rail. A GRBL controller fires
through the output chosen under **Shutter output**, for the time under
**Shutter pulse**; with **None** it cannot fire.

**Canon CCAPI** fires a Canon camera over the network. Enter its
**Camera address**, and **HTTPS** and **Port** as the camera shows them.

## Frames

**Canon CCAPI** fetches each new RAW file from the camera. JPEG files are left
on the card, so set the camera to record RAW.

**Camera upload folder** takes the pictures from a folder on this computer that
the camera uploads to. Have the camera send one file per shot: RAW, JPEG or
TIFF.

| Field | Meaning |
|---|---|
| **Upload folder** | Where the camera's files arrive. FocusForge only reads it |
| **Match frames by capture time** | On: a file counts only if the time the camera stamped on it fits the shot. Off: every new file counts, in time order |
| **Camera clock offset** | Filled in by the connection test |
| **Time tolerance** | How far off a file's time may be |

## Turntable

A driver that also turns the subject adds a **Turntable** section to the Live
stack tab's **Settings**. Set where it starts, how far it turns between stacks
and how many stacks to shoot. Each stack goes into its own folder.
