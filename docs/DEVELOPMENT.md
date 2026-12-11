# Development

## Prerequisites

Use macOS Apple Silicon (`aarch64-apple-darwin`) with `rustup` and the toolchain pinned in `rust-toolchain.toml` (`1.100.0`). Python 3 is needed only if you regenerate `THIRD_PARTY_NOTICES.md` with `scripts/generate-rust-notices.py`. The backend and platform crates can also be checked on Linux and Windows independently of GPUI. Xcode simulator tools and Android `adb` are needed only for their respective device helpers. See [Local releases](#local-releases) for bundling.

From the repository root, run the desktop app with an isolated profile and ports so it can run alongside any installed copy:

```sh
cargo run -p streamglass-app -- --data-dir .streamglass-dev --proxy-port 18080 --mcp-port 48723
```

Without CLI flags, the binary uses `~/Library/Application Support/Streamglass` and defaults to proxy port `9090`, management API port `47821`, and MCP port `48722`. Add `--headless` to start without opening GUI windows (prints a readiness JSON line on stdout) and `--enable-mcp` to enable MCP on startup.

| Variable | Purpose |
| --- | --- |
| `STREAMGLASS_DATA_DIR` | Select a separate application-data profile |
| `STREAMGLASS_PROXY_PORT` | Set or override the proxy port (`0` for ephemeral) |
| `STREAMGLASS_API_PORT` | Override the loopback management API port (`0` for ephemeral) |
| `STREAMGLASS_MCP_PORT` | Set the local MCP listener port (`0` for ephemeral) |
| `STREAMGLASS_NO_INSTANCE_LOCK` | Set to `1` to skip acquiring `<data_dir>/streamglass.lock` |
| `STREAMGLASS_KEEP_CAPTURES` | Set to `1` to keep captures across startup/shutdown for debugging |
| `STREAMGLASS_DISABLE_UPDATE_CHECK` | Set to `1` to disable GitHub update checks in packaged builds |
| `STREAMGLASS_PACKAGED` | Set to `1` to enable packaged-mode update checks in debug builds |
| `STREAMGLASS_ALLOW_DEV_ORIGIN` | Set to `1` to allow local dev origins on the management API |
| `STREAMGLASS_MCP_APPROVAL_KEY` | Override the HMAC key used to sign MCP breakpoint approval proofs |
| `STREAMGLASS_DEVICE_SHELL` | Set to `1` to force the device-first layout preview on, or `0` to force it off; unset uses the Settings toggle |

Profiles hold captures, credentials, certificate material, and saved network settings. Keep development profiles out of source control. To discard a profile, first restore any proxy changes through the app and close it; deleting the files alone does not restore system settings.

## Repository map

- `crates/`: Rust Cargo workspace — `streamglass-core`, `streamglass-scripts`, `streamglass-proxy`, `streamglass-api`, `streamglass-mcp`, `streamglass-platform`, `streamglass-ui`, and `streamglass-app`.
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `rustfmt.toml`: Rust workspace manifest, locked dependency graph, and pinned toolchain/formatting configuration.
- `assets/`: App bundle icons (`Streamglass.icns`, `streamglass.png`), vector logo (`streamglass.svg`), and `rust-license-supplements.json`.
- `scripts/`: macOS bundling and packaging (`bundle-macos-rust.sh`, `package-dmg-rust.sh`), notice generation (`generate-rust-notices.py`), version bumping (`bump-version.sh`), and install/uninstall/IT helpers (`install.sh`, `uninstall.sh`, `enable-mac-proxy.sh`).
- `docs/`: User workflows, device configuration, MCP, architecture, feature contracts, and this guide.

Read [architecture](ARCHITECTURE.md) before changing contracts across these layers.

## Continuous integration and releases

GitHub Actions workflows live in `.github/workflows/`:

- **CI** (`ci.yml`) runs on every pull request and every push to `main`. The `Test` job checks the generated third-party notices and formatting, runs Clippy across all targets and features, and runs the workspace test suite on macOS Apple Silicon. The `Rust advisories` job runs `cargo audit --file Cargo.lock` (failing on RustSec vulnerabilities while reporting unmaintained and yanked crates as warnings). Require the `Test` check in branch protection.
- **Bump version** (`bump-version.yml`) is started manually from the Actions tab (patch, minor, major, or an exact `x.y.z`). It runs `bash scripts/bump-version.sh`, which reads the workspace version from `Cargo.toml` and updates `Cargo.toml`, the workspace crates in `Cargo.lock`, and the fallback in `scripts/bundle-macos-rust.sh`, then opens a pull request. With the default workflow token, GitHub holds that PR's CI run until someone clicks "Approve and run workflows" on the PR; add a `BUMP_PR_TOKEN` repository secret (a personal access token with `repo` scope) to skip the approval. You can also run `bash scripts/bump-version.sh patch` locally.
- **Branch protection** on `main` requires a pull request, the `Test` check, and approval from a code owner (see `.github/CODEOWNERS`). A bump PR opened by the workflow is approved and merged by the owner. The repository has no other writers, so contributors work from forks (see the README). Administrators can still bypass the rules for their own changes.
- **Release** (`release.yml`) runs when `Cargo.toml` changes on `main`. If the workspace version differs from the previous commit and the `vX.Y.Z` tag does not exist, it checks `THIRD_PARTY_NOTICES.md` and `cargo audit --file Cargo.lock`, builds and ad-hoc signs `Streamglass.app`, packages both `Streamglass-X.Y.Z-arm64-mac.zip` and a drag-to-install `Streamglass-X.Y.Z-arm64-mac.dmg` (`scripts/package-dmg-rust.sh`), and publishes them with `SHA256SUMS.txt` on the GitHub Releases page. It can also be started manually on `main` to publish the current version when its tag is missing.

**Update notifications.** Packaged builds check GitHub releases at launch and every six hours (`crates/streamglass-platform/src/updater.rs`), and show a banner when a newer version exists; "View release" opens the release page in the browser. This is a notification, not an automatic install: automatic in-place updates require Developer ID signing, which ad-hoc/unsigned builds do not have. The updater accepts `vX.Y.Z` release tags and earlier `rust-vX.Y.Z` prerelease tags. Set `STREAMGLASS_DISABLE_UPDATE_CHECK=1` to turn the check off; development/debug runs never check unless `STREAMGLASS_PACKAGED=1` is set.

The release build is ad-hoc signed and not notarized; its checksum file is distributed alongside the artifacts and cannot independently authenticate them. Distribution authentication requires a separately trusted signing identity and verification process.

## Local releases

```sh
cargo build --locked --release -p streamglass-app
bash scripts/bundle-macos-rust.sh
```

This produces `target/bundle/Streamglass.app` with an ad-hoc signature. The workspace uses `crates/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, and `assets/`. Its build and bundle commands do not require Node.js or Python.

About → Third-party licenses lists the Apple Silicon release dependencies, their versions, license expressions, and exact source archives. The bundle contains the same [generated notices](../THIRD_PARTY_NOTICES.md) and the pinned Rust toolchain's standard-library copyright file. Install the toolchain's `rust-docs` component if the copyright file is unavailable.

Before merging a PR that changes Rust dependencies, regenerate the notices with Python 3:

```sh
python3 scripts/generate-rust-notices.py
```

The generator reads the locked Cargo graph for `streamglass-app` on Apple Silicon and collects license and attribution files from the resolved packages. For missing upstream notices, add the applicable license text and its source URL to `assets/rust-license-supplements.json`, then regenerate. CI and the release workflow check for stale output and dependencies whose notices still need review.

The app logo source is `assets/streamglass.svg`, with pre-rendered macOS icons at `assets/Streamglass.icns` and `assets/streamglass.png` (embedded at compile time by `crates/streamglass-ui/src/components/brand.rs`).

## Verification commands

Run only the checks appropriate to the change and authorized for the task. These commands are documented here; reading or updating documentation does not require running them.

| Command | Scope |
| --- | --- |
| `python3 scripts/generate-rust-notices.py --check` | Verify `THIRD_PARTY_NOTICES.md` matches the locked Cargo graph |
| `cargo fmt --all -- --check` | Rust formatting across the workspace |
| `cargo clippy --locked --workspace --all-targets --all-features` | Rust lints across all crates, tests, and examples |
| `cargo test --locked --workspace --all-features -- --test-threads=1` | Unit, parity, proxy, API, MCP, platform, UI model, and headless E2E tests |
| `cargo check --locked --lib -p streamglass-core -p streamglass-scripts -p streamglass-proxy -p streamglass-api -p streamglass-mcp -p streamglass-platform` | Cross-platform check of non-GPUI crates |
| `cargo run -p streamglass-ui --example screenshot_harness --features screenshot-harness -- <out-dir>` | Off-screen Metal scene renders for visual UI verification |

### Test matrix

| Change or claim | Relevant checks | What remains separate |
| --- | --- | --- |
| Core models, storage, rules, codecs, search, SSE parsing | `cargo test -p streamglass-core` | Unit/parity tests alone do not exercise live network sockets or GPUI windows |
| QuickJS script sandbox | `cargo test -p streamglass-scripts` | Sandbox tests do not exercise proxy flow integration |
| Proxy forwarding, TLS MITM, upstream reuse, SSE streaming, replay | `cargo test -p streamglass-proxy` | Loopback integration tests do not prove physical device routing |
| Management HTTP/WebSocket API and MCP server | `cargo test -p streamglass-api` and `cargo test -p streamglass-mcp` | Listener tests need permission to bind local loopback addresses |
| Platform helpers, app attribution, workspaces, update checks | `cargo test -p streamglass-platform` | Platform tests mock `networksetup`/`security`/`adb`/`simctl` via `MockCommandRunner` |
| GPUI UI models, bridge, actions, menus | `cargo test -p streamglass-ui` (plus `screenshot_harness` for off-screen Metal renders) | Pure model/off-screen tests do not replace interactive window testing |
| Full runtime and headless E2E | `cargo test -p streamglass-app` and `cargo test --locked --workspace --all-features -- --test-threads=1` | Headless E2E tests do not exercise a signed installer or physical devices |
| Mac, simulator, Android, physical iOS, TLS trust | Targeted manual checks using [device setup](DEVICES.md) | Report each tested OS/device/architecture separately; proxy and trust policies vary |

Use synthetic endpoints and data. A socket-bind failure in a restricted test environment is an environment limit; record the failing command and error rather than counting the blocked cases as passes. Likewise, distinguish tests that completed from those not run.

When changing compressed response handling, include cases whose decompressed size exceeds retention even when the wire body is small. Check that the capture reports an incomplete preview and that forwarding bytes remain unchanged (`crates/streamglass-core/src/large_body.rs` and `crates/streamglass-proxy/tests/proxy_deep_parity.rs`).

### Local release review

Before labeling a release artifact, use the [release qualification checklist](RELEASE.md). It separates source checks, package checks, distribution signing, and target-device exercises, and records which were actually completed.

### Performance baseline

For proxy and SSE benchmarks:

```sh
cargo test --release -p streamglass-app --test perf_parity -- --nocapture
```

## Troubleshooting

**Toolchain mismatch:** confirm `rustup show active-toolchain` matches the version pinned in `rust-toolchain.toml`.

**Port in use:** close the conflicting server or pass distinct `--proxy-port`, `--api-port`, and `--mcp-port` flags. Do not expose the engine management interface to solve a device connection issue; enable LAN proxy access in the app instead.

**No HTTPS bodies:** verify the client uses the proxy, trusts the public certificate, and the target domain is allowlisted. Reconnect the client after enabling inspection. Pinning or organization policies can prevent interception.

**Mac proxy helper denied:** follow the managed-Mac guidance in [device setup](DEVICES.md). Certificate-only simulator setup does not change network proxy settings; ask IT to configure those when policy requires it.

**Connection problems after exit:** restore saved proxy settings using the app, or inspect the affected platform's proxy configuration. A deleted capture or data directory cannot restore a network setting.

## Keeping captures between runs

The engine deletes all captures when it stops and when it starts. Set `STREAMGLASS_KEEP_CAPTURES=1` to disable both for debugging.
