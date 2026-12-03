#!/usr/bin/env bash
# Shared High-Performance Rust Lint Gate (coreseekdev/rust-perf-lint)
#
# Can be executed either standalone inside this repository (--self-test) or
# from any host Rust workspace that mounts this repository as a git submodule
# (e.g. tools/rust-perf-lint) with a host-level `perf-lint.toml`.
#
# Usage:
#   bash scripts/perf-lint.sh --self-test
#   bash scripts/perf-lint.sh --workspace <HOST_ROOT> [--config <FILE>] \
#        [--mode report|enforce] [--tier strict|relaxed|all] [--baseline <JSON>] [--skip-clippy]

set -euo pipefail

LINT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORKSPACE="$(pwd)"
CONFIG=""
MODE="report"
TIER="strict"
BASELINE=""
SELF_TEST=0
SKIP_CLIPPY=0
OFFLINE_FLAG=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --self-test)   SELF_TEST=1; shift ;;
        --workspace)   WORKSPACE="$(cd "$2" && pwd)"; shift 2 ;;
        --config)      CONFIG="$2"; shift 2 ;;
        --mode)        MODE="$2"; shift 2 ;;
        --tier)        TIER="$2"; shift 2 ;;
        --baseline)    BASELINE="$2"; shift 2 ;;
        --skip-clippy) SKIP_CLIPPY=1; shift ;;
        --offline)     OFFLINE_FLAG=(--offline); shift ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
done

CLIPPY_STRICT_FLAGS=(
    -D clippy::perf
    -D clippy::disallowed_types
    -D clippy::disallowed_methods
    -D clippy::disallowed_macros
    -D clippy::rc_buffer
    -D clippy::rc_mutex
    -D clippy::vec_box
    -D clippy::linkedlist
    -D clippy::large_types_passed_by_value
    -D clippy::large_stack_arrays
    -D clippy::large_include_file
    -D clippy::result_large_err
    -D clippy::ptr_arg
    -D clippy::cloned_instead_of_copied
    -D clippy::implicit_clone
    -D clippy::redundant_clone
    -D clippy::assigning_clones
    -D clippy::cloned_ref_to_slice_refs
    -D clippy::needless_collect
    -D clippy::format_push_string
    -D clippy::string_add
    -D clippy::string_add_assign
    -D clippy::inefficient_to_string
    -D clippy::manual_string_new
    -D clippy::trivially_copy_pass_by_ref
    -D clippy::needless_pass_by_value
    -D clippy::unnecessary_box_returns
    -D clippy::collection_is_never_read
    -D clippy::zero_sized_map_values
    -D clippy::mutex_atomic
    -D clippy::mutex_integer
    -D clippy::significant_drop_tightening
    -D clippy::suboptimal_flops
    -D clippy::allow_attributes
    -D clippy::allow_attributes_without_reason
)

CLIPPY_RELAXED_FLAGS=(
    -D clippy::perf
    -D clippy::disallowed_types
    -D clippy::disallowed_methods
    -D clippy::disallowed_macros
    -D clippy::rc_buffer
    -D clippy::rc_mutex
    -D clippy::vec_box
    -D clippy::linkedlist
    -D clippy::format_push_string
    -D clippy::redundant_clone
    -D clippy::zero_sized_map_values
)

run_clippy_negative_fixture() {
    local tmpd
    tmpd="$(mktemp -d)"
    trap 'rm -rf "$tmpd"' RETURN

    mkdir -p "$tmpd/src"
    cat > "$tmpd/Cargo.toml" <<'EOF'
[package]
name = "clippy_neg_fixture"
version = "0.1.0"
edition = "2021"
EOF
    cat > "$tmpd/src/lib.rs" <<'EOF'
use std::rc::Rc;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, LinkedList};
use std::io::BufRead;

pub enum HugeEnum {
    Small(u8),
    Huge([u64; 32]),
}

pub fn bad_rc_str(s: &str) -> Rc<str> { Rc::from(s) }
pub fn bad_refcell() -> RefCell<u32> { RefCell::new(0) }
pub fn bad_hashmap() -> HashMap<u32, u32> { HashMap::new() }
pub fn bad_linkedlist() -> LinkedList<u32> { LinkedList::new() }
pub fn bad_leak(v: Vec<u8>) -> &'static [u8] { v.leak() }
pub fn bad_box_local(b: Box<u64>) -> u64 { *b }
pub fn bad_box_collection(v: Box<Vec<u32>>) -> usize { v.len() }
pub fn bad_vec_box(v: Vec<Box<u64>>) -> usize { v.len() }
pub fn bad_format_push(s: &mut String, x: u32) { s.push_str(&format!("v={x}")); }
pub fn bad_triv_copy(x: &u32) -> u32 { *x }
pub fn bad_pass_by_val(s: String) -> usize { s.len() }
pub fn bad_redundant_clone(s: String) -> String { let t = s.clone(); t }
pub fn bad_bufread_lines<R: BufRead>(r: R) -> usize { r.lines().count() }
pub fn bad_dbg(x: u32) -> u32 { dbg!(x) }
pub fn bad_zero_map() -> BTreeMap<u32, ()> { BTreeMap::new() }
pub struct BigErr([u8; 96]);
pub fn bad_large_err() -> Result<u32, BigErr> { Ok(1) }
pub fn bad_assign_clone(a: &mut String, b: &str) { *a = b.to_owned(); }
pub fn bad_string_add(s: String) -> String { s + "x" }
#[allow(clippy::disallowed_types)]
pub fn bad_allow_bypass() -> Rc<u32> { Rc::new(1) }
EOF

    local out
    set +e
    out="$(CLIPPY_CONF_DIR="$LINT_ROOT/config/strict" \
        cargo clippy --manifest-path "$tmpd/Cargo.toml" "${OFFLINE_FLAG[@]}" -- "${CLIPPY_STRICT_FLAGS[@]}" 2>&1)"
    local rc=$?
    set -e

    if [[ $rc -eq 0 ]]; then
        echo "[FAIL] L1 Clippy negative fixture unexpectedly succeeded!" >&2
        exit 1
    fi

    local expected=(
        "alloc::rc::Rc"
        "perf_guard::StringArena"
        "core::cell::RefCell"
        "std::collections::HashMap"
        "std::collections::LinkedList"
        "alloc::vec::Vec::leak"
        "large size difference between variants"
        "local variable"
        "box_collection"
        "vec_box"
        "format_push_string"
        "trivially_copy_pass_by_ref"
        "needless_pass_by_value"
        "redundant_clone"
        "std::io::BufRead::lines"
        "std::dbg"
        "zero_sized_map_values"
        "result_large_err"
        "assigning_clones"
        "string_add"
        "allow_attributes"
    )
    for needle in "${expected[@]}"; do
        if ! grep -qi "$needle" <<<"$out"; then
            echo "[FAIL] L1 Clippy negative fixture did not emit expected diagnostic: $needle" >&2
            echo "$out" >&2
            exit 1
        fi
    done
    echo "[PASS] L1 Clippy negative fixture rejected all 20 anti-pattern classes (with perf_guard::StringArena hint)"
}

if [[ $SELF_TEST -eq 1 ]]; then
    echo "=== [SELF-TEST] L3: perf-guard unit & compile_fail layout tests ==="
    cargo test --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-guard "${OFFLINE_FLAG[@]}"

    echo "=== [SELF-TEST] L1 (positive): strict Clippy on perf-guard ==="
    CLIPPY_CONF_DIR="$LINT_ROOT/config/strict" \
        cargo clippy --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-guard --all-targets "${OFFLINE_FLAG[@]}" -- "${CLIPPY_STRICT_FLAGS[@]}"

    echo "=== [SELF-TEST] L1 (negative): strict Clippy rejects synthetic anti-patterns ==="
    run_clippy_negative_fixture

    echo "=== [SELF-TEST] L2: perf-lint AST linter tests (PERF001..PERF018 + config + ratchet) ==="
    cargo test --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}"

    echo "=== [SELF-TEST] ALL PASSED ==="
    exit 0
fi

FAIL=0

echo "=== [L3] Compile-time layout & Arena self-check (perf-guard) ==="
cargo test --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-guard "${OFFLINE_FLAG[@]}"

L2_COMMON=(--workspace "$WORKSPACE")
if [[ -n "$CONFIG" ]]; then
    L2_COMMON+=(--config "$CONFIG")
fi

echo "=== [L2] AST Performance Lint (perf-lint --tier $TIER --mode $MODE) ==="
L2_ARGS=("${L2_COMMON[@]}" --tier "$TIER" --mode "$MODE")
if [[ -n "$BASELINE" ]]; then
    L2_ARGS+=(--baseline "$BASELINE")
fi
if ! cargo run -q --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}" -- "${L2_ARGS[@]}"; then
    FAIL=1
fi

if [[ $SKIP_CLIPPY -eq 0 ]]; then
    if [[ "$TIER" == "strict" || "$TIER" == "all" ]]; then
        mapfile -t STRICT_PKGS < <(cargo run -q --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}" -- "${L2_COMMON[@]}" --print-clippy-packages strict)
        if [[ ${#STRICT_PKGS[@]} -gt 0 ]]; then
            echo "=== [L1] Clippy Strict Tier ==="
            for pkg in "${STRICT_PKGS[@]}"; do
                [[ -z "$pkg" ]] && continue
                echo "--- clippy (strict): $pkg ---"
                if ! CLIPPY_CONF_DIR="$LINT_ROOT/config/strict" \
                    cargo clippy --manifest-path "$WORKSPACE/Cargo.toml" -p "$pkg" --lib --no-deps "${OFFLINE_FLAG[@]}" -- "${CLIPPY_STRICT_FLAGS[@]}"; then
                    if [[ "$MODE" == "enforce" ]]; then
                        FAIL=1
                    fi
                fi
            done
        fi
    fi
    if [[ "$TIER" == "relaxed" || "$TIER" == "all" ]]; then
        mapfile -t RELAXED_PKGS < <(cargo run -q --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}" -- "${L2_COMMON[@]}" --print-clippy-packages relaxed)
        if [[ ${#RELAXED_PKGS[@]} -gt 0 ]]; then
            echo "=== [L1] Clippy Relaxed Tier ==="
            for pkg in "${RELAXED_PKGS[@]}"; do
                [[ -z "$pkg" ]] && continue
                echo "--- clippy (relaxed): $pkg ---"
                if ! CLIPPY_CONF_DIR="$LINT_ROOT/config/relaxed" \
                    cargo clippy --manifest-path "$WORKSPACE/Cargo.toml" -p "$pkg" --lib --no-deps "${OFFLINE_FLAG[@]}" -- "${CLIPPY_RELAXED_FLAGS[@]}"; then
                    if [[ "$MODE" == "enforce" ]]; then
                        FAIL=1
                    fi
                fi
            done
        fi
    fi
fi

if [[ $FAIL -ne 0 && "$MODE" == "enforce" ]]; then
    echo "=== perf-lint: FAILED (enforce mode) ===" >&2
    exit 1
fi
echo "=== perf-lint: DONE (mode=$MODE, tier=$TIER) ==="
