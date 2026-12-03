#!/usr/bin/env bash
# Shared Type-Size & Padding Audit (uses rustc nightly -Zprint-type-sizes)
#
# Usage:
#   bash scripts/type-size-audit.sh [--workspace <DIR>] <package> [top_n] [--all]
# Example:
#   bash scripts/type-size-audit.sh --workspace . rtcl-vm 30
#   bash scripts/type-size-audit.sh perf-guard 15

set -euo pipefail

WORKSPACE="$(pwd)"
if [[ "${1:-}" == "--workspace" ]]; then
    WORKSPACE="$(cd "$2" && pwd)"
    shift 2
fi

PKG="${1:-}"
if [[ -z "$PKG" ]]; then
    echo "Usage: type-size-audit.sh [--workspace <DIR>] <package> [top_n] [--all]" >&2
    exit 2
fi
TOP_N="${2:-30}"
SHOW_ALL=0
if [[ "${3:-}" == "--all" ]]; then
    SHOW_ALL=1
fi

if ! rustup toolchain list 2>/dev/null | grep -q '^nightly'; then
    echo "type-size-audit: nightly toolchain is not installed; skipping -Zprint-type-sizes." >&2
    echo "Install with: rustup toolchain install nightly" >&2
    exit 0
fi

TARGET_DIR="${TMPDIR:-/tmp}/rust-perf-lint-type-sizes-target"
CARGO_TARGET_DIR="$TARGET_DIR" cargo +nightly clean --manifest-path "$WORKSPACE/Cargo.toml" -p "$PKG" >/dev/null 2>&1 || true

TMP_OUT="$(mktemp)"
trap 'rm -rf "$TMP_OUT"' EXIT

echo "=== Collecting -Zprint-type-sizes for package: $PKG (workspace: $WORKSPACE) ==="
CARGO_TARGET_DIR="$TARGET_DIR" \
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" \
    cargo +nightly rustc --manifest-path "$WORKSPACE/Cargo.toml" -p "$PKG" --lib -- -Zprint-type-sizes >"$TMP_OUT" 2>&1 || {
        echo "type-size-audit: cargo +nightly rustc failed; tail of output:" >&2
        tail -n 30 "$TMP_OUT" >&2
        exit 1
    }

python3 - "$TMP_OUT" "$PKG" "$TOP_N" "$SHOW_ALL" <<'PY'
import re
import sys

path, pkg, top_n, show_all = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]) == 1

type_re = re.compile(r"^print-type-size type: `(.+)`: (\d+) bytes, alignment: (\d+) bytes")
pad_re = re.compile(r"^print-type-size\s+(?:end )?padding: (\d+) bytes")

STD_PREFIXES = (
    "core::",
    "alloc::",
    "std::",
    "hashbrown::",
    "smallvec::",
    "indexmap::",
    "num_bigint::",
    "num_integer::",
    "miniz_oxide::",
    "regex",
    "libc::",
    "<",
    "(",
    "[",
    "&",
    "*",
    "{",
)

types = []
cur = None
in_variant = False
variant_pad = 0
with open(path, "r", errors="replace") as f:
    for line in f:
        m = type_re.match(line)
        if m:
            if cur is not None:
                if in_variant:
                    cur["pad"] = max(cur["pad"], variant_pad)
                types.append(cur)
            cur = {
                "name": m.group(1),
                "size": int(m.group(2)),
                "align": int(m.group(3)),
                "pad": 0,
            }
            in_variant = False
            variant_pad = 0
            continue
        if cur is not None:
            if line.startswith("print-type-size     variant "):
                if in_variant:
                    cur["pad"] = max(cur["pad"], variant_pad)
                in_variant = True
                variant_pad = 0
                continue
            pm = pad_re.match(line)
            if pm:
                p = int(pm.group(1))
                if in_variant:
                    variant_pad += p
                else:
                    cur["pad"] += p
if cur is not None:
    if in_variant:
        cur["pad"] = max(cur["pad"], variant_pad)
    types.append(cur)

seen = {}
for t in types:
    name = t["name"]
    if not show_all and name.startswith(STD_PREFIXES):
        continue
    prev = seen.get(name)
    if prev is None or t["size"] > prev["size"]:
        seen[name] = t

owned = list(seen.values())
scope = "all types" if show_all else "crate-local types"
print(f"\n=== Top {min(top_n, len(owned))} largest {scope} in `{pkg}` ({len(owned)} scanned) ===")
print(f"{'SIZE':>6} {'ALIGN':>6} {'PAD':>6} {'LINES':>6}  TYPE")
for t in sorted(owned, key=lambda x: (-x["size"], x["name"]))[:top_n]:
    lines = (t["size"] + 63) // 64
    print(f"{t['size']:>6} {t['align']:>6} {t['pad']:>6} {lines:>5}L  {t['name']}")

padded = [t for t in owned if t["pad"] > 0]
print(f"\n=== Top {min(top_n, len(padded))} most-padded {scope} in `{pkg}` ===")
print(f"{'PAD':>6} {'SIZE':>6} {'ALIGN':>6}  TYPE")
for t in sorted(padded, key=lambda x: (-x["pad"], -x["size"], x["name"]))[:top_n]:
    print(f"{t['pad']:>6} {t['size']:>6} {t['align']:>6}  {t['name']}")
PY
