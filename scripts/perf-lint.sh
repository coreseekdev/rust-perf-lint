#!/usr/bin/env bash
# Shared High-Performance Rust Lint Gate (coreseekdev/rust-perf-lint)
#
# Can be executed either standalone inside this repository (--self-test) or
# from any host Rust workspace that mounts this repository as a git submodule
# (e.g. tools/rust-perf-lint) with a host-level `perf-lint.toml`.
#
# Anti-tamper defaults:
#   - Refuses to run from a dirty or locally-committed-away-from-origin lint
#     tool checkout (a locally weakened tool would silently apply).
#   - `--policy-guard` (default on when the host workspace is a git repo):
#     fails if perf-lint.toml / the ratchet baseline changed vs the merge-base
#     without an explicit `--allow-policy-edit` acknowledgement.
#
# Usage:
#   bash scripts/perf-lint.sh --self-test
#   bash scripts/perf-lint.sh --workspace <HOST_ROOT> [--config <FILE>] \
#        [--mode report|enforce] [--tier strict|relaxed|all] [--baseline <JSON>] [--skip-clippy]
#        [--policy-base <REF>] [--allow-policy-edit] [--allow-tool-bump] [--allow-dirty-tool]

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
POLICY_BASE=""
ALLOW_POLICY_EDIT=0
ALLOW_TOOL_BUMP=0
ALLOW_DIRTY_TOOL=0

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
        --policy-base) POLICY_BASE="$2"; shift 2 ;;
        --allow-policy-edit) ALLOW_POLICY_EDIT=1; shift ;;
        --allow-tool-bump)   ALLOW_TOOL_BUMP=1; shift ;;
        --allow-dirty-tool)  ALLOW_DIRTY_TOOL=1; shift ;;
        -h|--help)
            sed -n '2,25p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2
            ;;
    esac
done

# ---------------------------------------------------------------------------
# Anti-tamper gate
# ---------------------------------------------------------------------------

check_tool_integrity() {
    # Only meaningful when this script runs from a git checkout of the tool
    # (the usual submodule / clone case). Copied-tarball deployments skip it.
    if ! git -C "$LINT_ROOT" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        return 0
    fi

    if [[ -n "$(git -C "$LINT_ROOT" status --porcelain 2>/dev/null)" && $ALLOW_DIRTY_TOOL -eq 0 ]]; then
        echo "[GATE] ERROR: lint tool checkout is DIRTY ($LINT_ROOT)." >&2
        echo "       A locally modified tool would silently weaken the gate." >&2
        echo "       Commit + push to coreseekdev/rust-perf-lint, or pass --allow-dirty-tool (audited)." >&2
        exit 2
    fi

    # Local commits that origin/main has never seen: either an in-flight tool
    # upgrade or a forged lint. Both must be acknowledged explicitly.
    if git -C "$LINT_ROOT" show-ref --verify --quiet refs/remotes/origin/main; then
        if ! git -C "$LINT_ROOT" merge-base --is-ancestor HEAD refs/remotes/origin/main 2>/dev/null; then
            if [[ $ALLOW_TOOL_BUMP -eq 0 ]]; then
                echo "[GATE] ERROR: lint tool HEAD has commits not on origin/main ($LINT_ROOT)." >&2
                echo "       Push to coreseekdev/rust-perf-lint first; or pass --allow-tool-bump (audited)." >&2
                exit 2
            fi
        fi
    fi

    # Optional hard pin in the host config:  [tool]\npin = "<full-or-short sha>"
    local pin_cfg="${CONFIG:-$WORKSPACE/perf-lint.toml}"
    if [[ -f "$pin_cfg" ]]; then
        local pin head
        # `|| true` guards pipefail: grep exits 1 on "no pin line", which is
        # the normal case and must not trip `set -e` under `local pin=...`.
        pin="$(grep -E '^[[:space:]]*pin[[:space:]]*=' "$pin_cfg" 2>/dev/null | head -1 | sed 's/^[^=]*=[[:space:]]*"\{0,1\}//; s/"\{0,1\}[[:space:]]*$//' || true)"
        head="$(git -C "$LINT_ROOT" rev-parse HEAD 2>/dev/null || true)"
        if [[ -n "$pin" && -n "$head" && "$head" != "$pin"* ]]; then
            if [[ $ALLOW_TOOL_BUMP -eq 0 ]]; then
                echo "[GATE] ERROR: lint tool HEAD $head != [tool] pin '$pin' in $pin_cfg." >&2
                echo "       Update the pin together with the submodule bump, or pass --allow-tool-bump (audited)." >&2
                exit 2
            fi
        fi
    fi
}

check_policy_drift() {
    # Fail when the lint policy files changed on this branch vs the merge-base
    # with origin, unless explicitly acknowledged. Re-tiering crates, dropping
    # strict entries, or re-baselining the ratchet are policy changes that
    # deserve review — not silent edits buried in a large diff.
    local base="$POLICY_BASE"
    if [[ -z "$base" ]]; then
        local cand
        for cand in origin/main origin/master; do
            if git -C "$WORKSPACE" rev-parse --verify --quiet "$cand" >/dev/null 2>&1; then
                base="$(git -C "$WORKSPACE" merge-base HEAD "$cand" 2>/dev/null || true)"
                break
            fi
        done
    fi
    [[ -z "$base" ]] && return 0
    git -C "$WORKSPACE" rev-parse --is-inside-work-tree >/dev/null 2>&1 || return 0
    git -C "$WORKSPACE" cat-file -e "$base" -- 2>/dev/null || return 0

    local -a policy_files=()
    [[ -f "$WORKSPACE/perf-lint.toml" ]] && policy_files+=("perf-lint.toml")
    [[ -f "$WORKSPACE/config/workspace-lints.toml" ]] && policy_files+=("config/workspace-lints.toml")
    if [[ -n "$BASELINE" ]]; then
        local rel="$BASELINE"
        if [[ "$BASELINE" = /* && "$BASELINE" == "$WORKSPACE"/* ]]; then
            rel="${BASELINE#"$WORKSPACE"/}"
        fi
        policy_files+=("$rel")
    fi

    local changed=() f
    for f in "${policy_files[@]:-}"; do
        [[ -z "$f" ]] && continue
        # Only edits to policies that already existed at the merge-base count
        # as drift; the first introduction of a policy file is a feature.
        if ! git -C "$WORKSPACE" cat-file -e "$base:$f" 2>/dev/null; then
            continue
        fi
        if git -C "$WORKSPACE" diff --quiet "$base" -- "$f" 2>/dev/null; then
            continue
        fi
        # Ratchet artifacts get the monotone-decrease auto-pass: a change that
        # only pays debt down (pointwise non-increasing counts) is progress,
        # not policy. Anything else (counts raised, new keys with debt) still
        # requires an explicit ack.
        case "$f" in
            perf-lint-baseline.json|perf-lint-suppressions.json)
                local tmpold verdict
                tmpold="$(mktemp)"
                git -C "$WORKSPACE" show "$base:$f" > "$tmpold" 2>/dev/null || { rm -f "$tmpold"; changed+=("$f"); continue; }
                verdict="$(cargo run -q --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}" -- \
                    --policy-decrease "$tmpold" "$WORKSPACE/$f" 2>/dev/null || true)"
                rm -f "$tmpold"
                if grep -q 'POLICY-DECREASE: yes' <<<"$verdict"; then
                    echo "[GATE] note: $f strict monotone decrease auto-passed (${verdict#POLICY-DECREASE: })"
                else
                    echo "[GATE] $f changed without monotone decrease ($verdict)" >&2
                    changed+=("$f")
                fi
                ;;
            *)
                changed+=("$f")
                ;;
        esac
    done
    if [[ ${#changed[@]} -gt 0 && $ALLOW_POLICY_EDIT -eq 0 ]]; then
        echo "[GATE] ERROR: lint policy file(s) changed vs $base: ${changed[*]}" >&2
        echo "       Re-tiering crates or moving the ratchet baseline is a policy change;" >&2
        echo "       pass --allow-policy-edit after review to acknowledge it." >&2
        exit 2
    fi
}

if [[ $SELF_TEST -ne 1 ]]; then
    check_tool_integrity
    check_policy_drift
fi

# ---------------------------------------------------------------------------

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

    echo "=== [SELF-TEST] L2: perf-lint AST linter tests (PERF001..PERF020 + ARCH001..ARCH012 module-graph lints + alias evasion + suppression ratchet + scope check + config + ratchet) ==="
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

# Host-level false-positive rulings (perf-lint.toml [clippy] *_excluded_lints):
# lints removed from the tier's flag list before the gate runs them (e.g.
# suboptimal_flops on a byte-fidelity port, where the suggested FMA rewrite
# changes float results). Exclusions are POLICY — they live in perf-lint.toml,
# which the policy-drift guard above already audits. Fail-open by design: if
# the query fails, NO exclusions are applied, which is the stricter direction.
# An excluded lint is replaced with `-A <lint>` (not just dropped): clippy's
# disallowed_types/methods/macros are AUTO-ENABLED warn-level by their
# clippy.toml config tables regardless of command-line flags, so dropping the
# `-D` pair alone would leave them firing; an explicit allow outranks the
# table-driven enablement. The --self-test legs below keep the RAW lists —
# the tool's own red/green fixtures must not depend on host policy.
filter_flags() { # $1=tier; remaining args = flat lint-flag tokens (flag, lint, flag, lint, ...)
    local tier="$1"; shift
    local excluded
    excluded="$(cargo run -q --manifest-path "$LINT_ROOT/Cargo.toml" -p perf-lint "${OFFLINE_FLAG[@]}" -- \
        --workspace "$WORKSPACE" ${CONFIG:+--config "$CONFIG"} \
        --print-clippy-excluded-lints "$tier" 2>/dev/null || true)"
    local -a ex=()
    [[ -n "$excluded" ]] && mapfile -t ex <<< "$excluded"
    local -a out=()
    local d lint e drop
    while (( $# >= 2 )); do
        d="$1"; lint="$2"; shift 2
        drop=0
        for e in ${ex[@]+"${ex[@]}"}; do
            if [[ -n "$e" && "$lint" == "$e" ]]; then drop=1; break; fi
        done
        if [[ $drop -eq 1 ]]; then
            out+=("-A" "$lint")
        else
            out+=("$d" "$lint")
        fi
    done
    if [[ ${#out[@]} -gt 0 ]]; then
        printf '%s\n' "${out[@]}"
    fi
}
mapfile -t STRICT_FLAGS < <(filter_flags strict ${CLIPPY_STRICT_FLAGS[@]+"${CLIPPY_STRICT_FLAGS[@]}"})
mapfile -t RELAXED_FLAGS < <(filter_flags relaxed ${CLIPPY_RELAXED_FLAGS[@]+"${CLIPPY_RELAXED_FLAGS[@]}"})
# Suppression index (audited registry of perf-lint:expect sites): when the
# host keeps one, every L2 pass cross-checks it — stale entries (violation
# gone, comment lingers) and unindexed new suppressions fail enforce mode.
if [[ -f "$WORKSPACE/perf-lint-suppressions.json" ]]; then
    L2_COMMON+=(--suppressions "$WORKSPACE/perf-lint-suppressions.json")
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
                    cargo clippy --manifest-path "$WORKSPACE/Cargo.toml" -p "$pkg" --lib --no-deps "${OFFLINE_FLAG[@]}" -- "${STRICT_FLAGS[@]}"; then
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
                    cargo clippy --manifest-path "$WORKSPACE/Cargo.toml" -p "$pkg" --lib --no-deps "${OFFLINE_FLAG[@]}" -- "${RELAXED_FLAGS[@]}"; then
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
