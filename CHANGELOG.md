# Changelog

## [Unreleased]

### Added

- **iPhone and Android tools** mode, off by default: turn it on in **Settings ▸ Appearance** (or run with `STREAMGLASS_DEVICE_SHELL=1`) for a device and app switcher in the title bar (⌃⌘D / ⌃⌘A) and a section rail (⌃1–⌃7): Overview, Activity, Network, Logs, Storage, Simulate and Inspect. Off keeps Streamglass network only. Network holds today's workbench; the title bar shows each section's own tools, so capture, records, filters and rules appear only on Network.
- iOS simulators and Android emulators and devices in one switcher, with the same quick actions where the device allows them: start and turn off, screenshot, screen recording, open a link, test notification, light/dark appearance, open and close an app, allow/deny/reset a permission and reset app data.
- Logs (live `log stream` or `logcat` with level, search and app filters), Storage (browse an app's data and preview text, JSON, property lists, preferences, SQLite and images), Simulate (location and routes, network speed, airplane mode, cellular speed, text size, contrast), Inspect (live screen with an accessibility check and the element tree) and Activity (every device action and whether it worked).
- Loopback API routes for device logs, files, views, screen frames and activity, and MCP tools `read_device_logs`, `list_app_files`, `read_app_file`, `get_view_hierarchy`, `set_device_location`, `set_device_conditions` and `list_device_activity`, beside the existing `list_devices`, `list_device_apps`, `take_screenshot`, `set_appearance`, `open_deep_link`, `send_push_notification`, `set_app_permission` and `clear_app_data`, which now also work on Android.

### Changed

- New "Signal" colors, type and spacing in both modes, and device pages built from titled cards with icons: blue accents for iOS and green for Android with text labels alongside, visible keyboard focus, and colors checked for WCAG AA contrast in light and dark.

## [2.0.2] - 2026-12-08

### Security

- Updated `serde_json` to 1.0.157 for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659.

### Added

- Keyboard shortcuts: ⌘D pins or unpins in the table, ⌘⌫ deletes, ⌘↑/⌘↓ jump to the first or last row, ⌘L clears all requests, ⌘R edits and resends, ⇧⌘C copies as cURL, ⌘Z undoes a delete, ⌥⌘S / ⌥⌘I toggle the sidebar / inspector, ⇧⌘B opens Breakpoint rules, ⌘↵ adds a search condition, ⇧⌘⌫ drops the paused request, ↑/↓ moves through the paused queue, ⌘S or ⌘↵ saves in the rule editor, and ↵ or Space opens the focused request.
- Row context menu **Copy URL**; the empty table shows **Clear filters** when filters hide every request; the collapsed sidebar rail has a **Paused** entry.
- Windows reopen at their last size and position. Hover copy buttons on inspector rows.
- Breakpoints queue: **Continue all unmodified** and **Drop all** (with confirmation); request and response headers can be edited as a table or as JSON.
- Rule editor: live match preview against recent captures, and clickable Request / Response / SSE stage dots in the rule list.
- Toolbar: a **⋯** menu holds items hidden in narrow windows, and the proxy address opens a menu to copy it, copy shell exports or open Proxy settings. Quick-filter pills show match counts.
- ⌘[ / ⌘] switch inspector tabs; inspector parameter tabs are keyboard navigable, and Esc closes the Layout and Export menus.
- Overlays, confirmations, security prompts and toasts fade out when dismissed, and Tab stays inside open dialogs with visible focus rings.

### Changed

- Enter cancels destructive confirmation dialogs instead of confirming them.
- Clicking the footer capture status toggles capture.
- Settings **Save settings** is disabled until something changes, and LAN and MCP options are switch rows. Deleting a saved codec asks for confirmation.
- Space no longer pins; it opens the focused request like Enter.
- Unfocused table selections use a neutral inactive fill; a focused empty table shows an outline. The collapsed sidebar rail waits for hover intent before expanding.

## [2.0.1] - 2026-12-05

### Added

- Liquid Glass chrome on macOS: toolbar button groups, the capture pill, status capsule, inspector header buttons, the filter bar Columns button, the floating hover sidebar, the command palette and toasts use native `NSGlassEffectView` (macOS 26 and later) or `NSVisualEffectView` through gpui-kit's `gpui-fast` window composition. Settings → Appearance → Liquid Glass chrome turns it off, and Reduce Transparency falls back to flat fills.
- Selection menu: with two or more rows selected, a panel in the table's bottom-left corner offers Copy as cURL, Pin, Save, Export (hover for formats) and Delete.
- Exporting several captures produces one file: Everything (.zip), or a ZIP of a single format (cURL, requests, responses or SSE streams). The row context menu and File ▸ Export Selected export the whole selection the same way.
- The SSE inspector's list and detail panes can be resized by dragging the line between them (double-click resets).

### Changed

- The SSE inspector is laid out like DevTools' EventStream view: one compact row per event with its receive time, and a detail pane that follows the newest event until a row is picked. Stream status and timing (headers, first event, duration, gap statistics) moved to Overview ▸ SSE stream; the separate timeline table and stat tiles are gone.
- The inspector header's Right / Below / Window buttons are one Layout menu. Below 520px the header uses two rows so the URL gets its own line, shortened from the middle when it doesn't fit.
- New installs start with the inspector below the table.
- Toolbar expand-on-hover labels use calmer timing (140ms intent, 260ms in / 200ms out, sibling handoff), and icons on glass use the primary text color.
- The inspector header matches the filter bar height and aligns its trailing edge with the toolbar.

### Fixed

- The update banner sits in the layout instead of over it, so it no longer hides the filter bar or passes clicks to controls beneath it.
- The empty traffic table's "Ready when you are" card fits short tables instead of drawing over the column headers and filter bar.
- The hover sidebar no longer turns gray while another window has focus.

## [2.0.0] - 2026-12-04

### Added

- Releases also publish a drag-to-install DMG next to the ZIP.
- CI and the release workflow fail on RustSec vulnerabilities (`cargo audit`).
- Request sequence `#` column in the traffic table (resetting from 1 on reopen, Clear All, and deletion), `{seq}_{timestamp}_{endpoint}_{kind}` single-capture export filenames, and multi-capture **Export all (.zip)** bundles.
- **Saved** sidebar library with drag-to-Pin and drag-to-Save from the traffic table, plus automatic Breakpoints window activation when a new gate arrives.
- Full code editors in Replay, Create Mock, Share, Map Local, Block, and Journeys with shared Find/Replace, scroll chaining, and Monaco-compatible shortcuts.

### Changed

- Streamglass is now a pure Rust and GPUI repository. Removed the legacy Electron, React, and Python/mitmproxy codebase (`electron/`, `frontend/`, `backend/`, `tests/`, Node/Python manifests, legacy build scripts, and migration/historical audit docs). The pre-2.0.0 codebase is preserved in the private `streamglass-archived` repository.
- Replaced `scripts/bump-version.mjs` with `scripts/bump-version.sh` and updated `.github/workflows/bump-version.yml` to bump only the Rust workspace files (`Cargo.toml`, `Cargo.lock`, `scripts/bundle-macos-rust.sh`).
- Redesigned the inspector into a split Request / Response pane layout with a single-line `[METHOD] [STATUS] URL` bar, horizontally scrollable parameter tabs, sticky key-value table headers, grouped `Set-Cookie` attribute rows, syntax-colored `Raw` wire views, and full-height `Body` editors.
- Optimized Rust proxy, SQLite storage, and SSE hot paths: write-behind coalesced SQLite persistence, lazy payload serialization, lock-free published config snapshots, streaming upload teeing, inline uncompressed SSE decoding, off-path SSE capture batching, cached upstream TLS connectors, and wake-driven UI snapshot updates.
- Click a collapsed SSE event preview to expand it. Text is selectable in the expanded event.
- The breakpoint window's request pane starts at 45% of the editor area instead of 300px.
- Simplified the traffic row context menu with Export and Tools & Rules submenus while keeping Breakpoint and JavaScript rule actions top-level.
- Display loopback devices (`127.0.0.1`, `::1`, `localhost`) as Mac and show non-admin macOS manual Wi-Fi proxy setup guidance when proxy permissions are unavailable.

### Fixed

- Attribute simulator and emulator connections that close within milliseconds, such as requests answered by an immediate 502. The Rust engine reads socket owners through `libproc`, and proxy-generated replies wait briefly for a pending lookup.
- Refuse requests addressed to the proxy's own listener with a 502 instead of forwarding them to itself until connections run out.
- Drain bounded rejected request bodies on early `413` responses to prevent HTTP/1.1 TCP reset races.
- Stopping the proxy in the Rust app restores saved Mac system proxy settings again, and starting it resumes Mac monitoring.
- Mac capture resumes when the Rust app launches. Quitting restores the network's own proxy settings, and the app did not reapply them at the next launch, so Mac traffic stayed missing until capture was toggled.
- The sorted column's header highlight lines up with its column, and Map Local response headers stay inside their box.
- Interface zoom (⌘+, ⌘-, ⌘0 and Settings → Appearance) resizes the Rust app again. The level was saved but nothing applied it.
- A long request URL at the top of the traffic table's context menu is clipped with an ellipsis instead of running past the menu, and CONNECT encrypted hints wrap inside the menu.
- Prevent inspector pane tabs from snapping back on store sync, anchor traffic table drag ghosts to the cursor, and scroll nested capture pickers before chaining to the outer Tools window.
- Connect a device's footer shows a saved-proxy count with the targets in its tooltip, so the labels no longer push the Done button out of view.
- `scripts/enable-mac-proxy.sh` checks the `streamglass` binary instead of the removed `streamglass-engine` binary.
- Keep one Applications entry (`app:ios-simulator:<bundle_id>`) for an iOS Simulator app across reinstalls in the Rust attribution resolver when `CFBundleIdentifier` is available.

## [1.1.7] - 2026-12-03

### Changed

- Releases now ship the Rust app only. The release ZIP keeps the `Streamglass-X.Y.Z-arm64-mac.zip` name, so the install script installs the Rust app over an existing Electron copy in the same folder. Both apps use the same bundle identifier and data profile.
- CI builds, lints and tests only the Rust workspace. The Electron and Python app is no longer tested or released by CI.
- The Rust app's update check recognizes `vX.Y.Z` release tags as well as earlier `rust-vX.Y.Z` prerelease tags.
- `npm run bump` reads the version from `Cargo.toml` and updates the Rust workspace, `package.json`, `package-lock.json` and `pyproject.toml` together.

## [1.1.6] - 2026-12-03

### Added

- Add the native Rust and GPUI desktop app for macOS Apple Silicon, built from the same workspace version. See the [README](README.md) to bundle it with `scripts/bundle-macos-rust.sh`.
- Show generated third-party licenses in About.
- Add a setting to include capture metadata in JSON exports.

### Changed

- JSON export writes the body only by default.
- The inspector keeps request and response bodies and SSE events above secondary panels.

### Security

- Update Hono and its Node server, and remediate npm dependency advisories.

### Fixed

- Retry simulator socket attribution after a shared scan misses a new connection, and queue short bursts of attribution work.
- Keep one Applications entry for an iOS simulator app across reinstalls when its bundle identifier is available.

## [1.1.5] - 2026-11-19

### Added

- Reboot a selected iOS simulator from its HTTPS certificate step after installation to reload the trust store.

- Add optional JavaScript transforms to Custom Fields. MCP edits to scripted fields require approval.

### Changed

- Settings and Connect a device now open in separate windows. Agent (MCP) is in Settings.

- Redesigned device setup with guided phone setup, simulator and emulator connections, Metro options, and Revert. Android and iOS verify traffic independently each time the dialog opens. LAN device approvals expire after 24 hours, and Mac development ports other than Metro require destination approval.
- Quitting hides the windows at once; proxy restoration and engine shutdown finish behind them, and the shutdown steps run in parallel. Windows return if restoration needs attention.
- Lower renderer CPU during live traffic: the live-stream pulse and the new-row flash are compositor animations instead of repainted box-shadows. Switching back to a large JSON body reuses its formatted text.
- Lower engine overhead per request: state polls rebuild only changed rows, eviction no longer sorts the retained captures, and unmodified HTTP captures are serialized and saved fewer times.

### Security

- Scope MCP approval to the exact breakpoint edit, rule or script execution scope. Added MCP token rotation and tighter management API and LAN access checks.
- Pin CI actions, set Electron security fuses before signing, and support independently pinned installer checksums.

### Fixed

- Preserve old Android restore records for manual recovery without blocking quit.

- iOS Simulator and Android Emulator traffic now shows as separate devices named after the simulator (for example "iPhone 16 Pro (iOS 18.2)") or the AVD, instead of under the Mac. Each device has its own device filter, sidebar entry and Delete. A single device reached through `adb reverse` is named too. Mac traffic still shows as the Mac.
- Traffic no longer stops after the Mac sleeps with Streamglass running. On wake, connections that sleep left half-open are closed (paused breakpoints stay), a stopped listener restarts, and the Mac proxy is reapplied, so a restart is no longer needed.

## [1.1.4] - 2026-11-11

### Added

- Breakpoint and script rules are a compact table with folders as expandable rows. Folders can hold folders, remember whether they are open, and have a checkbox that turns everything inside on or off. Drag rows to reorder or move them (Option+Up/Down from the keyboard); the order shown is the order rules are tried in.
- The inspector can be hidden by clicking the active Right/Below button again or dragging its splitter to the window edge. It returns when a request is selected.
- A tooltip walkthrough points at the real controls after the welcome slides (also "Show walkthrough" in the command palette). Welcome slides show a second line of detail instead of hiding it behind an info icon.
- Connect a device lists approved devices and lets you allow a waiting phone on the Verify step.

### Changed

- The SSE timeline has a status pill, a step track, stat tiles and a delivery dot per event, and reflows when the inspector is narrow.
- Connect a device labels the QR code and URL as the certificate page (step 1) and the proxy address as step 2.
- Deleting a rule folder moves its rules and folders up one level instead of ungrouping everything.

- Approved devices are forgotten 7 days after approval (Settings → Proxy, on by default; each device shows the time left). Allowing a device again renews it.
- Table rows are more compact, and the proxy address in the header opens Proxy settings.
- The lock state moved from the Request cell to its own SSL column, which can be hidden like any other column.
- Selected sidebar items, toggles and tabs use a soft tint and an underline instead of a solid outlined block; footer status items are quiet chips; table rows alternate two close greys.

- A device asking to use the proxy now opens an approval popup instead of a row under the toolbar.
- Bulk deletes, workspace and custom-field deletes, and discarding unsaved changes ask in an in-app dialog instead of a system prompt.
- Connection, update and editor messages share one banner style; dialogs share one radius, shadow and backdrop.
- Settings has Cancel, a Saving state and an inline message for an invalid port. Explanations that were only tooltips (approved devices, LAN destinations, storage, MCP approvals) are now visible text.
- Input, button and toolbar edges and pane dividers are easier to see in both themes, with row hairlines left quiet.
- A breakpoint whose connection closes while paused stays open, read-only with your draft, and warns that the device can no longer receive it.

### Fixed

- Sidebar domains and paths are ordered by name, so rows no longer move as request counts change.
- The Undo toast waits while hovered or focused, and the delete is only sent once the toast goes away.
- Sidebar devices keep their position when new traffic arrives; new devices are added at the bottom.

## [1.1.3] - 2026-11-06

### Added

- Edit JavaScript rules in the bundled Monaco editor with JavaScript syntax colors, line numbers and find.

## [1.1.1] - 2026-11-01

### Added

- Filter traffic by JSON, Form, XML, JS, CSS, Document, Media and Other in one scrollable row. JSON includes JSON-formatted SSE events, and content filters can be saved.
- Search breakpoint, script and Tools lists.
- Drag column titles to reorder them and resize columns independently, with horizontal scrolling for wide tables.
- Animate switching the inspector between right and below, respecting reduced motion.

### Fixed

- Make selected devices and navigation states clearer in both themes while keeping traffic filters and selected requests quiet.
- Keep row lines and selection across the full table pane; remove the resize separator after the last column.
- Keep the header aligned with macOS window controls during resizing and zoom changes.
- Open HTTPS / TLS directly from TLS allowlist links and align the approved-devices heading.
- Restore the sidebar collapse button's full click area, remove device selection checkmarks, and hide application counts while pin controls are visible.
- Preserve editor Find shortcuts when searching Tools.
- Keep automated verification and release builds on a supported macOS runner.
- Keep text filtering usable in narrow traffic panes and prevent queued scroll events from dismissing a newly opened request menu.
