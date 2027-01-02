# Oink-H privacy notice

Sharing follows the individual controls on each device. When clipboard sharing and sending are enabled, copies can reach other paired computers automatically. Previous Manual and Private work modes no longer override these settings. Review the clipboard switches or pause sharing if you do not want automatic transfers.

Closing the window leaves the host running. Pausing sharing does not unpair devices or delete previously received files or caches. Audio and microphone routing still depend on the chosen devices and operating-system permissions.

## Remote-control software on Windows

Starting in 0.9.8, Oink-H keeps third-party keyboard and mouse events marked as injected by Windows on that PC by default. The local **Forward injected input** switch applies to all such apps; an earlier explicit choice is preserved. This policy uses the event flags, not an inventory of running programs or remote accounts. It cannot identify input that a driver presents as ordinary hardware. Clipboard sharing and files have separate controls.

## Clipboard history and reconnect checks

Starting in 0.9.6, the local backend keeps up to 20 recent ordinary shared clipboard items in memory, with a combined 32 MiB limit for retained text and image data. The history is local to each device, not a remotely browsable or synchronized database. Sensitive, transient, automatically generated and excluded clipboard formats are not retained. **Unmarked text can still contain sensitive information.** Opening history displays bounded previews, source device names and times on that computer. The shortcut is opt-in. No previews or search queries are sent to other devices or reporting services.

Restoring an item copies it to the local clipboard without simulating a paste. Local-origin items can be shared again under your usual settings. Received items are not re-announced. File selections reference the existing originals or received copies and require renewed identity checks, not a second download or a new access grant. Clearing history does not erase the OS clipboard, received files, or the ordinary transfer cache. History clears on pause, disabling sharing, a membership change or backend exit.

The incoming file queue in 0.9.7 keeps progress, the source device name and up to 20 finished batch records in local memory. The queue does not list file names or paths. Opening the queue does not request any files. **Download** explicitly requests the selected current batch; **Cancel** does not remove files already received. Clearing finished records does not delete files or change the clipboard. Pause, disabling sharing, changing membership or quitting resets the queue. Native file reads requested by other applications are independent.

On macOS 15 and later, after unlock the backend may check local access for an offline paired computer using an on-link address already retained for that member. The check connects a UDP socket without sending a payload. macOS owns the consent prompt; the app does not edit the privacy database or change firewall rules. The latency chart retains up to five minutes of per-device timing samples across short link losses in the same group. These in-memory samples are cleared on a group or roster change.

## Device tools in Oink-H

**Oink Drop.** Picking or dragging files stages a local selection for up to five minutes. Local shell helpers and the backend use the original paths. After you choose a paired device and click **Send**, the recipient can see the top-level names, item counts and total size **before** accepting. The offer also includes a digest to verify the file list. Acceptance allows the transfer of the relative directory tree, file sizes, checksums and contents. The sender’s absolute paths are not part of the offer or manifest.

Drop is separate from clipboard history. Its in-memory list shows device and file names. **Clear finished** hides completed rows; the backend may retain a receipt in memory to recognize a repeated request. Accepted files remain in `Downloads/Oink Drop` until you delete them yourself. Clearing the clipboard cache does not remove them.

**Oink Doctor.** The recent analysis uses up to 30 seconds of in-memory connection and display measurements. These samples contain no screen images, file contents, window titles or typed input. A health check does not initiate a file transfer. If either paired device starts **Two-way file test**, the other may respond without a file prompt when both devices allow sending and receiving. Only a fixed test tree generated from a fresh challenge is accepted. The test uses temporary folders, not your files, Downloads or the system clipboard.

**Physical display protection.** Saving a layout or starting an extended display can store a local record of monitor names, hardware identifiers, modes, positions, rotations and the primary monitor. It contains no screenshots. The protection record is not sent to peers. Restore requires local confirmation. If a Mac restore needs rotation, Oink-H sends the selected display UUID and the requested angle to the locally installed BetterDisplay command-line tool.

## Extended displays

Screen Recording access on macOS is optional. The display feature captures the new virtual desktop, not a physical monitor, and does not capture audio. Anything shown on that desktop can be seen on the receiving PC. The paired connection carries session setup; encrypted WebRTC video travels directly between devices. Oink-H does not save a recording or upload the stream. The viewer sends keyboard and pointer input back to the Mac. Audio routing and clipboard sharing have separate controls.

Pairing alone does not let a PC start a display. You can grant that device continuing permission to request one from the Mac device menu, and revoke it there. During an active session, either endpoint can minimize or restore the viewer and change its resolution. These controls cannot start a new session or select a physical Mac screen. Windows stores the resolution preference locally per Mac. When both endpoints support these controls, minimizing pauses new video encoding but the Mac still captures the virtual desktop and can resume sending it. **Minimizing is not a privacy boundary.** To stop sharing the display, close the viewer, stop the display, pause sharing, or quit Oink-H.

With 0.9, a visible session can exchange bounded performance readings (frame rates, encoding and presentation timing, video bitrate and pressure) over its paired connection. These readings do not carry window IDs, titles, paths or keystrokes. The performance panel only reads the current session. The Mac stores the last confirmed display mode locally per pairing.

With 0.9.1 on both ends, timing samples also correlate input sequence numbers, monotonic timestamps and video frame identifiers with the native Windows presentation. These short-lived measurements do not contain key values, pointer coordinates or images. A brief transport loss suspends media and input while reserving the original desktop for up to 30 seconds when both devices use 0.9.7 or later. Older peers may end recovery after eight seconds. Only the same still-running paired apps can agree to resume over a direct connection. Stop or pause sharing to end the session instead.

With 0.9.2 on both ends, the active pair also exchanges recent aggregate counts of input, delivery, capture, presentation and timing matches, plus flags such as whether pointer activity occurred outside the extended display. These diagnostics contain no coordinates or input contents. Counts expire and reset when the viewer is hidden, resized or reconnected. Reconnection retries exchange only session control messages; they do not replay old keyboard or pointer events.

With 0.9.3 on both ends, the Mac can also share the virtual refresh rate, fresh and repeated frame rates, aggregate frame intervals, long-gap counts and average capture callback delay. These readings do not include individual frame timestamps or images.

With 0.9.4 on both ends, the native Windows viewer can report monitor refresh, average frame reception time, average and maximum decode queue time and a count of replaced pictures. No monitor identifier is included. Pinning a viewer affects only that local window and does not grant any remote permissions.

Only the person at the Mac can move a foreground window with the local button, menu or shortcut. For Mac-initiated sessions, Oink-H keeps a small local history of window numbers, process identities and positions, not titles or documents. A later local start to the same paired device may move eligible open windows back onto the shared display automatically. To prevent this, move those windows back to the Mac before stopping. A Windows-initiated request does not read or replace that history.

In 0.9.5, **Work scenes** are separate from automatic window return. Only an explicit local save or update records a scene name, window numbers, process IDs and launch times, display identifiers and window geometry on this Mac. No titles, paths, screenshots or document contents are saved. Scenes are scoped to the original pairing, never sent to the viewer and never applied automatically. You can delete them from the scene menu. Undo keeps the last switch in memory for the current session. Moving a window onto a live extension makes it visible on the paired PC.

Starting in 0.9.6, saving or updating a scene can also store the local bundle identifier of an eligible single-window application. Only **Match by app** uses that identifier, after confirmation. It may put a different document from a restarted application on the shared display. Automatic return and ordinary scene selection never guess a replacement. The local arrangement picker exposes app names, ordinals and short-lived selection tokens to the Mac interface, not document titles or paths. The tokens are scoped to that display session, used once and expire after two minutes.

## Original Oink reporting and services notice

Crash and performance reporting is **off by default**. If you opt in, Oink sends
limited reports to **Sentry, our processor, in its EU data region** to help diagnose
faults and improve performance. Reports may be queued and sent later, including
after restarting Oink. Builds without reporting configured send no reports.

- **Crash reports** include the app version and build, affected Oink component,
  crash category and, when available, a numeric exception code and locations in
  Oink code (build identifiers and offsets, or source file and line numbers).
  Crash reports may include the exact OS version and build, the internal name of
  the thread that crashed, the names and code locations of operating system
  modules, and the system exception name. Reports exclude your file names and
  paths, device name, user name and exception messages.
- **Performance reports:** sampled durations and timing histograms for input,
  connections, drag and drop, and audio, with fixed categories such as platform,
  direct/relay connection, transport, and codec, plus app/build and broad OS version.
- Both use fresh random report identifiers and an occurrence time rounded to the
  hour; performance reports also include measured durations. There is no persistent
  installation or device identifier.

These reports never include screen, clipboard, keyboard/mouse, audio, or file
content, logs, breadcrumbs, error messages, raw crash dumps, memory or local
variables. Raw crash data is processed locally into the limited fields above.
Oink includes no IP address in the payload and explicitly disables Sentry's IP
inference. Sentry still sees the connection's IP address when receiving HTTPS traffic.

Reports are retained **up to 90 days, per the Sentry project's retention**. Local
diagnostics stay on your devices; Oink can gather diagnostics from paired devices
into a local bundle. Bundles are uploaded to us only when you choose to share them;
enabling reports does not upload them.

Turn reporting off at **Settings → Diagnostics → Send crash and performance reports**.
This stops collection and sending and clears pending local reports. It cannot
recall reports already sent.

At startup, Oink downloads the sponsor QR image from oink.hachiwii.com; this request contains no personal data beyond the IP address any web request reveals.

Contact: [legal@hachiwii.com](mailto:legal@hachiwii.com).
