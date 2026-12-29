# Oink-H

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

**Independent modification, not an official release.** Based on [Oink v0.3.8](https://github.com/oinkvm/oink/tree/28899575d79074fdd14900156616517710142b63) by Hachiwii and contributors. Modified by harryhuang0719 starting 2026-12-28. The original authors do not endorse this fork.

The source is licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md). Keep the original [attribution](NOTICE) and [third-party licenses](THIRD_PARTY_LICENSES.md). Report issues with this fork [here](https://github.com/harryhuang0719/Oink-H/issues).

## Using this fork

Keyboard, mouse, clipboard and file drag-and-drop work together without a mode switch. Each device keeps its own sharing preferences and OS permissions. Upgrading from the three-mode build removes the manual-send shortcut and restores the underlying channel settings. Copies can sync automatically again. [Sharing details](PRIVACY.md).

The Mac menu bar and Windows tray let you bring the pointer home, lock it, or pause and resume sharing. **Pointer rate** caps motion sent **from this device**. Start at 125 Hz, or try 250 Hz for high-polling mice. Higher rates can increase network traffic and cannot remove radio interference. Relative game motion is independent of this setting.

Click the Mac menu bar icon to see the connection path and current round-trip time. “Last minute · 4/58 > 50 ms” means four of 58 valid samples exceeded 50 milliseconds, not packet loss. The row is hidden for stale data or fewer than five measurements. Double-click to open the main window.

Closing the last window releases the UI process after three seconds. The menu bar, device connections and sharing stay active. Use **Quit Oink-H** to stop the host.

### Use a Windows PC as a Mac display (0.9.5)

Upgrade both devices in place and connect directly on the same LAN. Keep the existing pairing. On the Mac, open the Windows device menu in Oink-H and select **Open extended display**. Allow Oink-H in System Settings → Privacy & Security → Screen & System Audio Recording. Reopen Oink-H if macOS requires it, then start again. Keyboard, mouse and clipboard sharing alone do not require this permission.

- **Keep the same edge.** In a two-device group with one verified, non-mirrored Windows panel next to a Mac display, the extended desktop takes the PC’s place. Drag Mac windows across that edge. Switch to Windows and the same edge leads to the PC. No saved screen needs to move.
- **Switch without F8.** Use the device card on either computer, the menu bar or tray, or move to the bottom of the full-screen viewer to reveal its controls. Return from the card, menu or taskbar. You can also assign a keyboard or mouse shortcut in Settings. F8 remains a local fallback in the viewer. Minimizing suspends new video encoding, not the session. To end sharing, stop the display or close the viewer.
- **Pick a resolution.** Start at 1920×1200 or select 1280×800, 1600×1000, 2560×1600 or 2880×1800. The two largest presets request 2× backing for legible text. **Follow window** adjusts to the viewer. Windows remembers the choice for this Mac. After a session ends, the Mac can start directly at the last confirmed size, even in Follow mode.
- **Keep the Mac visible while working on Windows.** In the windowed viewer, click the pin next to the full-screen button. Click again to unpin. Minimizing still works; entering full screen or ending the session clears the pin. It applies only to this window and cannot be requested by the Mac.
- **Choose a smoother HiDPI desktop.** With 0.9.4 on both devices, 2560×1600, 2880×1800 and Follow support up to 60 fps where the monitor and decoder allow it. Try 2560×1600 for larger text with less video to send. The other fixed presets target 30 fps. The viewer remembers the selection, not a temporary frame-rate reduction.
- **Keep input responsive.** The Mac limits short bursts of video when the link becomes uneven. Sustained congestion reduces bitrate before frame rate. When motion stays smooth, the frame rate recovers first. Resolution and layout stay fixed. Static pictures use fewer frames; supported viewers draw the cursor separately.
- **Move an app window.** With the extension visible, use **Move front window** on the Mac or assign a key chord or mouse side button in Settings → Shortcuts. Press again with that window active to bring it back. No global shortcut is assigned by default. Allow Accessibility on the Mac. Full-screen, minimized and non-movable windows are not eligible.
- **Tile a window.** On the Mac’s Windows device card, click **Left**, **Right** or **Fill**. These controls use the extension’s available space without entering macOS full screen. Reposition the same window as often as you like; **Move front window** brings it back. Each placement can have its own optional keyboard or mouse shortcut. Apps may impose minimum sizes.
- **Save a work scene.** Start the extension from the Mac. Arrange your windows, open **Work scenes → Save current scene** on the Windows device card and give it a name. Save up to eight scenes per pairing, each with up to 32 visible, movable windows across your Mac displays and the extension. The scene records positions, not documents. Switching never starts an app or changes the monitor arrangement.
- **Switch or undo.** Click a saved scene to arrange the same still-open windows. Closed windows, relaunched apps and disconnected displays are skipped. **Undo last switch** applies once in this session, leaving manually moved windows alone. Use the menu next to a scene to update positions, rename or delete it. Named scenes never load automatically and are unavailable when Windows initiated the session.
- **Resume your workspace.** When you start from this Mac, up to 16 ordinary windows left on the extension can return next time you start from the same Mac to the same paired PC. Only still-open windows that have not moved or resized since their return are eligible. No apps are launched. Move a window back before stopping to leave it on the Mac. A session requested by Windows never automatically sends Mac windows.
- **Check performance.** Open **Display performance** on either device card or the Windows toolbar. Compare actual viewer FPS to the sending rate and cap. The first-packet-to-present measurement starts at the Windows receiver, not at the Mac keyboard. A dash indicates no current sample, including unavailable decoder timings. Both devices need 0.9 for these readings.
- **Check capture cadence.** In 0.9.3, open **Display performance → Fresh SCK frames** on the Mac. Upgrade both devices to see it on Windows too. For 60 fps, the Mac tries a 180 Hz virtual display, then 120 or 60 Hz when unsupported. This does not change physical displays or the video cap. Compare new ScreenCaptureKit frames with new and repeated submissions to the encoder. Gaps over 25 ms can indicate uneven motion; intervals over 125 ms are excluded as idle. Callback delay uses only frames whose reported display time is not in the future.
- **Check Windows delivery.** In 0.9.4, open **Display performance → Windows delivery** when using native playback. Compare the monitor’s reported refresh rate, the time to receive a complete frame, and the average and longest wait for decoding. Frames not shown are split into those dropped before decoding and those replaced by a newer picture after decoding. Neither count measures packet loss. Upgrade both devices to see this breakdown on the Mac.
- **Input to next frame** (both devices on 0.9.1 or later) measures the time from an observed input to Windows presenting the next fresh picture captured after the Mac received that input. It does not measure the app's reaction or the physical panel response. Windows input uses one clock. Mac input shows the estimated clock uncertainty. To collect samples, scroll in the visible extended desktop using the native Windows viewer.
- **Measurement details** (both devices on 0.9.2) shows recent counts for Mac and Windows input, delivery to the Mac, fresh captures, Windows presentations and successful matches. A dash means unavailable, not zero. If no delay is shown, the panel distinguishes input outside the extension, missing fresh frames, uncertain clocks and other gaps. An idle desktop or cursor-only movement does not guarantee a new picture.
- **Move it separately.** Stop the session and choose **Open as a separate display** in the Mac device menu. Drag the extended display tile or use the arrow keys and Shift for fine adjustments. A 0.7 peer, multiple monitors on the PC or an ambiguous edge use separate placement automatically. New remote controls require 0.8 on both ends.
- **Brief outages.** With 0.9.1 or later on both devices, Oink-H can hold the same desktop and windows for up to eight seconds without video or remote input. Update both to 0.9.2 for an explicit Windows acknowledgement before the Mac creates a new stream. The apps retry the handshake inside the original time limit. Both must still be running, directly connected and authorized for the original display. You can stop while offline. Stop, pause, revocation, device replacement or timeout ends the session. Oink-H brings movable windows back where possible. A later connection never reopens an ended session.
- To let Windows start a session, separately allow that device to request an extended display and send input from its device menu on the Mac. This allows future requests without per-session approval. Leave it off to start only from the Mac.

Adapted from [Meldow v0.4.9](https://github.com/musterkill007/meldow/tree/v0.4.9). The virtual display uses private macOS interfaces that may change with an OS update. Windows needs H.264 decoding and compatible graphics drivers.

### Copy files from Mac to Windows

Select files or folders in Finder and press `⌘C`. Open a destination folder in Windows File Explorer and use **Paste** or `Ctrl+V` on a Windows keyboard. **Paste as File** is for saving other clipboard content such as text or images. Keep the Mac online, the originals readable and the clipboard unchanged until the copy finishes: Windows fetches the bytes on demand.

If Paste is unavailable, check that the Mac sends and Windows receives clipboard content and neither device is paused. Try one local file and a local NTFS folder. Receiving uses the Windows Cloud Files platform, not a cloud storage account.

### Windows x64 build

Sign in to GitHub and download the `Oink-H-…-windows-x64` artifact from a successful [Oink-H Windows build](https://github.com/harryhuang0719/Oink-H/actions/workflows/oink-h-windows.yml). Extract it and verify the source and `SHA256SUMS` before running this unsigned MSI. The `sources` artifact on the same run contains the matching fork and WiX sources.

**Upgrade in place. Uninstalling first deletes local data.** Finish transfers, double-click `Oink-…-windows-x64.msi` normally and check that Setup says “Oink-H: modified build of Oink”. Check the login option before installing. Let Setup request elevation when needed. The installation path, Start menu entry and user data still use Oink. If it does not reopen, launch Oink from Start and confirm Oink-H and its version under About. This fork does not update through the official feed.

## Upstream documentation

The installation, support and sponsorship links below refer to the original project, not builds of this fork.

Oink, short for "Oink Is Not only a KVM", is modern software that builds a peer-to-peer sharing network across multiple Windows and Mac computers. Use the keyboard, mouse and trackpad of any device to control any nearby device, with the same native feel everywhere; play the audio of several devices through the speakers or headphones connected to one of them; share the clipboard and drag and drop between devices; discover devices on the local network automatically; all traffic is encrypted by default.

## Install

Get installers and matching source from [GitHub Releases](https://github.com/oinkvm/oink/releases).

Supported operating systems and versions:

- **Mac:** Apple silicon (arm64), macOS 14.2+; Intel (x64), macOS 14.2+ (untested)
- **Windows:** x64, Windows 10 version 1809 (build 17763) or later, or Windows 11. Windows 10 versions before 22H2 are untested. Windows 10 LTSC (such as LTSC 2019 / LTSC 2021) does not include the WebView2 Runtime; install the Microsoft Edge WebView2 Runtime (Evergreen) first: https://developer.microsoft.com/microsoft-edge/webview2/

If SmartScreen says "Windows protected your PC", use **More info → Run anyway** only if offered. UAC may show an unknown publisher.

### Sponsor

If this project helps you, consider sponsoring some of my AI subscription costs. Those tokens help make Oink better.

<a href="https://ko-fi.com/hachiwii"><img alt="Ko-fi" src="https://ko-fi.com/img/githubbutton_sm.svg" height="36"></a>

## Contributing

This project does not accept pull requests without context, because there is no one to review the code. Please use [Issues](https://github.com/oinkvm/oink/issues) for all bug reports and feature requests. When you report a problem, please include your device environment, diagnostic data, steps to reproduce and your AI-assisted investigation's conclusions. Using Oink in real environments and sending feedback is the biggest contribution to this project.

## FAQ

**Is Oink based on, or compatible with, Deskflow?**\
No. Oink is a project started completely from scratch. It uses its own peer-to-peer (not client–server) protocol and is not compatible with other software KVMs.

**Do I have to designate one device as the controller?**\
No. Oink uses a peer-to-peer design: the keyboard and mouse connected to any device can control the other devices.

**Can I share trackpad gestures?**\
Yes, but trackpads on Windows have not been tested.

**Does it support clipboard sharing and drag and drop across operating systems?**\
Yes. The clipboard is synced across devices automatically, and you can drag text, images and files directly from one device to another — even straight into apps such as Chrome.

**Do I need to buy a license for personal or commercial use?**\
No. Oink is free software released under GPL-3.0-only with additional terms, so you can use it for any personal or commercial purpose without asking for any further license. If you distribute Oink or a modified version of it, you must provide the complete source code under the same license, keep the original author attribution and license notices, and mark your changes; under the additional terms you also may not use the Oink name to promote derived products. Modifying Oink only for your own use, without distributing it, carries none of these obligations.

## License

This project is licensed under [GPL-3.0-only](LICENSE) with [additional terms](LICENSE-ADDITIONAL-TERMS.md).
