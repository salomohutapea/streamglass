# Streamglass Rust + GPUI Migration Status & Handoff

The Rust + GPUI port lives in `crates/` in the Streamglass repository alongside Electron and Python. See the [development guide](../DEVELOPMENT.md#continuous-integration-and-releases) for CI and the two release workflows, and [parity verification](PARITY_VERIFICATION.md) for checks and historical results.

---

## 1. Historical migration snapshot

### Workspace snapshot
- **Crates & code footprint**: 8 workspace crates, **137 `.rs` files**, **116,993 total Rust LOC** (`find crates -name '*.rs'`, including `examples/screenshot_harness.rs`), **0 `TODO` / `FIXME` / `unimplemented!` markers**.
- **Crate version**: `1.1.7` ([`Cargo.toml`](../../Cargo.toml), [`scripts/bundle-macos-rust.sh`](../../scripts/bundle-macos-rust.sh)).
- **Toolchain & key dependencies** ([`Cargo.toml`](../../Cargo.toml), [`rust-toolchain.toml`](../../rust-toolchain.toml)):
  - Rust edition `2024`, `rust-version = "1.95"`, pinned toolchain `1.100.0` (`aarch64-apple-darwin`)
  - UI stack: `gpui-kit = "=0.12.0"` (`default-features = false`, features: `gpui-pre`, `component`, `assets`, `tree-sitter`, `tree-sitter-javascript`, `tree-sitter-html`, `tree-sitter-css`; optional `screenshot-harness = ["gpui-kit/test-support"]` example feature)
  - Proxy / HTTP / TLS: `tokio 1.54.1`, `hyper 1.13.0`, `h2 0.4.21`, `rustls 0.23.46` (`ring`), `rcgen 0.14.10`
  - API / Storage / Scripting: `axum 0.8.9`, `rusqlite 0.43.0` (`bundled`, `cache`), `rquickjs 0.15.0` (`std`, `loader`, `futures`)
- **Worktree vs original repository**:
  - Rust migration work lives exclusively in `/Users/salomohutapea/tvlk/streamglass-rust` (linked git worktree on branch `feature/flight/rust-gpui-migration`, base `aa74145`).
  - The original Electron/Python checkout at `/Users/salomohutapea/tvlk/streamglass` (`aa74145`, branch `feature/flight/release-1.1.4`) is completely untouched by Rust work (it still holds the user's pre-existing Electron/Python working-tree edits).

### Checks and artifacts from before Phase 8

The checks below were run in the original Rust worktree before the Phase 8 parity additions documented in section 2.

- **Latest full workspace pass (pre-Phase 8 snapshot after Phase 7 upstream connection reuse)**: `cargo test --workspace` **728 passed, 0 failed, 0 ignored**.
- **Targeted Phase 6 test pass** (after final Phase 6 UI edit via `cargo test -p streamglass-core -p streamglass-ui -p streamglass-app`): **544 passed, 0 failed, 0 skipped, 0 warnings**:
  - `streamglass-core`: **231** (43 unit + 188 in `parity_suite`)
  - `streamglass-ui`: **304** (247 unit + 57 in `ui_parity`)
  - `streamglass-app`: **9** (1 unit + 4 in `headless_e2e` + 4 in `perf_parity`)
- **Previous full workspace pass** (Phase 5 snapshot before Phase 6–8 edits, via `cargo check --workspace --tests --all-targets && cargo test --workspace`): **677 passed, 0 failed, 0 ignored, 0 warnings**, including `streamglass-scripts` (**16**), `streamglass-proxy` (**18**), `streamglass-api` (**13**), `streamglass-mcp` (**13**), and `streamglass-platform` (**113**).
- **Off-screen Metal visual parity capture (Phase 6 pre-Phase 8)**: `cargo run -p streamglass-ui --example screenshot_harness --features screenshot-harness` rendered **72/72** off-screen scenes (`0 failures`; Phase 8 added scene `30b-settings-export`, unrun).
- **Release binary & macOS `.app` bundle** (Phase 5 pre-Phase 6–8 `1.1.4` build; **not rebuilt** after Phase 6–8 changes):
  - Binary: `/Users/salomohutapea/tvlk/streamglass-rust/target/release/streamglass` (45,135,904 bytes / ~43 MB, SHA-256 `03f7dec0c753771e710f503de0c8083b46bbb53028ab3925df02f8dfa4111f16`, `--version` reports `streamglass 1.1.4`).
  - macOS bundle: Built via [`scripts/bundle-macos-rust.sh`](../../scripts/bundle-macos-rust.sh) at `/Users/salomohutapea/tvlk/streamglass-rust/target/bundle/Streamglass.app` (bundle id `dev.streamglass.desktop`, min macOS `13.0`, entitlements `com.apple.security.network.client` + `com.apple.security.network.server`, ad-hoc signed `-`; Mach-O inside bundle is 44,874,176 bytes, SHA-256 `bc3245a89102926765b6d5164fade80671863d0fa98138b0a5effb1907460943`).
  - Bundle verification: `codesign --verify --deep --strict --verbose=2` passed (`valid on disk`, `satisfies its Designated Requirement`).
- **Synthetic bidirectional Electron <-> Rust round-trips** (executed against the bundled `Streamglass.app/Contents/MacOS/streamglass` binary using isolated throwaway temp directories):
  - **Direction A (`Electron -> Rust -> Electron`)**: **PASS** — seeded Electron SQLite + PKCS#1 RSA CA + `workspaces.json` (`version: 1`) + `mcp.json` + `ui-zoom.json`, launched the bundled binary with `--headless -psn_0_12345` omitting `--proxy-port` (confirming Rust binds Electron's stored `proxyPort`), updated `inspectedStorageMiB` (`2048` -> `512`) and `tlsDomains` via `PUT /api/settings`, stopped cleanly with `SIGTERM` (exit `0`), re-opened in Python `Service`, and passed Python validators (`rules`, `lab.validate_scenarios`, `codecs.validate_profiles`, `traffic_tools.validate`, `productivity.migrate`) plus `CertStore.from_store` leaf minting.
  - **Direction B (`Rust fresh -> Electron`)**: **PASS** — initialized a fresh profile with `--headless --enable-mcp`, wrote settings (`inspectedStorageMiB: 1024`), folder (`POST /api/folders`), rules (`PUT /api/rules`), scenarios (`PUT /api/scenarios`), codecs (`PUT /api/codecs`), and traffic tools (`PUT /api/traffic-tools`), stopped cleanly with `SIGTERM` (exit `0`), opened cleanly in Python `Service`, passed Python validators, verified `mcp.json` schema (`enabled`, 64-hex `token`, `approvedRedirects`), and minted a leaf certificate from Rust's generated ECDSA CA via `CertStore.from_store`.

> **Note on performance numbers**: The Step 3 `perf_parity` timings in [`PARITY_VERIFICATION.md`](PARITY_VERIFICATION.md) were measured at Step 3 (before Phase 4–5 additions) and are kept clearly labeled as Step 3 measurements.

---

## 2. Chronological Migration Log (What Was Done So Far)

1. **Phase 1 — Design specs & 8-crate Rust build-out**
   - Authored read-only migration specs from the working tree of `/Users/salomohutapea/tvlk/streamglass`:
     - [`01-backend-spec.md`](01-backend-spec.md)
     - [`02-host-mcp-scripts-devices-spec.md`](02-host-mcp-scripts-devices-spec.md)
     - [`03-ui-design-windows-spec.md`](03-ui-design-windows-spec.md)
     - [`04-rust-crate-blueprint.md`](04-rust-crate-blueprint.md)
   - Implemented all 8 crates (`streamglass-core`, `streamglass-scripts`, `streamglass-proxy`, `streamglass-api`, `streamglass-mcp`, `streamglass-platform`, `streamglass-ui`, `streamglass-app`), [`THIRD_PARTY_NOTICES.md`](../../THIRD_PARTY_NOTICES.md), and [`scripts/bundle-macos-rust.sh`](../../scripts/bundle-macos-rust.sh).

2. **Phase 2 (Steps 2 & 3) — Keyed-codec hooks, UI parity suite, benchmarks, cold release build**
   - Wired `decode_record` and `decode_pending_gate` onto `RealEngineBridge` (`crates/streamglass-app/src/bridge.rs`) so inspector and breakpoint windows decode AES/custom-JS payloads using engine-held session keys and `ScriptSandbox`.
   - Added 53 public-API UI parity tests in `crates/streamglass-ui/tests/ui_parity.rs`.
   - Measured Step 3 `perf_parity` workloads (debug & release profiles), ran cold release compilation, and produced initial `PARITY_VERIFICATION.md` (669 tests, 0 warnings).

3. **Phase 3 — macOS bundle & Mac capture fix**
   - Assembled and ad-hoc signed `target/bundle/Streamglass.app` using `scripts/bundle-macos-rust.sh` and verified with `codesign --verify`.
   - Fixed `"macOS required"` failure in `streamglass-platform`: `std::env::consts::OS` on macOS returns `"macos"` while Node/Electron returns `"darwin"`; added `is_macos_platform(platform)` in `crates/streamglass-platform/src/devices.rs` (used by both `devices.rs` and `crates/streamglass-platform/src/applications.rs`) accepting `"darwin" | "macos"`.
   - Wired live LAN interface discovery (`list_lan_ipv4_addresses`, `lan_addresses` passed to `ApplicationResolverConfig::get_interface_addresses` and `DeviceServiceConfig::get_lan_info`) in `crates/streamglass-app/src/runtime.rs`.
   - Fixed `ConnectDeviceWindow` (`crates/streamglass-ui/src/windows/connect_device.rs`) action payloads (`target` and `networkTarget`) and synchronized `AppStore.mac_capture_enabled` in `apply_listing`.
   - Added platform regression tests `macos_rust_os_constant_is_accepted_as_macos_platform` (`devices_test.rs`) and `macos_rust_os_constant_resolves_local_app` (`applications_test.rs`).

4. **Phase 4 — Silent `.app` crash fix & bidirectional Electron <-> Rust parity**
   - Fixed silent failure when launching `open -n Streamglass.app` via macOS LaunchServices:
     - `parse_cli_args` (`crates/streamglass-app/src/lib.rs`) ignores macOS `-psn_*` process serial arguments (`parse_cli_args_ignores_macos_psn_flag`).
     - `main.rs` (`crates/streamglass-app/src/main.rs`) displays a native macOS `osascript` critical alert (`show_startup_error_dialog`) if non-headless startup fails.
   - Fixed CA interoperability (`crates/streamglass-proxy/src/ca.rs`, `crates/streamglass-app/src/runtime.rs`):
     - `runtime.rs` points `ProxyConfig` at `data_dir.join("mitmproxy")`.
     - `ca.rs` wraps PKCS#1 `RSA PRIVATE KEY` PEMs into RFC 5208 PKCS#8 DER (`wrap_rsa_pkcs1_as_pkcs8`, `load_ca_keypair`) so `rcgen`/`ring` can load Electron/mitmproxy RSA CAs (`ca_loads_mitmproxy_pkcs1_rsa_ca_and_signs_leaf` + DER unit tests).
   - Fixed SQLite config & WAL interoperability (`crates/streamglass-core/src/models.rs`, `storage.rs`):
     - `Settings::inspected_storage_mib` uses `#[serde(rename = "inspectedStorageMiB", alias = "inspectedStorageMib", default = "default_inspected_mib")]` and `Storage::load_config` normalizes legacy `inspectedStorageMib` on read and writes canonical `inspectedStorageMiB` on persist (`electron_rust_bidirectional_sqlite_config_roundtrip`).
     - `Storage::shutdown_cleanup` runs `PRAGMA wal_checkpoint(TRUNCATE);` so Electron/Python sees all persisted updates cleanly after Rust exits.
   - Verified `workspaces.json` (`version: 1`, `workspaces.rs`), `mcp.json` (`config.rs`), and added bidirectional `ui-zoom.json` sync in `crates/streamglass-ui/src/prefs.rs` (`ui_zoom_syncs_bidirectionally_with_electron_file`).
   - Verified synthetic Direction A (`Electron -> Rust -> Electron`) and Direction B (`Rust fresh -> Electron`) round-trips end-to-end.

5. **Phase 5 — UI polish & Welcome Tour rebuild**
   - Fixed undersized `gpui-component` widgets caused by `sync_component_theme` previously setting `theme.font_size = px(12.0)`: raised `theme.font_size` to `px(14.5)` in `crates/streamglass-ui/src/theme.rs` so `gpui-component` `1rem` buttons/inputs render at ~29px Medium height while Streamglass window roots explicitly set `typography::BASE` (`px(12.0)`).
   - Added Lucide icon helpers (`icon`, `setting_summary_icon`, etc. backed by `gpui_kit::assets::IconName`) in `crates/streamglass-ui/src/windows/ui.rs` and wired vector icons across utility windows (e.g., `AboutWindow` in `windows/about_window.rs`).
   - Rebuilt all 5 interactive animated slides, interactive progress dots (`ob-dot-{i}`), `TourState` timers/staggered motion, and centered/animated modal dialog presentation (`present_dialog`, `backdrop`, `dialog`) in `crates/streamglass-ui/src/overlays/onboarding.rs` and `crates/streamglass-ui/src/overlays/mod.rs`.
   - Polished overlays, workbench, windows, editors, and inspector views while preserving the read-only inspector invariant (`inspector_sources_never_call_rule_gate_or_traffic_tool_mutations`).

6. **Phase 6 — Visual parity, shared `components/` library, motion & screenshot harness**
   - Extracted shared UI components under `crates/streamglass-ui/src/components/` (`window_header`, `hover_button`, `splitter`, `dialog`, `primitives`, `motion`) and re-exported them through `windows::ui`.
   - Added `screenshot-harness = ["gpui-kit/test-support"]` + off-screen Metal example [`examples/screenshot_harness.rs`](../../crates/streamglass-ui/examples/screenshot_harness.rs) (`72` synthetic scenes rendered at `(-10000, -10000)` via `VisualTestAppContext` / `Window::render_to_image`).
   - Fixed window-chrome and interaction bugs: enabled `app_owns_titlebar_drag: true` in `window_options` (`lib.rs`) + full-header dragging and double-click zoom via `WindowDragRegistry` / `window_drag_root` across all windows; deferred `close_window` (`cx.defer`) + `close_current_window` so `Cancel` / `Done` / `Close` buttons close windows reliably; eliminated expand-on-hover ping-pong (`Scripts` -> `Breakpoints`) via `HoverExpandTracker`'s 280ms/4px stationary-cursor reflow guard and 170ms collapse cleanup; moved `"Ready when you are"` out of `#traffic-hscroll` so empty states stay viewport-centered under horizontal scroll.
   - Aligned visual parity across all 6 UI groups while preserving intentional Rust/GPUI UX choices: kept Breakpoints/Scripts detail split-pane in-window with a live-resizable `Splitter` + compact `<640px` tree columns; kept Customize Device inline in the sidebar with responsive button wrapping fitting cleanly down to `180px`; fixed `ConnectDeviceWindow` `null` device listing handling, Tools narrow-width truncation & Replay/Journeys/Custom Fields/Create Mock parity, `overlays::confirm` usage on Clear Captures, Light mode appearance parity, and reduced-motion-safe entrance/transition motion (`motion.rs`).
   - Added targeted unit + regression tests in `components/` and `crates/streamglass-ui/tests/ui_parity.rs` (**304** total tests in `streamglass-ui`).

7. **Phase 7 — Upstream connection reuse and SSE append cost (2026-12-03)**
   - A headless benchmark against the shipping Python engine found that the Rust proxy dialed a new upstream TCP (and TLS) connection per request (`forward_to_upstream` → `connect_upstream_tcp`), leaving ~10,000 sockets in `TIME_WAIT` per 8,000 requests and exhausting macOS ephemeral ports above ~550 req/s sustained.
   - Added per-client-connection upstream reuse ([`crates/streamglass-proxy/src/upstream_pool.rs`](../../crates/streamglass-proxy/src/upstream_pool.rs)), matching mitmproxy: each accepted client connection owns HTTP/1.1 and HTTP/2 senders keyed by dial address, TLS server name and ALPN offer. Pools are never shared across client connections, and dropping the client connection (`ConnDropGuard`) drops its pool, so servers still see the client go away. LAN-guard pre-connect and peer checks plus Android alias routing still run on every request, including reused ones.
   - `send_upstream` (`proxy.rs`) replaces the duplicated dial/handshake code in `forward_to_upstream` and `forward_passthrough_upstream_stream`. Reused HTTP/1.1 senders are checked out only when hyper reports them idle (`is_ready`); a request hyper never wrote is retried on a new connection, and a request on a connection the server had just closed is retried once only when its body is buffered and the method idempotent. Reused requests leave connect/TLS timings empty. WebSocket upgrades and replays still dial fresh connections.
   - `TlsConfigBuilder::upstream_client_config` now caches one `rustls::ClientConfig` per ALPN offer instead of building one per request, which also enables TLS session resumption for new upstream connections.
   - SSE appends no longer grow with stream length: `CaptureRecord::storage_payload_json` writes `events: []` without serializing the events (byte-identical output, covered by `storage_payload_tests`), `EngineState::try_save_record` hands the record back on failure so the write queue moves events instead of cloning them, and `save_record` copies the retention eviction list only when a save would exceed a limit. Measured per-append cost at 1,000 events dropped from 1,322 µs to 23 µs (release).
   - `GET /api/export-all` and the desktop export snapshot records under the engine lock and serialize after releasing it, so large exports no longer stall the proxy.
   - New tests: `crates/streamglass-proxy/tests/upstream_reuse.rs` (8: keep-alive reuse and timings, per-client isolation, close propagation, `Connection: close`, server-closed keep-alive recovery including a POST, SSE incremental streaming on a reused connection, client disconnect mid-SSE, paused pass-through reuse, HTTPS inspection reusing an upstream h2 connection per tunnel) and 2 payload-equivalence unit tests in `streamglass-core`. Five of the eight reuse tests fail with the pool disabled.
   - Full workspace run after Phase 7: `cargo test --workspace` **728 passed, 0 failed**.

8. **Phase 8 — `v1.1.5` (`1038e02`, `3a46eb4`) & unreleased `1.1.6` (`origin/main` `b996ef1`) feature parity port (2026-12-03, static review only; builds & tests not yet run)**
   - **Version & Mac proxy helper**: bumped [`Cargo.toml`](../../Cargo.toml) and [`scripts/bundle-macos-rust.sh`](../../scripts/bundle-macos-rust.sh) default version from `1.1.4` to `1.1.5`; added standalone IT helper [`scripts/enable-mac-proxy.sh`](../../scripts/enable-mac-proxy.sh) targeting `streamglass`.
   - **Export metadata setting & body-only JSON export**: added `Settings.export_include_metadata` (default `false`) across core, SQLite config, HTTP API (`exportIncludeMetadata`), UI `SettingsSection::Export` / `MockBridge`, and `RealEngineBridge`. Added shared [`crates/streamglass-core/src/export.rs`](../../crates/streamglass-core/src/export.rs) (`export_record_data`, `parse_json_text`, `parsed_or_raw`) used by `streamglass-api` (`/api/export/{id}`), `streamglass-mcp` (`export_capture`), `MockBridge`, and `RealEngineBridge`; default exports output body-only JSON (`.json`) or plain text (`.txt`) / SSE `data` arrays, while `exportIncludeMetadata: true` exports full metadata with JSON-parsed `body` / `data`. Updated [`crates/streamglass-ui/src/inspector/mod.rs`](../../crates/streamglass-ui/src/inspector/mod.rs) to save using `payload.suggested_name`.
   - **Rule sharing & import (`.sgrules` v1)**: added `RULE_BUNDLE_FORMAT`, `RULE_BUNDLE_VERSION`, `RuleImportSummary`, `build_rule_bundle`, and `EngineState::import_rule_bundles` (`streamglass-core`); exposed `POST /api/rules/import` (`69` API handlers total); added `rules_import` (`74` `UiBackendBridge` ops), [`rule_bundle.rs`](../../crates/streamglass-ui/src/editors/rule_bundle.rs), `AppStore::report_rule_import`, single-rule context-menu `Share…` and indented row drop bars in [`rule_tree.rs`](../../crates/streamglass-ui/src/editors/rule_tree.rs), scoped `Share rules` picker, `Import…` picker, `ExternalPaths` drop, cross-window confirmations, and `rule_shows_script` (script editor/limit on breakpoints carrying scripts) in [`rule_editor.rs`](../../crates/streamglass-ui/src/editors/rule_editor.rs), plus `ExternalPaths` drop import on [`WorkbenchRoot`](../../crates/streamglass-ui/src/workbench/mod.rs).
   - **MCP diagnostics & scoping**: added read-only [`crates/streamglass-mcp/src/diagnostics.rs`](../../crates/streamglass-mcp/src/diagnostics.rs) (`diagnose_connection`, `TROUBLESHOOTING_INSTRUCTIONS`), wired `"instructions"` on MCP `initialize`, added `host` and `since` capture scoping to `list_captures`, bringing MCP tool count to **76** (with workspaces) / **73** (without).
   - **iOS Simulator reboot & Wi-Fi hint**: added `DeviceSetupService::reboot_simulator` (`simctl reboot` + `simctl bootstatus`) in `streamglass-platform`, `devices_reboot_simulator` in `UiBackendBridge` / `RealEngineBridge` / `MockBridge`, **Reboot Simulator** button on simulator cards (`cert.status == "ok"`), and the `"Waiting for new traffic. Open an app on the phone to verify the proxy."` hint in [`connect_device.rs`](../../crates/streamglass-ui/src/windows/connect_device.rs).
   - **Automatic macOS sleep/wake recovery**: added [`crates/streamglass-platform/src/power.rs`](../../crates/streamglass-platform/src/power.rs) (`PowerWakeMonitor` via `IORegisterForSystemPower` + `CFRunLoop`) and wired `recover_after_wake` (`ProxyRuntime::wake()` + `DeviceService::reconcile_monitor(true)`) into [`AppRuntime`](../../crates/streamglass-app/src/runtime.rs) (with `disable_power_monitor` opt-out for headless/E2E runs).
   - **Body-first inspector ordering & response toggle removal**: moved custom fields below body/headers/events in [`http_view.rs`](../../crates/streamglass-ui/src/inspector/http_view.rs) and [`sse_view.rs`](../../crates/streamglass-ui/src/inspector/sse_view.rs); placed request Form/Multipart above Query; removed `Structured / Raw` `view_toggle` on non-image responses and moved `Set-Cookie` into a collapsed `set_cookies_disclosure` below body.
   - **Verification status**: static source review and cross-crate symbol/initializer/route/inspector-read-only grep checks completed; builds and tests intentionally not executed per [`AGENTS.md`](../../AGENTS.md).

9. **Phase 9 - Performance pass (2026-12-04, uncommitted; builds and tests not run for these doc updates)**
   - **Write-behind persistence** ([`storage.rs`](../../crates/streamglass-core/src/storage.rs)): SQLite writes queue to a background writer thread that commits batches (about 4 ms linger, 1,024 operations) in one transaction, coalesces repeated writes of a record, batches deletes into multi-row statements, drops the delete of a record that never reached SQLite, applies backpressure at about 256 MiB queued (savers wait outside the engine lock from about 128 MiB), flushes before synchronous operations and on `Drop`, and counts failures (`write_error_count`, `last_write_error`). `EngineState::prepare_record` / `save_prepared` serialize outside the engine lock. A crash can lose only the last few ms of queued capture writes.
   - **Lock-free published config** ([`published.rs`](../../crates/streamglass-core/src/published.rs)): pause switch and `Arc` snapshots of rules, traffic tools and scenarios are readable without the engine lock; every mutator republishes. The request path takes about 3 engine-lock acquisitions (was about 25) and skips rule stages when nothing can match.
   - **SSE capture batching** ([`sse_stream.rs`](../../crates/streamglass-proxy/src/sse_stream.rs)): capture writes batch in a 20 ms / 512-command window, coalesced per record, with barriers on save/finalize/cancel/forget; flush commands flush immediately. Forwarding does not wait on the queue.
   - **UI** ([`app.rs`](../../crates/streamglass-ui/src/app.rs), [`bridge.rs`](../../crates/streamglass-ui/src/bridge.rs), [`motion.rs`](../../crates/streamglass-ui/src/components/motion.rs)): the 16 ms polling pump became a wake-driven pump (`UiEventWait`); snapshots (still coalesced at 100 ms) share `Arc<StateRow>` rows with per-record caching and `ptr_eq` diffing; repeating animations are capped at 10 fps and stop when the app is inactive; the inspector image cache is keyed by record, side, length and hash.
   - **Engine and UI bookkeeping**: `RecordOrder` ([`record_order.rs`](../../crates/streamglass-core/src/record_order.rs)) replaces the linear-scan id vector; `PublishedConfig` mirrors `proxy_enabled`; the UI store keeps incremental `DeviceAgg` totals and a merge-based `diff_rows` ([`state.rs`](../../crates/streamglass-ui/src/state.rs)); new-row flash highlights expire per id after 500 ms, capped at 2,048 ([`traffic_table.rs`](../../crates/streamglass-ui/src/workbench/traffic_table.rs)); storage WAL pragmas are `wal_autocheckpoint=4000`, `temp_store=MEMORY` and a bounded `cache_size`.
   - **Coalesced UI record events** ([`runtime.rs`](../../crates/streamglass-app/src/runtime.rs)): `spawn_event_forwarders` forwards record updates in a 33 ms window, one event per record with the latest SSE count; inspector live updates can lag by up to that window.
   - **Deferred first save for large request bodies** ([`proxy.rs`](../../crates/streamglass-proxy/src/proxy.rs)): bodies of 16 KiB or more on flows with no rules, tools or scenarios have the pending record prepared and saved on a background thread while the request is forwarded (`finish_deferred_save`). `register_unsaved` / `settle_unsaved` in [`published.rs`](../../crates/streamglass-core/src/published.rs) keep a clear or delete issued in that window effective.
   - **Counted payloads and lazy serialization** ([`models.rs`](../../crates/streamglass-core/src/models.rs), [`storage.rs`](../../crates/streamglass-core/src/storage.rs)): records with 8 KiB or more of body text are counted (`storage_payload_len`, `json_escaped_len`) for retention accounting and serialized by the writer at commit (`lazy_payload`, `payload_seq`), so superseded saves are never serialized. Stored bytes are unchanged.
   - **CONNECT path caches** ([`tls.rs`](../../crates/streamglass-proxy/src/tls.rs), [`proxy.rs`](../../crates/streamglass-proxy/src/proxy.rs)): `TlsAllowlistCache` for compiled `tls_domains` patterns; downstream `ServerConfig` cached per CA, host and ALPN (cap 1,024) with server-side session resumption disabled; v4 ids from a thread-local CSPRNG (`new_random_id`).

---

## 3. What Is Migrated (Architecture & Source Navigation Map)

| Electron / Python source | Rust crate | Key Rust files & verified symbols | Automated tests & verification boundary |
|---|---|---|---|
| `backend/service.py`, `models`, `traffic_rules.py`, `traffic_tools.py`, `rule_folders.py`, `search.py`, `codecs.py`, `custom_fields.py`, `productivity.py`, `lab.py`, `sse.py`, `sse_status.py`, `timings.py`, `lan_guard.py`, `large_body.py`, `body_preview.py`, `capture_sessions.py` | `streamglass-core` (17 files, 22,194 LOC) | `models.rs` (`Settings`, `Rule`, `RuleFolder`, `CaptureRecord`, `RuleImportSummary`, `build_rule_bundle`), `export.rs` (`ExportedRecord`, `export_record_data`, `parse_json_text`, `parsed_or_raw`), `storage.rs` (`Storage`, `PersistedConfig`), `state.rs` (`EngineState`, `StateRow`, `import_rule_bundles`), `rules.rs`, `search.rs`, `codecs.rs`, `custom_fields.rs`, `productivity.rs`, `scenarios.rs`, `sse.rs`, `timings.rs`, `lan_guard.rs`, `large_body.rs`, `security.rs` | Phase 7 verified: **235 tests**; Phase 8 additions (`export.rs` +4 unit, `parity_suite` +2) added, **not yet run**. **Real SQLite + pure Rust logic**. |
| `electron/script-service.mjs`, `electron/script-worker.mjs` | `streamglass-scripts` (4 files, 1,592 LOC) | `lib.rs` (`create_sandboxed_runtime`), `sandbox.rs` (`ScriptSandbox`, `SandboxConfig`, `SandboxStats`), `types.rs` (`ScriptHook`, `ScriptRequest`, `CustomFieldScriptRequest`, `CodecScriptRequest`, `WALL_TIMEOUT_MS`, `MEMORY_LIMIT_BYTES`) | **16 tests** (1 unit in `src/lib.rs` + 15 in `tests/scripts.rs`). **Real in-process `rquickjs` QuickJS VM**; validates memory/stack/wall timeouts, concurrency limits, and serial custom-field lane. |
| `backend/engine.py`, `backend/repeat_replay.py`, mitmproxy MITM core | `streamglass-proxy` (12 files, 11,595 LOC) | `lib.rs` (`SharedProxyState`, `ProxyError`), `upstream_pool.rs` (`UpstreamPools`, `ConnUpstreamPool`, `UpstreamKey`), `ca.rs` (`CertAuthority`, `wrap_rsa_pkcs1_as_pkcs8`), `tls.rs` (`TlsConfigBuilder`, `TlsFailureTracker`, `compile_tls_allowlist`), `proxy.rs` (`ProxyRuntime`, `ProxyConfig`), `gates.rs` (`GateManager`, `FlowGateHandler`, `PausedSseQueue`), `sse_stream.rs` (`RecordWriteQueue`, `spawn_sse_forwarding_stream`), `replay.rs` (`ReplayManager`, `ReplayJob`), `events.rs` (`ProxyEvent`) | **26 tests** (Phase 7 verified: 3 unit + 8 `proxy_deep_parity` + 7 `proxy_integration` + 8 `upstream_reuse`). **Real loopback TCP/TLS/HTTP1/H2 + `openssl` subprocess check** for PKCS#1 RSA CA test. |
| `backend/api.py` | `streamglass-api` (11 files, 6,355 LOC) | `lib.rs` (`build_router`, `ApiConfig`, `ApiState`, `serve_listener`), `auth.rs`, `error.rs`, `ws.rs`, `routes_state.rs`, `routes_records.rs`, `routes_rules.rs`, `routes_sessions.rs`, `routes_tools.rs` (**69** `(Method, Path)` handlers including `POST /api/rules/import`) | Phase 7 verified: **13 tests** (`7` `api_exhaustive_routes` + `6` `api_parity`); Phase 8 added +1 test & updated export assertions, **not yet run**. **Real loopback Axum HTTP + WS**. |
| `electron/mcp-server.mjs`, `mcp-config.mjs`, `mcp-tools.mjs`, `mcp-diagnostics.mjs`, `mcp-traffic-rules.mjs` | `streamglass-mcp` (9 files, 10,627 LOC) | `config.rs`, `approvals.rs`, `diagnostics.rs` (`diagnose_connection`, `TROUBLESHOOTING_INSTRUCTIONS`), `tools.rs` (**76** tools w/ workspaces or **73** w/o, scoped `list_captures`, delegated `export_capture`), `traffic_tools.rs`, `server.rs` (`initialize` instructions) | Phase 7 verified: **13 tests**; Phase 8 updated counts (`76`/`73`) + added `diagnostics.rs` unit & integration coverage, **not yet run**. **Real Streamable HTTP `/mcp` server**. |
| `electron/devices.mjs`, `device-setup.mjs`, `device-inventory.mjs`, `adb-pairing.mjs`, `applications.mjs`, `setup-site.mjs`, `workspaces.mjs`, `updater.mjs` | `streamglass-platform` (18 files, 13,709 LOC) | `devices.rs`, `device_setup.rs` (`reboot_simulator`, `RebootSimulatorResult`), `power.rs` (`PowerWakeMonitor`, `classify_power_message`), `device_inventory.rs`, `adb_pairing.rs`, `applications.rs`, `cert.rs`, `setup_site.rs`, `workspaces.rs`, `updater.rs`, `instance_lock.rs`, `runner.rs` | Phase 7 verified: **113 tests**; Phase 8 added simulator reboot test in `device_setup_test.rs`, **not yet run**. **Mocked via `MockCommandRunner`**. |
| `frontend/src/*`, `electron/menu.mjs`, `electron/tools-window.mjs`, `electron/export-session.mjs`, `electron/map-local-file.mjs` | `streamglass-ui` (60 files, 45,977 LOC) | `lib.rs`, `components/`, `theme.rs`, `prefs.rs`, `actions.rs`, `menu.rs`, `bridge.rs` (`UiBackendBridge` **74 ops**, `SettingsSection::Export`, `MockBridge`), `state.rs` (`AppStore`, `report_rule_import`, `WindowRegistry`), `window_manager.rs`, `workbench/` (`ExternalPaths` drop import), `inspector/` (read-only body-first tabs, non-image response raw-only view, collapsed `Set-Cookie`, suggested filename export), `editors/` (`rule_bundle.rs`, `RuleEditorWindow` Share/Import/drop & script-on-breakpoint, `RuleTree` Share & indented drop bars, `PausedWindow`), `windows/`, `overlays/`, `examples/screenshot_harness.rs` | Phase 6 verified: **304 tests**; Phase 8 added unit tests (`rule_bundle.rs`, `rule_editor.rs`) + 3 tests in `ui_parity.rs` and scene `30b-settings-export`, **not yet run**. |
| `electron/main.mjs`, `electron/preload.cjs`, `backend/__main__.py` | `streamglass-app` (6 files, 4,944 LOC) | `main.rs`, `lib.rs` (`parse_cli_args`, `CliOptions`), `runtime.rs` (`AppRuntime`, `AppRuntimeOptions`, `PowerWakeMonitor` wake recovery, `resolve_data_dir`), `bridge.rs` (`RealEngineBridge` 74 ops) | Phase 7 verified: **9 tests**; Phase 8 added export metadata & `rules_import` E2E assertions in `headless_e2e.rs`, **not yet run**. |

---

## 4. Bidirectional Electron <-> Rust Interoperability Matrix

Default data directory on macOS: `~/Library/Application Support/Streamglass` (`resolve_data_dir` in [`crates/streamglass-app/src/runtime.rs`](../../crates/streamglass-app/src/runtime.rs)). Override with `--data-dir <path>` or `STREAMGLASS_DATA_DIR`.

### Shared 1-to-1 state files
| File / Path | Owner in Rust | Format & contract | Bidirectional compatibility notes |
|---|---|---|---|
| `captures.sqlite3` (+ `-wal`, `-shm`) | `Storage` (`crates/streamglass-core/src/storage.rs`), `EngineState` (`state.rs`) | SQLite WAL (`PRAGMA journal_mode=WAL; synchronous=NORMAL;`); tables `config`, `records`, `events`, `capture_sessions`, `session_records`; 9 config keys (`settings`, `rules`, `rulesRevision`, `folders`, `trafficTools`, `trafficToolsRevision`, `scenarios`, `codecs`, `productivity`). | `Storage::shutdown_cleanup` executes `PRAGMA wal_checkpoint(TRUNCATE);` on shutdown so WAL frames flush cleanly before Python opens the DB. `Settings` accepts both `inspectedStorageMiB` and legacy `inspectedStorageMib` (`models.rs`), normalizing to `inspectedStorageMiB` on save. |
| `mitmproxy/mitmproxy-ca.pem` & `mitmproxy/mitmproxy-ca-cert.pem` | `CertAuthority` (`crates/streamglass-proxy/src/ca.rs`), `ProxyConfig::new(data_dir.join("mitmproxy"))` (`runtime.rs`) | Combined key+cert PEM (`0o600`) and public cert PEM (`0o644`). | **Electron -> Rust**: Rust unwraps/wraps PKCS#1 `-----BEGIN RSA PRIVATE KEY-----` into PKCS#8 DER (`wrap_rsa_pkcs1_as_pkcs8`) so `rcgen`/`ring` loads Electron's `mitmproxy` RSA CA. **Rust -> Electron**: Rust generates an ECDSA P-256 CA; Python's `CertStore.from_store` loads it and mints leaf certs. |
| `workspaces.json` | `WorkspaceService` (`crates/streamglass-platform/src/workspaces.rs`) | JSON `{ version: 1, activeId, workspaces: [{ id, name, updatedAt, config }] }`; `config` stores the 7 `WORKSPACE_CONFIG_FIELDS` (`tlsDomains`, `rules`, `folders`, `trafficTools`, `scenarios`, `codecs`, `productivity`). Max 100 entries / 128 MiB; atomic `0o600` write. | 1-to-1 compatible with `electron/workspaces.mjs`. |
| `mcp.json` | `streamglass-mcp::config` (`crates/streamglass-mcp/src/config.rs`) | JSON `{ enabled: bool, token: <64 lowercase hex>, approvedRedirects: [...] }` with `0o600` permissions. Starts `enabled: false` unless `--enable-mcp` or toggled in Settings. | 1-to-1 compatible with `electron/mcp-config.mjs`. `approvedRedirects` is preserved as display-only legacy metadata. |
| `ui-zoom.json` | `prefs.rs` (`crates/streamglass-ui/src/prefs.rs`) | JSON `{ level: f32 }` clamped to `-2.0..=2.0` (step `0.5`). | Synced bidirectionally: `load_preferences` applies `ui-zoom.json` when `ui-preferences.json` is missing or older (`mtime`); `save_preferences` atomically writes both `ui-preferences.json` and `ui-zoom.json`. |
| `mac-monitor.json` | `MacProxyCore` (`crates/streamglass-platform/src/devices.rs`) | JSON `{ enabled: bool, override: Option<String> }` (also accepts legacy `{ target }` shape on read). | 1-to-1 compatible with `electron/devices.mjs`. |
| `device-proxy-state.json` | `MacProxyCore` & `DeviceSetupService` (`devices.rs`, `device_setup.rs`) | JSON object keyed by `mac:<target>`, `ios-simulator:<udid>`, `android:<serial>` storing pre-Streamglass proxy restore snapshots (`SavedProxyEndpoint`, `AndroidSetupRecord`). | 1-to-1 compatible restore journal between `electron/devices.mjs` / `device-setup.mjs` and Rust. |
| `device-setup-options.json` | `DeviceSetupService` (`crates/streamglass-platform/src/device_setup.rs`) | JSON `{ reapply, revertOnQuit, autoConnect, metroMode }` (`"auto"` / `"always"` / `"off"`). | 1-to-1 compatible with `electron/device-setup.mjs`. |

### Divergent state files
| File / Mechanism | Rust behavior | Electron behavior | Impact |
|---|---|---|---|
| `ui-preferences.json` | `prefs.rs` persists all 18 renderer keys plus `uiZoom` (`0o600` atomic write). | Stored in Chromium `localStorage`; Electron does not read or write `ui-preferences.json`. | Theme, column selection/widths, sidebar/inspector layout, favorites, device labels, palette recents, and tour completion do **not** sync across apps — only `ui-zoom.json` syncs. |
| `streamglass.lock` | `InstanceLock::try_acquire` (`crates/streamglass-platform/src/instance_lock.rs`) holds an exclusive advisory file lock on `<data_dir>/streamglass.lock` (bypassed via `--no-instance-lock` or `STREAMGLASS_NO_INSTANCE_LOCK=1`). | Uses Electron's `app.requestSingleInstanceLock()` IPC lock, ignoring `streamglass.lock`. | Running Electron and Rust simultaneously against the same `data_dir` is **not** blocked by a shared lock and will fail with port conflicts (`9090` / `47821` / `48722`) or race on SQLite/CA files. Always use `--data-dir` and distinct ports when running both side-by-side. |

### `--proxy-port` CLI override subtlety
- Passing `--proxy-port <p>` (or `STREAMGLASS_PROXY_PORT`) overrides `engine.settings.proxy_port` in memory after loading SQLite (`crates/streamglass-app/src/runtime.rs:283-295`). If a subsequent `PUT /api/settings` (or Settings window Save) writes settings without restoring the previous `proxyPort`, `<p>` is persisted into SQLite `config['settings']`.
- Passing `--proxy-port 0` binds an ephemeral port and writes `bound_addr.port()` into in-memory `engine.settings.proxy_port` (`runtime.rs:335-336`).
- Normal macOS `.app` launches (including LaunchServices launches with `-psn_*`) omit `--proxy-port`, so `Storage::load_config(None)` preserves Electron's stored `proxyPort` (falling back to `9090` only when no `settings` row exists).

---

## 5. What Is Missing, Unverified, or Incomplete

1. **Live interactive macOS GUI verification & visual polish**
   - Live Metal window rendering across Dark and Light themes (`ThemeMode`) for all 9 `WindowKind` variants (`Main`, `DetachedInspector`, `Breakpoints`, `Scripts`, `Paused`, `Settings`, `ConnectDevice`, `Tools`, `About` — up to `MAX_OPEN_WINDOWS = 8` simultaneously).
   - Visual review after Phase 5 UI rebuilds (`14.5px` `rem` component sizing vs `12px` root body text, Lucide icons, all 5 animated Welcome Tour slides, walkthrough spotlight, splitters, virtualized 60 Hz scrolling).
   - VoiceOver announcements, CJK IME composition (marked text & candidate window placement in filter bar, rule patterns, notes, JSON/script editors), and live GUI process RSS / CPU under active SSE streaming.
2. **Real OS & mobile device integration**
   - All 113 `streamglass-platform` tests use `MockCommandRunner`. Real execution of `/usr/sbin/networksetup` (including admin `osascript` elevation prompts), Keychain `/usr/bin/security` CA install & trust verification, `xcrun simctl`, physical Android USB + wireless ADB mDNS pairing, and the LAN phone-setup HTTP site from an actual phone remain unverified manually.
3. **Packaging & distribution**
   - `scripts/bundle-macos-rust.sh` currently builds an **ad-hoc signed `arm64`-only** `.app` (`--sign -`).
   - Missing: Apple Developer ID signing, Apple notarization, `.dmg` / installer packaging, universal `x86_64` + `arm64` build, auto-install updater (`updater.rs` only checks GitHub releases), and Windows/Linux target builds.
4. **Test & benchmark coverage gaps**
   - Missing like-for-like 20 HTTP req/s added latency + engine CPU% benchmark in `perf_parity.rs` (`PARITY_VERIFICATION.md` §9 G2).
   - No literal `assert_eq!(..., 68)` route count test in `streamglass-api` (`G4`).
   - Read-only inspector invariant (`ui_parity.rs`) is verified via static source scan over `src/inspector/`, not a runtime behavioral test (`G6`).
   - `ui_parity.rs` exercises pure models, `AppStore`, and `MockBridge` without a live GPUI `Window` / display context.

---

## 6. Technical Drawbacks, Risks & Trade-offs vs Electron

- **Pre-release GPUI stack**: Pinning `gpui-kit = "=0.12.0"` (`gpui-pre 0.3.15` + `gpui-component 0.12.0` + `runtime_shaders`) carries upstream API churn risk, compiles shaders at runtime (no `xcrun metal` precompilation when Metal Toolchain is absent), lacks Chromium DevTools/WebInspector for layout debugging, and requires manual modal, animation, accessibility, and IME handling.
- **`rem` scaling trap in `gpui-component`**: `gpui-component` sizes buttons/inputs from `Theme.font_size` (`1rem`). Lowering `theme.font_size` to `12px` shrinks standard controls; `sync_component_theme` (`crates/streamglass-ui/src/theme.rs`) sets `theme.font_size = px(14.5)` while window roots apply `typography::BASE` (`px(12.0)`). Any newly adopted `gpui-component` widget must be checked under this `14.5px` / `12px` split.
- **QuickJS (`rquickjs 0.15.0`) vs Node `vm` worker**: QuickJS runs in-process with strict `32 MiB` memory and stack limits and does not expose Node globals (`Buffer`, Node built-ins), so edge-case JS differences vs the Electron Node worker are possible.
- **Custom proxy stack vs Python `mitmproxy`**: `hyper 1.13.0` / `h2 0.4.21` / `rustls 0.23.46` / `rcgen 0.14.10` is far faster and uses ~23 MiB RSS headlessly, but freshly generated CAs default to ECDSA P-256 (unlike `mitmproxy`'s RSA-2048 default) and non-standard upstream HTTP/TLS edge cases depend on custom proxy logic rather than `mitmproxy`'s parser.
- **App icons are stored per capture, as in Python**: both engines embed `application.icon` (a PNG data URL, typically 3–10 KB) in every attributed capture (`backend/service.py:774`), so memory and export size scale with it. The Rust engine attributes loopback apps in-process even headless, while the headless Python engine only does so with Electron's script service; compare engines with that in mind. Interning icons (for example `Arc<str>`) would cut memory but is not implemented.
- **UI preference split**: Only `ui-zoom.json` syncs between Electron and Rust; `ui-preferences.json` diverges from Chromium `localStorage`.
- **Dual-codebase maintenance & cold release build time**: While both codebases coexist, feature work must stay aligned across Python/Electron and Rust; cold `--release` builds (`lto = "thin"`, `codegen-units = 1`) take ~7 minutes.

---

## 7. Quick Start, Commands & Invariants for Future Agents

### Recommended reading order
1. [`docs/rust-migration/MIGRATION_STATUS.md`](MIGRATION_STATUS.md) (this handoff)
2. [`docs/rust-migration/PARITY_VERIFICATION.md`](PARITY_VERIFICATION.md) (detailed parity evidence, LOC, Step 3 benchmarks, gaps)
3. [`AGENTS.md`](../../AGENTS.md) & [`docs/AGENT_GUIDE.md`](../AGENT_GUIDE.md) (workspace rules and contracts)
4. Migration specs as needed: [`01-backend-spec.md`](01-backend-spec.md), [`02-host-mcp-scripts-devices-spec.md`](02-host-mcp-scripts-devices-spec.md), [`03-ui-design-windows-spec.md`](03-ui-design-windows-spec.md), [`04-rust-crate-blueprint.md`](04-rust-crate-blueprint.md)

### Commands (require explicit user authorization before running)
> **Rule**: Per [`AGENTS.md`](../../AGENTS.md), do **not** run `cargo build`, `cargo test`, `scripts/bundle-macos-rust.sh`, or device/system setup commands unless explicitly authorized by the user. Documentation changes require source and link review only.

```sh
# Toolchain PATH if ~/.cargo/bin is not in PATH
export PATH="$HOME/.cargo/bin:$PATH"

# Full workspace compile & test (inside /Users/salomohutapea/tvlk/streamglass-rust)
cargo check --workspace --tests --all-targets
cargo test --workspace

# Off-screen Metal screenshot harness (writes PNGs without disturbing on-screen windows)
cargo run -p streamglass-ui --example screenshot_harness --features screenshot-harness -- /tmp/streamglass-screenshots

# Cold release build + macOS .app bundle + signature verify
cargo build --release -p streamglass-app
./scripts/bundle-macos-rust.sh
codesign --verify --deep --strict --verbose=2 target/bundle/Streamglass.app

# Launch bundled app with an isolated profile (ALWAYS pass --data-dir for tests)
open -n /Users/salomohutapea/tvlk/streamglass-rust/target/bundle/Streamglass.app --args --data-dir "$HOME/streamglass-rust-trial" --proxy-port 9191 --api-port 47999

# Launch bundled app against the shared default profile (quit Electron first)
open -n /Users/salomohutapea/tvlk/streamglass-rust/target/bundle/Streamglass.app

# Headless daemon with isolated profile
/Users/salomohutapea/tvlk/streamglass-rust/target/release/streamglass --headless --data-dir "$HOME/streamglass-rust-trial" --proxy-port 9191 --api-port 47999
```

### Prioritized next steps
1. **Interactive macOS GUI review**: Launch `Streamglass.app` (with an isolated `--data-dir`), verify Light/Dark rendering across all window kinds, Welcome Tour animations, `14.5px` control sizing, VoiceOver, CJK IME, and live SSE streaming RSS/CPU.
2. **Real device & OS setup smoke checks**: Exercise This Mac proxy + Keychain trust, iOS Simulator, Android USB/wireless pairing, and the LAN phone-setup page with user authorization.
3. **Close remaining benchmark/test gaps**: Run workspace compile & test checks after Phase 8 parity additions (once authorized), add a like-for-like 20 HTTP req/s added-latency/CPU benchmark, optional route-count assertion (`69`) in `streamglass-api`, and behavioral read-only inspector checks.
4. **Release engineering**: Rebuild release binary + `target/bundle/Streamglass.app` for `1.1.5` (once authorized), decide Developer ID signing, notarization, `.dmg` packaging, and universal binary scope.

### Hard invariants to preserve
- **Read-only inspector**: Inspector tabs/windows must never mutate rules, breakpoints, or traffic tools (`RuleEditorWindow` and `PausedWindow` are separate windows).
- **Pause & retention safety**: Paused flows must pass straight through untouched; capture retention limits must never truncate forwarded traffic.
- **Shared engine validation**: Desktop UI (`RealEngineBridge`), HTTP API (`streamglass-api`), and MCP (`streamglass-mcp`) must share `streamglass-core` validation and persistence.
- **Synthetic data only**: Never read or commit real files from `~/Library/Application Support/Streamglass` (captures, CA private keys, tokens, profiles).
