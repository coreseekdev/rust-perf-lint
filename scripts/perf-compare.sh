#!/usr/bin/env bash
# scripts/perf-compare.sh — generic interleaved A/B wall-time comparison.
#
# Ported from graphviz-rs's cross-validate/perf_harness.sh (the audited T9
# protocol that took the port from ratio 1.75 to 0.74 against the C
# reference), generalized: the two sides are arbitrary command templates
# with a `{file}` placeholder, not fixed binaries.
#
# Protocol (why it looks like this — see docs/PROFILING.md §5):
#   * per file: 1 untimed warmup per side, then ROUNDS timed rounds
#     INTERLEAVED a/b. Interleaving cancels thermal/frequency drift
#     (powersave governors showed ~40% single-file run-to-run spread);
#     MIN is the statistic, MEDIAN reported alongside.
#   * CPU pinning via taskset is strongly recommended (-c CORES, e.g. 2,3)
#     so both sides run on the same fixed core set. Default: no pinning
#     (portable); the section header records the choice either way.
#   * machine header (CPU model, cores, governor, kernel, date) lands in
#     the MD so every baseline section is self-describing.
#   * output: append-only COMPARE.tsv + COMPARE.md under OUTDIR — one
#     dated section per run, history is part of the deliverable. The
#     optional --ceiling check fails the run when the TOTAL a/b ratio
#     exceeds the bar (the graphviz-rs ≤2× gate shape).
#
# Usage:
#   bash scripts/perf-compare.sh -a 'CMD_A {file}' -b 'CMD_B {file}' \
#        --files FILE [FILE...] [-r ROUNDS] [-c CORES] [-o OUTDIR] \
#        [-t TITLE] [--ceiling MAX_RATIO]
#
# Example (port vs C reference, the graphviz-rs gate shape):
#   bash scripts/perf-compare.sh \
#     -a 'target/perf/dot -Tsvg -o /dev/null {file}' \
#     -b 'cross-validate/ref-root/bin/dot -Tsvg -o /dev/null {file}' \
#     --files cross-validate/corpus-perf/perf-*.gv \
#     -r 5 -c 2,3 --ceiling 2.0
#
# Template limits: `{file}` is replaced literally and the result is split
# on whitespace (no shell quoting inside templates — keep file paths free
# of spaces or pre-staging symlinks).
set -euo pipefail

CMD_A=""; CMD_B=""; ROUNDS=5; CORES=""; OUT="profile-out/compare"; TITLE="compare"; CEILING=""
FILES=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        -a) CMD_A="$2"; shift 2 ;;
        -b) CMD_B="$2"; shift 2 ;;
        -r) ROUNDS="$2"; shift 2 ;;
        -c) CORES="$2"; shift 2 ;;
        -o) OUT="$2"; shift 2 ;;
        -t) TITLE="$2"; shift 2 ;;
        --ceiling) CEILING="$2"; shift 2 ;;
        --files)
            shift
            while [[ $# -gt 0 && "$1" != -* ]]; do FILES+=("$1"); shift; done
            ;;
        -h|--help) sed -n '2,40p' "$0"; exit 0 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done
[[ -n "$CMD_A" && -n "$CMD_B" && ${#FILES[@]} -gt 0 ]] || {
    echo "usage: $0 -a 'CMD {file}' -b 'CMD {file}' --files FILE... [-r rounds] [-c cores] [-o outdir] [-t title] [--ceiling x]" >&2
    exit 2
}
for f in "${FILES[@]}"; do
    [[ -f "$f" ]] || { echo "ERROR: file not found: $f" >&2; exit 1; }
done
# Pre-flight: both templates' first word (the binary) must be runnable, so a
# missing side fails loudly BEFORE any timing instead of mid-run under set -e.
for side in A B; do
    tpl_var="CMD_$side"
    tpl="${!tpl_var}"
    bin="${tpl%% *}"
    if ! command -v "$bin" >/dev/null 2>&1 && [[ ! -x "$bin" ]]; then
        echo "ERROR: side $side binary not runnable: $bin" >&2
        exit 1
    fi
done
command -v taskset >/dev/null 2>&1 || [[ -z "$CORES" ]] || {
    echo "ERROR: -c $CORES given but taskset not found" >&2; exit 1;
}

# run one timed round of a template against a file -> milliseconds (3 dp)
run_ms() { # $1=template $2=file
    local tpl="$1" f="$2" t0 t1 expanded argv rc
    expanded="${tpl//\{file\}/$f}"
    read -ra argv <<< "$expanded"
    t0=$(date +%s.%N)
    if [[ -n "$CORES" ]]; then
        taskset -c "$CORES" "${argv[@]}" > /dev/null 2> "$OUT/run.err" && rc=0 || rc=$?
    else
        "${argv[@]}" > /dev/null 2> "$OUT/run.err" && rc=0 || rc=$?
    fi
    t1=$(date +%s.%N)
    if [[ $rc -ne 0 ]]; then
        echo "ERROR: workload failed (rc=$rc): $expanded" >&2
        tail -n 5 "$OUT/run.err" >&2 || true
        exit 1
    fi
    awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.3f", (b-a)*1000}'
}

min_of() { local m="$1" x; shift; for x in "$@"; do [[ "$(awk -v a="$x" -v b="$m" 'BEGIN{print (a<b)?1:0}')" = "1" ]] && m="$x"; done; printf '%s' "$m"; }
median_of() { printf '%s\n' "$@" | sort -g | awk '{a[NR]=$1} END{print a[int((NR+1)/2)]}'; }

mkdir -p "$OUT"
TSV="$OUT/COMPARE.tsv"
MD="$OUT/COMPARE.md"
STAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
CPU_MODEL="$(lscpu 2>/dev/null | awk -F': *' '/Model name/{print $2; exit}' || echo unknown)"
CPU_N="$(nproc 2>/dev/null || echo '?')"
GOV="$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo unknown)"
KERNEL="$(uname -r)"
PIN_DESC="${CORES:-none}"

echo "=== perf-compare: $TITLE (rounds=$ROUNDS, taskset=$PIN_DESC, min of interleaved)"
SUM_A=0; SUM_B=0
ROWS=()
for f in "${FILES[@]}"; do
    base="$(basename "$f")"
    # warmups — one per side, untimed
    run_ms "$CMD_A" "$f" > /dev/null
    run_ms "$CMD_B" "$f" > /dev/null
    A=(); B=()
    for ((i = 1; i <= ROUNDS; i++)); do
        A+=("$(run_ms "$CMD_A" "$f")")
        B+=("$(run_ms "$CMD_B" "$f")")
    done
    amin="$(min_of "${A[@]}")"; amed="$(median_of "${A[@]}")"
    bmin="$(min_of "${B[@]}")"; bmed="$(median_of "${B[@]}")"
    ratio="$(awk -v a="$amin" -v b="$bmin" 'BEGIN{printf "%.2f", a/b}')"
    SUM_A="$(awk -v s="$SUM_A" -v x="$amin" 'BEGIN{printf "%.3f", s+x}')"
    SUM_B="$(awk -v s="$SUM_B" -v x="$bmin" 'BEGIN{printf "%.3f", s+x}')"
    ROWS+=("$(printf '%s\t%s\t%s\t%s' "$base" "$amin" "$bmin" "$ratio")")
    printf '  %-28s a %9s ms (med %9s)  b %9s ms (med %9s)  a/b %5s\n' \
        "$base" "$amin" "$amed" "$bmin" "$bmed" "$ratio"
done
TOT_RATIO="$(awk -v a="$SUM_A" -v b="$SUM_B" 'BEGIN{printf "%.2f", a/b}')"
printf '  %-28s a %9s ms             b %9s ms             a/b %5s\n' "TOTAL" "$SUM_A" "$SUM_B" "$TOT_RATIO"

if [[ -n "$CEILING" ]]; then
    if [[ "$(awk -v r="$TOT_RATIO" -v c="$CEILING" 'BEGIN{print (r<=c)?1:0}')" != "1" ]]; then
        echo "ERROR: TOTAL a/b ratio $TOT_RATIO exceeds the ceiling $CEILING" >&2
        exit 1
    fi
fi

# ---------------------------------------------------- COMPARE.tsv (append-only)
if [[ ! -f "$TSV" ]]; then
    printf '# perf-compare baseline — scripts/perf-compare.sh (append-only; one dated section per run)\n' > "$TSV"
fi
{
    printf '\n# ==== RUN %s  title=%s  rounds=%s  taskset=%s ====\n' "$STAMP" "$TITLE" "$ROUNDS" "$PIN_DESC"
    printf 'file\ta_ms\tb_ms\tratio_a\n'
    for r in "${ROWS[@]}"; do printf '%s\n' "$r"; done
    printf 'TOTAL\t%s\t%s\t%s\n' "$SUM_A" "$SUM_B" "$TOT_RATIO"
} >> "$TSV"

# ---------------------------------------------------- COMPARE.md (append-only)
if [[ ! -f "$MD" ]]; then
    printf '# perf-compare — history, newest section last\n\n' > "$MD"
fi
{
    printf '\n---\n\n## Run %s (%s)\n\n' "$STAMP" "$TITLE"
    printf '| item | value |\n|---|---|\n'
    printf '| title | %s |\n' "$TITLE"
    printf '| CPU | %s |\n' "$CPU_MODEL"
    printf '| cores | %s |\n' "$CPU_N"
    printf '| governor | %s (min-of-%s interleaved is the mitigation) |\n' "$GOV" "$ROUNDS"
    printf '| kernel | %s |\n' "$KERNEL"
    printf '| taskset | %s |\n' "$PIN_DESC"
    printf '| rounds | %s |\n' "$ROUNDS"
    printf '| date | %s |\n' "$STAMP"
    printf '\n| file | a_ms (min) | b_ms (min) | a/b |\n|---|---|---|---|\n'
    for r in "${ROWS[@]}"; do printf '| %s |\n' "$(printf '%s' "$r" | tr '\t' '|')"; done
    printf '| **TOTAL** | **%s** | **%s** | **%s** |\n' "$SUM_A" "$SUM_B" "$TOT_RATIO"
} >> "$MD"

echo "=== perf-compare: wrote $TSV and $MD (appended run $STAMP)"
