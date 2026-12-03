# Architecture

Streamglass is a macOS-first native desktop application written in Rust, combining a GPUI desktop interface (`streamglass-ui`), an in-process HTTP/HTTPS/SSE proxy engine (`streamglass-proxy` on `hyper`, `h2`, `rustls`, and `rcgen`), and an embedded QuickJS JavaScript sandbox (`streamglass-scripts` on `rquickjs`). This document describes the current Rust implementation; [workflows](WORKFLOWS.md) covers user-facing behavior. (The legacy Electron, React, and Python/mitmproxy implementation remains in `electron/`, `frontend/`, and `backend/` during the transition.)

```mermaid
flowchart LR
  Client[Mac app or device] -->|HTTP/HTTPS/SSE proxy| Proxy[streamglass-proxy]
  Proxy <-->|HTTP / HTTPS / SSE| Origin[Origin server]
  Proxy -->|Captures, rules and state| Core[streamglass-core + SQLite]
  UI[streamglass-ui GPUI] <-->|In-process UiBackendBridge| Runtime[streamglass-app]
  Runtime --> Proxy
  Proxy <-->|Sandboxed hooks| Scripts[streamglass-scripts QuickJS]
  Runtime --> Platform[streamglass-platform]
  Api[streamglass-api loopback HTTP/WS] --> Core
  MCP[Local MCP client] <-->|Bearer-authenticated /mcp| McpSrv[streamglass-mcp]
  McpSrv --> Core
```

## Components

| Crate / Location | Responsibility |
| --- | --- |
| `crates/streamglass-app/` | Binary entrypoint (`main.rs`), CLI parsing (`--headless`, `--data-dir`, `--proxy-port`, `--api-port`, `--mcp-port`, `--enable-mcp`, `--no-instance-lock`), `AppRuntime` Tokio supervisor, and `RealEngineBridge` |
| `crates/streamglass-core/` | Domain models (`Settings`, `Rule`, `CaptureRecord`), SQLite WAL storage (`Storage`), `EngineState`, rule matching/execution, search, SSE framing, bounded large-body previews, timings, `LanGuard`, codecs, custom fields, scenarios, productivity analysis, and exports |
| `crates/streamglass-proxy/` | Async HTTP/1.1 & HTTP/2 MITM proxy (`ProxyRuntime`), per-client upstream connection pool (`UpstreamPools`), local CA (`CertAuthority`), TLS config/allowlist (`TlsConfigBuilder`), breakpoint gates (`GateManager`), incremental SSE forwarding (`RecordWriteQueue`), and sequential replay (`ReplayManager`) |
| `crates/streamglass-scripts/` | In-process `rquickjs` sandbox (`ScriptSandbox`) with memory (`32 MiB`), stack, interrupt, wall-timeout, output, and concurrency bounds |
| `crates/streamglass-api/` | Loopback Axum HTTP and WebSocket management API (`build_router`), bearer-token + Host/Origin authentication (`auth.rs`), and routes for state, records, rules, sessions, and tools |
| `crates/streamglass-mcp/` | Standalone Axum Streamable HTTP `/mcp` server (`McpServer`), `mcp.json` credential storage, `diagnose_connection`, tool registry, and `InteractiveApprovalBroker` |
| `crates/streamglass-platform/` | Network monitoring and Mac proxy snapshots/restoration (`devices.rs`), iOS Simulator / Android setup (`device_setup.rs`, `adb_pairing.rs`), process/socket attribution via `libproc` + `lsof` (`applications.rs`, `socket_owners.rs`), phone setup HTTP server (`setup_site.rs`), workspaces (`workspaces.rs`), update checker (`updater.rs`), wake monitor (`power.rs`), and instance lock (`instance_lock.rs`) |
| `crates/streamglass-ui/` | GPUI desktop UI (`gpui-kit`): native menus (`menu.rs`), shortcuts (`actions.rs`), `AppStore` (`state.rs`), preferences (`prefs.rs`), workbench table/sidebar/filters (`workbench/`), read-only inspector (`inspector/`), separate rule and breakpoint windows (`editors/`), Tools/Settings/Connect-device/About windows (`windows/`), and overlays/approval prompts (`overlays/`) |

`streamglass` runs as a single native binary (`crates/streamglass-app/src/main.rs`) hosting GPUI on the main thread and a multi-threaded Tokio runtime (`streamglass-rt`) in the background. In desktop mode, `streamglass-ui` calls `RealEngineBridge` (`UiBackendBridge`) directly in-process and receives coalesced state snapshots and record/gate events over an internal `UiEvent` channel drained at 60 Hz (`16 ms`). Headless runs (`--headless`) skip the GUI and print a readiness JSON line containing `proxyAddr`, `apiAddr`, `apiToken`, `mcpAddr`, and `dataDir`.

The management HTTP/WebSocket listener (`streamglass-api`, default `127.0.0.1:47821`, configurable via `--api-port` or `STREAMGLASS_API_PORT`) binds only to loopback, requires a random per-launch bearer token, and checks `Host` and `Origin` values. The proxy is a separate listener (`127.0.0.1:9090` by default, or `0.0.0.0` when LAN access is on). While LAN access is on, `crates/streamglass-core/src/lan_guard.rs` refuses proxy clients that are not loopback until the user approves their IP address, and refuses connections from those devices to non-global destinations (this Mac's own services, private, link-local and VPN-routed addresses) unless the user allowed them. Checks run before upstream connection and again after connecting, so a name that re-resolves to a private address after the first check is still refused. See [development](DEVELOPMENT.md) for isolated source-run flags. Enabling LAN proxy access does not expose the management API or MCP.

Editor windows are distinct from the read-only inspector; pending gates share one Breakpoints window, and Tools opens in its own reusable window (`ToolId`). Code and JSON panes use `gpui-kit` `EditorState` with tree-sitter syntax highlighting and line numbers, folding up to `2 MiB`, and `Compare` uses `similar::TextDiff` rendered in `gpui-kit`'s `Diff` view. Headers are collapsed disclosures by default, with bodies first.

## Request and breakpoint lifecycle

Rules match URL wildcards and optional HTTP methods, in list order. A rule can target request, response, or SSE-event stages, run JavaScript, create a breakpoint, or combine both. Scripts transform the message before a single breakpoint presents the combined result. Header pairs preserve duplicate names; bodies include text and base64 representations. Edits are validated before application.

Rule-list replacement uses optimistic concurrency: `/api/state` supplies `rulesRevision`, and `/api/rules` requires that revision with the replacement list. A stale writer receives `revision_conflict` and must reload. Folder changes and workspace loads that alter rules advance the revision. This protects one client's rule edits from being silently replaced by another client's stale list.

Request gates pause before upstream dispatch. Buffered response gates pause before downstream dispatch. SSE response headers can be edited before streaming begins; individual event gates can then edit event fields, but cannot change headers already sent. Gates have unique tokens, reject stale or duplicate resumes, and have no internal Streamglass timeout: a gate waits until the user or MCP resolves it, capture is paused, the proxy stops, the client disconnects, or the app quits. The client app's HTTP timeout, the upstream server's idle timeout, and any intermediary timeout can still end a long pause and cannot be extended from here (the gate then disappears from the list or is marked Disconnected in the Breakpoints window). Continue applies the accepted value; Drop terminates the flow.

Capture pause switches traffic to pass-through and bypasses rules. Waiting gates continue with their original values, and unsent script results are discarded. Already transmitted edits cannot be undone. Requests started while paused and streams switched to pass-through retain that mode until completion. Deleting retained data leaves live connections and pending gates intact; stopping the proxy terminates active traffic.

## Streaming and limits

`streamglass-proxy` (`crates/streamglass-proxy/src/proxy.rs`, `sse_stream.rs`, `upstream_pool.rs`) implements async HTTP/1.1, HTTP/2, TLS MITM, and incremental SSE forwarding directly in Rust on `hyper`, `h2`, `rustls`, and `rcgen`. Each accepted client connection maintains its own per-connection upstream pool so keep-alive and HTTP/2 upstream connections are reused without sharing across clients, and closing the client connection drops its upstream pool.

The SSE parser (`crates/streamglass-core/src/sse.rs`) handles split line endings, multiline data, UTF-8 boundaries, comments, IDs, retry fields, and incomplete EOF frames. Unedited event blocks preserve their original bytes. Supported compression is decoded incrementally; Brotli output is requested in steps of at most 64 KiB. Edited streams remove obsolete length and encoding headers.

Each paused stream has a bounded queue; overflow terminates that stream. This is a memory bound rather than a guarantee of complete HTTP/2 backpressure. Editable SSE events are limited to 8 MiB. Oversized events without a matching event rule switch the remaining stream to exact forwarding with a capture warning; a rule requiring full-event processing instead receives an explicit limit error. Retention can stop while forwarding continues.

Large or unknown-length REST responses use bounded capture previews. Their full bodies cannot be edited or exported as though retained. Response status and headers remain editable before forwarding begins. See [large-response behavior](WORKFLOWS.md#large-responses) for practical limits.

## Scripts

JavaScript hooks receive serialized request, response, or event objects. QuickJS (`rquickjs`) runs in-process inside isolated per-invocation sandboxes (`crates/streamglass-scripts/src/sandbox.rs`) with memory (`32 MiB`), stack, bytecode-interrupt, wall-timeout, output, and concurrency bounds. Scripts have no Node, filesystem, network, or device APIs. Bounded console output is attached to the capture. Script or validation failures terminate the affected flow and are visible to the user. The hook contract and examples are in [workflows](WORKFLOWS.md#rules-and-scripts).

## Persistence and exports

Map Local and network profiles persist under the `trafficTools` config key; `/api/traffic-tools` reads/replaces the validated configuration. State snapshots omit base64 fixture bodies and include their decoded sizes. The desktop imports a chosen file via native GPUI file dialogs and passes bytes to the core state rather than storing filesystem paths. A matching local response is selected after request rules and enters the existing response pipeline. Pausing an unsent synthetic response returns to upstream dispatch using the original request. Active Map Local requires bounded request buffering; see [workflows](WORKFLOWS.md#map-local).

Network delay is asynchronous and cancellable on capture pause. Rate shaping uses small asynchronous send chunks for HTTP request/response bytes, including SSE. A fast path preserves normal forwarding when rates are not enabled or a flow does not match. Rates are per flow, selected for new requests; opaque tunnels are not shaped.

Pins are persisted inside capture records. Automatic eviction skips pinned entries but keeps the storage budget bounded; explicit delete/clear includes them. Captures for TLS-allowlisted domains (and any capture that was SSL-inspected) have their own budget of 5,000 captures and `settings.inspectedStorageMiB` (1 GiB by default, 256 MiB to 4 GiB, lowered budgets evict immediately), separate from the 1,000-capture and 256 MiB budget for all other traffic, so other traffic never evicts them; within each budget the oldest unpinned capture is evicted first. Retention limits never truncate forwarded data. Live captures do not outlive a session: the engine deletes unpinned captures at startup and clears live captures on graceful shutdown (unless `STREAMGLASS_KEEP_CAPTURES=1` is set), while rules, settings, TLS domains, and saved capture sessions remain. UI layout/column preferences persist in `ui-preferences.json` and `ui-zoom.json` and do not alter capture contents.

The engine stores retained records and configuration in `captures.sqlite3` under `~/Library/Application Support/Streamglass` (override with `--data-dir` or `STREAMGLASS_DATA_DIR`). The database runs in WAL mode (`PRAGMA journal_mode=WAL; synchronous=NORMAL;`) and checkpoints (`PRAGMA wal_checkpoint(TRUNCATE);`) on shutdown. SSE events live in their own append-only `events` table, one row per event, so a growing stream never rewrites its history. A retained event keeps `rawBase64` only when `raw` can't represent its bytes; exports and saved sessions always include it. Settings, rules, folders, network-monitor configuration, saved proxy snapshots, MCP credentials, `workspaces.json`, `streamglass.lock`, and the `mitmproxy/` local CA live under the data directory. Captures are local files containing sensitive plaintext, not an encrypted vault.

Selected-capture exports return cURL, request/response JSON (body-only by default, or full metadata when `Settings → Export → Include metadata` is enabled), or retained SSE events. Export all writes a session JSON containing retained records, including encrypted tunnel metadata and incomplete-capture warnings. Exports do not reconstruct missing bodies or events.

Named capture archives occupy separate `capture_sessions` and `session_records` SQLite tables. They never replace live captures. `.sgsession` transfers stream newline-delimited JSON; imports validate a bounded staged set before one transaction inserts the archive. Daily preferences persist under `productivity` and are included in configuration workspaces. Analysis caches are invalidated on capture changes; a background task computes assertion summaries without editing flows. JSONPath analysis is explicitly incomplete beyond its byte/event/expansion budgets.

Repeated replay (`crates/streamglass-proxy/src/replay.rs`) reuses the validated request builder and proxy transport. Each job owns one flow at a time, awaits its completion with a deadline, and cancels only its transports and pending flow on cancellation. Jobs and their bounded result history live in memory; shutdown cancels them before stopping the proxy.

## Devices, applications, and TLS

Mac monitoring follows the active network and saves previous proxy values before changing them. An advanced override handles ambiguous network selection. Simulator preparation combines certificate setup and Mac proxy monitoring; certificate-only setup supports managed environments where network settings require IT configuration. Physical Android Wi-Fi setup needs no ADB; optional automatic Android helpers require `adb` and authorized debugging. Physical iOS trust remains an explicit device workflow. On quit (`AppRuntime::shutdown` / `DeviceService::prepare_quit`), Streamglass suspends monitoring and restores Mac proxy fields still pointing at its listener without prompting for administrator credentials. Monitoring intent survives for the next launch. `PowerWakeMonitor` (`crates/streamglass-platform/src/power.rs`) listens for macOS sleep/wake notifications and triggers `ProxyRuntime::wake()` plus `DeviceService::reconcile_monitor(true)`. Failed restoration retains recovery snapshots and shows a warning, as do outstanding managed Android overrides; externally changed Mac proxy fields are preserved.

Local process resolution (`crates/streamglass-platform/src/applications.rs`, `socket_owners.rs`) uses an in-process `libproc` socket-owner lookup on macOS before falling back to `lsof`, and groups known application helpers under their app. It is best-effort: unsupported, short-lived, or ambiguous connections can remain unattributed. Remote clients are grouped by peer address. Device platform icons use captured user-agent hints, with generic fallbacks.

A private CA is generated locally (ECDSA P-256 for fresh Rust profiles; existing PKCS#1 RSA CAs from legacy profiles are also loaded seamlessly). Only public certificate files are offered for device installation. TLS inspection is opt-in by domain; upstream certificate verification stays enabled. Enabling inspection closes existing opaque tunnels newly matched by the allowlist so clients can reconnect. Unrelated and already-inspected connections stay open. Tunnel metadata never enters the HTTP breakpoint/script pipeline, and existing tunnel records cannot be decrypted retroactively.

Certificate trust, app pinning, system permissions, and device-management restrictions remain platform constraints. See [device setup](DEVICES.md) and [security](../SECURITY.md).

## MCP boundary

Decoded response text is an ephemeral view, not retained capture content. Codec profiles are persisted, but AES keys remain in engine memory and are excluded from workspace/MCP output. Changed decoded responses must pass encode/decode round-trip verification before the existing resume validator accepts them; unchanged responses retain original bytes. Generic primitives do not implement a backend-selected app envelope automatically.

Scenario rules are persisted configuration; one-shot consumption is session state. Request replay uses `streamglass-proxy`'s replay path after validating an explicit HTTP request. Captured SSE event frames support timed synthetic responses through the asynchronous send path, rather than delaying a fully buffered response. Timeline timestamps are measured at the proxy.

Configuration workspaces atomically replace domains, rules/folders, traffic tools, scenarios and codec profiles (`WorkspaceService` in `crates/streamglass-platform/src/workspaces.rs`). Listener settings, OS proxy state, CA material, capture history and session keys are outside workspace scope.

`streamglass-mcp` exposes the running engine over Axum Streamable HTTP (`/mcp`, default `http://127.0.0.1:48722/mcp`). The server is off until the user enables it. MCP uses a dedicated persisted bearer token (`mcp.json`), loopback binding, Host validation, and rejection of browser Origin headers.

Tools read retained captures and SSE events, manage rules/folders, resolve pending gates, update capture/proxy/TLS settings, diagnose connection issues, and export text through the existing engine validators. They do not install certificates, change OS proxy settings, run shell commands, or expose arbitrary filesystem access. Reads, edits, and notifications have explicit output and transport bounds. Tools that send traffic, redirect it, add TLS inspection domains, install new rule JavaScript, or load a workspace wait for an Allow click in the main window (`InteractiveApprovalBroker`; refused after 120 seconds). See [MCP](MCP.md) for the tool contract and client setup.

## Qualification

The repository contains Rust unit/integration/E2E suites under `crates/*/tests/` as well as legacy JavaScript/Python/desktop suites. Verification results depend on the exact checkout, architecture, and device. A successful local build does not establish physical-device compatibility, long-duration reliability, Intel packaging, or signed/notarized distribution. The [development guide](DEVELOPMENT.md) lists checks that can be run when requested.
