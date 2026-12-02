# rx-switch Architecture

[Chinese](ARCHITECTURE.md) | [Features](README.en.md)

Application 0.1.0, protocol v3, unreleased. The controller captures and routes input; agents receive and inject it. Device identity and layout persist, while each connection gets a fresh session.

## Input

- Both world axes use the controller's screen width as their unit. Each screen is 1 unit wide, with height determined by its aspect ratio.
- Controller layout drags preview edge snapping and save the nearest adjacent position without overlaps. Offsets along an edge remain adjustable; corner-only contact is avoided. Cancellation or a failed save restores the original position.
- Pointer messages carry normalized absolute positions at 250 Hz, falling back to 125 Hz under high RTT or RTT variation.
- Positions, semantic events, and state snapshots share one input model. Adjacent positions may merge; every other message first commits preceding movement, preserving click, drag, and key order.
- State snapshots run every 500 ms. Switching releases the old target and transfers mouse buttons and Caps state; held keyboard keys must be pressed again.
- Disconnects and session errors release input and return control locally. Reconnect starts inactive, and old session commands cannot reach its replacement.
- Windows uses low-level capture hooks and absolute `SendInput`; Raw Input only detects outward motion at the host edge. Tauri uses the `Always` device event filter so the capture thread owns Raw Input registration and window focus does not interfere with keyboard hooks. macOS uses `CGEventTap` and `CGEventPost`, requesting and checking Accessibility and event posting together. The UI continually refreshes permission status and clears resolved permission errors.
- Intentional Caps Lock presses are distinct from lock-state repair. When Caps Lock input-source switching is enabled on macOS, TIS selects the remembered ASCII / non-ASCII source on the main thread. The injector waits for completion with cancellation on shutdown. Reconciliation only repairs lock state; ordinary lock changes post native `FlagsChanged` events.
- macOS keyboard, mouse, and wheel injection share a private event source and explicit modifier flags. Modifier releases are constructed as key-up before conversion to `FlagsChanged`, preventing mouse clicks from inheriting stale Command state after the keyboard has released it.

## Transport

Each agent uses one input TCP connection with `TCP_NODELAY`. SPAKE2 derives keys, ChaCha20-Poly1305 encrypts messages, and contiguous sequence numbers verify order.

A shared Tokio runtime drives TCP readiness and timers for both input and clipboard sockets. Native capture sends through a synchronous, nonblocking Tokio unbounded channel, waking the controller immediately. Connection workers wait for input, accept/read/write readiness, or a pointer/status deadline instead of sleeping and checking every socket each millisecond. PAKE connect/handshake deadlines and reconnect backoff use Tokio timers; native stop flags are checked at most every 10 ms while waiting.

Native input hooks/injection, clipboard access, and disk work retain their dedicated threads. Those threads drive their async network futures alongside the shared I/O driver, keeping blocking platform operations off the runtime worker. Partial headers, bodies, and writes remain in the bounded framer across waits and cancellation. Clipboard body pacing remains 2 ms while sending; idle clipboard workers wait for readiness or their next control check. Wire protocol v3 is unchanged by this migration. Windows → macOS hardware validation remains pending for screen switching, modifier release, and clipboard paste.

Frames contain a big-endian `u16` length followed by a protocol packet, limited to 1024 bytes. The handshake is `HELLO → ACCEPT → CONFIRM → CONFIRM_ACK`; input is processed only after authentication.

The controller sends heartbeats every 100 ms to the active target and every 500 ms to other agents. Agents send every 500 ms; 3 seconds without messages ends the connection. Send queues have capacity and timeout limits. Logs report queue state and injection timing; the UI shows RTT and RTT variation, without estimating IP packet loss.

Initial agent connection attempts share a 5-second window. After an authenticated link disconnects, input is released on detection and recovery lasts up to 30 seconds, with a 1-second delay after each failed attempt. TCP connection and handshake waits share the same deadline; failed attempts never extend it. The user can stop from the window at any time. Expiry ends the session, preserves an actionable error, and reaps old workers so a new pairing code can be used.

TCP loss can delay input during retransmission; position merging only reduces application backlog. Listening ports are chosen from 45890–45999. Both endpoints use the same build.

## Local controller history

After successful authentication, the agent stores the controller device ID, OS hostname, pairing code, and connection time in `~/.rx-switch/controllers.json`. Atomic replacement preserves the previous file on write failures; Unix files use mode 0600. Failed pairing creates no record. Pairing the same device again updates its record, with a limit of 32 controllers. Invalid or unsupported files remain untouched and produce an error.

Startup and switching to the agent role restore the selected record, falling back to the existing last-code behavior when history is empty. With multiple records, a custom hostname/IP list replaces the agent's copy button. Selection persists and fills the original editable code cells; no separate input mode is introduced. Controllers retain their copy button. There is no LAN discovery: changed or expired codes require manual entry.

Protocol v3 carries the controller hostname in the encrypted `CONFIRM_ACK`. Identity and hostname are saved only after key confirmation. Both endpoints must use the same protocol version.

## Clipboard

- Enabled by default, with a persistent live toggle at either end. Sync is bidirectional between the controller and the most recently selected agent. The first sole connection is selected automatically; switching to another agent can share the controller's current local copy. Imported clipboard entries are never shared with a third device. Returning to the host preserves the selection and background transfers; other agents do not exchange clipboard data.
- Supports plain text, RGBA images, multiple files, and folders. File batches are limited to 1 GB (1,000,000,000 bytes), 10,000 entries, 64 path components, and a 1 MiB manifest. Text is limited to 16 MiB and decoded images to 128 MiB. Symlinks, special files, and names outside the shared Windows/macOS filename subset reject the entire batch.
- The authenticated input stream carries fresh random keys, a session ID, and an ephemeral TCP port. A separate connection proves possession of those keys and uses ChaCha20-Poly1305 with contiguous sequence numbers. Every replacement connection gets new keys. Frames are limited to 60 KiB and body chunks to 16 KiB.
- Native clipboard revisions detect changes on each machine. A transfer ID contains the activation epoch, a logical counter, and the authenticated source device ID. Valid incoming versions advance the counter. Concurrent equal counters are ordered by device ID. Wall time and time zones never affect ordering. Each endpoint uses its own monotonic clock for timeouts. Switching or disconnecting cancels unfinished transfers, and old requests and chunks cannot match the new session.
- Text and images up to 64 KiB are sent directly. Larger text and images announce their format and wait for a native clipboard read before requesting bytes. Mac uses an AppKit data provider and Windows uses a clipboard owner window. Unrequested offers expire after 60 seconds. If a native read times out after three seconds, the transfer continues and publishes the result for the next paste if the clipboard revision is still current. Files transfer in the background after the receiver accepts the manifest.
- The receiver checks the local revision before publishing so a copy made during a transfer wins. Imported items carry a private marker. Mac publishes them as `currentHostOnly` and Windows disables cloud upload for those items. Normal local copies retain the system's behavior. Clipboard contention retries every 100 ms, with a five-second limit on publishing completed transfers.
- On-demand clipboard transfers use clipboard protocol v3 and require both endpoints to upgrade. The keyboard and pointer protocol is unaffected.
- Files stream into a private temporary directory. Only a complete validated batch publishes local file paths for pasting into Finder / Explorer. Failed, oversized, or cancelled batches remove their partial cache. The last published cache survives until the next successful sync or application exit; exiting before pasting can invalidate those file paths.
- Background workers handle OS clipboard access, disk I/O, and transfer independently of input queues. Session shutdown cancels and joins workers. Settings shows only the toggle while idle, with status during transfer, after completion, or on failure.
- Input and clipboard listeners log their complete bound IP and port. Connection failures retain the destination IP and port; clipboard errors are logged without repeating the same error on every retry.

## Code

- `clipboard/`: native clipboard, file manifests, temporary cache, and separate encrypted transfers.
- `input/`: platform capture, shared input messages, and injection.
- `net/`: sessions, handshake, TCP framing, encryption, heartbeat, and the shared Tokio I/O driver.
- `layout.rs`: world coordinates, routing, and layout.
- `config.rs`, `state.rs`: settings and runtime lifecycle.
- `tray.rs`: left-click restores the main window; the right-click menu offers About and Quit, with labels following the UI language. macOS uses an SF Symbol template image; closing the main window switches to Accessory activation policy to hide its Dock icon, and restoring it switches back to Regular. About preloads in a hidden Webview at startup, displays only after content is ready, and hides on close. A separate lightweight command supplies version, build, and system information.
- `ui/`: HTML, CSS, and JavaScript interface.
