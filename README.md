<p align="center"><img src="frontend/src/assets/streamglass.svg" width="88" alt="Streamglass logo"></p>

# Streamglass

A macOS traffic workbench for HTTP, HTTPS, and server-sent events. See what an app sends, pause a response, edit an event, and let the connection continue.

<p align="center"><img src="docs/images/streamglass.png" alt="Streamglass with captured requests from an app, a status bar showing where it listens, and a JSON response open in the inspector" width="900"></p>

<p align="center"><sub>Screenshot uses synthetic example data.</sub></p>

Streamglass is a native macOS desktop app built in Rust (using GPUI for the desktop UI, an in-process Hyper/rustls HTTP(S) proxy engine, and an embedded QuickJS script sandbox). Rules and settings are stored on your Mac; captured traffic is kept only while the app runs and is deleted when you quit. The packaged app is self-contained; using it does not require Python, Node.js, or Xcode. (The legacy Electron, React, and Python/mitmproxy implementation remains in the repository during the transition.)

## How it works

```mermaid
flowchart LR
  Client[Mac apps and mobile devices] <-->|Proxy traffic| Proxy[Rust proxy engine]
  Proxy <-->|HTTP, HTTPS and SSE| Server[API server]
  Proxy -->|Captured traffic| Store[(Local SQLite)]
  UI[Streamglass GPUI desktop] <-->|In-process bridge| Proxy
  Proxy <-->|Allowed inspection only| Tools[Breakpoints and QuickJS scripts]
  Agent[AI agent] <-->|Authenticated local MCP, off by default| UI
```

Clients send traffic through the local proxy. HTTPS content is visible only when the client trusts the certificate and the domain has SSL inspection enabled; otherwise, Streamglass shows encrypted connection metadata. SSE events arrive progressively. Breakpoints and scripts can change inspected traffic; **Pause capture and rules** bypasses both and forwards traffic without new capture. See [architecture](docs/ARCHITECTURE.md) for the detailed lifecycle and limits.

## What it does

- Inspect requests, responses, encrypted HTTPS destinations, and individual SSE events.
- Find traffic by URL, request, response, or event content; filter by device or local application, with app icons where available.
- Pause requests, responses, and SSE events with wildcard breakpoint rules, then edit or drop them in dedicated windows.
- Transform matching traffic with sandboxed JavaScript hooks and inspect their console output.
- Read formatted JSON with folding and precise numeric text; expand headers when needed.
- Export a selected capture as cURL or JSON, or export all retained captures as a session file.
- Follow the active Mac network automatically, prepare simulator capture, and connect Android or iOS devices.
- Connect a local AI client through the authenticated [MCP server](docs/MCP.md), which is off until you enable it. Actions that send traffic or widen access wait for your approval in the app.
- Pin captures, combine HTTP/HTTPS/SSE and status-family filters, choose table columns, and place the inspector below or to the right.
- Serve local response fixtures with Map Local and simulate request latency and per-flow upload/download rates. Active-tool pills open their settings.
- Diagnose SSE timing, run repeatable scenarios, compare captures, create mocks, edit and resend requests, share redacted exports, and switch configuration workspaces.
- Configure optional decoded views and response re-encoding at breakpoints; app-specific encryption protocols require a matching codec.
- Save and reopen capture archives, correlate search journeys with a waterfall, highlight custom field values from specific APIs, evaluate assertions, repeat requests with limits, and save filters with capture notes/highlights.

## Install or update

On an Apple silicon Mac, run:

```sh
curl -fsSL https://salomo.dev/streamglass/install.sh | bash
```

> **Release channels:** `scripts/install.sh` installs the latest `vX.Y.Z` GitHub release (`Streamglass-X.Y.Z-arm64-mac.zip`, currently the legacy Electron/Python build). Rust macOS builds are published separately as prereleases (`rust-vX.Y.Z`, as `Streamglass-X.Y.Z-rust-arm64-mac.dmg` and `.zip`) on GitHub Releases, or can be built locally from source.

The script asks where to install Streamglass:
- `/Applications`, which may need an administrator password;
- `~/Applications`, which needs no admin rights and suits managed office Macs;
- the current folder;
- or a folder you type.

It defaults to the folder where Streamglass is already installed. It downloads the latest release and checks it against the release's `SHA256SUMS.txt`. The checksum detects download corruption, but does not authenticate the release: an attacker who can replace both files can replace the checksum too. Set `STREAMGLASS_SHA256` to a digest obtained independently for the target zip to require a pinned match. The installer then quits a running Streamglass, replaces the app in that folder and opens the new copy.

To update, run the same command and pick the same folder. If that version is already installed, it just opens the app. Releases are unsigned, so the script removes the macOS quarantine flag, which lets the app open without a Gatekeeper prompt. Only run it if you trust this repository's releases.

Optional environment variables:
- `STREAMGLASS_DIR=~/Applications` installs to that folder without asking.
- `STREAMGLASS_VERSION=1.0.4` installs a specific version.
- `STREAMGLASS_FORCE=1` reinstalls the version you already have.

## Start capturing

Open Streamglass and choose **Connect a device** to open its setup window. On **This Mac**, enable capture, check certificate trust, and add the destination domains to the TLS allowlist for HTTPS content. For a booted iOS simulator, use **iOS → Simulator → Connect**. Settings also opens in its own window, with MCP configuration under **Agent (MCP)**. See [device setup](docs/DEVICES.md) for Android, physical iOS, managed Macs, and proxy restoration.

For a first local inspection, start the proxy, configure a client to use the address shown in **Connect a device**, and send a request to a test endpoint you control. Select its row to inspect the request and response. If the row is an encrypted HTTPS destination, complete certificate trust and allowlist setup, then reconnect and retry the request. To inspect an SSE stream, open its **SSE** tab; events appear as they arrive. When finished, turn off Mac capture if enabled and use the app's restoration controls before removing a development profile.

The proxy listens on `127.0.0.1` and MCP is off in a new installation. To connect a phone or another device, turn on **Allow devices on the local network** in Settings → Proxy; each device then has to be approved in the app, and devices cannot reach this Mac's own services or private networks unless you allow it. Existing profiles keep their stored settings. See [device setup](docs/DEVICES.md#local-network-exposure) and [security](SECURITY.md).

Only allowlisted HTTPS domains are decrypted. Other HTTPS connections appear as encrypted destinations. Adding a domain can interrupt its existing encrypted connections so the client reconnects with inspection enabled.

**Pause capture and rules** forwards traffic without new capture, breakpoints, or scripts. Waiting breakpoints continue with their original value. Existing pass-through requests and streams stay pass-through until they finish. **Stop Proxy** interrupts active traffic. Deleting a capture removes retained data and does not stop its connection.

## Uninstall

`scripts/uninstall.sh` removes Streamglass for the current Mac user. Run it as that user, not as root, from a checkout of this repository:

```sh
scripts/uninstall.sh
```

It quits the app, restores the Mac proxy settings Streamglass changed, removes trust in this installation's CA and its login-keychain copy, deletes `~/Library/Application Support/Streamglass` (captures, rules, the CA private key and the MCP token) with its preferences and caches, and deletes Streamglass.app from `/Applications` or `~/Applications`. Use `--keep-app` to keep the app and `--yes` to skip the confirmation; `STREAMGLASS_DATA_DIR` selects a non-default data folder. It warns about a copy of the CA in the System keychain and about Android devices. Remove the CA from phones and simulators, and any Streamglass entry in your AI client's MCP configuration, yourself. See [security](SECURITY.md#removing-streamglass).

## Run from source

Requires macOS Apple Silicon and the Rust toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml).

```sh
cargo run -p streamglass-app -- --data-dir .streamglass-dev --proxy-port 18080 --mcp-port 48723
```

Passing `--data-dir`, `--proxy-port`, and `--mcp-port` isolates the source run from an installed copy (without flags, the binary uses `~/Library/Application Support/Streamglass` and ports `9090` / `48722`). Add `--headless` to run without opening desktop windows.

For the legacy Electron, React, and Python/mitmproxy app (requires macOS, Node.js 22.12 or newer, and Python 3.12 or newer):

```sh
npm run dev
```

The legacy launcher installs missing dependencies, prepares `.venv`, starts Vite and the Python engine, and opens Electron with `.streamglass-dev`. See the [development guide](docs/DEVELOPMENT.md) for details and troubleshooting.

## Build a local release

For the Rust and GPUI app on macOS Apple Silicon:

```sh
cargo build --locked --release -p streamglass-app
bash scripts/bundle-macos-rust.sh
```

The bundle is `target/bundle/Streamglass.app` (ad-hoc signed, unnotarized). See the [development guide](docs/DEVELOPMENT.md#continuous-integration-and-releases) for the separate release channels.

For the legacy Electron and Python app:

```sh
npm run build:release
```

This builds the UI, freezes the Python engine, and packages a macOS app and installers. Local releases are unsigned and unnotarized. Signing and notarization require Apple credentials and an explicit signed release. See the [release instructions](docs/DEVELOPMENT.md#electron-and-python-legacy).

## Guides

Start with [workflows](docs/WORKFLOWS.md) for capture and breakpoints, [testing tools](docs/TESTING_TOOLS.md) for controlled traffic experiments, or [daily debugging](docs/DAILY_TOOLS.md) for saved captures and analysis. Contributors can follow the [agent guide](docs/AGENT_GUIDE.md) to the owning source and tests. The [development guide](docs/DEVELOPMENT.md) contains a verification matrix and local release checklist.

| Guide | Covers |
| --- | --- |
| [Workflows](docs/WORKFLOWS.md) | Search, breakpoints, JavaScript hooks, JSON editing, exports, and capture limits |
| [Testing tools](docs/TESTING_TOOLS.md) | SSE timeline, scenarios, comparison, replay, mocks, redaction, workspaces, and codecs |
| [Daily debugging](docs/DAILY_TOOLS.md) | Saved sessions, journey waterfall, custom fields, assertions, repeated replay, saved filters, and notes |
| [Device setup](docs/DEVICES.md) | Mac networks, simulators, Android, physical iOS, trust, LAN approval, and restoration |
| [MCP](docs/MCP.md) | Client configuration, tools, authentication, approvals, and streaming notifications |
| [Architecture](docs/ARCHITECTURE.md) | Runtime components, data flow, storage, and isolation |
| [Development](docs/DEVELOPMENT.md) | Setup, commands, verification matrix, and troubleshooting |
| [Release qualification](docs/RELEASE.md) | Candidate checklist and evidence record |
| [Pre-1.0.0 hardening](docs/HARDENING.md) | Executed checks, improvements, and remaining release blockers |
| [Agent guide](docs/AGENT_GUIDE.md) | Where to start, source ownership, and feature-to-test map |
| [Feature contracts](docs/FEATURE_CONTRACTS.md) | Cross-layer changes, traffic invariants, persistence, and MCP parity |
| [Feature roadmap](docs/ROADMAP.md) | Implemented workbench additions and follow-up ideas |
| [Contributing](CONTRIBUTING.md) | Focused changes and useful verification |
| [Security](SECURITY.md) | Captured secrets, local access, certificate handling, and reporting |
| [Security review](docs/SECURITY_REVIEW.md) | Historical hardening evidence, defaults and approvals, dependency repairs and qualification limits |
| [Dependency compatibility build](docs/DEPENDENCY_PATCH.md) | Legacy Python mitmproxy patch, provenance and maintenance |
| [Architecture review](docs/ARCHITECTURE_REVIEW.md) | Historical SOLID assessment, extension seams, and design limits |
| [Performance audit](docs/PERFORMANCE_AUDIT.md) | Historical Electron/Python hot paths and measurement plan |
| [Rust migration status](docs/rust-migration/MIGRATION_STATUS.md) | Rust + GPUI workspace snapshot, migration log, and parity status |

## Current limits

Current desktop builds target macOS Apple Silicon (`aarch64-apple-darwin`); Intel macOS, Windows, and Linux desktop packaging are not qualified (though the Rust backend and platform crates compile on Linux and Windows). Local application attribution is best-effort; remote devices are identified by peer address and may share an address. Apps that ignore system proxies or pin certificates may need app-specific debug configuration. OS and organization policies still apply.

Capture retention, viewers, scripting, and editable bodies are bounded. Streamed bodies may have previews rather than complete retained content; exports identify unavailable data. Streamglass does not recover events that were forwarded without retention. Physical-device workflows, Intel packaging, signed distribution, and long-duration load need qualification on the intended target. Captures are stored unencrypted on your Mac, and local builds are not Developer ID signed or notarized.

## Contributing

Direct pull requests are not accepted from branches in this repository. Contribute from your own fork:

1. Fork [salomohutapea/streamglass](https://github.com/salomohutapea/streamglass) on GitHub.
2. Clone your fork and add this repository as `upstream`:
   ```sh
   git clone https://github.com/<you>/streamglass.git
   cd streamglass
   git remote add upstream https://github.com/salomohutapea/streamglass.git
   ```
3. Create a branch from the latest `main` (`git fetch upstream && git checkout -b my-change upstream/main`).
4. Read [CONTRIBUTING.md](CONTRIBUTING.md) and the [development guide](docs/DEVELOPMENT.md) first. For Rust changes, use the toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml); for legacy Electron/Python changes, run `npm run setup`. Use synthetic data only, never real captures or credentials.
5. Check your work with the tests that cover what you changed (`cargo fmt`, `cargo clippy`, `cargo test`, and `python3 scripts/generate-rust-notices.py --check` for Rust; `npm run typecheck` and `npm test` for legacy Electron/Python — see the [test matrix](docs/DEVELOPMENT.md#test-matrix)).
6. Push the branch to your fork and open a pull request against `main` here. Describe the problem, the resulting behavior, and which checks you ran.
7. The required CI checks (`Rust CI` and, for legacy paths, `Test`) must pass (a maintainer approves the first run for new contributors), and a code owner must approve the PR before it is merged.

## License

Streamglass is released under the [MIT License](LICENSE). Bundled third-party software keeps its own licenses.
