#!/usr/bin/env bash
# Run the `Re-run stale edit runs for this commit` step of
# .github/workflows/ci-edit-rerun.yml against a fake `gh`. The script under test
# is extracted from the workflow itself, so this cannot drift from what CI
# executes. Needs bash, awk and jq.
set -euo pipefail

cd "$(dirname "$0")/.."
workflow=.github/workflows/ci-edit-rerun.yml
step="Re-run stale edit runs for this commit"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/mur-ci-edit-rerun.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

# The step's `run: |` block, with its YAML indentation removed.
awk -v name="- name: $step" '
  index($0, name) { in_step = 1; next }
  in_step && !in_run && $1 == "run:" { in_run = 1; next }
  in_run {
    if ($0 ~ /^[[:space:]]*$/) { print ""; next }
    match($0, /^ */)
    if (!indent) indent = RLENGTH
    if (RLENGTH < indent) exit
    print substr($0, indent + 1)
  }
' "$workflow" >"$tmp/rerun.sh"
[ -s "$tmp/rerun.sh" ] || { echo "step '$step' not found in $workflow"; exit 1; }

# Fake `gh api`: serves $FAKE_RUNS, records which runs get re-run, and refuses
# to re-run $REFUSE_ID.
gh() {
  case "$*" in
    *"/actions/workflows/ci.yml/runs?"*) printf '%s\n' "$FAKE_RUNS" ;;
    "api -X POST "*/rerun-failed-jobs)
      local path=${4%/rerun-failed-jobs}
      echo "${path##*/}" >>"$RERUN_LOG"
      [ "${path##*/}" != "${REFUSE_ID:-}" ] || { echo "gh: HTTP 403" >&2; return 1; }
      ;;
    *) echo "unexpected gh call: $*" >&2; return 2 ;;
  esac
}
export -f gh

edit_name='CI (title/body edit)'
failures=0

# run <id> <status> <conclusion> [display title]
run() {
  jq -nc --argjson id "$1" --arg status "$2" --arg conclusion "$3" --arg title "${4:-$edit_name}" \
    '{id: $id, status: $status, display_title: $title,
      conclusion: (if $conclusion == "none" then null else $conclusion end),
      created_at: "2000-01-01T00:00:0\($id)Z"}'
}

# check <expected re-run ids, in order> <label> <run>...
# WANT_EXIT is the expected exit code, 0 by default.
check() {
  local want=$1 label=$2 code=0 got
  shift 2
  : >"$tmp/log"
  REFUSE_ID=${REFUSE_ID:-} FAKE_RUNS=$(printf '%s\n' "$@" | jq -sc '{workflow_runs: .}') RERUN_LOG="$tmp/log" \
    REPO=o/r HEAD_SHA=aaaa REAL_RUN_ID=9 EDIT_RUN_NAME="$edit_name" \
    bash "$tmp/rerun.sh" >"$tmp/out" 2>&1 || code=$?
  got=$(paste -sd' ' "$tmp/log")
  if [ "$code" = "${WANT_EXIT:-0}" ] && [ "$got" = "$want" ]; then
    echo "ok   - $label"
  else
    echo "FAIL - $label (want '$want', got '$got', exit $code)"
    sed 's/^/       /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

check "1"   "failed edit run"                "$(run 1 completed failure)"
check "1"   "cancelled edit run"             "$(run 1 completed cancelled)"
check "1"   "timed-out edit run"             "$(run 1 completed timed_out)"
check ""    "successful edit run"            "$(run 1 completed success)"
check ""    "edit run still in progress"     "$(run 1 in_progress none)"
check ""    "cancelled real run"             "$(run 1 completed cancelled CI)"
check "1 2" "newest edit run is re-run last" "$(run 2 completed cancelled)" "$(run 1 completed failure)"
REFUSE_ID=1 WANT_EXIT=1 \
  check "1 2" "a refused re-run does not stop the next" "$(run 1 completed cancelled)" "$(run 2 completed cancelled)"

[ "$failures" = 0 ] || { echo "$failures check(s) failed"; exit 1; }
