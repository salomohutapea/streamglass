# Workbench features and follow-ups

## Implemented from the 2026-10-18 feature list

| Feature | Implementation |
| --- | --- |
| Favorite / pin | Persistent per-capture pins, row/context-menu actions, Pinned library, protection from automatic eviction within the capture budget |
| Map Local | Ordered method/wildcard rules with imported file snapshots, status, duplicate-preserving header pairs, enable/disable and reorder controls |
| Map Remote, Rewrite, Block | Ordered method/wildcard lists (Block, Map Local, Map Remote, request Rewrite, upstream, response Rewrite); per-rule header overrides for staging/production credentials, group labels, applied-rule notes on captures |
| Inspector placement | Right/below modes, persisted sizes and placement, native View menu actions |
| Device setup | This Mac, iOS and Android guides with real-device Wi-Fi setup, simulator/emulator connection, Metro options and Revert |
| Network conditions | Presets/custom request latency and per-flow upload/download rates, host/device scope, asynchronous forwarding and pause bypass |
| Active-tool pills | Clickable footer indicators for enabled rules, Map Local, network conditions, SSL inspection and Mac capture; suspended indicator when relevant |
| Configurable columns | Header context menu and accessible button, 11 sortable properties, persisted visibility |
| Quick filters | HTTP/HTTPS/SSE and 1xx–5xx chips, composed with existing search/device/application filters |

See [workflows](WORKFLOWS.md) for instructions and limits. Pins and traffic tools also have [MCP access](MCP.md).

Map Local imports a file snapshot rather than watching it. It has a 32 MiB combined fixture-body budget and requires bounded request buffering while active. Network conditions are application-level, per-flow rate simulation; they do not simulate packet loss, shape opaque TLS tunnels, or set an aggregate device bandwidth ceiling.

## Additional testing tools now implemented

The [testing tools guide](TESTING_TOOLS.md) covers SSE timing and termination diagnostics; context-only, delayed-event, disconnect and one-shot error scenarios; structural capture comparison; complete capture-to-mock conversion with timed SSE events; explicit request editing/replay; previewed redacted exports; named configuration workspaces; and optional decoded response views/editing with re-encoding.

Automatic app-specific decryption is deferred: backend-selected crypto artifacts differ by app version and platform. Configurable primitive/custom codecs are available without claiming compatibility with a downloaded protocol bundle.

## Daily tools now implemented

The [daily debugging guide](DAILY_TOOLS.md) covers immutable named capture archives with streaming `.sgsession` import/export and archived/live comparison; configured search-journey correlation and waterfall timing; custom fields that highlight JSONPath or header values in the table and inspector; background assertions and MCP results; bounded sequential repeated replay with cancellation; and persisted saved filters with capture notes and highlights. Map Remote and WebSocket inspection remain outside the current scope.

## Security hardening implemented on 2026-10-29

Safer defaults (LAN access off, MCP off), LAN device approval and a LAN destination guard, a Host-checked phone setup site with a certificate fingerprint, in-app approval of risky MCP actions, proxy-stop restoration of Mac proxy settings, bounded decoding and a separate inspected-capture budget, `scripts/uninstall.sh`, and dependency updates are implemented. See the [security review](SECURITY_REVIEW.md#2026-10-29-hardening), [device setup](DEVICES.md#local-network-exposure) and [MCP approvals](MCP.md#actions-that-need-your-approval).

## Follow-ups, not implemented

1. Broader interchange support for HAR and legacy session imports; `.sgsession` capture archives are implemented.
2. Fixture directories and optional file watching with scoped path resolution.
3. Revision checks for every concurrent desktop/MCP rule edit; workspace restoration is atomic, but individual editors still use fetch-latest conflict handling.
4. Full SSE transport recording, including unretained heartbeat/comment frames, beyond retained event fixtures.
5. Developer ID signing, notarization and the hardened runtime for local unsigned builds. `scripts/bundle-macos-rust.sh` and `release.yml` produce ad-hoc signed Apple Silicon `.app` / ZIP / DMG builds without the hardened runtime or notarization; the legacy Electron `npm run build:release -- --signed` path already enables the hardened runtime and notarization when Apple credentials are configured.
6. Encryption at rest for retained captures, which are stored unencrypted in the local SQLite database.

(In the legacy Python/mitmproxy stack, mitmproxy offers [local mapping options](https://docs.mitmproxy.org/stable/concepts/options/) and [replay features](https://docs.mitmproxy.org/stable/overview/features/). Any feature additions in the Rust engine—`streamglass-core` and `streamglass-proxy`—must preserve Streamglass's pause, validation and incremental SSE contracts.)

Use [feature contracts](FEATURE_CONTRACTS.md) and the [source/test map](AGENT_GUIDE.md) when implementing follow-ups. Only the user's requested scope authorizes work.
