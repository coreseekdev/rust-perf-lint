#!/usr/bin/env bash
# scripts/check-upstream.sh — drift check for knowledge inlined from upstream.
#
# docs/PERF-PLAYBOOK.md and docs/PORTING-TO-RUST.md are adapted from
# EL4CTEO/fast-anything (MIT OR Apache-2.0); docs/upstream/fast-anything.toml
# pins the upstream commit they reflect and lists the tracked source files.
# This script answers one question: did any of those files change upstream
# since the pin was taken? If yes, re-read them and refresh the docs.
#
# Checks performed (default):
#   1. LOCAL  — compare the sibling checkout (pin `local_dir`, or
#      $FAST_ANYTHING_DIR) HEAD against the pinned commit; on drift, list
#      which tracked files changed (git diff --name-only PIN..HEAD).
#   2. REMOTE — git ls-remote the upstream repo for the newest v* tag and
#      compare it to the pin (skipped with --offline; network failure is a
#      warning, never a failure).
#
# Usage:
#   bash scripts/check-upstream.sh              # full check (local + remote)
#   bash scripts/check-upstream.sh --offline    # local checkout only
#   bash scripts/check-upstream.sh --bump       # re-pin to the local checkout's
#                                               # HEAD after re-review (updates
#                                               # commit/tag/extracted in the pin)
#
# Exit codes: 0 = in sync, 1 = drift detected (re-review needed),
#             2 = cannot determine (no checkout, offline, ...).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PIN_FILE="$ROOT/docs/upstream/fast-anything.toml"

die() { echo "check-upstream: error: $*" >&2; exit 2; }
note() { echo "check-upstream: $*"; }

[ -f "$PIN_FILE" ] || die "pin file missing: $PIN_FILE"

# --- minimal TOML reading: flat `key = "value"` lines only -------------------
pin_get() { # pin_get <key>
  grep -E "^$1 = " "$PIN_FILE" | head -1 | sed -E 's/^[^"]*"([^"]*)".*/\1/'
}
pin_files() { # tracked_files array members, one per line
  sed -n '/^tracked_files = \[/,/^\]/p' "$PIN_FILE" | sed -nE 's/.*"([^"]+)".*/\1/p' | grep -v '^tracked_files' || true
}

PIN_COMMIT="$(pin_get commit)"
PIN_TAG="$(pin_get tag)"
PIN_DATE="$(pin_get extracted)"
PIN_URL="$(pin_get url)"
PIN_LOCAL="$(pin_get local_dir)"
FA_DIR="${FAST_ANYTHING_DIR:-$ROOT/$PIN_LOCAL}"

[ -n "$PIN_COMMIT" ] || die "no commit in $PIN_FILE"
note "pin: $PIN_TAG @ ${PIN_COMMIT:0:12} (extracted $PIN_DATE)"

OFFLINE=0
BUMP=0
for arg in "$@"; do
  case "$arg" in
    --offline) OFFLINE=1 ;;
    --bump) BUMP=1 ;;
    -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
    *) die "unknown flag: $arg" ;;
  esac
done

# --- --bump: re-pin to the local checkout's HEAD ------------------------------
if [ "$BUMP" = 1 ]; then
  [ -d "$FA_DIR/.git" ] || die "--bump needs the local checkout at $FA_DIR (set FAST_ANYTHING_DIR)"
  NEW_COMMIT="$(git -C "$FA_DIR" rev-parse HEAD)"
  NEW_TAG="$(git -C "$FA_DIR" describe --tags --exact-match 2>/dev/null || git -C "$FA_DIR" describe --tags 2>/dev/null || echo "$PIN_TAG")"
  NEW_DATE="$(date +%F)"
  if [ "$NEW_COMMIT" = "$PIN_COMMIT" ]; then
    note "local checkout is already at the pinned commit; nothing to bump."
    exit 0
  fi
  sed -i -E \
    -e "s|^commit = \"[^\"]*\".*|commit = \"$NEW_COMMIT\"   # $NEW_TAG|" \
    -e "s|^tag = \"[^\"]*\"|tag = \"$NEW_TAG\"|" \
    -e "s|^extracted = \"[^\"]*\"|extracted = \"$NEW_DATE\"|" \
    "$PIN_FILE"
  note "bumped pin: $PIN_TAG -> $NEW_TAG @ ${NEW_COMMIT:0:12} (extracted $NEW_DATE)"
  note "remember: this is only honest if docs/PERF-PLAYBOOK.md and"
  note "docs/PORTING-TO-RUST.md were re-reviewed against the tracked files."
  exit 0
fi

# --- local drift check ---------------------------------------------------------
DRIFT=0
if [ -d "$FA_DIR/.git" ]; then
  HEAD="$(git -C "$FA_DIR" rev-parse HEAD)"
  HEAD_DESC="$(git -C "$FA_DIR" describe --tags 2>/dev/null || echo '(no tag)')"
  if [ "$HEAD" = "$PIN_COMMIT" ]; then
    note "local checkout $FA_DIR: in sync ($HEAD_DESC)."
  else
    note "local checkout $FA_DIR: HEAD is $HEAD_DESC (${HEAD:0:12}), pin is ${PIN_COMMIT:0:12}."
    if git -C "$FA_DIR" cat-file -e "$PIN_COMMIT" 2>/dev/null; then
      CHANGED="$(git -C "$FA_DIR" diff --name-only "$PIN_COMMIT..HEAD" -- $(pin_files | tr '\n' ' ') || true)"
      if [ -n "$CHANGED" ]; then
        note "DRIFT: tracked files changed since the pin:"
        echo "$CHANGED" | sed 's/^/    /'
        DRIFT=1
      else
        note "no tracked file changed between pin and local HEAD (docs likely still accurate)."
      fi
    else
      note "warning: pinned commit not found in local checkout (shallow?); cannot diff."
      DRIFT=1
    fi
  fi
else
  note "warning: no local checkout at $FA_DIR (set FAST_ANYTHING_DIR); skipping local diff."
  [ "$OFFLINE" = 1 ] && die "offline mode needs the local checkout."
fi

# --- remote drift check --------------------------------------------------------
if [ "$OFFLINE" = 0 ]; then
  if REMOTE_TAGS="$(git ls-remote --tags "$PIN_URL" 'refs/tags/v*' 2>/dev/null)"; then
    # prefer peeled (^{}) lines so annotated tags compare by target commit
    LATEST="$(echo "$REMOTE_TAGS" | grep '\^{}' | sed 's|refs/tags/||; s|\^{}||' \
              | sort -t/ -k2 -V | tail -1)"
    [ -z "$LATEST" ] && LATEST="$(echo "$REMOTE_TAGS" | sed 's|refs/tags/||' | sort -V | tail -1)"
    if [ -n "$LATEST" ]; then
      L_COMMIT="$(echo "$LATEST" | awk '{print $1}')"
      L_TAG="$(echo "$LATEST" | awk '{print $2}')"
      if [ "$L_COMMIT" = "$PIN_COMMIT" ]; then
        note "remote: newest tag $L_TAG matches the pin."
      else
        note "REMOTE DRIFT: newest upstream tag is $L_TAG (${L_COMMIT:0:12}); pin is $PIN_TAG (${PIN_COMMIT:0:12})."
        note "  fetch upstream, review the tracked files, refresh the docs, then: bash scripts/check-upstream.sh --bump"
        DRIFT=1
      fi
    else
      note "warning: no v* tags found at $PIN_URL."
    fi
  else
    note "warning: could not reach $PIN_URL (network?); remote check skipped."
  fi
fi

if [ "$DRIFT" = 1 ]; then
  note "result: DRIFT — re-review docs/PERF-PLAYBOOK.md and docs/PORTING-TO-RUST.md."
  exit 1
fi
note "result: in sync."
exit 0
