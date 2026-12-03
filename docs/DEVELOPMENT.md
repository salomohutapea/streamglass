# Development

## Prerequisites

For the Rust desktop app, use macOS Apple Silicon (`aarch64-apple-darwin`) with `rustup` and the toolchain pinned in `rust-toolchain.toml` (`1.100.0`). Python 3 is needed only if you regenerate `THIRD_PARTY_NOTICES.md` with `scripts/generate-rust-notices.py`. The backend and platform crates can also be checked on Linux and Windows independently of GPUI. Xcode simulator tools and Android `adb` are needed only for their respective device helpers. See [Rust and GPUI](#rust-and-gpui) for bundling.

From the repository root, run the Rust desktop app with an isolated profile and ports so it can run alongside any installed copy:

```sh
cargo run -p streamglass-app -- --data-dir .streamglass-dev --proxy-port 18080 --mcp-port 48723
```

Without CLI flags, the binary uses `~/Library/Application Support/Streamglass` and defaults to proxy port `9090`, management API port `47821`, and MCP port `48722`. Add `--headless` to start without opening GUI windows (prints a readiness JSON line on stdout) and `--enable-mcp` to enable MCP on startup.

For the legacy Electron and Python app, use macOS with Node.js 22.12 or newer and Python 3.12 or newer, and run:

```sh
npm run dev
```

The legacy launcher installs missing Node dependencies, prepares `.venv`, installs Python project dependencies when needed, starts Vite (`127.0.0.1:5173`), starts the Python engine, and opens Electron using `.streamglass-dev`, proxy port `18080`, and MCP port `48723`. `npm run setup` prepares the legacy dependencies without opening the app.

| Variable | Purpose |
| --- | --- |
| `STREAMGLASS_DATA_DIR` | Select a separate application-data profile |
| `STREAMGLASS_PROXY_PORT` | Set or override the proxy port (`0` for ephemeral) |
| `STREAMGLASS_API_PORT` | Override the loopback management API port (`0` for ephemeral) |
| `STREAMGLASS_MCP_PORT` | Set the local MCP listener port (`0` for ephemeral) |
| `STREAMGLASS_NO_INSTANCE_LOCK` | Set to `1` to skip acquiring `<data_dir>/streamglass.lock` (Rust) |
| `STREAMGLASS_KEEP_CAPTURES` | Set to `1` to keep captures across startup/shutdown for debugging |
| `STREAMGLASS_DISABLE_UPDATE_CHECK` | Set to `1` to disable GitHub update checks in packaged builds |
| `STREAMGLASS_PACKAGED` | Set to `1` to enable packaged-mode update checks in debug builds (Rust) |
| `STREAMGLASS_ALLOW_DEV_ORIGIN` | Set to `1` to allow the Vite `:5173` origin on the management API |
| `STREAMGLASS_MCP_APPROVAL_KEY` | Override the HMAC key used to sign MCP breakpoint approval proofs |
| `STREAMGLASS_SETUP_PORT` | Override the phone setup HTTP port (legacy Electron build only) |
| `STREAMGLASS_PYTHON` | Use a preconfigured Python executable (legacy Electron/Python setup only) |

Profiles hold captures, credentials, certificate material, and saved network settings. Keep development profiles out of source control. To discard a profile, first restore any proxy changes through the app and close it; deleting the files alone does not restore system settings.

## Repository map

- `crates/`: Rust Cargo workspace — `streamglass-core`, `streamglass-scripts`, `streamglass-proxy`, `streamglass-api`, `streamglass-mcp`, `streamglass-platform`, `streamglass-ui`, and `streamglass-app`.
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `rustfmt.toml`: Rust workspace manifest, locked dependency graph, and pinned toolchain/formatting configuration.
- `assets/`: Rust app bundle icons (`Streamglass.icns`, `streamglass.png`) and `rust-license-supplements.json`.
- `scripts/`: Rust bundling (`bundle-macos-rust.sh`, `package-dmg-rust.sh`, `generate-rust-notices.py`), install/uninstall (`install.sh`, `uninstall.sh`, `enable-mac-proxy.sh`), icon generation (`build-icons.mjs`), and legacy Electron/Python dev/release helpers.
- `docs/`: User workflows, device configuration, MCP, architecture, Rust migration notes (`docs/rust-migration/`), and this guide.
- `frontend/src/`, `electron/`, `backend/`, `tests/`: Legacy React UI, Electron shell, Python/mitmproxy engine, and Node/Python test suites.

Read [architecture](ARCHITECTURE.md) before changing contracts across these layers. For the legacy Python engine, dependencies (`mitmproxy==12.2.3+streamglass.2` and `aiohttp==3.14.5`) and `constraints-macos.txt` are documented in [DEPENDENCY_PATCH.md](DEPENDENCY_PATCH.md); run `npm run audit:js` and `npm run audit:python` when maintaining that stack.

## Continuous integration and releases

GitHub Actions workflows live in `.github/workflows/` and build and release only the Rust app. The Electron and Python app is no longer tested or released by CI; use the local commands below for it.

- **CI** (`ci.yml`) runs on every pull request and every push to `main`. The `Test` job checks the generated third-party notices and formatting, runs Clippy across all targets and features, and runs the workspace test suite on macOS Apple Silicon. The `Rust advisories` job runs `cargo audit --file Cargo.lock` (failing on RustSec vulnerabilities while reporting unmaintained and yanked crates as warnings). Separate jobs check that the backend and platform crates compile on Linux and Windows independently of the desktop UI. Require the `Test` check in branch protection.
- **Bump version** (`bump-version.yml`) is started manually from the Actions tab (patch, minor, major, or an exact `x.y.z`). It runs `npm run bump`, which reads the workspace version from `Cargo.toml` and updates `Cargo.toml`, the workspace crates in `Cargo.lock`, the fallback in `scripts/bundle-macos-rust.sh`, `package.json`, the lockfile root, and `pyproject.toml`, then opens a pull request. With the default workflow token, GitHub holds that PR's CI run until someone clicks "Approve and run workflows" on the PR; add a `BUMP_PR_TOKEN` repository secret (a personal access token with `repo` scope) to skip the approval. You can also run `npm run bump -- patch` locally.
- **Branch protection** on `main` requires a pull request, the `Test` check, and approval from a code owner (see `.github/CODEOWNERS`). A bump PR opened by the workflow is approved and merged by the owner. The repository has no other writers, so contributors work from forks (see the README). Administrators can still bypass the rules for their own changes.
- **Release** (`release.yml`) runs when `Cargo.toml` changes on `main`. If the workspace version differs from the previous commit and the `vX.Y.Z` tag does not exist, it checks `THIRD_PARTY_NOTICES.md` and `cargo audit --file Cargo.lock`, builds and ad-hoc signs `Streamglass.app`, packages both `Streamglass-X.Y.Z-arm64-mac.zip` and a drag-to-install `Streamglass-X.Y.Z-arm64-mac.dmg` (`scripts/package-dmg-rust.sh`), and publishes them with `SHA256SUMS.txt` on the GitHub Releases page. It can also be started manually on `main` to publish the current version when its tag is missing. Releases up to 1.1.6 contain the Electron app; earlier Rust prereleases used `rust-vX.Y.Z` tags.

**Update notifications.** Packaged builds check GitHub releases at launch and every six hours (`crates/streamglass-platform/src/updater.rs` for Rust, or `electron/updater.mjs` for legacy Electron), and show a banner when a newer version exists; "View release" opens the release page in the browser. This is a notification, not an automatic install: automatic in-place updates require Developer ID signing, which ad-hoc/unsigned builds do not have. The Rust app accepts `vX.Y.Z` release tags and the earlier `rust-vX.Y.Z` prerelease tags. Set `STREAMGLASS_DISABLE_UPDATE_CHECK=1` to turn the check off; development/debug runs never check unless `STREAMGLASS_PACKAGED=1` is set.

The release build is unsigned and not notarized; its checksum file is distributed alongside the artifacts and cannot independently authenticate them. Distribution authentication requires a separately trusted signing identity and verification process. See the Local releases section for what users see on first launch.

The macOS packaging hook sets Electron fuses before either signature is applied. Packaged builds disable Run as Node, Node environment options and Node inspector arguments. They load the app from the integrity-checked ASAR. The hook applies an ad-hoc signature after the fuse changes. Electron-builder replaces it for Developer ID builds.

## Local releases

### Rust and GPUI

```sh
cargo build --locked --release -p streamglass-app
bash scripts/bundle-macos-rust.sh
```

This produces `target/bundle/Streamglass.app` with an ad-hoc signature. The Rust workspace uses `crates/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, and `assets/`. Its build and bundle commands do not require Electron, the web renderer, Node.js, or Python. Both apps share a bundle identifier and use the same default profile. Use the Rust app's `--data-dir` and distinct proxy and API ports when running them side by side.

About → Third-party licenses lists the Apple Silicon release dependencies, their versions, license expressions, and exact source archives. The bundle contains the same [generated notices](../THIRD_PARTY_NOTICES.md) and the pinned Rust toolchain's standard-library copyright file. Install the toolchain's `rust-docs` component if the copyright file is unavailable.

Before merging a Rust PR, regenerate the notices with Python 3:

```sh
python3 scripts/generate-rust-notices.py
```

The generator reads the locked Cargo graph for `streamglass-app` on Apple Silicon and collects license and attribution files from the resolved packages. For missing upstream notices, add the applicable license text and its source URL to `assets/rust-license-supplements.json`, then regenerate. CI and the release workflow check for stale output and dependencies whose notices still need review.

### Electron and Python (legacy)

```sh
npm run build:release
```

The release command prepares dependencies, builds the UI and frozen engine, then packages a macOS `.app`, DMG, and ZIP for the current machine architecture. Each run writes to a new versioned, timestamped directory under `release/local/` and refuses to overwrite an existing destination. After a successful build, older timestamped build folders there are deleted so only the newest remains; pass `--keepPreviousBuilds` (`npm run build:release -- --keepPreviousBuilds`) to keep them. A failed build removes nothing. `npm run package:mac` is an alias for the same workflow.

The default produces a local build without distribution signing or notarization. macOS may require explicit approval to open an externally distributed build. The command does not establish release qualification for other architectures or machines.

For a distribution build with configured Apple signing and notarization credentials:

```sh
npm run build:release -- --signed
```

Keep credentials outside the repository. Check the resulting signing/notarization status before distributing. Do not describe a default local build as signed for distribution or notarized.

The app logo source is `frontend/src/assets/streamglass.svg`. On macOS, `npm run build:icons` uses Chrome and `iconutil` to regenerate matching icons in `assets/` for Rust and `electron/assets/` for Electron. The Rust toolbar and About window embed the PNG at compile time.

## Verification commands

Run only the checks appropriate to the change and authorized for the task. These commands are documented here; reading or updating documentation does not require running them.

### Rust workspace

| Command | Scope |
| --- | --- |
| `python3 scripts/generate-rust-notices.py --check` | Verify `THIRD_PARTY_NOTICES.md` matches the locked Cargo graph |
| `cargo fmt --all -- --check` | Rust formatting across the workspace |
| `cargo clippy --locked --workspace --all-targets --all-features` | Rust lints across all crates, tests, and examples |
| `cargo test --locked --workspace --all-features -- --test-threads=1` | Unit, parity, proxy, API, MCP, platform, UI model, and headless E2E tests |
| `cargo check --locked --lib -p streamglass-core -p streamglass-scripts -p streamglass-proxy -p streamglass-api -p streamglass-mcp -p streamglass-platform` | Cross-platform check of non-GPUI crates |
| `cargo run -p streamglass-ui --example screenshot_harness --features screenshot-harness -- <out-dir>` | Off-screen Metal scene renders for visual UI verification |

### Legacy Electron and Python

| Command | Scope |
| --- | --- |
| `npm run typecheck` | Frontend TypeScript contracts |
| `npm run test:shell` | JavaScript helpers, scripts, MCP, applications, exports, and viewer behavior |
| `npm run test:engine` | Python engine and API tests |
| `npm run build:ui` | Production renderer assets |
| `npm run test:desktop` | Electron integration; requires built UI assets. Prefix `STREAMGLASS_BACKGROUND=1` to keep test windows invisible, so they don't take focus |
| `npm run build:engine` | Frozen Python engine |

For a legacy desktop check against a packaged app, set `STREAMGLASS_TEST_APP` to that app's `Contents/MacOS/Streamglass` executable. Source checks and packaged checks establish different things; report which target was used. Device certificate trust, proxy restoration, managed-device permissions, and application pinning need target-specific verification.

### Test matrix

| Change or claim | Relevant checks | What remains separate |
| --- | --- | --- |
| Core models, storage, rules, codecs, search, SSE parsing | `cargo test -p streamglass-core` | Unit/parity tests alone do not exercise live network sockets or GPUI windows |
| QuickJS script sandbox | `cargo test -p streamglass-scripts` | Sandbox tests do not exercise proxy flow integration |
| Proxy forwarding, TLS MITM, upstream reuse, SSE streaming, replay | `cargo test -p streamglass-proxy` | Loopback integration tests do not prove physical device routing |
| Management HTTP/WebSocket API and MCP server | `cargo test -p streamglass-api` and `cargo test -p streamglass-mcp` | Listener tests need permission to bind local loopback addresses |
| Platform helpers, app attribution, workspaces, update checks | `cargo test -p streamglass-platform` | Platform tests mock `networksetup`/`security`/`adb`/`simctl` via `MockCommandRunner` |
| GPUI UI models, bridge, actions, menus | `cargo test -p streamglass-ui` (plus `screenshot_harness` for off-screen Metal renders) | Pure model/off-screen tests do not replace interactive window testing |
| Full Rust runtime and headless E2E | `cargo test -p streamglass-app` and `cargo test --locked --workspace --all-features -- --test-threads=1` | Headless E2E tests do not exercise a signed installer or physical devices |
| Legacy React / Electron / Python changes | `npm run typecheck`, `npm run test:shell`, `npm run test:engine`, `npm run build:ui`, `npm run test:desktop` | Legacy checks only cover the Electron/Python implementation |
| Mac, simulator, Android, physical iOS, TLS trust | Targeted manual checks using [device setup](DEVICES.md) | Report each tested OS/device/architecture separately; proxy and trust policies vary |

Use synthetic endpoints and data. A socket-bind failure in a restricted test environment is an environment limit; record the failing command and error rather than counting the blocked cases as passes. Likewise, distinguish tests that completed from those not run.

When changing compressed response handling, include cases whose decompressed size exceeds retention even when the wire body is small. Check that the capture reports an incomplete preview and that forwarding bytes remain unchanged; `backend/tests/test_body_preview.py` covers bounded decoding primitives.

### Local release review

Before labeling a 1.0.0 artifact, use the [release qualification checklist](RELEASE.md). It separates source checks, package checks, distribution signing, and target-device exercises, and records which were actually completed.

### Performance baseline

For Rust proxy and SSE parity benchmarks:

```sh
cargo test --release -p streamglass-app --test perf_parity -- --nocapture
```

For the legacy Electron/Python app:

```sh
npm run build:ui && node scripts/perf-baseline.mjs [--quick] [--skip-sse]
```

The legacy script seeds 1,000 synthetic captures, sends synthetic HTTP and SSE traffic through the proxy, and prints renderer, Electron and engine metrics as JSON. It sets `STREAMGLASS_BACKGROUND=1`, which works only in unpackaged builds. In that mode windows are invisible and ignore the mouse, focus requests do nothing, and there's no Dock icon. Results and the findings they test are in the [performance audit](PERFORMANCE_AUDIT.md). Add `--ux` for cold start, scrolling, filter typing, large-body and Tools-window timings.

For the legacy Python engine alone, `.venv/bin/python scripts/perf-engine.py --out <new directory> [scenario ...]` starts the engine with a temporary profile against a synthetic loopback origin.

### Showcase captures

The screenshots and clips on the [product site](https://salomo.dev/streamglass) were captured using the legacy Electron app:

```sh
npm run build:ui && node scripts/capture-showcase.mjs <output-dir> [live] [stills] [breakpoint] [connect] [tools]
```

Requires `ffmpeg`. The script launches the app with a temporary data directory and drives it with synthetic traffic only. The fixture backend listens on port 80 on all interfaces; `api.localtest.me` resolves to 127.0.0.1. Requests come from a copy of `node` named `TripApp`, and the device is labelled as an iOS simulator. The Connect Device still shows a placeholder LAN address, with a QR code that matches it.

## Troubleshooting

**Startup dependency failure:** read the launcher's first error, verify the Node/Python versions, and rerun `npm run setup`. If using `STREAMGLASS_PYTHON`, install project dependencies into that environment yourself.

**Port in use:** close the conflicting development server or set a separate proxy/MCP port. Vite expects its configured loopback port. Do not expose the engine management interface to solve a device connection issue; enable LAN proxy access in the app instead.

**No HTTPS bodies:** verify the client uses the proxy, trusts the public certificate, and the target domain is allowlisted. Reconnect the client after enabling inspection. Pinning or organization policies can prevent interception.

**Mac proxy helper denied:** follow the managed-Mac guidance in [device setup](DEVICES.md). Certificate-only simulator setup does not change network proxy settings; ask IT to configure those when policy requires it.

**Connection problems after exit:** restore saved proxy settings using the app, or inspect the affected platform's proxy configuration. A deleted capture or data directory cannot restore a network setting.

## Keeping captures between runs

The engine deletes all captures when it stops and when it starts. Set `STREAMGLASS_KEEP_CAPTURES=1` to disable both for debugging; the desktop tests set it because they seed `captures.sqlite3` before launching.
