# Oink-H

**English** · [简体中文](README.zh-CN.md)

**One keyboard and mouse for your Mac and PC.** Move across the edge of the screen to work in native Windows apps. When you need more room on the Mac, use the same PC as an extra Mac display. Switch back to Windows without disconnecting the display.

**Unofficial modification** of [Oink v0.3.8](https://github.com/oinkvm/oink/tree/28899575d79074fdd14900156616517710142b63), with extended display support adapted from [Meldow v0.4.9](https://github.com/musterkill007/meldow/tree/d520b1fd828c580e6f79855b675b00ff0a2fccbc). Neither upstream project endorses this fork.

**Current paired build: `0.9.9-inhouse.4` (909004).** [Download and verify Windows x64](#install-or-upgrade) · Apple silicon Mac: local build only. Both ends need this build or later for file delivery without the clipboard and the two-way test.

[Feature guide](#feature-guide) · [Pair devices](#pair-devices) · [Device tools](#device-tools) · [Shortcuts](#shortcuts) · [Troubleshooting](#performance-and-troubleshooting) · [Version compatibility](#mixed-versions)

![Work scenes on the Windows device card, with the PC on the left extending the Mac’s three displays on the right.](.github/assets/work-scenes.png)

*Built-in demo view. Device names, scenes and readings are examples, not benchmark results.*

## Feature guide

| What you want to do | Where to start | Scope |
| --- | --- | --- |
| Work across computers | [Arrange screens](#input-and-screen-layouts), move the pointer across an edge, and type | Either computer can control the other |
| Copy a folder from Finder to File Explorer | [Copy and paste or drag and drop](#clipboard-and-files) | Both directions; text, links and images too |
| Send files without changing the clipboard | [Oink Drop](#oink-drop) → choose a recipient → **Send** | The recipient reviews the offer and accepts or declines |
| Find something you copied earlier | Open [Clipboard history](#clipboard-history) in the title bar | Recent shared items on this device; no automatic pasting |
| Manage incoming file batches | [Clipboard history → File transfers](#file-transfers) | Download an eligible offer, follow progress or cancel one batch |
| Listen to multiple computers on one headset | [Choose an audio output](#audio-and-microphone) or share a microphone | Independent of video |
| Use the PC as a second Mac screen | On the Mac, choose [Open extended display](#use-windows-as-a-mac-display) | Mac sends a new desktop; Windows displays it and returns input |
| Arrange several Mac windows | [Work scenes → Arrange windows](#arrange-windows) | Pick two to four windows on the Mac for the extension |
| Restore a working arrangement | [Save a work scene](#windows-and-work-scenes) and select it again later | Start from the Mac; moves only the original open windows |
| Check a connection or a video stall | [Oink Doctor](#oink-doctor) → select the other device → **Analyze last 30s** | Includes only available measurements; a file test is a separate action |
| Recover a portrait monitor or misplaced primary screen | [Physical display protection](#physical-display-protection) → compare layouts | Local monitors only; restore requires confirmation |

Oink provides LAN input sharing, screen layouts, clipboard, drag and drop, and audio routing. Oink-H adds menu bar and tray controls, pointer and network pacing improvements, an extended Mac desktop, diagnostics on both ends, and Mac window management. Windows keeps [simulated remote-control input](#use-uu-remote-on-windows) local by default.

## Install or upgrade

This build uses manual updates. **Finish transfers and upgrade in place to keep your pairing. Do not uninstall first: uninstalling removes local data.** This fork reuses some upstream system identifiers and data directories. Run only one copy and keep only one login entry. Check **Settings → General → Current version** and the modified-build notice in **About**.

| Platform | Requirements | How to install |
| --- | --- | --- |
| Mac | Apple silicon, macOS 14.2 or later | Use a trusted local Oink-H build. The 909004 Mac build is Apple Development signed, not notarized. There is no public Mac installer or Intel Mac build for this version |
| Windows | x64, Windows 11 or Windows 10 1809 (17763) or later. Windows 10 before 22H2 is untested. Some LTSC systems need the [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/) | Sign in to GitHub and use the ZIP below. After verification, double-click the MSI normally and let Setup request elevation. Keep your login choice. The Start menu entry may still say `Oink` |

**Windows build 909004** · [Installer ZIP](https://github.com/harryhuang0719/Oink-H/actions/runs/53160593544/artifacts/18410688357) · [App and WiX sources](https://github.com/harryhuang0719/Oink-H/actions/runs/53160593544/artifacts/18411496434) · [Build and tests](https://github.com/harryhuang0719/Oink-H/actions/runs/53160593544) · [Source `4449878`](https://github.com/harryhuang0719/Oink-H/tree/444987869e4b1a372ebb5dd32633fba0d08c1c8a)

**The MSI is unsigned.** Some in-app links in 909004 still lead to the upstream project. Use this fork’s installer, not an upstream release. Verify the original ZIP before extracting it, then verify the MSI. Run each command in the directory containing that file:

```powershell
Get-FileHash -Algorithm SHA256 -LiteralPath 'Oink-H-0.9.9-inhouse.4-windows-x64.zip'
Get-FileHash -Algorithm SHA256 -LiteralPath 'Oink-0.9.9-inhouse.4-windows-x64.msi'
```

| File | SHA-256 |
| --- | --- |
| `Oink-H-0.9.9-inhouse.4-windows-x64.zip` | `e8a04dcd91e3ac3387d350522544b585f7d06cc9677f22b44d5204749a2ff5a9` |
| `Oink-0.9.9-inhouse.4-windows-x64.msi` | `17ef7b34c015f0af93ea97719420cb9dc978d67d7a47abe712b6883dd41ba718` |

The MSI hash must also match `SHA256SUMS` and `release.json`. Check `build` (909004) and `source_commit` against the linked run, **not** the latest `main`. Windows Installer shows `0.13.57036` for this build. Setup must identify itself as `Oink-H: modified build of Oink`. Stop if anything differs.

These artifacts are scheduled to expire on **2027-04-01 (UTC)**. If unavailable, choose a successful [Oink-H Windows x64 installer run](https://github.com/harryhuang0719/Oink-H/actions/workflows/oink-h-windows.yml) and use **that run’s** checksums and `sources` artifact. See [how the packages are built](build-support/README.md).

## Pair devices

1. Open Oink-H on both computers on the same reachable LAN. Connections are encrypted and peer-to-peer; no permanent server is required. Choose **Add device**, then a nearby device or **Pair by IP address**. Verify the device and enter the six-digit code shown on the other screen. Pair only computers you trust: they can control your computer.
2. On the Mac, open **Settings → Permissions**. Local Network enables discovery and connections. Input Monitoring lets this Mac control another computer; Accessibility permits incoming input and window movement. File Provider enables receiving files. Screen Recording, system audio and microphone access are separate. Input sharing alone does not require Screen Recording.
3. Arrange the screens to match your desk, with adjoining edges touching. Move the pointer across, then try copying a line of text. Paired devices reconnect when available.
4. For background use, turn on **Settings → General → Launch at login**. The interface process exits about three seconds after the last window closes; sharing continues. Double-click the Mac menu bar icon to reopen the window. Use the menu bar or tray to pause or quit. Pausing preserves pairing and received files.

## Input and screen layouts

- **Device groups:** Up to 16 devices. Share the keyboard and mouse separately or keep them local. Lock the pointer, pause a device, edit offline addresses, remove devices or leave the group. Blocked devices cannot send pairing requests through to you.
- **Arrangement:** Drag, snap, auto-compact, hide screens, undo or redo. Use arrow keys to move, `Shift` for finer steps and `⌘` or `Ctrl` with arrows to resize regular layout tiles. Save up to 16 named layouts and assign shortcuts. Edits save to the current layout. Optional system synchronization can change the local OS display arrangement. Windows can also disable hidden displays, except the last one.
- **Control feel:** Use corner guards and crossing resistance to prevent accidental transitions. Adjust remote pointer speed by device or screen. Set pointer trails, scroll direction, lines per wheel event and modifier mappings with per-device overrides. Windows can use native touchpad events, multi-finger gestures or shortcut mapping where supported. Windows touchpads as input sources have limited testing.
- **Latency and compatibility:** Cap outgoing pointer motion at 125, 250 or 500 Hz, or leave it unlimited, from the menu bar or tray. Start at 125 Hz or try 250 Hz for a high-polling mouse. This is not video FPS and does not limit relative game input. macOS can request low-latency networking. Game mode supports automatic detection or manually selected relative motion. Windows has options for foreground handling, injected input and Quicker compatibility.
- **Daily use:** Change the device name, notifications, theme, accent and motion. The interface supports English, Simplified and Traditional Chinese, Japanese, Korean and Brazilian Portuguese. Keep the display awake while using another device, or propagate manual locking. Automatic unlock requires separate enrollment on the receiving computer and stores its login password encrypted locally. Synchronized unlock applies only to enrolled devices. Windows Hello-only sign-in is incompatible with automatic unlock.

### Use UU Remote on Windows

On the Windows PC, search **Settings → Input** for `UU Remote`. Leave **Forward injected input** off. The switch affects all apps that simulate keyboard and mouse input, including macros. An explicit setting from an older version is preserved. Release any held keys or buttons before switching.

- With the shared pointer on the Mac, use UU Remote to move, click, drag, scroll and type in a Windows app. Input marked by Windows as simulated stays on the PC without moving group focus or triggering Oink-H sharing shortcuts. Physical devices still follow the shared layout. You do not need to pause Oink-H.
- If a keyboard or mouse driver reports its events as hardware, Oink-H cannot distinguish them from your physical devices. Try turning off [UU mouse simulation](https://uuyc.163.com/blog/guide-gamer-20250708.html) for desktop work. If necessary, set the affected PC device to **Local** in its device menu. That also keeps the corresponding physical device local until you restore **Shared**. If another window takes focus, turn off **Take the foreground when the pointer leaves**.

## Clipboard and files

**Mac → Windows:** Select one or more files or folders in Finder and press `⌘C`. Open the destination in File Explorer and press `Ctrl+V` or right-click **Paste**. Reverse the steps to send files back. You can also drag text, images and files into apps that accept them.

- **Paste** transfers the original files. Data is read on demand: keep both computers online and the source readable until the transfer finishes. Keep the originals in place. Replacing a pending offer with a new copy is different from cancelling an active download. Windows uses the OS Cloud Files interface, not a cloud storage account. Receiving files on Mac requires File Provider.
- **Paste as File** creates a new file from clipboard text or an image. Enable its context menu entry in **Settings → Tools**. You do not need it to paste existing files.
- **Automatic sharing:** When device sharing, sending and receiving are enabled, copies sync automatically. There is no separate Manual or Private work mode. Upgrading from the old three-mode builds removes the one-shot send shortcut and may resume automatic copying. Optional deduplication avoids repeated transfers; Mac can omit `.DS_Store` from outgoing folders. Files are transferred on demand, not kept in sync as a folder.
- **Settings → Clipboard** manages received files and the transfer cache. Choose cleanup after 7 days, 30 days or never. Save files you want to keep elsewhere first: if the original is gone, a cleaned-up file may not be recoverable.

### File transfers

On the receiving computer, open **Clipboard history → File transfers**. The list shows the sending device and progress, not file names or paths. Opening the list does not download anything.

- **Waiting for paste** is the current offer. Paste as usual, or choose **Download** if available to receive the entire batch into Oink-H’s received files. This does not paste it into the foreground app.
- **Queued** means a batch has already been requested. Each receiver runs up to two batches and holds up to eight more in order. Separate file reads by the OS and drag-and-drop operations are not batch jobs.
- **Cancel** targets only the selected job. Keep the source online. Unknown folder totals are not estimated. **Clear finished** removes completed, failed and cancelled rows, never the files. The most recent 20 finished records are kept in memory.
- **Brief disconnects:** A repeated offer is not a second download. On Mac 0.9.9, a completed automatic small-file transfer reuses the cached copy without adding another finished row, provided the sending app is still running and the clipboard selection, permissions and cache remain valid. An interrupted transfer can resume. Copying the files again deliberately starts a new batch.
- **Pausing sharing** cancels active and queued transfers and clears the list. Resuming does not restart them: copy the files again. A late cancel cannot turn a finished or failed transfer into a cancellation.

### Clipboard history

Open **Clipboard history** from the main window’s title bar. Search the text preview, file name or source device. Select with the arrow keys and press `Enter` to copy, then paste in the destination app. `Esc` closes the panel. **Settings → Shortcuts → Open clipboard history** suggests `Ctrl+Alt+V` when available; enable it on each computer where you want it.

If another action already uses `Ctrl+Alt+V`, choose a different shortcut. Saving shortcuts from an older client will not activate the suggestion or erase your saved history shortcut.

- Each device keeps its own last 20 eligible outgoing and incoming shared items in memory, with a combined 32 MiB limit for standard text and image data. Excluded, concealed and transient content does not enter history. Use **Remove selected item** or **Clear history** without changing the current clipboard. Pausing, disabling sharing, changing group membership or quitting clears the local list.
- A copy originally made here can sync again under the normal sharing settings. Restoring something received from a peer copies it locally only. This is not an additional sync channel or an archive: other devices cannot browse this list.
- File entries refer to existing selections, not backup copies. A selection can contain up to 64 roots. Missing or replaced originals, expired references and data that was never delivered can be unavailable. Browsing history does not force a download. Refresh after the original transfer finishes.

## Device tools

Open these tools at the bottom of the main window’s sidebar. Select a screenshot to enlarge it. The images use **demo data**, not live devices or measured benchmarks.

<p>
  <a href=".github/assets/oink-drop.png"><img src=".github/assets/oink-drop.png" width="32%" alt="Oink Drop: incoming approval, recipient selection and progress"></a>
  <a href=".github/assets/oink-doctor.png"><img src=".github/assets/oink-doctor.png" width="32%" alt="Oink Doctor: a network and display analysis with an example encoding warning"></a>
  <a href=".github/assets/screen-guard.png"><img src=".github/assets/screen-guard.png" width="32%" alt="Physical display protection: compare a landscape monitor with its saved portrait orientation"></a>
</p>

### Oink Drop

1. Choose files or folders in **Oink Drop**, select a paired computer and click **Send**. Finder’s context menu (extension required), the Mac menu bar icon, File Explorer’s context menu (**Show more options** on Windows 11) and the drop window opened from the Windows tray only stage a selection. They never send it automatically.
2. On the other device, review the sender, names, counts and size. Choose **Accept files** or **Decline** within five minutes. The sender needs permission to send and the recipient needs permission to receive. The existing clipboard stays intact.
3. Keep the originals available until the recipient finishes verification. A brief disconnect can resume in the same app sessions. **Show in folder** opens a new batch folder under `Downloads/Oink Drop`, separate from the clipboard cache. Clearing finished records does not delete files.

One batch can have up to 64 top-level selections, 4,096 files and directories combined, and 256 GiB. Links and non-portable names are rejected. For an older peer, use [copy and paste](#clipboard-and-files).

### Oink Doctor

- **Health check** reads the local state. Select a peer to see the connection, versions and available features. **Analyze last 30s** separates network, capture, encoding, sending, receiving, decoding, presentation and input timing. For video, keep the picture moving during the check. Missing readings are not zero.
- **Two-way file test** is a separate action. Both computers must allow sending and receiving. Each generates two test files, sends one on its own and the other inside a folder, then verifies the return transfer in temporary storage. The clipboard is not used.

On a paired Mac and Windows PC running 909004, the test verified **531,080 bytes across both directions**, with no change to the Mac clipboard counter. This checks the file channel, not Finder or Explorer paste, large-file throughput or display latency.

### Physical display protection

Choose **Save current layout** while your monitors look right. Before opening an extended display, the Mac also takes a local snapshot without replacing a confirmed layout. A change shows a comparison of position, resolution, refresh rate, rotation and primary display.

If the change was intentional, choose **Keep changes**. Otherwise review **Restore saved layout** and confirm. The tool never restores on its own. Restore requires matching physical monitors and permission to sync the system arrangement. Stop a docked extension before restoring. Mac rotation also requires BetterDisplay. If the hardware changed, reconnect the original monitors or explicitly adopt the new layout.

## Audio and microphone

- Choose **Set as audio output** on the computer with your headphones. On each source, forward audio to it. Choose the playback device, quality, volume and mute state, and whether to keep playing locally. System audio capture on Mac requires permission.
- To share a microphone, grant access and choose a source input. The receiver needs a working virtual microphone. In your call app, select `Oink Microphone` on Mac or `CABLE Output` on Windows (VB-CABLE). The device menu offers local, send and receive modes. Driver and signing requirements apply: the development-signed Mac build may not be able to install the original plugin.

## Use Windows as a Mac display

On your Mac, select **Open extended display** on the Windows device card. Allow Oink-H in **System Settings → Privacy & Security → Screen & System Audio Recording** when prompted. Drag a Mac window onto the new desktop. The PC needs working H.264 decoding and graphics drivers. Its viewer can send keyboard and pointer input back to the Mac.

Only one extension can run at a time. This does not extend Windows onto a Mac, mirror a physical Mac monitor or share just one app window.

### Placement and desktop switching

- **Reuse the PC position.** With one Mac and one single-screen, non-mirrored PC sharing an unambiguous edge, the extension takes the PC’s slot. Switch to Windows to reach the native desktop across the same edge. Stopping restores the layout. This shared slot is not draggable during the session.
- **Choose a different edge.** Stop first, then select **Open as a separate display** from the Windows device menu on the Mac. Drag it to a free edge or use arrow keys with `Shift` for fine adjustments. Multi-screen PCs and ambiguous arrangements fall back to separate placement.
- **Switch without F8.** Use either device card, the menu bar or tray, or the toolbar at the bottom of the full-screen viewer. Return from the card, menu or Windows taskbar. Bind a shortcut or mouse side button if preferred. Pin a windowed viewer on the PC to keep it on top; full screen or ending the session clears the pin.
- **Start from Windows.** Pairing alone is not enough. On the Mac, explicitly enable **Allow display requests and input from this device** for that PC. This permission persists until revoked and permits future requests without another Mac confirmation. Leave it off if you only start from the Mac.

### Picture quality and connection

| Stream resolution | Target | Good for |
| --- | --- | --- |
| 1280×800, 1600×1000, 1920×1200 (default) | 30 fps | Lower bandwidth; step down if the connection is unstable |
| 2560×1600, 2880×1800 | Up to 60 fps, preferring 2× HiDPI | Small text, spreadsheets and dense displays |
| Follow window | Up to 60 fps | Resizing the viewer frequently |

Either side can adjust a live session. Windows remembers the preference per Mac, and the Mac remembers the last confirmed mode per pairing. The virtual display’s refresh rate, the sender’s frame rate cap and the actual viewer FPS are different. Older peers expose only compatible options.

**If a portrait monitor turns sideways:** macOS can recall a different arrangement when the virtual display connects. Leave the extension open, go to **System Settings → Displays**, select the affected physical monitor and restore its previous **Rotation**. Check the arrangement again after stopping the extension.

Encrypted WebRTC carries H.264 video directly between the devices. Oink-H does not save a recording or embed audio in this stream. Static content sends fewer frames; supported clients send the cursor separately. Under sustained congestion, bitrate falls before frame rate. As the link recovers, frame rate returns first, without resizing the desktop.

With 0.9.7 on both devices, a brief network loss suspends video and remote input but keeps the original desktop for **up to 30 seconds**. A second drop during recovery does not restart that clock. The viewer distinguishes reconnecting from waiting for a fresh picture. Only the same running apps, pairing, display, permissions and a restored direct link can resume. No keyboard or pointer events are replayed. Stop, pause, revoke access or let the time expire to end the session.

**Switching to Windows is not the same as stopping sharing.** Minimizing pauses new encoding, but the Mac still captures the virtual desktop. To stop, choose **Stop extended display**, close the Windows viewer, pause sharing or quit Oink-H. The virtual display uses private macOS interfaces; system updates can affect compatibility.

## Windows and work scenes

**Example: report on the left, notes on the right.** Start from the Mac and keep the extension visible. Focus the report window and choose **Left** on the Windows device card on your Mac. Focus the notes and choose **Right**. Select **Work scenes → Save current scene** and name it “Reading”. After rearranging your desk, select “Reading” to restore those open windows.

| Feature | What it remembers | When it acts |
| --- | --- | --- |
| Screen layout | Which screens touch and where the pointer crosses | Selecting a layout changes the arrangement, not app windows |
| Move front window and tiling | The original position of one window | Send the window, then use Move again to bring it back. Retiling preserves the original position. Fill uses the available area, not macOS full screen |
| Automatic return | Up to 16 eligible windows left on the extension when it ends | On the next Mac-initiated start to the same PC, tries once with windows still open, unmoved and unresized after returning to the Mac. Move a window back before stopping to exclude it |
| Work scenes | Window positions and sizes on physical Mac displays and the extension | Up to 8 scenes per pairing and 32 windows per scene. Applied only when selected, without changing screen layout |

- Update window positions, rename or delete a scene. Names must be unique and 1–32 characters long. When the usable area changes, positions scale to fit. Missing displays or windows are skipped and reported. **Undo last arrangement** works once in this session and respects windows you have since moved.
- Selecting the scene name still matches the exact original windows. To use a restarted app, open the scene’s **… → Match by app…**, review the warning and confirm. Oink-H will use a new window only when the saved app and its one current window are unambiguous. Save or update an older scene in 0.9.6 first to record eligible app identifiers. This can move a different document onto the PC: check it before confirming.
- No apps or documents are opened. Hidden, full-screen, minimized, modal or immovable windows can be skipped. Windows-initiated sessions do not use scenes or automatic return history.
- Initiate window moves locally on the Mac from the device card, device menu, menu bar or shortcut. Scene names, process and window identifiers, launch times, display identifiers, eligible app bundle identifiers and geometry stay on the Mac. No titles, paths, screenshots or documents are stored in a scene. **Anything placed on the extension is visible to the PC.**

### Arrange windows

In a Mac-initiated session, select **Work scenes → Arrange windows**. Pick the windows in placement order, then choose **Arrange on extension**. Multiple windows of one app are numbered, not identified by their document titles.

| Layout | Selection | Placement |
| --- | --- | --- |
| Halves | 2 windows | Left, then right |
| Grid | 4 windows | Top left, top right, bottom left, bottom right |
| Main left | 2–4 windows | First window uses the left two-thirds. Others stack on the right |

The picker expires after two minutes. Refresh if the session, screen layout or selected windows changed. The arrangement and scene switch share one **Undo last arrangement** action; windows you moved since are left alone. Apps can enforce their own minimum sizes.

## Shortcuts

Defaults below. On Mac, `Alt` means `Option`. Check **Settings → Shortcuts** for your bindings.

| Action | Keys |
| --- | --- |
| Recall pointer / toggle pointer lock | `Ctrl+Alt+H` / `Ctrl+Alt+L` |
| Temporarily bypass pointer lock or crossing resistance | Hold `Alt` |
| Pause or resume this device / pause reachable group members | `Ctrl+Alt+P` / `Ctrl+Alt+Shift+P` |
| Emergency pause | `Ctrl+Alt+Shift+Esc` or hold `Esc` for 5 seconds (hold can be disabled) |
| Re-enable disabled local keyboard or mouse | Hold `Ctrl+Alt+Shift+U` for 1 second |
| Toggle game mode | `Ctrl+Alt+G` |
| Open clipboard history (opt in) | `Ctrl+Alt+V` if available |
| From Windows, lock the remote Windows PC under the pointer | `Win+Shift+L`; `Win+L` locks the local PC |
| Switch to the local desktop in the Windows viewer | `F8` |

Desktop switching, window movement and the three tiling actions take no global shortcuts by default. Assign your own keys or mouse side buttons. You can also bind opening the app, cycling or jumping to a device, muting the shared microphone and switching layouts.

## Performance and troubleshooting

In **Settings**, the latency chart keeps up to five minutes of measurements from the same group through a brief disconnect. Missing readings are gaps, not zero latency. Changing group membership clears the previous window. Active keyboard, pointer and audio traffic take priority over background file transfers.

If an established direct connection stops answering, Oink-H makes up to two extra checks **within the same two-second timeout**. When both ends support it, the final check uses a separate control stream on the same connection so it need not wait for earlier lost messages.

Two computers retry directly, without waiting for a relay. For the first 30 seconds after a network drop, Oink-H waits at most one second between a full unanswered attempt and the next automatic retry. That is the retry interval, not a guarantee of reconnection. Groups with three or more members keep relay support.

### Windows is visible but offline after a Mac restart

1. **Keep the existing pairing.** Check that both apps are running, sharing is not paused and the computers can reach each other on the LAN. Seeing the PC or making a TCP connection does not prove that the Mac backend can send UDP.
2. On the Mac, check **System Settings → Privacy & Security → Local Network** for **Oink-H**, not just the upstream app. If macOS asks whether Oink-H may find devices on local networks, choose **Allow**. Screen Recording is a separate permission.
3. On macOS 15 and later, once unlocked, Oink-H checks the local route to an offline paired device. It uses a fresh UDP socket without sending a payload. An explicit denial shows **Open Settings**; otherwise choose **Retry connection** under Offline to check again. After permission is granted, the backend retries missing connections without disturbing healthy ones. No re-pairing is necessary.
4. If it stays offline, verify the PC’s address, guest-network isolation and firewall access for Oink-H (default `47470/UDP` and `47470/TCP`). `No route to host` and `QUIC dial deadline` are network symptoms, not proof of lost pairing. Do not disable the firewall.

### Diagnosing choppy video

Open **Display performance** on either device card or the Windows viewer toolbar. Scroll a document **inside the extended display** for 20–30 seconds. Compare the sender and viewer while the picture is changing. A static desktop, moving only the independent cursor, reconnecting or resizing may leave no valid samples. A dash means unavailable, not zero.

If RTT spikes even at low video bitrates, repeat the same scroll at the same resolution over Ethernet or 5 GHz Wi-Fi. Strong signal alone does not rule out a busy 2.4 GHz channel. Compare the spikes and viewer FPS before lowering resolution.

| Symptom | What to check |
| --- | --- |
| Pointer stuck or lost | Recall it, then check pause, lock, touching edges, hidden screens and input permissions. For discovery issues, check LAN access and firewalls, then pair by IP |
| File paste unavailable | Test plain text first. Check send and receive, source availability and the file service. Try a regular local file and a local NTFS destination on Windows |
| Drop or the two-way test is unavailable | Select an online peer in [Oink Doctor](#oink-doctor). Check both versions, sharing and the direction permissions. A successful network check alone does not grant access to files |
| No extension or scenes | Check compatible Oink-H builds and a direct link. Quit and reopen the Mac app if macOS requests it after granting Screen Recording. Scenes require a Mac-initiated, visible extension and Accessibility |
| Choppy motion | Compare viewer FPS with sent FPS and cap, bitrate, round-trip time, encoding, decoding and presentation. Menu bar or tray distinguishes direct and relayed links. Settings → Diagnostics shows the last five minutes of connection and audio quality |
| Sender cannot keep up | Compare fresh ScreenCaptureKit frames, new frames submitted to the encoder, repeats and callback delay. During scrolling, look at gaps over 25 ms. Idle intervals over 125 ms are excluded |
| Sender healthy, display slow | Check Windows monitor Hz, frame receive time, and mean and peak decode queue time. Frames dropped before decoding or replaced afterwards are not a packet-loss count |
| Latency numbers disagree | RTT measures a network round trip. First packet to presentation measures the receiver only. Input to next frame correlates an event with a fresh frame submitted for presentation on Windows, not app completion or physical screen response. Mac input has a separate clock error estimate |

The Mac menu bar’s `4/58 > 50 ms` means four of 58 valid samples exceeded 50 ms in the last minute, not packet loss. The count is hidden when stale or below five samples.

### Mixed versions

Use matching builds when possible. Older peers may hide controls or measurements.

| Version | Capability |
| --- | --- |
| 0.7 / 0.8 | 0.7 uses separate placement; 0.8 on both ends enables cross-device switching and resolution controls |
| 0.9 / 0.9.1 | Live performance panel in 0.9. With 0.9.1 on both ends, eight-second retention and native viewer input-to-next-frame timing |
| 0.9.2 / 0.9.3 | 0.9.2 adds timing details and reconnect confirmation. 0.9.3 adds Mac capture metrics. At a 60 fps target, the virtual panel tries 180, 120 then 60 Hz; video remains capped at 60 fps |
| 0.9.4 / 0.9.5 | 0.9.4 adds Windows receive details, viewer pinning and the higher-rate 2560×1600 option. 0.9.5 adds Mac tiling and work scenes |
| 0.9.6 | Install on each device where you want local history. Mac login recovery, app matching and smart arrangement do not require an update to a working 0.9.5 viewer |
| 0.9.7 | Install on the receiver for its file queue. Update both ends for the full 30-second desktop recovery window; an older peer may still time out at 8 seconds |
| 0.9.8 | Build 908001 keeps Windows simulated input local by default. Build 908002 fixes cancellation on the receiving device. Update both ends if you transfer files both ways. No re-pairing needed |
| 0.9.9-inhouse.1 · 909001 | Mac reuses completed [small-file transfers](#file-transfers) after a brief reconnect. The Windows viewer handles missing video packets more efficiently. The Mac can reduce bitrate earlier when slow frame delivery coincides with rising RTT |
| [0.9.9-inhouse.2 · 909002](https://github.com/harryhuang0719/Oink-H/commit/96ec23596c68e5d06986879feffdb0cc4abf2dab) | Mac only. Sends video packets sooner when bandwidth is available, refreshes a still desktop on request and limits repeated background cleanup attempts if File Provider fails. Works with the 909001 Windows viewer |
| [0.9.9-inhouse.3 · 909003](https://github.com/harryhuang0719/Oink-H/commit/a1ec2255866d05e313849c671ef831845199f62b) | Both ends can make the final direct-link check on a separate control stream. Two-device groups retry sooner after a timeout. Mac distinguishes coalesced capture from encoder overload; Windows prefers a newer frame when two arrive together |
| [0.9.9-inhouse.4 · 909004](https://github.com/harryhuang0719/Oink-H/commit/444987869e4b1a372ebb5dd32633fba0d08c1c8a) | Adds [device tools](#device-tools) and adjusts capture, packet timing and viewer presentation. Update both ends for Oink Drop and the two-way test. A 909003 peer can still share input and clipboard without re-pairing |

Report problems in [this fork’s Issues](https://github.com/harryhuang0719/Oink-H/issues) with both versions, OS versions, connection type, resolution and steps to reproduce. **Settings → Diagnostics → Save diagnostics** exports local records. Check for sensitive information before posting. Crash and performance reporting is off by default; see [Privacy](PRIVACY.md).

## Credits and license

Original **Oink** © 2026 Hachiwii and contributors. **Meldow** modifications © 2026 musterkill007. Independently modified by harryhuang0719 since 2026-12-28. Licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md). When redistributing, provide complete corresponding source, retain attribution and license notices, and mark modifications clearly. The original name may not be used to endorse or promote derivatives. See [NOTICE](NOTICE) and [third-party licenses](THIRD_PARTY_LICENSES.md).
