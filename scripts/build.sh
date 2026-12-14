#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
ROOT=$(CDPATH= cd -- . && pwd)
. "$ROOT/scripts/tool-env.sh"
tool_env_apply
tool_env_verify_clang || { echo 'Bend 2.0.41 requires clang 14 or newer (install with user approval).' >&2; exit 1; }
tool_env_verify_rust || { echo 'Rust 1.95.0 with a working linker is required; run sh scripts/setup-tools.sh' >&2; exit 1; }
BEND=$(sh scripts/bend-path.sh)
shasum -a 256 -c laws/frozen.sha256
mkdir -p build
# A failed checker must never leave a stale generated policy or stamp.
rm -f build/candidate.sha256 build/graph-policy.sha256 build/graph-policy.c
"$BEND" laws/PROOF.bend --check-only
"$BEND" laws/Runtime.bend --check-only
"$BEND" laws/successor/validation/Graph.bend --check-only
"$BEND" laws/successor/validation/Shape.bend --check-only
"$BEND" laws/successor/validation/Preservation.bend --check-only
"$BEND" laws/successor/ValidationRuntime.bend --check-only
"$BEND" laws/successor/ValidationPolicy.bend --check-only
"$BEND" laws/successor/ValidationPolicy.bend -o build/graph-policy.c
case "${1:-}" in
  '') cargo build --locked ;;
  --release) cargo build --locked --release --bin sifttext ;;
  *) echo 'usage: sh scripts/build.sh [--release]' >&2; exit 1 ;;
esac
