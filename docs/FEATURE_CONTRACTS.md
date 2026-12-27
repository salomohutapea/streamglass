# Contracts for new features

These are current constraints and extension guidance, not a second API specification. Use [architecture](ARCHITECTURE.md), [workflows](WORKFLOWS.md), and [MCP](MCP.md) for existing behavior and payload examples. Last source review: 2026-10-29.

## Ownership and communication

| Boundary | Owner and rule |
| --- | --- |
| Traffic forwarding and retained records | Rust engine (`crates/streamglass-proxy`, `crates/streamglass-core`); UI and MCP must not implement independent forwarding behavior |
| Management API | `crates/streamglass-api` (`server.rs`); authenticated loopback access, validated inputs, bounded responses |
| Desktop privileges and runtime | `crates/streamglass-app` (`runtime.rs`, `bridge.rs`) and `crates/streamglass-platform`; never expose arbitrary shell or filesystem APIs |
| Scripts | In-process QuickJS sandbox via `crates/streamglass-scripts`; keep runtime/resource limits and output validation |
| MCP | `crates/streamglass-mcp` (`tools.rs`, `traffic_tools.rs`, `server.rs`); shares core state/validators and owns authenticated `/mcp` transport |
| Presentation and editor drafts | GPUI (`crates/streamglass-ui`); the engine remains authoritative about whether a gate is pending |

When adding an operation, trace it through the core model/validation, API route, persisted configuration, `UiBackendBridge` + GPUI views, and relevant MCP tool. Expose suitable traffic operations through MCP; OS certificate installation and unrestricted local file access are not part of the current MCP boundary.

## Forwarding is different from retention

- Opaque HTTPS tunnels expose destination metadata, not endpoints, status codes, bodies, or SSE events. Their CONNECT status is not an origin API response status.
- Enabling SSL inspection affects new connections after existing matching opaque tunnels are interrupted. Never relabel historical encrypted records as decrypted requests.
- TLS inspection does not decrypt application-level encrypted payloads. Preserve those bytes and allow raw text/base64 views where available.
- Capture limits and preview pagination must not silently truncate bytes sent to the client. Mark missing retained content explicitly in views and exports.
- Request and response bodies over the 8 MiB buffering threshold (and compressed bodies under 8 MiB on the wire that expand past 8 MiB decoded) spill raw wire bytes off the forwarding path to `<data_dir>/bodies/<flow-id>.<req|resp>` with owner-only (`0600`) permissions, while the SQLite capture row keeps only the 64 KiB preview, wire/decoded sizes, `bodyStored: true`, and `bodyFile` (never inlining huge bodies into SQLite). Forwarding chunks never await disk I/O and never drop chunks silently; disk write failures fall back to a 64 KiB preview with an explicit warning. `EngineState::load_full_body` / `load_raw_body` decode `Content-Encoding` (`gzip`, `deflate`, `br`, `zstd`, or `identity`) lazily on read for the inspector, MCP `get_capture`/`export_capture`, exports, Copy as cURL, Compare, and Replay. Breakpoint and rule body editing remains unavailable above 8 MiB. Spill files are deleted on capture delete, clear, eviction, and session shutdown without saving; saving a session copies referenced spill files into `<data_dir>/bodies/sessions/<session-id>/` and deleting a session removes them; startup cleans orphan files. Untrusted `.sgsession` imports strip external `bodyFile`/`eventsFile` references.
- SSE events beyond the in-memory `MAX_CAPTURE / 2` (16 MiB) budget spill as NDJSON lines to `<data_dir>/bodies/<flow-id>.events.ndjson` instead of being dropped, and are lazy-loaded by the SSE tab, exports, and MCP `get_capture_events`/`get_event_content`. Compressed SSE streams still bound incremental Brotli decoding to steps of at most 64 KiB.
- Do not buffer an entire long-lived SSE response to implement search, export, throttling, or a new viewer.
- Preserve duplicate headers using header pairs. Keep content encoding and length consistent when applying edits; reuse current mutation helpers.

## LAN access and MCP approvals

These controls came from the 2026-10-29 hardening. Keep them when changing proxy or MCP behavior.

- New profiles listen on `127.0.0.1` (`listenHost`); the user opts in to `0.0.0.0` in Settings. MCP is off until enabled; `mcp.json` starts as `{enabled:false, token, approvedRedirects:[]}`. Existing profiles keep stored values.
- `crates/streamglass-core/src/lan_guard.rs` owns LAN policy. While LAN access is on, a non-loopback client must be in `settings.lanDevices` (IP addresses), otherwise the connection is refused with `client.error` and recorded as a request in the state summary (`lanRequests`: at most 32, not persisted). Approving writes `lanDevices` through `/api/lan-devices` or `UiBackendBridge::settings_resolve_lan_device`. An approval lasts `DEVICE_TTL_SECONDS` (24 hours) from when it was given: `settings.lanDeviceApprovals` maps address to approval time, `LanGuard::prune` drops expired addresses before every membership check and state summary, and allowing again renews. `settings.lanDeviceExpiry` (default true, a boolean accepted by `/api/settings`) turns this off; turning it back on starts a fresh 24-hour window for every device. Devices approved before this existed start their 24-hour window on first prune. `lanDeviceApprovals` is engine-owned and not writable through the settings route; the state summary carries `lanDeviceTtlSeconds`. The main window asks in a modal Device approval popup (oldest request first; Enter never allows, and Esc only hides it until that device tries again); it is suppressed while Settings, Connect a device, the welcome tour or the walkthrough is open, and Connect a device shows the same request inline for physical devices. Loopback clients (this Mac, simulators, `10.0.2.2`, `adb reverse`) are never restricted.
- Apart from the This-Mac dev-server exception below, approved LAN devices cannot reach non-global destinations (loopback, private, link-local, CGNAT, ULA, multicast, reserved) unless matched by `settings.lanAllowedDestinations` (host wildcards, IP addresses or CIDR ranges; `*`, `*.*` and `/0` rejected; at most 100). The proxy checks every resolved address before connecting and checks the peer actually connected (`crates/streamglass-proxy/src/proxy.rs`). Do not add a path that connects before these checks run. Public IPs behind a VPN are not detected.
- Physical Android setup never applies a global proxy. USB and wireless ADB can prepare the CA, and USB can create a Metro reverse. The phone uses the manual per-network Wi-Fi proxy guide. The restore journal can recover an earlier Streamglass-owned global proxy via the phone’s current ADB transport, and bulk Revert also restores owned Mac proxies. Unavailable devices keep their restore records.
- Device routing stays active while capture/rules are paused. When dialing upstream, a loopback peer identified as an Android emulator targeting Android's `10.0.2.2` host alias connects to `127.0.0.1` on the same port for HTTP, CONNECT/TLS and WebSockets; URL, Host and TLS SNI retain the original destination. Mac apps, iOS simulators and unattributed clients keep their original destination. Captured alias requests receive an editable note explaining the route to this Mac.
- This-Mac destinations (localhost, loopback ranges and addresses assigned to Mac interfaces) have a hard LAN port boundary, even with destination approval: only `crates/streamglass-core/src/lan_guard.rs:DEV_SERVER_PORTS` (3000, 3001, 4200, 5000, 5173, 7000, 8000, 8080, 8081, 8888, 19000, 19001, 19002, 19006) are allowed, plus plain HTTP requests to this Mac's non-loopback IP literal on Streamglass's own actively running phone setup-site port (`LanDestinationPolicy::setup_port`, never loopback, DNS-rebound hostnames, `CONNECT`/HTTPS, or a stopped setup port). Metro on 8081 is available after device approval. Other dev ports additionally require a saved destination approval. The current proxy and management API ports are always blocked for LAN clients. HTTP and CONNECT handlers return explanatory 403 responses before connection; pre-connect and post-connect checks enforce the same boundary for final destinations and DNS rebinding. Loopback peers remain unrestricted.
- The phone setup site answers only a `Host` header that is one of the Mac's LAN IPv4 addresses (421 otherwise) and shows the CA's SHA-256 fingerprint. It runs only while `Settings::lan_access_enabled()`: it starts automatically while LAN access is on, rebinds if `proxyPort` changes, `devices_setup_site` refuses to start it when LAN access is off, and the runtime's setup-site follower (plus `settings_update`) closes it immediately when LAN access turns off (any path); quit closes it too.
- Revocation closes open LAN connections. Removing a device in Settings or denying it closes that device's connections. 24-hour expiry goes through `EngineState::prune_lan_devices` (state summaries and desktop snapshots) or `LanGuard::prune` inside proxy checks; both return or queue the expired devices' connection IDs, and every caller closes them (`take_closed_lan_connections`). Removing any `lanAllowedDestinations` entry closes every tracked non-loopback connection (`LanGuard::lan_connection_ids`), because connections are tracked per client, not per destination.
- MCP actions that send traffic or widen access wait for in-app Allow. Deny is the default, requests expire after 120 seconds, and at most eight can wait. When a new approval request arrives (tracked by approval ID in `McpApprovalActivationTracker` in `crates/streamglass-ui/src/window_manager.rs`, so re-renders, countdown ticks and already-shown requests do not re-trigger), Streamglass unhides/unminimizes and focuses the main window, reopening it if it was closed (`cx.activate(true)` + `window.activate_window()`), requests user attention (Dock bounce via `NSApp requestUserAttention:`) if activation is not possible, and arms a 1-second keyboard guard (`AutoActivationKeyGuard`) that ignores Space on Allow alongside the permanent Enter block while leaving mouse clicks and Deny/Esc immediate. Replay, sensitive Map Remote, Map Local and response Rewrite rules, widening script scope, new TLS domains and loading workspaces require approval. For breakpoint edits that change the destination, HTTP response or SSE event, the engine validates the edit and verifies a proof bound to that gate and edit. Older server approvals are display-only. MCP restricts TLS wildcard syntax and uses a compare-and-swap baseline when updating TLS patterns. MCP `load_workspace` reuses the same broad-pattern check (`refuse_broad_tls_additions` in `crates/streamglass-mcp/src/tools.rs`) before prompting, lists what the workspace turns on (`approval_text::workspace_summary`, at most 10 items per list), and loads only if the saved configuration still matches what was approved (`WorkspaceService::load_if_unchanged`). Desktop settings and desktop workspace loads remain configurable. Approval text built from client-chosen names, ids and patterns goes through `crates/streamglass-mcp/src/approval_text.rs`: control, line-breaking and invisible characters are escaped, names are capped at 80 characters, and each rule section shows match and destination or response before the name. MCP refuses such characters in new names (`tools::parse_name`); stored names are not revalidated on load. The UI also escapes line breaks in prompt titles and detail labels (`visible_line`). Rotating the MCP token closes active MCP sessions and invalidates the old credential.
- Quitting restores saved Mac system proxy settings that still point at Streamglass; stopping the proxy listener also restores them and starting it reapplies them through Mac monitoring. A saved local proxy that no longer accepts connections is restored as off, on quit and with Disable capture. Every way of quitting counts: ⌘Q, closing the last window, the Dock menu, AppleScript, logging out and restarting. `launch_desktop` registers a GPUI quit observer that runs `UiBackendBridge::shutdown` synchronously, because macOS ends the process without returning from `Application::run`. Shutdown clears live captures except pinned and saved ones (`STREAMGLASS_KEEP_CAPTURES=1` keeps all), restores the Mac before Android devices, and bounds every step so logging out is not held up.
- On system wake (`PowerWakeMonitor` in `crates/streamglass-platform/src/power.rs` calling `recover_after_wake` in `crates/streamglass-app/src/runtime.rs`, or `POST /api/wake`), `ProxyRuntime::wake` closes every live proxy connection except those holding a paused breakpoint, because keep-alive connections can be half-open after sleep or a network change and clients would otherwise keep waiting on them. In-flight requests end with `WAKE_RESET_REASON`; tunnels finish as complete. A listener that stopped while asleep restarts on the same port. Mac monitoring then reapplies the system proxy (`reconcile_monitor(true)`). A proxy the user stopped stays stopped and its system proxy stays released. `spawn_system_proxy_follower` in `crates/streamglass-app/src/runtime.rs` follows the `proxyEnabled` setting: turning it off calls `DeviceService::release_system_proxy`, and turning it back on calls `restore_monitor(false)`. Mac monitoring never points the Mac at the proxy port while Streamglass isn't listening on it. The follower also calls `restore_monitor(false)` when the listener starts after a port conflict; other listener restarts trigger neither. At launch, `spawn_launch_monitor_restore` calls `restore_monitor(true)` in the background: when Mac monitoring was enabled, it starts the listener if needed and reapplies the system proxy that quitting restored. Shutdown cancels it before quit-time restoration.
- When the Mac's addresses change (another network, a VPN), `ProxyRuntime::network_changed` stops reusing upstream connections opened before the change. Responses in progress continue; new requests dial again.
- An open WebSocket keeps its client connection registered, so stopping the proxy, waking the Mac or removing a LAN device closes it. A failed upstream WebSocket connection answers 502 and marks the capture with the reason.
- If another app holds the proxy port, the traffic table, footer, Settings and Connect a device name the port. Starting again (Try again, the capture button, ⇧⌘K, the API or MCP `proxyEnabled: true`) retries the same port.

## Device setup

- `crates/streamglass-ui/src/windows/connect_device.rs` presents This Mac, iOS and Android; platform tabs default to the real-device guide, while explicit simulator/emulator links remain available. Manual phone setup uses the LAN proxy and certificate QR page with inline approval and separate HTTPS, Metro and traffic evidence. Installation confirmation is not proof of HTTPS trust.
- This Mac shows the saved monitoring state, the applied HTTP/HTTPS proxy, and observed Mac traffic separately. It checks the active public CA's SHA-256 fingerprint in Keychain and asks macOS to evaluate SSL trust. A failed status lookup leaves the result unknown.
- `crates/streamglass-platform/src/lan_addresses.rs` reads the Mac's LAN IPv4 addresses (`getifaddrs`), most reachable first. The app runtime re-reads them every 2 seconds into one shared list and pushes a snapshot when it changes. The toolbar, Settings, the setup QR code, the setup page's Host check and app attribution all use that list; do not cache an address elsewhere.
- `crates/streamglass-platform/src/device_setup.rs` saves Android global proxy settings before setting the emulator alias, USB loopback or wireless LAN address. It journals owned reverses, temporary system CA mounts, the hash-named copied `.crt` and whether it rooted adbd for Revert; reverses are created after `adb root`, which drops them; changed external proxy settings are not overwritten. Rootable images get temporary system trust; other devices require user installation. Simulator Connect installs the public root certificate and enables Mac monitoring. The simulator card offers an explicit reboot after certificate installation. Reboot targets the selected booted simulator and preserves the saved proxy setup. Revert leaves simulator trust installed and restores an owned Mac proxy when no other simulator needs it.
- A missing proxy permission (`PlatformError::ProxyPermission`, mapped to `BridgeError::Denied`) is not an error in Connect a device. `ConnectDeviceWindow::run` (via `ui::spawn_bridge_typed`) turns `Denied`, a `partial` simulator-prepare reply, or a simulator proxy step of `manual` into the manual proxy panel (steps, an Open Wi-Fi/Network settings button and copy buttons) instead of a red banner. Simulator Connect without permission keeps the certificate, records the proxy step as `manual`, returns `ok: true` and saves its setup so auto-connect does not retry. Background monitor failures of this kind set `DeviceListResponse::monitor_needs_manual_proxy`, which hides `monitor_error` on the Mac page in favour of the same panel. `MacProxyCore::configure_network` may elevate only for an explicit **Disable capture** by an administrator. Enabling, monitoring, launch, port recovery and quit never do, because a proxy that needed a password to turn on could not be restored silently.
- Metro defaults to auto, probing `127.0.0.1:8081/status`; always and off override display and setup. Android emulator and USB connections add a Metro reverse when enabled; Wi-Fi uses the LAN route. Reapply defaults on for emulator and USB reconnects, revert on quit defaults on for adb setups, and auto-connect for new emulators and simulators defaults off. Manual Wi-Fi proxies cannot be reverted by Streamglass.

## Device attribution for loopback clients

The iOS Simulator, the Android Emulator (`10.0.2.2`) and `adb reverse` all reach a `127.0.0.1` listener over loopback, so the client address cannot tell them from the Mac.

- A record's `device` is still the client address. Loopback records can also carry `deviceId`, `deviceName` and `deviceKind`, resolved per connection by `crates/streamglass-platform/src/applications.rs` and `socket_owners.rs`. The lookup finds the process that owns the client socket (via in-process `libproc` first, falling back to `lsof` and `ps`):
  - A path under `CoreSimulator/Devices/<UDID>` or `XCTestDevices/<UDID>` gives `ios-simulator:<UDID>`. Runtime processes outside that folder, such as Safari, WebKit networking and `nsurlsessiond`, use the `launchd_sim` parent's bootstrap path. The name is the simulator's `device.plist` name and runtime, for example "iPhone 16 Pro (iOS 18.2)".
  - `qemu-system-*` or `emulator` gives `android-emulator:<AVD>`, taken from `-avd` or `@name`. The name is the AVD's `avd.ini.displayname`, or the AVD name with spaces for underscores.
  - Newer emulators send guest traffic (`10.0.2.2`) through one shared `netsimd` daemon, whose socket names no AVD. `netsimd` gives the AVD of the running `qemu-system-*` process when exactly one AVD is running, otherwise `android-emulator:unknown`. Like `qemu` and `adb`, it is a relay and is never shown as an application.
  - The adb server gives `android-device:<serial>` when exactly one online device reverses the proxy port. An emulator serial maps to its AVD id. Otherwise the record gets the shared `android-device:adb`. The resolver runs only the SDK's adb (`find_adb` in `crates/streamglass-platform/src/devices.rs`), never the binary at the socket owner's path.
  - A simulator process whose UDID cannot be found becomes `ios-simulator:unknown`. Every other Mac process has no device and stays under the Mac's address.
  - Simulator apps are grouped by bundle identifier when available, so reinstalls keep one Applications entry. Apps without a bundle identifier use their executable's app bundle path.
- The socket lookup includes closing TCP connections whose client socket still has a process owner. If that socket is gone before the lookup, the record stays under its address.
- Only loopback clients can receive a resolved device identity (`deviceId`, `deviceName`, `deviceKind`), validated for a known prefix, a 1–128 character name without control characters, and a matching kind and platform. A LAN client cannot claim one. Records start under their address and switch when the lookup answers. During capture pause, only Android alias routing initiates a lookup.
- `devicePlatform` in state rows comes from `deviceKind` first, then the user agent. Device fields are display and filter data only. LAN-guard policy, LAN approvals and the network profile's `deviceId` still key on the client address.
- The effective device id everywhere (sidebar, device filter, `DELETE /api/records?device=`, MCP `list_captures`/`clear_captures`) is `deviceId`, falling back to `device`. Deleting `127.0.0.1` therefore leaves simulator and emulator captures alone. Saved sessions keep the three fields.
- The proxy runs up to 16 local lookups at a time and admits up to 64 additional requests into a bounded queue. Lookup queueing and socket scans run in the background. When a shared scan misses a socket, the resolver shares a newer scan for the retry. Once an identity is resolved, later response saves preserve it. Connections with no confirmed owner stay under their peer address.
- On macOS the resolver reads socket owners in-process through `libproc` before falling back to `lsof`. It first checks the 16 most recent socket owners, then every process; a full scan takes milliseconds instead of the hundreds `lsof` needs, so connections that close soon after a reply are still found. An identity found this way is reused for five seconds per owner process and proxy port. If the native scan finds no single owner, the `lsof` scan runs as before.
- A proxy-generated reply (an upstream connect failure, a malformed request, or another `plain_response`), a reply carrying `Connection: close`, or a request that fails without a response waits up to 500 ms for a pending lookup on its connection. The client cannot close its socket before the reply arrives, so the lookup can still find the owner. Upstream replies on kept-alive connections are not delayed, and connections without a lookup, including those accepted while capture is paused, never wait.

## TLS failure diagnostics

When the engine terminates TLS (SSL inspection) and a handshake fails, `tls_failed_client`/`tls_failed_server` record `tlsFailure: {side, reason, at, likelyCause}` on the CONNECT/tunnel record, creating an error tunnel record if none exists (nothing is recorded while capture is paused). `likelyCause` is `untrusted-ca`, `pinning`, `protocol`, or `unknown`; it is a heuristic (client disconnects mid-handshake, or repeated rejections from a device that completed other handshakes, suggest pinning). A zero-request inspected connection that closes after the handshake is flagged `closed-after-handshake` only when that `(device, host)` has no decrypted HTTPS requests; redundant parallel/coalesced connections (for example OkHttp HTTP/2 pooling) on an already-decrypted `(device, host)` drop their unpinned provisional tunnel instead of reporting a false TLS error. The table shows a warning badge and a "TLS errors" quick filter; the Overview callout lists per-platform fixes and a button that removes covering patterns from `tlsDomains` through the existing settings API. Diagnostics never change forwarded bytes.

## Pause, rules, and gates

Scripts run before the matching breakpoint presents the resulting message. Request, response, and event stages have distinct edit capabilities: an event cannot change HTTP status or headers already sent. New breakpoints created in the Breakpoints editor pause at request and response by default; scripts default to request. Saved rules and explicit MCP `stages` are unchanged.

Breakpoint gates have no timeout. They wait until continued or dropped by the user or MCP, released by pausing capture, or ended by proxy stop, client disconnect or app quit. All pending gates are shown in a single Breakpoints window (oldest first, live wait time); resolving one selects the next, and the window closes about 2.5 seconds after its last gate is resolved if no new gate arrives. A gate whose flow ends in an error without being resolved there (typically the client or server disconnecting on its own timeout) stays in the list in its place, marked Disconnected, and stays selected if it was being edited. Its editor keeps the draft read-only under a warning that states how long it was paused, the reason, and that the request can no longer be sent or the device can no longer receive the response or event. Continue and Drop are replaced by Dismiss and no resolve call is made for that token; the window closes only after such entries are dismissed. This is renderer state only: the engine remains the authority on what is pending. A newly arrived gate activates the app and focuses the Breakpoints window (`WindowRegistry::decide` returns `focus: true` for automatic `Paused` routes, and `window_manager::open_route` calls `cx.activate(true)`), whether it opens the window or routes into the open one; at the window cap automatic arrivals are still dropped silently.

**Pause capture and rules** is pass-through: no new capture, breakpoints, or scripts. Waiting gates release their original values and unsent transformations are discarded. Already-transmitted edits cannot be undone. Requests begun paused and streams switched to pass-through retain that mode until completion. **Stop Proxy** instead interrupts traffic.

Map Local and network conditions also honor pause.Map Remote, Rewrite and Block follow the same rule: nothing applies while paused, and a flow marked pass-through never receives them. Their order is Block, Map Local, Map Remote, request Rewrite, upstream, response Rewrite; response body replacement is limited to complete UTF-8 non-SSE bodies of at most 8 MiB (compressed bodies are decoded with the bounded decoder, and the decoded size counts) and otherwise forwards the original bytes.  An unsent mapped response returns to the origin path when pause releases its response gate; network waits are cancelled. Do not add a separate toggle that appears paused while an engine tool still alters traffic.

The Breakpoints queue rail has two bulk actions. **Continue all unmodified** releases each queued live gate that has no local draft edits, sequentially and with progress, by sending a Continue with no value, so the engine forwards the original message byte for byte; edited gates stay paused with their drafts. **Drop all** asks for confirmation inside the window, then drops every live gate (Disconnected entries stay until dismissed). A gate that closes or is resolved elsewhere mid-run is counted as already closed and skipped; an engine error is reported and the run continues, except that an unavailable engine stops it. While a bulk run or the confirmation is open, single-gate Continue/Drop and the auto-close are paused. Both actions work only on live gates, so pass-through is unaffected.

Request and response headers in the Breakpoints editor can be edited as a **Table** (add, edit and remove rows) or as raw **JSON** `[["Name", "value"]]` pairs. The table serializes exactly like the engine's header JSON, so duplicate names, order, empty values and Unicode survive switching modes; invalid JSON keeps the editor in JSON mode and shows the error inline instead of switching.

Paused window keyboard: ⌘↵ continues a live gate or dismisses a disconnected item, ⇧⌘⌫ drops the selected gate (only while it is still held), and ↑/↓ step through the queued gates when focus isn't in a text field. Drop connection sits at the left end of the footer, away from Continue. Live wait times turn amber at 30 seconds and red at 60 seconds; the one-second ticker runs only while a live gate is queued. Disconnected and locked request/response/event fields use read-only inputs and editors (`.readonly(true)`) so their text remains focusable, selectable and copyable. In the rule editor ⌘S or ⌘↵ saves.

The rule windows have no window footer: list actions are in the bar above the list, and the form shows its Cancel / Save bar only for a new, changed or capture-seeded draft (`form_footer_visible`). The list reuses the traffic table's selection model (`TableSelection`) over the visible rules, never folders; ⌘-click and ⇧-click only select and never change the open rule, and `RuleTreeEvent::ShareRules` exports the selection in list order.

Leaving a changed rule draft (selecting another rule, Add rule, Cancel, ×, ⌘W, the red button or Quit) asks **Save / Discard / Cancel**; an untouched new rule doesn't ask. A save that fails, is invalid or conflicts keeps the window and the draft open. Deleting a rule offers an inline Undo that restores its folder (if it still exists) and position through the same revision-checked write.

`crates/streamglass-ui/src/focus_return.rs` remembers the app in front when a held request brings Streamglass forward and activates it again when the paused window closes with focus. Settling in another Streamglass window forgets it. It applies to the paused window only; every other window keeps the macOS default.

Gate tokens are the authority for Continue/Drop. Reject stale or duplicate resolutions, including concurrent UI/MCP submissions. Continue should apply the current validated draft, support Command+Enter, and close the editor after success. Validation failures must leave the editor open with its draft intact. Closing the editor alone is not a resolution.

The inspector stays read-only; edits use detached windows. Request context remains available beside response/event editing, and prior SSE events remain read-only and copyable. Request/Response tabs add read-only structured views (query, form, multipart, cookies, Set-Cookie, image preview via data URL) with a Structured/Raw toggle; records carry `requestSize`/`responseSize` (decoded bytes, null if unknown) plus `...Encoded` sizes.

## Timing details

`crates/streamglass-core/src/timings.rs` stores `record.timings` (epoch milliseconds plus derived durations) when the response hook runs: `requestStart`, `requestSent`, `responseHeaders`, `responseEnd`, upstream `connectStart`/`tcpSetup`/`tlsSetup`, and `connectMs`, `tlsMs`, `requestMs`, `serverMs`, `downloadMs`, `pausedMs`. Missing values are omitted (reused connections have no handshake). `requestSent` is the later of the request hook releasing the request (after rules and breakpoints) and the upstream handshake completing, so breakpoint time never counts as `serverMs` (`responseHeaders - requestSent`); it is reported as `pausedMs` and response-side pauses are removed from `downloadMs`. This is an approximation of the upstream send, not a socket-level measurement. Capture-list summaries carry `serverMs`; the optional Server time column and the Overview Timing waterfall render it with the Duration format. Timings are observational and must not change forwarded data.

SSE events carry `gapMs` (time since the previous event; the first is relative to response headers) and `sseDiagnostics.gapStats` holds `count/minMs/avgMs/p95Ms/maxMs`. The Events view flags gaps over 3x the median (needs 4+ gaps). MCP `get_capture` metadata, `get_capture_events` and `get_sse_diagnostics` expose these fields without new tools.

SSE connection status comes from `SseStatus` in `crates/streamglass-core/src/models.rs` and `crates/streamglass-proxy/src/sse_stream.rs`: `connecting`, `open` and `streaming` while live, then one of `server-closed`, `client-closed`, `server-dropped`, `stream-reset`, `proxy-closed` or `error`. When a stream ends, the engine stores `sseDiagnostics.endReason` as that code, `endDetail` as the original message, and `endedAt`, once. Capture rows and `/api/records/{id}` add `sseStatus`. The proxy's error text is the source of the end side; HTTP/2 resets distinguish client `CANCEL` resets from server resets. Streamglass marks a flow `proxy-closed` before killing it. Older captures keep the raw message in `endReason` and are classified when read.

## SSE and body handling

Use `crates/streamglass-core/src/sse.rs` and `crates/streamglass-proxy/src/sse_stream.rs`.

Preserve incremental UTF-8 and line framing, event order, multiline data, comments, IDs, retry fields, supported compression, and incomplete EOF behavior. An untouched event should keep its original wire bytes. A retained event is not proof that the entire response has completed.

Large REST responses and oversized SSE events have different retention/edit policies. Consult the current constants and [large-response guide](WORKFLOWS.md#large-responses); do not duplicate numerical limits in new features. A preview must never become a full replacement body or complete fixture without an explicit completeness check.

## Persistent data and concurrency

The engine owns capture/configuration storage under the selected application-data profile. Add backward-compatible defaults for new fields. Do not reset old profiles, replace the SQLite database, or drop unrelated configuration on upgrade.

Capture persistence is write-behind. The in-memory engine state is authoritative, and SQLite writes are queued to a background writer that commits a batch after about 4 ms (or 1,024 operations) and coalesces repeated writes of one record. Reads, exports and imports flush the queue first, so they see all earlier writes, and `Storage` flushes on drop. A crash can lose the last few milliseconds of queued capture writes; do not assume a write is on disk when a mutator returns. Write failures are counted (`write_error_count`, `last_write_error`) rather than raised to the request. SSE capture writes are additionally batched in a 20 ms window, which never delays forwarding to the client. Record bodies of 8 KiB or more are serialized by the writer at commit rather than when the mutator returns, and a large request body (16 KiB or more) on a flow no rule can change has its pending record saved in the background while it is forwarded; a clear or delete issued before that save lands still removes the capture. UI record-update events are coalesced in a 33 ms window (one event per record, latest SSE count), so inspector live updates can lag by up to that much.

Code that changes rules, traffic tools, scenarios or `capture_paused` must go through the engine mutators (or call `EngineState::changed(None)`), so the lock-free published view the proxy reads is republished.

UI windows and MCP clients can edit rules concurrently. Follow the existing rule-update path and its concurrency handling. Keep stable rule/folder/flow identities; array position is not a durable identifier.

`CaptureRecord::saved` (row `saved`) puts a capture in the sidebar's Saved library. `CaptureRecord::is_kept` (pinned or saved) is what retention, the pinned budget, `clear_unpinned_captures` and device Clear check, so saved captures are kept exactly like pinned ones; explicit deletes still remove them. Saved filters accept `library: "saved"`.

The inspector never cancels an in-flight detail read for the same capture: a newer row revision sets a flag and reads again once the current read finishes, so a capture that keeps changing cannot leave the Request/Response tabs on "Loading". When the engine reports a capture the table still lists as missing, the inspector retries a few times, then shows an error instead of "Loading". Every code editor (`CodeViewer`, Breakpoints, Rule Editor, Compare, Custom Fields, Codecs, Replay, Create Mock, Share, Map Local, Block, and Journeys) uses `components::editor_support` with `.scroll_beyond_last_line(Some(0))` so there is no blank half-viewport gap below the last line: Find changes first unfold and scroll the editor's own viewport to the active match (`EditorSearchFollower::sync`), and `CodeViewerEvent::RevealMatch` reports bounds clamped inside the editor box so the inspector pane only scrolls when the editor/match is off-screen. Vertical scroll wheel events at an overflowing editor's top or bottom edge chain into the enclosing pane's `ScrollHandle` instead of being trapped by the editor. All code editors expose Monaco-compatible shortcuts (`⌘F`, `⌥⌘F` / `⌘⇧H` Replace on editable editors, `⌘G` / `F3` Find Next, `⇧⌘G` / `Shift+F3` Find Previous, `⌥⌘↵` Replace All, `⌘D`, `⇧⌘L`, `⌘L`, `⇧⌘K`, `⌥↑`/`⌥↓`, `⇧⌥↑`/`⇧⌥↓`, `⌘/`, `⇧⌘↵`, `⌘Y`, `⌥⌘[`/`⌥⌘]`). When the inspector shows a non-tunnel capture, its top bar displays `[METHOD] [STATUS REASON] URL` on a single line with copy/layout/export controls, and splits into a table-bordered resizable 50:50 Request / Response layout (left/right when docked below or detached; top/bottom when docked on the right; double-click splitter resets to 50:50). The Request pane exposes horizontally scrollable inline parameter tabs (`Overview`, `Headers`, `Query`, `Body`, `Cookies`, `Raw`) and the Response pane exposes (`Headers`, `Body`, `Set-Cookie`, `Raw`, `SSE`, `Console`) with table-bordered key/value grids, grouped Proxyman-style `Set-Cookie` attribute rows, syntax-colored `Raw` HTTP wire views, full-height `Body` code editors, and lazy hydration of both active panes. Traffic table rows (single or multi-selection) can be dragged onto the sidebar's `Pinned` or `Saved` items (both expanded and collapsed rail) to pin or save them.

Each capture carries `seq`, its session request number for the `#` column. `EngineState::save_prepared` assigns it the first time a record is saved, keeps the stored number when a writer saves its own copy without one (or with a stale number from before a renumber), and adds it to the prepared payload without serializing the record again. Reopening Streamglass (`EngineState::open`), clearing traffic (`clear_unpinned_captures` / `discard_captures`), or explicitly deleting captures (`delete_records`) renumbers remaining retained captures sequentially from 1 (oldest first) and resets the next number to one past the last retained capture; automatic retention eviction does not renumber. Single-record exports (`crates/streamglass-core/src/export.rs`) name files `{seq}_{YYYYMMDD-HHMMSS local}_{normalized path}_{curl|request|response|event}.{ext}`, falling back to the short record id when `seq` is missing.

`/api/state` rows (and `EngineSnapshot` in `crates/streamglass-ui/src/bridge.rs`) carry no icon data; icons are in `applicationIcons`, keyed by application id. A mutation that changes a row must go through the engine's persistence/revision helpers so snapshots and polling etags stay consistent. `/api/records/{id}?compact=1` omits `raw` and `rawBase64` from events, so exports and MCP read the full record instead. With `since`, `/api/state` returns `delta: true`, the changed `rows` and the full `ids` order instead of `records`. Retained events are append-only: code that appends must save, and code that removes events must shorten the list, which rewrites the stored rows. Custom fields follow the same rule: a state row carries `fields` only when a configured field matches, `productivity.fields` in the state summary is the field count, `GET/PUT /api/productivity` uses `fields` (not `watches`), and `/api/analysis` rows carry `fields`. Row values are filled in asynchronously by a background worker, capped at 256 characters, with `summaries` (`[N items]`, `{N keys}`) for arrays and objects; `GET /api/records/{id}/fields` returns one capture's values up to 64 KiB each. Extraction is read-only and never alters forwarded traffic.

The rules PUT endpoint replaces the entire rule list and requires the current integer `rulesRevision` from `/api/state`. It returns the new revision. A missing revision is rejected with HTTP 428; a stale revision returns HTTP 409 `revision_conflict`, so the client must reload and reconcile its draft. Editor and MCP mutations fetch current rules before applying a change. Folder mutations and workspace loads also advance the persisted revision when they change the rule list. Do not retry a rejected write blindly or replace another client's changes from a stale snapshot. Folder deletion moves the folder's rules and sub-folders up one level rather than deleting or disabling them.

Rule sharing uses a versioned `.sgrules` JSON bundle. The native chooser reads only selected files. `POST /api/rules/import` (and `UiBackendBridge::rules_import`) validates every rule through the existing rules validator and appends disabled copies with fresh IDs in one config write. The append uses the current rule list in the engine and advances `rulesRevision`; concurrent revision-checked edits are still protected. The bundle carries rule behavior and relative rule order, with no folder IDs or capture data.

Rule folders form a tree per kind (`ordered_rules` in `crates/streamglass-core/src/models.rs`): a folder may carry `parentId` (same kind, no cycles, at most 8 levels), `enabled`, `expanded` and a numeric `order`; rules may carry `order`. Names are unique among siblings. Siblings, rules and folders together, sort by `order` (items without one keep their stored position, folders first), and every rules or folder write stores the rule list in that tree order, because list order is the order rules are tried in. `PATCH /api/folders/{id}` accepts any of `name`, `parentId` (null for the top level), `enabled`, `expanded`, `order`; setting `enabled` also sets every rule and folder below it in the same write. A folder's own `enabled` is a saved switch, not a gate: matching still reads each rule's `enabled`. Existing clients that send only `name`, and the MCP folder tools, are unchanged. `crates/streamglass-ui/src/editors/rule_tree.rs` mirrors the ordering for display and computes drop positions.

Captures of TLS-allowlisted (inspected) domains have their own budget of 5000 captures and `settings.inspectedStorageMiB` (default 1024, accepted 256–4096; Settings → Storage), separate from the 1000 captures and 256 MiB for other traffic, so other traffic never evicts them. Both evict the oldest unpinned capture first, and retention never truncates forwarded data. Pins protect captures from automatic eviction within the existing capture budget. Explicit deletion removes them, and pins do not restore truncated content. Saved-session features must distinguish complete bodies from previews and retain incomplete-capture warnings.

## Verification to design with the change

Build small cases around the affected boundary: malformed API input; stale gate; pause before/during interception; split SSE frame; compressed and large body; restart with older config; two clients updating the same settings. Add only relevant cases and use existing suites from [the agent guide](AGENT_GUIDE.md).

Run builds/tests only when authorized. A source review does not establish successful packaging, certificate trust, device connectivity, or long-duration streaming behavior.

## Content-type quick filters

The row summary includes bounded `requestContentType` and `responseContentType`
strings, normalized from captured Content-Type headers; it adds no body or full
header arrays to snapshots. JSON/Form/XML/JS/CSS/Document/Media/Other filters use
these values. Form may match the request independently of the response type;
opaque tunnels do not match content categories. Each group is OR, groups compose
with AND, and All resets only the quick-filter groups. Saved views carry optional
`contentTypes` through backend validation, Tools IPC and MCP; absence in an older
saved view means no content-type constraint. These filters never change forwarding.

JSON also includes SSE streams once any retained event data parses as JSON,
including while streaming. `hasJsonEvents` is a derived snapshot boolean, cached
per append-only retained event history and cleared on capture removal. It is
recomputed from retained events after restart, not trusted from persisted input.
Blank events, plain text, malformed JSON and [DONE] alone do not match. Detection
is bounded to 1,048,576 characters per event and does not change event forwarding.

## Rule-list and tool-navigation search

Search is display-only and runs locally over the already loaded rules or static
tool navigation. It must preserve rule IDs, original order, folder assignment,
enabled state, server revisions and unsaved editor drafts. The selected folder
scopes rule results. Rule actions still receive the original full rule object.
Older and newly added rules enter results on the next normal state refresh.
Tool navigation search must not switch sections until the user selects a result
or presses Enter. No search query is sent to the backend or saved in workspaces.
Cmd+F within a code editor retains its editor Find behavior rather than focusing
the Tools navigation search.

## Rule editor preview and stage dots

The Breakpoints and Scripts rule editor shows a live preview under Method and URL wildcard: "Matches N of M readable (K encrypted not checked)", counting at most the newest 500 captures in the UI store. It uses the engine matcher `streamglass_core::matches_pattern_method` (so wildcard and method semantics can't drift), skips encrypted tunnels because rules can't intercept them, and lists up to five distinct matching `METHOD url` samples on request. Evaluation is debounced (`SEARCH_DEBOUNCE_MS`) and runs on the background executor; a generation counter drops stale results. Empty, over-long (more than 4,096 characters, the engine limit) and no-capture states have their own messages. The preview is advisory and never blocks saving.

In a wide rule window the detail pane slides open and closed. While it closes it shows its last content but takes no clicks, and the unsaved-changes check runs before it starts. The rule list switches between text and icon stage headings (Request, Response, SSE) by itself when its width crosses 640px. Reduced motion skips both animations.

In the sidebar a small green dot at the left edge marks a domain on the TLS allowlist; it takes no width from the name. The row tooltip says whether a domain is on the allowlist, or encrypted and not on it.

Labels, menu items, placeholders and progress text do not end with an ellipsis. `…` is used only where content was shortened or folded.

The Request, Response and SSE dots on a rule row toggle that stage directly. The change saves through the same `rulesRevision`-checked rule write as the enable switch: on a conflict the app refreshes, re-applies the requested on/off state to the fresh rule (so another client's changes are kept) and retries once. The last active stage can't be turned off (the dot is disabled with an explanatory tooltip). Clicking a dot doesn't select the row or start a drag.

## Traffic column sizing

Dragging a column title before or after another title reorders the visible columns;
Option+Left/Right on the focused title moves it one position. Column widths and
the active row sort stay attached to their column identities. Order uses the
existing local column preference. Fresh installs show Method, Request, Status, Time, SSL,
Device and Custom Fields (column id `fields`, so saved preferences are unchanged);
saved preferences are never rewritten, except that the `#` column is inserted first
once (`streamglass.idColumn.v1`), like the first-run SSL column; hiding it afterwards
sticks. Clicking a title still sorts rows; dragging
does not change the row sort. The drop marker is on the side of the title
where the column will land. The Columns menu opens under its button and closes with Esc.

Dragging or keyboard-resizing a column separator changes only the column to its
left, including Request and the last data column (its right border is a separator
too; the trailing filler absorbs or yields the difference, and the table scrolls
horizontally once columns exceed the pane). Other visible widths are held
at their current sizes; later columns move without resizing. Double-click resets
only that column. Widths remain local preferences, bounded to 48–900 CSS pixels.
An empty trailing area fills unused pane width so row borders, hover and selection
extend to the right edge without stretching data columns. Row actions take no
column width: they float over the right edge of the hovered row, and a pinned row shows
only its pin marker at rest. When columns exceed the pane width, the table scrolls
horizontally inside the traffic pane.
Request context menus remember the table scroll position at opening: an already
queued scroll event at that position leaves the menu open, while later movement
closes it. The text-filter controls wrap when needed to keep the input usable in
narrow panes; the content-type quick-filter strip remains a single row.

When requests arrive while the table is scrolled away from the top, the rows in view stay
in place and an "N new requests ↑" button jumps back to the newest. At the top, new rows
appear as before.

## Inspector orientation transition

The header's Layout menu (Right, Below, Open in window) and the equivalent menu commands share one position handler.
Manual changes may use native view-transition snapshots, without replacing the
live pane nodes or changing selected capture, body/editor data, forwarding or
listener state. The sidebar/toolbar are not animated. A superseded queued callback
must not overwrite the latest orientation request. Skipped/unsupported transitions
fall back to the requested position; reduced motion removes the spatial animation.

## Inspector header

Fresh installs start with the inspector below the table (`inspectorPosition` defaults to `below`); a saved choice is kept. The docked header is 44px tall, matching the filter bar. On the left it shows method and status badges, the URL and Copy URL. On the right is a glass group with two buttons: Layout, which shows the current position and opens the Right / Below / Open in window menu, and Export. When the docked pane is narrower than 520px, the header splits into two rows. The 44px row keeps the badges and buttons, and a 30px strip below it holds the URL and a small copy button. If the URL doesn't fit on that strip, it's shortened from the middle: the scheme goes first, then middle path segments become `…` so the host and the end of the path stay visible. The tooltip shows the full URL and Copy URL copies the full URL. The detached inspector window keeps its single-row summary strip.

Switching captures keeps the previous capture on screen, its URL, headers and body together, until the new one has loaded, then swaps everything in one step with a short fade. The URL of one capture must never appear above the content of another. "Loading" shows only after 150ms. A failed read clears the previous capture and shows the error for the selected row.

## Selection menu

While two or more rows are selected, a one-line bar sits directly under the traffic table, so it never covers rows. It offers the parts of the row context menu that work on several rows: Copy as cURL (⌘C), Pin or Unpin (⌘D), Save to sidebar or Remove from Saved, Export, and Delete N requests (⌘⌫ or ⌫, with undo). It starts with "N selected" and an × that clears the selection, as does Esc. Export opens a menu with Everything (.zip), cURL, Requests, Responses and SSE streams. It's a plain bar, not glass.

Exporting several rows always produces one file. Everything is the existing all-formats ZIP. A single format is a ZIP of that format for each capture (`export_record_bundle_formats`); encrypted tunnels are skipped, and a capture that can't produce the format (for example no SSE events) is listed in `NOT_EXPORTED.txt` instead. The row context menu's Export submenu and File ▸ Export Selected follow the same rule, and one row still exports as a plain file. Redacted export stays single-row.

## Table empty state

The empty-state card in the traffic table fits the height of the table body. With 250px or more it shows the icon, title, description and button. From 150px it drops the icon, and below that it shows only the title and button. It's clipped to the table body, so it never draws over the column header or filter bar. When a filter or search hides every request, the card reads "No matching requests" with a **Clear filters** button; the button appears only while a filter is active. Once a search result has settled for the current query, background re-evaluations triggered by new traffic keep showing the settled empty state, row count, and search bar without flashing "Searching…", swapping only if matches actually appear. When the user changes the query or search filters and the engine search takes longer than 250 ms (`motion::SEARCH_INDICATOR_DELAY_MS`), a quiet inline muted spinner and "Searching…" label appear inside a fixed-height slot of the same card without swapping the block or shifting layout height.

## Table keyboard and context menu

Table shortcuts (bound in the `TRAFFIC_TABLE` context in `crates/streamglass-ui/src/actions.rs`; `SHORTCUTS` feeds the shortcut sheet): ↑/↓ move, ⌘↑/⌘↓ jump to the first or last row, ⇧↑/⇧↓ extend, ⌘A select all, ↵ or Space open the focused request, ⌘D pin or unpin (Space no longer pins), ⌘⌫ or ⌫ delete, ⌘C copy as cURL. Workbench shortcuts: ⌘L clear all requests (asks first), ⌘R edit and resend, ⇧⌘C copy as cURL, ⌘Z undo delete, ⌥⌘S / ⌥⌘I toggle the sidebar / inspector, ⇧⌘B Breakpoint rules. ⌘[ and ⌘] step to the previous or next inspector tab (Overview, Request, Response, SSE Events, Console, wrapping), in the main window and the detached inspector; they're also in the Inspect menu. ⌘↵ in the filter bar adds a search condition. These are contextual, so they don't shadow text inputs or code editors. The row context menu has **Copy URL** (**Copy URLs** with several rows selected).

When the table doesn't have focus (and no row menu is open), selected rows use a neutral inactive fill (`traffic_selection_inactive`) with a muted left bar instead of the accent selection. The check is made once per rendered batch, so the list stays virtualized. A focused table with nothing selected draws a thin perimeter outline under the header. Inside the inspector, the Request and Response parameter tab strips are keyboard-reachable: Tab reaches the active tab, ←/→ move between tabs (wrapping), and Home/End jump to the first or last. Esc closes the inspector's Layout and Export menus and returns focus to where it was, without clearing the table selection. Splitters, column headers and resizers, and the inspector's icon buttons show a focus ring only for keyboard focus, and clicking them with the pointer neither shows the ring nor takes keyboard focus from the table.

## Overlay exit motion and dialog focus

Dismissing the command palette, shortcut sheet, welcome tour, walkthrough, confirmation dialogs, MCP approval and LAN prompts, and toasts plays a 120ms fade-out (`motion::EXIT_MS`; dialogs and the palette also slide 8px). The overlay state is cleared immediately and the exit is a render-only copy (`closing_overlay`, `closing_prompt`, `closing_toasts` in `AppStore`): a copy ignores input and doesn't occlude, and a generation counter means a stale timer can't remove a newer overlay. Opening an overlay while one is closing (`AppStore::open_overlay`) replaces it at once. With reduced motion there is no closing phase, so nothing lingers.

Behavior never waits on the animation. A confirmation's callback runs once, as the dialog closes. MCP approval and LAN Allow/Deny decisions go to the engine immediately and the prompt then fades out; a prompt that disappears because it expired or was resolved elsewhere fades out too. Enter never activates Allow on a security prompt, and Space on Allow is also ignored for 1 second after an MCP approval auto-activates the window while pointer clicks remain immediate. Esc denies an MCP approval. On a LAN prompt Esc only hides it until that device tries again: the device stays refused, and nothing is saved. Allow and Deny ignore input for 500ms after each new prompt appears (`PromptGuard` in `crates/streamglass-ui/src/overlays/security_prompts.rs`, checked in the action as well as the button), so a double-click can't decide the next request in the queue. MCP approvals and LAN prompts draw above other dialogs; LAN prompts still wait while Settings, Connect a device, Customize device, the tour or the walkthrough is open. A new MCP approval brings the main window forward, reopening it if needed, and a toast says when one expired without a decision. Confirmation dialogs keep their rule: Enter cancels a destructive dialog and confirms any other (a focused Cancel button keeps its own Enter).

Tab and Shift+Tab stay inside the open confirmation, security prompt, shortcut sheet and dialog frames, with a visible focus ring on the buttons, and focus returns to the previously focused element when the overlay closes. While a dialog or security prompt is open, workbench shortcuts are ignored, except that ⌘K closes the command palette and ⌘/ closes the shortcut sheet.

A toast with an action (Undo) stays for 8 seconds and other toasts for 5. A new toast appears above a pending Undo toast instead of replacing it.

## Toolbar overflow and proxy address menu

When the window is narrow enough to hide toolbar items, a **⋯** button appears at the end of the trailing capsule and opens a menu with exactly the hidden controls (`ToolbarLayout::hidden_items`): Export all captures and Clear all requests (≤680px), Welcome tour and Theme (≤760px), and the proxy address actions (≤980px, or when the status capsule shows only the state). Between 981px and 1180px the capsule shows just the port, which opens the full address menu. When status badges need room, the toolbar drops the Streamglass name first and then shrinks the badges. Items run the same actions as the toolbar buttons, including their disabled state while there are no requests or the app is busy. Esc, an outside click, or choosing an item closes the menu (Esc doesn't clear the table selection).

Clicking the proxy address in the status capsule opens a menu with **Copy address** (`host:port`), **Copy shell exports** (`export http_proxy=http://host:port https_proxy=http://host:port`) and **Open Proxy settings**. The footer shows capture status, request count and active-tool chips only; it has no proxy address.

Quick-filter pills show a live count next to their label when it is above zero (for example `5xx 3`). Counts cover the rows visible under every filter except the quick filters themselves, so a pill's count matches what it will show. They're computed in one pass and memoized by traffic revision and filter scope in `FilterBar`, never per frame.

## Update banner

The main window's update banner sits in the layout between the toolbar and the workbench and pushes the workbench down. It isn't drawn as an overlay, so it never covers the filter bar or lets the pointer reach controls underneath it. Tools shows the same banner directly below its header. A banner never sits above a window's header, because the window buttons are drawn over that strip.

Opening a tool scrolls its row in the Tools list fully into view.
Narrow windows still force below placement and keep the stored wide-window
preference. Resizing splitters is immediate and does not start this animation.

## Sidebar controls

The collapsed rail has a warning-tinted **Paused** entry that shows the paused count and jumps to the oldest paused record. Devices keep a stable order: a device holds its position for the session regardless of which one sent the latest
request, and a new device is appended (oldest first request first on initial load). Use `stable_device_order` in
`crates/streamglass-ui/src/state.rs`; do not derive display order from record order.

An unpinned, collapsed sidebar rail waits 140ms of hover intent before expanding, so moving the pointer across it doesn't flash the panel open. The panel uses the saved sidebar width (216 to 320px), opens over 180ms and closes over 140ms, and can reverse midway. Leaving it closes it unless one of its menus or editors is open, and pinning cancels a pending expand.

The pin/collapse header button has a full-row hit target even though only its
icon carries pressed styling. Device action buttons use a separate inline group:
hidden buttons occupy no space, and hover or focus within the row reveals the
actions so they remain keyboard-accessible. Names use the full row at rest. A pinned
device keeps a small pin marker. Customize device floats beside its row. Device
selection uses its highlight and pressed state rather than an extra check icon.
Application request counts hide while their pin action is visible (hover, keyboard
focus, or an active pin), retaining their layout space to avoid label movement.

## Pickers and unsaved changes

Every picker in a form floats above the form and never pushes content down. Use `components::dropdown` (`select_field` for a fixed list, `method_input` for an HTTP method, which also accepts typed text) instead of an inline list.

The rule editors, Tools and the Breakpoints queue register a close guard (`crates/streamglass-ui/src/window_manager.rs`). ⌘W, the red button, Close and Quit all go through it. A guard only answers whether the window may close; it must not discard anything itself, because another window can still cancel a quit. For the same reason, choosing Discard during a quit keeps the edits until the app exits (`approve_quit_discard`), and cancelling the quit protects them again. Settings has no guard: its unsaved text fields are dropped when the window closes. Tools asks once for all its panels: Save saves each unsaved area in turn and keeps the window open, on the tool that failed, if one can't be saved. Replay edits have nowhere to be saved, so the prompt says they are lost.

## Window zoom and settings routing

In the GPUI app, UI zoom is shared across windows (`crates/streamglass-ui/src/prefs.rs`, persisted in `ui-preferences.json` and synced with `ui-zoom.json`). View → Zoom In / Zoom Out / Actual Size (⌘+ or ⌘=, ⌘-, ⌘0) and Settings → Appearance → Interface zoom step the level from -2 to 2 in 0.5 steps (factor `1.2^level`, 48% to 144%). `crates/streamglass-ui/src/zoom.rs` applies it: UI code states sizes in design pixels through `zoom::px`, which multiplies by the factor, and the gpui-kit theme's rem size is rebuilt from the same factor. Window header strips, the toolbar height and the traffic-light inset stay fixed (`zoom::fixed_px`) because macOS draws the traffic lights. Screen measurements (window size, pointer positions, measured bounds) are converted back with `zoom::logical` before they feed design-pixel sizes; scroll offsets and painted canvases stay in screen pixels.

## Liquid Glass chrome

The GPUI app builds on gpui-kit's `gpui-fast` backend so it can use window composition. `crates/streamglass-ui/src/components/glass.rs` places native material views between GPUI's base surface and a foreground GPUI surface. These are `NSGlassEffectView` on macOS 26 and later, and `NSVisualEffectView` on earlier macOS. The glass refracts the app's own content, and GPUI still draws icons, labels and hitboxes above it in the same Core Animation commit. Each toolbar button group is one glass capsule. Glass also backs the capture pill, status capsule, inspector header buttons and Copy URL (single-row header), the filter bar Columns button, the floating hover sidebar panel, the command palette and toasts. Traffic rows, chips, editors, form cards and the Tools navigation stay plain GPUI. AppKit draws glass in a non-key window with a lighter inactive look, which turned the sidebar gray whenever another window had focus. So the hover sidebar uses glass only while its window is key, and switches to the flat fill otherwise. The pinned sidebar is always a flat panel. The hover panel's glass starts past the window's left edge and is clipped there, so only its right-hand corners are rounded. Native glass is clipped to its visible area rather than resized to it, so a clipped edge stays straight. The native host view ignores pointer and accessibility hit tests, so input and VoiceOver stay with GPUI. Overlays render above every glass surface.

Glass surfaces don't animate on hover or press. GPUI owns mouse input, so the native view never receives events, and custom imitations didn't look native. `effectIsInteractive` is still set on control capsules (macOS 27) in case AppKit starts delivering interaction to it. Icons on glass buttons use the primary text colour instead of the secondary gray, so they stay legible over the material.

The expandable icon buttons use "calm" timing (`HoverExpandTracker::calm` in `crates/streamglass-ui/src/components/hover_button.rs`). The first label of a visit waits 140ms for hover intent, so sweeping the pointer across the toolbar expands nothing. It then expands over 180ms and collapses over 140ms with an ease-out-cubic curve. While a label is open, or within 300ms after one closes, moving to a neighbour swaps right away.

Glass is on by default. Settings → Appearance → Liquid Glass chrome turns it off (`glass_chrome` in `ui-preferences.json`). The app also falls back to the flat GPUI fills, with the same layout, when macOS Reduce Transparency is on, off macOS, or under the `screenshot-harness` feature, so screenshots stay deterministic. Material views follow the in-app theme (`NSAppearance` Aqua / DarkAqua), not the system appearance.

Settings and Connect a device each open in their own native window, one instance
each, like Tools (`WindowRegistry` in `crates/streamglass-ui/src/state.rs` and `crates/streamglass-ui/src/window_manager.rs`). Opening again focuses the window and
sends the requested section or platform to it. Settings sections are Proxy,
HTTPS / TLS, Storage, Export, Agent (MCP) and Appearance; Agent (MCP) is not in Tools.
TLS allowlist links (sidebar, connection setup, inspector and SSL footer control)
open HTTPS / TLS. General settings and proxy-port entry points open Proxy; the
Agent (MCP) menu item and palette command open Agent (MCP). The settings section is
controlled independently of the unsaved settings values, so section navigation does
not discard drafts or save configuration implicitly. The Settings window fills its
form once from the first state it receives and saves with Save settings; the main
window sees the change on its next poll. The Connect a device window watches device
inventory while it is open (the main process also stops the watch when it closes)
and asks the main window to filter to a device through `show-device-traffic`. While
either window is open, the main window holds back its device approval popup because
both show approval requests inline. Height changes inside Connect a device animate
over 200 ms unless reduced motion is requested. Workbench shortcuts apply when
the main window has focus.

Settings enables **Save settings** only while the draft differs from the saved settings, and the LAN and MCP options are switch rows. Deleting a saved codec, clearing captures, rotating the MCP token, reverting all proxies, rebooting a simulator and overwriting a workspace ask for confirmation first.

Confirmation dialogs: Esc cancels. Enter cancels a destructive (danger) dialog and confirms any other, so a stray Enter never destroys data.

Window size and position are remembered per window kind (Main, Breakpoints, Scripts, Paused, Settings, Connect a device, Tools) in `ui-preferences.json` and restored on launch, clamped to the visible area of the saved display (centered on the primary display if it is gone; maximized windows reopen maximized). Detached inspector and About windows are not remembered.

The footer's capture status (Recording / Paused / Stopped) is clickable and toggles capture like the toolbar pill (⇧⌘P); the footer has no proxy address (see Toolbar overflow and proxy address menu). The inspector's Overview, Sizes, Applied rules and header rows show a copy button on hover.
