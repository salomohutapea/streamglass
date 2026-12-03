# Release qualification

This checklist records what was actually verified for a specific Streamglass artifact. A passing source suite, local `.app` bundle, signed distribution, and device test are different claims. Keep the release record beside the artifact; do not infer an unchecked result from another gate.

## Prepare the candidate

### Rust and GPUI macOS release

1. Confirm [Cargo.toml](../Cargo.toml) and [Cargo.lock](../Cargo.lock) have the intended workspace version and locked dependency set. Verify `python3 scripts/generate-rust-notices.py --check` passes and [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md) is current. Review release notes and update the [README](../README.md), [security guide](../SECURITY.md), [device guide](DEVICES.md), and [roadmap](ROADMAP.md) where the candidate changes behavior.
2. Review the source tree for generated profiles, captures, keys, credentials, and machine-specific paths. Use synthetic fixtures in the repository. The packaged `.app` should include only the `streamglass` binary, `Info.plist`, `Streamglass.icns`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, and `Rust-Standard-Library-Copyright.html` (from `rust-docs`).
3. Record the source revision, macOS version, CPU architecture (`aarch64-apple-darwin`), pinned Rust toolchain (`rust-toolchain.toml`), and exact commands. Keep ad-hoc local output separate from signed distribution output.

### Legacy Electron and Python release

The identified legacy Python dependency advisories are resolved by the reviewed [compatibility build](DEPENDENCY_PATCH.md) for Apple Silicon. Rerun both audits (`npm run audit:js` and `npm run audit:python`) for a legacy candidate and confirm `package.json`, `package-lock.json`, and `pyproject.toml` match before building with `npm run build:release`.

## Verify the candidate

Run checks only when authorized for the release task. The [test matrix](DEVELOPMENT.md#test-matrix) explains their scope.

### Rust workspace and bundle gates

| Gate | Suggested command or exercise | Record |
| --- | --- | --- |
| Rust advisories | `cargo install cargo-audit --locked --version 0.23.0`, then `cargo audit --file Cargo.lock` | Vulnerability count (must be 0) and unmaintained or yanked warnings |
| Notices and licenses | `python3 scripts/generate-rust-notices.py --check` | Pass/fail and toolchain version |
| Formatting and lints | `cargo fmt --all -- --check` and `cargo clippy --locked --workspace --all-targets --all-features` | Pass/fail and warnings |
| Rust workspace suite | `cargo test --locked --workspace --all-features -- --test-threads=1` | Counts and any environment-blocked cases |
| Cross-platform backend check | `cargo check --locked --lib -p streamglass-core -p streamglass-scripts -p streamglass-proxy -p streamglass-api -p streamglass-mcp -p streamglass-platform` | Pass/fail on Linux/Windows |
| Local `.app` bundle | `cargo build --locked --release -p streamglass-app` then `bash scripts/bundle-macos-rust.sh` | `.app` path, `codesign --verify --deep --strict` result, and launch result |
| Release archive | `ditto -c -k --keepParent target/bundle/Streamglass.app Streamglass-<ver>-rust-arm64-mac.zip` + `shasum -a 256` | Archive path and SHA-256 digest (ad-hoc signed, unnotarized) |
| Release disk image | `bash scripts/package-dmg-rust.sh --app target/bundle/Streamglass.app --out Streamglass-<ver>-rust-arm64-mac.dmg` + `shasum -a 256` | DMG path, SHA-256 digest, and that the mounted volume shows the app next to an Applications shortcut |

### Legacy Electron and Python gates

| Gate | Suggested command or exercise | Record |
| --- | --- | --- |
| Frontend contract | `npm run typecheck` | Pass/fail and compiler version |
| Dependency advisories | `npm run audit:js` and `npm run audit:python` | Database date, active advisories, lookup failures and disposition |
| JavaScript services and helpers | `npm run test:shell` | Counts and any environment-blocked cases |
| Engine/API behavior | `npm run test:engine` | Counts and any environment-blocked cases |
| Desktop integration | `npm run build:ui`, then `npm run test:desktop` | Source or packaged executable under test |
| Frozen engine | `npm run build:engine`, then `npm run test:frozen-engine` | Isolated startup, authenticated API, gzip forwarding, bounded preview and SSE capture |
| Local package | `npm run build:release` | `.app`, DMG, ZIP paths and launch result |
| Signed distribution, if applicable | `npm run build:release -- --signed` | Signature, notarization, and install/open result |

For any packaged verification run, launch with an isolated `--data-dir` (or `STREAMGLASS_DATA_DIR`) and distinct `--proxy-port` / `--api-port` (or `STREAMGLASS_TEST_APP` for legacy desktop tests). Do not reuse a live application profile for verification. Local Rust bundles (`scripts/bundle-macos-rust.sh`) and `release-rust.yml` artifacts are ad-hoc signed and unnotarized.

Use controlled clients and endpoints for these manual checks on each intended target:

- Start and stop the proxy. Confirm an HTTP request forwards and appears in the table.
- Enable trust and allowlist for one HTTPS test host. Confirm inspected content on a new connection, and confirm other domains still show only encrypted destination metadata.
- Send a gradual SSE stream with split frames and a terminal event. Confirm events appear before the connection ends and forwarding continues when retention limits are reached.
- Pause capture and rules during a waiting breakpoint and during a stream. Confirm traffic continues with unsent edits bypassed, then resume new traffic. Confirm Stop Proxy interrupts traffic.
- Save and reopen a capture archive, export/import a synthetic `.sgsession`, and verify incomplete-body warnings remain visible.
- Exercise the local MCP client against the packaged app with its dedicated token, including one read and one bounded mutation, if MCP is part of the candidate scope.
- On a target Mac, verify proxy restoration after normal exit and failed setup. Test simulator, Android, and physical iOS only when those paths are claimed for the release.

## Release record

Record each result as **passed**, **failed**, **blocked**, or **not run**, with the target and evidence. Include known limitations such as certificate pinning, managed-Mac permissions, Intel builds, and untested physical devices. Keep captured traffic and credentials out of public release notes. Do not label unsigned or unnotarized artifacts as ready for signed distribution.
