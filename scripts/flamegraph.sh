#!/usr/bin/env bash
# scripts/flamegraph.sh — CPU flamegraph harness for any Rust binary.
#
# Ported from rtcl bench/profile.sh (production-proven), generalized: the
# profiled program is any command, not a fixed interpreter.
#
# Three adaptive channels (first available wins):
#   A. perf         — kernel sampling, most accurate. Needs
#                     kernel.perf_event_paranoid <= 2 (often 4:
#                     sudo sysctl -w kernel.perf_event_paranoid=1).
#   B. gdb poor-man's — no perf rights? gdb attaches its own child and
#                     samples backtraces via SIGABRT bursts (legal under
#                     yama ptrace_scope=1). Workload must outlast the
#                     sampling window (use -n to loop the command).
#   C. guidance     — neither available: prints unlock instructions.
#
# Symbols: build with frame pointers / symbols first, e.g.
#   CARGO_PROFILE_RELEASE_STRIP=none cargo build --release
#
# Env knobs (channel A): PERF_CALL_GRAPH=dwarf|fp|lbr (default dwarf —
# without call graphs the collapsed stacks are single-frame and the
# flamegraph is flat; dwarf needs the unstripped binary the script already
# demands), PERF_FREQ (default 997, the audited sampling rate).
#
# Usage:
#   bash scripts/flamegraph.sh [-o outdir] [-d secs] [-n repeats] [-k comm] \
#        -- CMD [ARGS...]
# -d secs bounds the perf-channel sampling window (`timeout` around the
# command; useful for workloads that never terminate on their own).
# Outputs ($OUT, default profile-out/cpu):
#   cpu_flame.svg      flamegraph
#   cpu_collapsed.txt  collapsed stacks (diffable / re-renderable)
#   cpu_perf.data      (channel A) raw perf data for `perf report`
set -euo pipefail

OUT=profile-out/cpu
DURATION=8
REPEATS=1
COMM=""
CMD=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        -o) OUT="$2"; shift 2 ;;
        -d) DURATION="$2"; shift 2 ;;
        -n) REPEATS="$2"; shift 2 ;;
        -k) COMM="$2"; shift 2 ;;
        --) shift; CMD=("$@"); break ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done
if [[ ${#CMD[@]} -eq 0 ]]; then
    echo "usage: $0 [-o outdir] [-d secs] [-n repeats] [-k comm] -- CMD [ARGS...]" >&2
    exit 2
fi
[[ -z "$COMM" ]] && COMM="$(basename "${CMD[0]}")"

BIN="${CMD[0]}"
if command -v file >/dev/null 2>&1 && [[ -f "$BIN" ]]; then
    if ! file "$BIN" 2>/dev/null | grep -q 'not stripped'; then
        echo "flamegraph: $BIN looks stripped — rebuild with symbols first:" >&2
        echo "  CARGO_PROFILE_RELEASE_STRIP=none cargo build --release" >&2
        exit 2
    fi
fi

mkdir -p "$OUT"

# Render collapsed stacks to a flamegraph. Prefers inferno (rust, `cargo
# install inferno --locked`), falls back to vendored perl tools if present,
# else leaves the collapsed file + a hint (collapsed stacks are already
# diffable and machine-readable).
render() {
    local collapsed="$1"
    if command -v inferno-flamegraph >/dev/null 2>&1; then
        inferno-flamegraph --countname samples < "$collapsed" > "$OUT/cpu_flame.svg"
    elif [[ -f "$(dirname "${BASH_SOURCE[0]}")/tools/flamegraph.pl" ]]; then
        perl "$(dirname "${BASH_SOURCE[0]}")/tools/flamegraph.pl" --countname samples \
            < "$collapsed" > "$OUT/cpu_flame.svg"
    else
        echo "flamegraph: collapsed stacks written; install a renderer for svg:" >&2
        echo "  cargo install inferno --locked   # then: inferno-flamegraph < $collapsed > flame.svg" >&2
        return 0
    fi
    echo "flamegraph: $OUT/cpu_flame.svg  $collapsed"
}

# ── A. perf ───────────────────────────────────────────────────────────
if command -v perf >/dev/null 2>&1; then
    CALL_GRAPH="${PERF_CALL_GRAPH:-dwarf}"
    FREQ="${PERF_FREQ:-997}"
    CG=()
    if [[ -n "$CALL_GRAPH" && "$CALL_GRAPH" != "none" ]]; then
        CG=(--call-graph "$CALL_GRAPH")
    fi
    set +e
    timeout "$DURATION" perf record -q -F "$FREQ" -e cycles:u "${CG[@]}" \
        -o "$OUT/cpu_perf.data" -- "${CMD[@]}" >/dev/null 2>&1
    perf_rc=$?
    set -e
    # rc 124 = `timeout` bounded the run: perf already wrote the samples.
    if [[ $perf_rc -eq 0 || $perf_rc -eq 124 ]]; then
        FOLDED=0
        # inferno-collapse-perf consumes `perf script` TEXT (never the raw
        # perf.data — feeding raw data yields "Weird event line" noise).
        if command -v inferno-collapse-perf >/dev/null 2>&1; then
            if perf script -i "$OUT/cpu_perf.data" \
                | inferno-collapse-perf > "$OUT/cpu_collapsed.txt" 2>/dev/null; then
                FOLDED=1
            fi
        fi
        if [[ $FOLDED -eq 0 ]]; then
            if [[ -f "$(dirname "${BASH_SOURCE[0]}")/tools/stackcollapse-perf.pl" ]]; then
                perf script -i "$OUT/cpu_perf.data" \
                    | perl "$(dirname "${BASH_SOURCE[0]}")/tools/stackcollapse-perf.pl" \
                    > "$OUT/cpu_collapsed.txt"
                FOLDED=1
            else
                perf script -i "$OUT/cpu_perf.data" > "$OUT/cpu_perf.script"
                echo "flamegraph: perf script written ($OUT/cpu_perf.script); install inferno to fold" >&2
                exit 0
            fi
        fi
        render "$OUT/cpu_collapsed.txt"
        echo "cpu-profile[perf]: $OUT/cpu_flame.svg  $OUT/cpu_collapsed.txt  $OUT/cpu_perf.data"
        sort -t';' -k2 "$OUT/cpu_collapsed.txt" | head -12 || true
        exit 0
    fi
    echo "flamegraph: perf unavailable (perf_event_paranoid=$(cat /proc/sys/kernel/perf_event_paranoid 2>/dev/null)) — falling back to gdb poor-man's" >&2
fi

# ── B. gdb SIGABRT sampling ──────────────────────────────────────────
# yama ptrace_scope=1 friendly: gdb is the target's parent (launch-time
# sampling is legal). Each round: run → external kill -ABRT → gdb batch
# prints all stacks → N rounds fold into a flamegraph.
if command -v gdb >/dev/null 2>&1; then
    SAMPLES="${PM_SAMPLES:-30}"
    DELAY="${ABRT_DELAY:-1.2}"
    RUNLOG="$OUT/pm_run.log"
    RAW="$OUT/pm_stacks.raw"
    : > "$RAW"
    ok=0
    WRAP=()
    if [[ "$REPEATS" -gt 1 ]]; then
        WRAP=("sh" "-c" "for i in \$(seq $REPEATS); do $(printf '%q ' "${CMD[@]}"); done")
    else
        WRAP=("${CMD[@]}")
    fi
    for _ in $(seq "$SAMPLES"); do
        gdb -batch \
            -ex 'handle SIGABRT stop nopass' \
            -ex 'run' \
            -ex 'thread apply all bt' \
            --args "${WRAP[@]}" > "$RUNLOG" 2>&1 &
        GPID=$!
        TPID=""
        for _ in $(seq 80); do
            TPID=$(ps --ppid "$GPID" -o pid=,comm= 2>/dev/null \
                | awk -v c="$COMM" '$2 == c { print $1; exit }' || true)
            [[ -n "$TPID" ]] && break
            sleep 0.05
        done
        if [[ -n "$TPID" ]]; then
            sleep "$DELAY"
            kill -ABRT "$TPID" 2>/dev/null || true
            sleep 0.4
        fi
        wait "$GPID" 2>/dev/null || true
        if grep -q '^#0' "$RUNLOG" 2>/dev/null; then
            cat "$RUNLOG" >> "$RAW"
            ok=$((ok + 1))
        fi
    done
    if [[ "$ok" -gt 0 ]]; then
        # Fold: #N frame → semicolon chain, one line per sample (target
        # symbols preferred, anonymous/runtime frames skipped).
        perl -e '
            my %t;
            my ($cur, $n) = ("", 0);
            open(my $fh, "<", $ARGV[0]) or die;
            my @lines = <$fh>;
            for my $line (@lines) {
                chomp $line;
                if ($line =~ /^#\d+\s+(?:0x[0-9a-f]+\s+in\s+)?([^\s(]+)/) {
                    my $f = $1;
                    next if $f eq "??" || $f =~ /^__/;
                    $cur = "$f;$cur";
                    $n++;
                } elsif ($n) {
                    $t{$cur}++;
                    ($cur, $n) = ("", 0);
                }
            }
            $t{$cur}++ if $n;
            print "$_ $t{$_}\n" for sort { $t{$b} <=> $t{$a} } keys %t;
        ' "$RAW" > "$OUT/cpu_collapsed.txt"
        render "$OUT/cpu_collapsed.txt"
        echo "cpu-profile[gdb-sigabrt]: $ok/$SAMPLES valid rounds"
        head -8 "$OUT/cpu_collapsed.txt"
        exit 0
    fi
    echo "flamegraph: gdb SIGABRT sampling produced nothing (workload shorter than ABRT_DELAY? tune -n/ABRT_DELAY)" >&2
fi

# ── C. guidance ──────────────────────────────────────────────────────
echo "flamegraph: no sampling channel available. Pick one:" >&2
echo "  sudo sysctl -w kernel.perf_event_paranoid=1   # unlock perf (channel A)" >&2
echo "  sudo apt install gdb                          # or gdb (channel B)" >&2
exit 3
