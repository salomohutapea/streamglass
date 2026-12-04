#!/usr/bin/env bash
# Bump the Streamglass workspace version across Cargo.toml, Cargo.lock, and scripts/bundle-macos-rust.sh.
# Usage: bash scripts/bump-version.sh <patch|minor|major|x.y.z>

set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: bash scripts/bump-version.sh <patch|minor|major|x.y.z>" >&2
  exit 1
fi

REQUEST="$1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
CARGO_TOML="${ROOT}/Cargo.toml"
CARGO_LOCK="${ROOT}/Cargo.lock"
BUNDLE_SCRIPT="${ROOT}/scripts/bundle-macos-rust.sh"

CURRENT="$(awk '
  /^\[workspace\.package\]$/ { in_pkg = 1; next }
  /^\[/ { in_pkg = 0 }
  in_pkg && /^version = "/ {
    sub(/^version = "/, "")
    sub(/".*$/, "")
    print
    exit
  }
' "${CARGO_TOML}")"

if [[ ! "${CURRENT}" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "Could not find a valid x.y.z workspace version in Cargo.toml (got \"${CURRENT}\")." >&2
  exit 1
fi

MAJOR="${BASH_REMATCH[1]}"
MINOR="${BASH_REMATCH[2]}"
PATCH="${BASH_REMATCH[3]}"

case "${REQUEST}" in
  major) NEXT="$((MAJOR + 1)).0.0" ;;
  minor) NEXT="${MAJOR}.$((MINOR + 1)).0" ;;
  patch) NEXT="${MAJOR}.${MINOR}.$((PATCH + 1))" ;;
  *)
    if [[ ! "${REQUEST}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
      echo "Use patch, minor, major, or an exact x.y.z version." >&2
      exit 1
    fi
    NEXT="${REQUEST}"
    ;;
esac

if [[ "${NEXT}" == "${CURRENT}" ]]; then
  echo "Version is already ${CURRENT}." >&2
  exit 1
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/streamglass-bump.XXXXXX")"
trap 'rm -rf "${TMP_DIR}"' EXIT

awk -v next_ver="${NEXT}" '
  /^\[workspace\.package\]$/ { in_pkg = 1; print; next }
  /^\[/ { in_pkg = 0; print; next }
  in_pkg && /^version = "[^"]*"$/ && !done {
    print "version = \"" next_ver "\""
    done = 1
    next
  }
  { print }
  END { if (!done) exit 1 }
' "${CARGO_TOML}" > "${TMP_DIR}/Cargo.toml" || {
  echo "Could not update [workspace.package] version in Cargo.toml." >&2
  exit 1
}

awk -v next_ver="${NEXT}" '
  prev_ws && /^version = "[^"]*"$/ {
    print "version = \"" next_ver "\""
    prev_ws = 0
    count++
    next
  }
  {
    prev_ws = ($0 ~ /^name = "streamglass-[a-z]+"$/)
    print
  }
  END { if (count == 0) exit 1 }
' "${CARGO_LOCK}" > "${TMP_DIR}/Cargo.lock" || {
  echo "Could not update workspace crate versions in Cargo.lock." >&2
  exit 1
}

awk -v next_ver="${NEXT}" '
  /VERSION="\$\{VERSION:-[^}]*\}"/ && !done {
    sub(/VERSION="\$\{VERSION:-[^}]*\}"/, "VERSION=\"${VERSION:-" next_ver "}\"")
    done = 1
  }
  { print }
  END { if (!done) exit 1 }
' "${BUNDLE_SCRIPT}" > "${TMP_DIR}/bundle-macos-rust.sh" || {
  echo "Could not update fallback version in scripts/bundle-macos-rust.sh." >&2
  exit 1
}

cat "${TMP_DIR}/Cargo.toml" > "${CARGO_TOML}"
cat "${TMP_DIR}/Cargo.lock" > "${CARGO_LOCK}"
cat "${TMP_DIR}/bundle-macos-rust.sh" > "${BUNDLE_SCRIPT}"

printf '%s\n' "${NEXT}"
