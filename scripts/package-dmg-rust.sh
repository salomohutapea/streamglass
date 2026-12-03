#!/usr/bin/env bash
# Package a built Streamglass.app (from scripts/bundle-macos-rust.sh) into a compressed,
# drag-to-install disk image: the app next to an Applications shortcut.

set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/package-dmg-rust.sh --app <Streamglass.app> --out <file.dmg> [--volume-name <name>]

Options:
  --app <path>           Built Streamglass.app bundle to package.
  --out <path>           Output .dmg path. An existing file is replaced.
  --volume-name <name>   Mounted volume name (default: Streamglass).
  -h, --help             Show this help message.
EOF
}

APP_PATH=""
OUT_PATH=""
VOLUME_NAME="Streamglass"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --app)
      APP_PATH="${2:?--app requires a path}"
      shift 2
      ;;
    --out)
      OUT_PATH="${2:?--out requires a path}"
      shift 2
      ;;
    --volume-name)
      VOLUME_NAME="${2:?--volume-name requires a name}"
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

if [[ -z "${APP_PATH}" || -z "${OUT_PATH}" ]]; then
  usage >&2
  exit 2
fi
if [[ ! -d "${APP_PATH}" || "${APP_PATH%/}" != *.app ]]; then
  echo "Not an app bundle: ${APP_PATH}" >&2
  exit 1
fi

STAGING="$(mktemp -d "${TMPDIR:-/tmp}/streamglass-dmg.XXXXXX")"
trap 'rm -rf "${STAGING}"' EXIT

# ditto keeps the bundle's code signature, extended attributes and symlinks intact.
ditto "${APP_PATH}" "${STAGING}/$(basename "${APP_PATH%/}")"
ln -s /Applications "${STAGING}/Applications"

mkdir -p "$(dirname "${OUT_PATH}")"
rm -f "${OUT_PATH}"
hdiutil create \
  -volname "${VOLUME_NAME}" \
  -srcfolder "${STAGING}" \
  -fs HFS+ \
  -format UDZO \
  -imagekey zlib-level=9 \
  -ov \
  "${OUT_PATH}" >/dev/null
hdiutil verify "${OUT_PATH}" >/dev/null

echo "${OUT_PATH}"
