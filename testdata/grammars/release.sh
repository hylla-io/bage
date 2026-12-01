#!/usr/bin/env bash
# Builds and ships a release.
set -euo pipefail

declare -r VERSION="${1:-0.0.1}"
readonly ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export RUST_LOG=info
targets=(x86_64 aarch64)

log() {
  local level=$1
  shift
  printf '[%s] %s\n' "$level" "$*" >&2
}

function build {
  local target
  for target in "${targets[@]}"; do
    log info "building $target"
    cargo build --release --target "$target-apple-darwin"
  done
}

ship() {
  case "$1" in
    dry-run)
      log info "would ship ${VERSION}"
      ;;
    *)
      gh release create "v${VERSION}" --notes-file "$ROOT/CHANGELOG.md"
      ;;
  esac
}

cat <<EOF
Release ${VERSION}
EOF

build
ship "${2:-dry-run}"
