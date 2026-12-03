#!/usr/bin/env bash
# Assemble Streamglass.app for macOS from the compiled Rust `streamglass` binary
# with Info.plist, Resources/Streamglass.icns, network client/server entitlements,
# and ad-hoc signing parity with `scripts/adhoc-sign.cjs`.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

DRY_RUN=0
BIN_PATH="${REPO_ROOT}/target/release/streamglass"
OUT_DIR="${REPO_ROOT}/target/bundle"
ICON_PATH="${REPO_ROOT}/assets/Streamglass.icns"
SIGN_IDENTITY="-"
VERSION=""
ENTITLEMENTS_OUT=""

usage() {
  cat <<'EOF'
Usage: scripts/bundle-macos-rust.sh [options]

Options:
  --dry-run                Print planned bundle layout, Info.plist, entitlements, and codesign
                           commands without modifying files or running codesign.
  --bin <path>             Path to compiled streamglass binary (default: target/release/streamglass).
  --out-dir <dir>          Output directory for Streamglass.app (default: target/bundle).
  --icon <path>            Path to .icns icon (default: assets/Streamglass.icns).
  --identity <id>          Codesign identity (default: "-" for ad-hoc parity with adhoc-sign.cjs).
  --entitlements-out <p>   Path for generated entitlements plist (default: <out-dir>/Streamglass.entitlements).
  --version <ver>          Bundle version override (default: workspace version from Cargo.toml).
  -h, --help               Show this help message.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --bin)
      BIN_PATH="${2:?--bin requires a path}"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="${2:?--out-dir requires a path}"
      shift 2
      ;;
    --icon)
      ICON_PATH="${2:?--icon requires a path}"
      shift 2
      ;;
    --identity)
      SIGN_IDENTITY="${2:?--identity requires an identity}"
      shift 2
      ;;
    --entitlements-out)
      ENTITLEMENTS_OUT="${2:?--entitlements-out requires a path}"
      shift 2
      ;;
    --version)
      VERSION="${2:?--version requires a version}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ -z "${VERSION}" ]]; then
  VERSION="$(awk -F'"' '/^version = "/ { print $2; exit }' "${REPO_ROOT}/Cargo.toml")"
  VERSION="${VERSION:-1.1.5}"
fi

APP_DIR="${OUT_DIR}/Streamglass.app"
CONTENTS_DIR="${APP_DIR}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"
INFO_PLIST="${CONTENTS_DIR}/Info.plist"
TARGET_BIN="${MACOS_DIR}/streamglass"
TARGET_ICON="${RESOURCES_DIR}/Streamglass.icns"

if [[ -z "${ENTITLEMENTS_OUT}" ]]; then
  ENTITLEMENTS_OUT="${OUT_DIR}/Streamglass.entitlements"
fi

read -r -d '' INFO_PLIST_XML <<EOF || true
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Streamglass</string>
  <key>CFBundleExecutable</key>
  <string>streamglass</string>
  <key>CFBundleIconFile</key>
  <string>Streamglass.icns</string>
  <key>CFBundleIdentifier</key>
  <string>dev.streamglass.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Streamglass</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
EOF

read -r -d '' ENTITLEMENTS_XML <<'EOF' || true
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>com.apple.security.network.client</key>
  <true/>
  <key>com.apple.security.network.server</key>
  <true/>
</dict>
</plist>
EOF

if [[ "${SIGN_IDENTITY}" == "-" ]]; then
  # Ad-hoc signature parity with scripts/adhoc-sign.cjs
  SIGN_ARGS=(--force --deep --sign - --timestamp=none --entitlements "${ENTITLEMENTS_OUT}" "${APP_DIR}")
else
  SIGN_ARGS=(--force --deep --sign "${SIGN_IDENTITY}" --options runtime --timestamp --entitlements "${ENTITLEMENTS_OUT}" "${APP_DIR}")
fi
VERIFY_ARGS=(--verify --deep --strict "${APP_DIR}")

if [[ "${DRY_RUN}" -eq 1 ]]; then
  echo "[dry-run] Bundle layout:"
  echo "  ${APP_DIR}/"
  echo "  ├── Contents/"
  echo "  │   ├── Info.plist"
  echo "  │   ├── MacOS/"
  echo "  │   │   └── streamglass   <- ${BIN_PATH} (present=$([[ -f "${BIN_PATH}" ]] && echo yes || echo no))"
  echo "  │   └── Resources/"
  echo "  │       ├── Streamglass.icns <- ${ICON_PATH} (present=$([[ -f "${ICON_PATH}" ]] && echo yes || echo no))"
  echo "  │       ├── LICENSE"
  echo "  │       ├── THIRD_PARTY_NOTICES.md"
  echo "  │       └── Rust-Standard-Library-Copyright.html"
  echo "[dry-run] Entitlements file: ${ENTITLEMENTS_OUT}"
  echo "[dry-run] Info.plist contents:"
  printf '%s\n' "${INFO_PLIST_XML}"
  echo "[dry-run] Entitlements contents:"
  printf '%s\n' "${ENTITLEMENTS_XML}"
  echo "[dry-run] Codesign commands:"
  printf '  /usr/bin/codesign'
  printf ' %q' "${SIGN_ARGS[@]}"
  printf '\n'
  printf '  /usr/bin/codesign'
  printf ' %q' "${VERIFY_ARGS[@]}"
  printf '\n'
  exit 0
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "macOS .app bundling requires Darwin (macOS)" >&2
  exit 1
fi

if [[ ! -f "${BIN_PATH}" ]]; then
  echo "Compiled binary not found: ${BIN_PATH}" >&2
  echo "Build it first (e.g. cargo build --release -p streamglass-app) or pass --bin <path>." >&2
  exit 1
fi

if [[ ! -f "${ICON_PATH}" ]]; then
  echo "App icon not found: ${ICON_PATH}" >&2
  exit 1
fi

RUST_SYSROOT="$(cd "${REPO_ROOT}" && rustc --print sysroot)"
RUST_COPYRIGHT="${RUST_SYSROOT}/share/doc/rust/COPYRIGHT-library.html"
if [[ ! -f "${RUST_COPYRIGHT}" ]]; then
  echo "Missing Rust standard-library notices. Install rust-docs for the pinned toolchain." >&2
  exit 1
fi

rm -rf "${APP_DIR}"
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

cp "${BIN_PATH}" "${TARGET_BIN}"
chmod 0755 "${TARGET_BIN}"
cp "${ICON_PATH}" "${TARGET_ICON}"
cp "${REPO_ROOT}/LICENSE" "${REPO_ROOT}/THIRD_PARTY_NOTICES.md" "${RESOURCES_DIR}/"
cp "${RUST_COPYRIGHT}" "${RESOURCES_DIR}/Rust-Standard-Library-Copyright.html"

printf '%s\n' "${INFO_PLIST_XML}" > "${INFO_PLIST}"
printf '%s\n' "${ENTITLEMENTS_XML}" > "${ENTITLEMENTS_OUT}"

/usr/bin/codesign "${SIGN_ARGS[@]}"
/usr/bin/codesign "${VERIFY_ARGS[@]}"

echo "Bundled and signed ${APP_DIR} (version ${VERSION}, identity ${SIGN_IDENTITY})"
