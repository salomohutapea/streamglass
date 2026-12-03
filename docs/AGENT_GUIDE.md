# Agent development guide

Read this before implementing a feature. Source code is authoritative; verify the named files against the checkout rather than assuming this guide is current forever.

## Reading order

1. [README](../README.md): product scope and commands.
2. [Architecture](ARCHITECTURE.md): Rust workspace crates, lifecycle, streaming limits, and isolation.
3. [Feature contracts](FEATURE_CONTRACTS.md): behavior that new features must preserve.
4. [Development](DEVELOPMENT.md): isolated profiles, packaging, and authorized verification.
5. [Workflows](WORKFLOWS.md), [devices](DEVICES.md), or [MCP](MCP.md) for the affected user-facing contract.
6. [Rust migration status](rust-migration/MIGRATION_STATUS.md): crate layout, state-file compatibility, and parity notes.

Do not implement roadmap items merely because they are listed. Confirm the current task's scope from the user's request.

Before release or dependency work, read [the hardening result](HARDENING.md), [security review](SECURITY_REVIEW.md), and [third-party notices](../THIRD_PARTY_NOTICES.md). Run `python3 scripts/generate-rust-notices.py` after Rust dependency changes. For the legacy Python/Electron build, also read [compatibility-build recipe](DEPENDENCY_PATCH.md); its patched mitmproxy metadata is deliberate for the Python engine—do not replace it with the public dependency caps or bypass pip validation. Do not mistake existing pins or passing tests for security approval.

## Change map

Streamglass is a Rust Cargo workspace in `crates/` (8 crates, GPUI desktop UI + in-process proxy, API, MCP, QuickJS sandbox, and platform integration). Paths below are relative to the repository root. Read the relevant caller and its downstream consumer before editing.

| Feature area | Rust source entry points | Existing verification to extend when appropriate |
| --- | --- | --- |
| Traffic table, sorting, search, column UI | `crates/streamglass-ui/src/workbench/traffic_table.rs`, `root.rs`, `filter_bar.rs`, `crates/streamglass-core/src/search.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-ui/tests/ui_parity.rs` |
| Inspector and detached breakpoint editor | `crates/streamglass-ui/src/inspector/panel.rs`, `editors/rule_editor.rs`, `editors/paused_window.rs`, `window_manager.rs` | `crates/streamglass-ui/tests/ui_parity.rs` |
| JSON display and editing | `crates/streamglass-ui/src/inspector/code_view.rs`, `json_format.rs`, `editors/json_body.rs` | Unit tests in `json_format.rs` / `json_body.rs`, `crates/streamglass-ui/tests/ui_parity.rs` |
| Rules, folders, pending gates, capture settings, `.sgrules` import | `crates/streamglass-core/src/state.rs`, `rules.rs`, `crates/streamglass-api/src/routes_rules.rs`, `routes_state.rs`, `crates/streamglass-ui/src/editors/rule_tree.rs`, `rule_bundle.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-api/tests/api_exhaustive_routes.rs` |
| SSE framing and async forwarding | `crates/streamglass-core/src/sse.rs`, `crates/streamglass-proxy/src/proxy.rs`, `sse_stream.rs`, `upstream_pool.rs`, `gates.rs` | `crates/streamglass-proxy/tests/proxy_integration.rs`, `proxy_deep_parity.rs`, `upstream_reuse.rs` |
| Large response previews and limits | `crates/streamglass-core/src/large_body.rs`, `models.rs`, `crates/streamglass-proxy/src/proxy.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-proxy/tests/proxy_deep_parity.rs` |
| Map Local, Map Remote, Rewrite, Block, network conditions, pins | `crates/streamglass-core/src/rules.rs`, `models.rs`, `crates/streamglass-api/src/routes_tools.rs`, `crates/streamglass-ui/src/windows/traffic_tools.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-proxy/tests/proxy_deep_parity.rs` |
| Workbench preferences and quick filters | `crates/streamglass-ui/src/prefs.rs`, `state.rs`, `workbench/filter_bar.rs`, `sidebar.rs` | `crates/streamglass-ui/tests/ui_parity.rs` |
| Testing tools and SSE diagnostics | `crates/streamglass-core/src/scenarios.rs`, `timings.rs`, `crates/streamglass-ui/src/windows/testing_tools.rs`, `compare_diff.rs`, `inspector/sse_view.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-ui/tests/ui_parity.rs` |
| Configuration workspaces | `crates/streamglass-platform/src/workspaces.rs`, `crates/streamglass-api/src/routes_rules.rs` | `crates/streamglass-platform/tests/workspaces_updater_lock_test.rs` |
| Capture archives and streaming `.sgsession` import/export | `crates/streamglass-core/src/storage.rs`, `export.rs`, `crates/streamglass-api/src/routes_sessions.rs`, `routes_records.rs`, `crates/streamglass-ui/src/windows/daily_tools.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-api/tests/api_parity.rs` |
| Journeys, assertions, saved filters, notes | `crates/streamglass-core/src/productivity.rs`, `crates/streamglass-ui/src/windows/daily_tools.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-ui/tests/ui_parity.rs` |
| Custom fields (table column, inspector sections) | `crates/streamglass-core/src/custom_fields.rs`, `crates/streamglass-ui/src/inspector/custom_fields.rs`, `windows/daily_tools.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-ui/tests/ui_parity.rs` |
| Sequential repeated replay | `crates/streamglass-proxy/src/replay.rs`, `crates/streamglass-core/src/scenarios.rs`, `crates/streamglass-ui/src/windows/daily_tools.rs` | `crates/streamglass-proxy/tests/proxy_deep_parity.rs`, `crates/streamglass-app/tests/headless_e2e.rs` |
| Optional decoded response editing (codecs) | `crates/streamglass-core/src/codecs.rs`, `crates/streamglass-app/src/bridge.rs`, `crates/streamglass-ui/src/windows/testing_tools.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-app/tests/headless_e2e.rs` |
| JavaScript execution (QuickJS) | `crates/streamglass-scripts/src/sandbox.rs`, `types.rs`, `crates/streamglass-proxy/src/gates.rs` | `crates/streamglass-scripts/tests/scripts.rs`, `crates/streamglass-proxy/tests/proxy_integration.rs` |
| Device/certificate setup, Mac capture, wake recovery | `crates/streamglass-platform/src/devices.rs`, `device_setup.rs`, `cert.rs`, `power.rs`, `crates/streamglass-ui/src/windows/connect_device.rs` | `crates/streamglass-platform/tests/devices_test.rs`, `device_setup_test.rs` |
| Application attribution and device labels | `crates/streamglass-platform/src/applications.rs`, `socket_owners.rs`, `crates/streamglass-app/src/runtime.rs` | `crates/streamglass-platform/tests/applications_test.rs`, `crates/streamglass-proxy/tests/proxy_deep_parity.rs` |
| Native menu, actions, and UI bridge | `crates/streamglass-ui/src/menu.rs`, `actions.rs`, `bridge.rs`, `crates/streamglass-app/src/bridge.rs` | `crates/streamglass-ui/tests/ui_parity.rs` |
| Independent Settings, Connect a device, Tools, About windows | `crates/streamglass-ui/src/window_manager.rs`, `windows/settings_window.rs`, `connect_device.rs`, `tools_window.rs`, `about_window.rs` | `crates/streamglass-ui/tests/ui_parity.rs` |
| MCP tools, diagnostics, and notifications | `crates/streamglass-mcp/src/tools.rs`, `traffic_tools.rs`, `diagnostics.rs`, `server.rs`, `config.rs` | `crates/streamglass-mcp/tests/mcp_all_75_tools.rs`, `mcp_parity.rs` |
| LAN device approval, destination guard, MCP approval prompts | `crates/streamglass-core/src/lan_guard.rs`, `crates/streamglass-mcp/src/approvals.rs`, `crates/streamglass-platform/src/setup_site.rs`, `crates/streamglass-ui/src/overlays/security_prompts.rs` | `crates/streamglass-core/tests/parity_suite.rs`, `crates/streamglass-platform/tests/setup_site_test.rs`, `crates/streamglass-mcp/tests/mcp_parity.rs` |
| Removing the app and its data | `scripts/uninstall.sh` | `tests/uninstall.test.mjs` |
| Export selected/all retained data | `crates/streamglass-core/src/export.rs`, `crates/streamglass-api/src/routes_records.rs`, `crates/streamglass-app/src/bridge.rs`, `crates/streamglass-ui/src/inspector/mod.rs` | `crates/streamglass-api/tests/api_parity.rs`, `crates/streamglass-app/tests/headless_e2e.rs` |
| App entry point, headless runtime, and Rust bundling | `crates/streamglass-app/src/main.rs`, `cli.rs`, `runtime.rs`, `scripts/bundle-macos-rust.sh`, `scripts/generate-rust-notices.py` | `crates/streamglass-app/tests/headless_e2e.rs`, `perf_parity.rs` |

UI design references are [PRODUCT.md](../frontend/PRODUCT.md) and [DESIGN.md](../frontend/DESIGN.md), along with [03-ui-design-windows-spec.md](rust-migration/03-ui-design-windows-spec.md). Preserve the established interface, accessible labels, keyboard navigation, and resizable panes. Use text for Breakpoints and Scripts actions, as in the current product.

> **Legacy Electron/Python codebase:** The previous Electron + React + Python/mitmproxy implementation still resides in `electron/`, `frontend/`, `backend/`, and `tests/` alongside `crates/`. If a task explicitly targets that legacy stack, check `electron/main.mjs`, `backend/api.py`, `backend/service.py`, `backend/engine.py`, and `frontend/src/App.tsx`.

## Useful symbols to locate

- `AppRuntime::start` and `RuntimeInner` in `crates/streamglass-app/src/runtime.rs` own lifecycle, Tokio runtime, proxy, API, MCP, setup site, workspaces, devices, and wake recovery.
- `RealEngineBridge` (`crates/streamglass-app/src/bridge.rs`) implements `UiBackendBridge` (`crates/streamglass-ui/src/bridge.rs`) in-process for the GPUI desktop.
- `build_router` in `crates/streamglass-api/src/server.rs` and `auth::boundary_middleware` own the loopback HTTP/WebSocket management routes and authentication boundary.
- `EngineState` (`crates/streamglass-core/src/state.rs`) and `Storage` (`crates/streamglass-core/src/storage.rs`) own SQLite WAL persistence, configuration, retention, and `rulesRevision` / `trafficToolsRevision` optimistic concurrency.
- `ProxyRuntime` (`crates/streamglass-proxy/src/proxy.rs`), `GateManager` (`gates.rs`), and `UpstreamPools` (`upstream_pool.rs`) own HTTP/1.1, HTTP/2, TLS MITM, upstream connection reuse, and breakpoint gates.
- `ScriptSandbox` (`crates/streamglass-scripts/src/sandbox.rs`) owns bounded in-process `rquickjs` JavaScript execution.
- `ToolRegistry` (`crates/streamglass-mcp/src/tools.rs`) and `InteractiveApprovalBroker` (`approvals.rs`) register MCP tools and gate risky actions behind in-app Allow/Deny approval.
- `WorkbenchRoot` (`crates/streamglass-ui/src/workbench/root.rs`), `TrafficTable` (`traffic_table.rs`), `RuleEditorWindow` (`editors/rule_editor.rs`), and `PausedWindow` (`editors/paused_window.rs`) own the main workbench and rule/breakpoint windows.

## API and module navigation

In desktop mode, `streamglass-ui` calls `EngineState`, `ProxyRuntime`, `WorkspaceService`, and `DeviceService` directly in-process via `RealEngineBridge` (`UiBackendBridge`). The authenticated loopback management API (`crates/streamglass-api/src/server.rs:build_router`) exposes the same operations over HTTP/WebSocket for `--headless` clients and integration tests, and `streamglass-mcp` adapts `EngineState`, `ProxyRuntime`, and `WorkspaceService` directly over Streamable HTTP (`/mcp`).

| Question | Start here | Follow through |
| --- | --- | --- |
| Why is a capture visible or searchable? | `EngineState` in `crates/streamglass-core/src/state.rs`, `/api/state`, `/api/records/{id}`, `/api/search` in `crates/streamglass-api/src/routes_records.rs` | `crates/streamglass-core/src/search.rs`, `crates/streamglass-ui/src/workbench/traffic_table.rs` |
| How does a rule or gate change traffic? | `crates/streamglass-core/src/rules.rs`, `crates/streamglass-proxy/src/gates.rs`, `/api/rules`, `/api/pending/{token}` | `crates/streamglass-proxy/src/proxy.rs`, `crates/streamglass-ui/src/editors/rule_editor.rs`, `paused_window.rs`; compare `rulesRevision` before replacing rules |
| Where do settings and workspaces persist? | `crates/streamglass-core/src/storage.rs`, `crates/streamglass-platform/src/workspaces.rs`, `/api/settings`, `/api/traffic-tools` | `crates/streamglass-core/src/state.rs`, `crates/streamglass-ui/src/prefs.rs` |
| How are retained records exported or deleted? | `crates/streamglass-core/src/export.rs`, `storage.rs`, `/api/export/{id}`, `/api/export-all`, `/api/records` | `crates/streamglass-api/src/routes_records.rs`, `routes_sessions.rs`, `crates/streamglass-ui/src/windows/daily_tools.rs` |

Use [the MCP guide](MCP.md) for the client-facing MCP surface. API paths above are source navigation, not a promise that the management listener is a public remote API.

## A feature delivery checklist

1. State the observable behavior and whether it changes forwarding, retained data, UI-only state, or OS settings.
2. Identify every affected layer from the table. A new engine capability may need core model/storage migration, API routes/validation, `UiBackendBridge` + GPUI views, and MCP schemas/approvals.
3. Define behavior while paused, on reconnect, with truncated captures, and with more than one editor or MCP client.
4. Reuse existing helpers. Add focused regression coverage for non-trivial logic; do not run checks unless authorized.
5. Update the relevant user guide and contract documentation. Clearly distinguish implemented behavior from proposals.
6. Report source review separately from executed tests and real-device verification.

## Development isolation

Run from source with `cargo run -p streamglass-app -- --data-dir .streamglass-dev --proxy-port 18080 --mcp-port 48723` so it uses an isolated profile and ports alongside any installed app (without flags, the binary defaults to `~/Library/Application Support/Streamglass` and ports `9090` / `47821` / `48722`). See [development](DEVELOPMENT.md) before launching builds or tests. Do not use the installed app's real profile for automated experiments or change the user's system proxy/certificate settings to make a test pass.

Use synthetic fixtures for HTTP, encrypted tunnel metadata, REST bodies, and SSE. App-level encrypted response strings are valid opaque body content; lack of JSON does not mean lack of a response.
