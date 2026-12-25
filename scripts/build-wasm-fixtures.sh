#!/usr/bin/env bash
# Builds the Go modules and the Vite + Go package that the real tests run, each
# one with the `.provenance` record that
# crates/edger-orchestrator/tests/support/provenance.rs checks.
#
#   scripts/build-wasm-fixtures.sh <output directory>
#
# Needs Go 1.27, Bun and zip. Vite comes from the lockfile of workers/, which is
# installed there when it is missing. The variables that the tests read go to
# the standard output, one NAME=path per line; everything else goes to stderr.
set -euo pipefail

VITE_VERSION=8.1.4

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  echo "usage: $0 <output directory>" >&2
  exit 2
fi
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$1"
out="$(cd "$1" && pwd)"
work="$(mktemp -d "$out/build.XXXXXX")"
trap 'rm -rf "${work:?}"' EXIT

# build <source directory> <artifact> <command> <source>...
# Runs the command exactly as it is recorded, over a copy of the sources: the
# checkout stays clean and no other file can get into the artifact.
build() {
  local sources="$root/$1" artifact="$2" command="$3" dir="$work/$2"
  shift 3
  mkdir -p "$dir"
  (cd "$sources" && cp -- "$@" "$dir/")
  if [ "$artifact" = go-wasm-fullstack.zip ]; then
    mkdir "$dir/backend"
    cp "$out/go-wasm-http.wasm" "$dir/backend/index.wasm"
    ln -s "$vite_modules" "$dir/node_modules"
  fi
  echo "building $artifact" >&2
  (cd "$dir" && bash -c "$command") >&2
  # Hashed where they were read, then moved together.
  (cd "$dir" && sha256sum -- "$@" "$artifact" && echo "build: $command") >"$work/record"
  mv "$dir/$artifact" "$out/$artifact"
  mv "$work/record" "$out/$artifact.provenance"
}

go_build() {
  build "$1" "$2" "GOOS=wasip1 GOARCH=wasm GOTOOLCHAIN=local GOWORK=off GOPROXY=off go build -trimpath -buildvcs=false -buildmode=c-shared -ldflags='-s -w' -o $2 ." abi.go main.go go.mod
}

vite_version() {
  sed -n 's/^  "version": "\(.*\)",\{0,1\}$/\1/p' "$1/vite/package.json" 2>/dev/null
}

find_vite() {
  local dir
  for dir in "$root/workers/node_modules" "$root/workers/core/cpanel/node_modules"; do
    if [ "$(vite_version "$dir")" = "$VITE_VERSION" ]; then
      echo "$dir"
      return
    fi
  done
  return 1
}

if ! vite_modules="$(find_vite)"; then
  (cd "$root/workers" && bun install --frozen-lockfile) >&2
  vite_modules="$(find_vite)" || {
    echo "Vite $VITE_VERSION is not in the install of workers/" >&2
    exit 1
  }
fi

go version >&2
go_build workers/examples/go-wasm-http go-wasm-http.wasm
go_build workers/examples/sse-go-wasm sse-go-wasm.wasm
go_build crates/edger-orchestrator/tests/fixtures/go-wasm-crud go-wasm-crud.wasm
build workers/examples/go-wasm-fullstack go-wasm-fullstack.zip \
  "bun node_modules/vite/bin/vite.js build && zip -q -X -r go-wasm-fullstack.zip manifest.yaml dist backend" \
  index.html manifest.yaml package.json vite.config.mjs

echo "EDGER_GO_WASM_FIXTURE=$out/go-wasm-http.wasm"
echo "EDGER_GO_WASM_SSE_FIXTURE=$out/sse-go-wasm.wasm"
echo "EDGER_GO_WASM_CRUD_FIXTURE=$out/go-wasm-crud.wasm"
echo "EDGER_GO_WASM_FULLSTACK_ZIP=$out/go-wasm-fullstack.zip"
