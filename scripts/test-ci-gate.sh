#!/usr/bin/env bash
# Run the `Fail on any job the API reports as failed` step of
# .github/workflows/ci.yml against a fake `gh`. The script under test is
# extracted from the workflow itself, so this cannot drift from what CI
# executes. Needs bash, awk and jq.
set -euo pipefail

cd "$(dirname "$0")/.."
workflow=.github/workflows/ci.yml
step="Fail on any job the API reports as failed"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/mur-ci-gate.XXXXXX")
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
' "$workflow" >"$tmp/gate.sh"
[ -s "$tmp/gate.sh" ] || { echo "step '$step' not found in $workflow"; exit 1; }

# Fake `gh api`: the Nth call answers with the Nth line of $FAKE_REPLIES, and
# the last line repeats. An exported function, so nothing has to be executed
# out of the temp dir.
gh() {
  case "$2" in
    repos/o/r/actions/runs/2/jobs\?*filter=latest*) ;;
    *) echo "unexpected gh call: $*" >&2; return 2 ;;
  esac
  echo x >>"$FAKE_CALLS"
  local n total reply
  n=$(grep -c x "$FAKE_CALLS")
  total=$(grep -c '' "$FAKE_REPLIES")
  [ "$n" -le "$total" ] || n=$total
  reply=$(sed -n "${n}p" "$FAKE_REPLIES")
  if [ "$reply" = ERROR ]; then echo "gh: HTTP 502" >&2; return 1; fi
  printf '%s\n' "$reply"
}
export -f gh

# jobs <name=status/conclusion>... : one API reply. `CI pass` itself is always
# in the list and still running, as it is when the step runs.
jobs() {
  printf '%s\n' "CI pass=in_progress/" "$@" | jq -Rnc '
    [inputs | capture("^(?<name>.*)=(?<status>[^/]*)/(?<c>.*)$")
      | {name, status, conclusion: (if .c == "" then null else .c end)}]
    | {total_count: length, jobs: .}'
}

failures=0
# check <expected exit> <timeout secs> <label> <reply>...
check() {
  local want=$1 timeout=$2 label=$3 got=0
  shift 3
  printf '%s\n' "$@" >"$tmp/replies"
  : >"$tmp/calls"
  FAKE_REPLIES="$tmp/replies" FAKE_CALLS="$tmp/calls" \
    REPO=o/r RUN_ID=2 SELF_NAME='CI pass' \
    IGNORED_NAME='Prune superseded Rust caches' \
    SETTLE_TIMEOUT_SECS=$timeout POLL_SECS=0 \
    bash "$tmp/gate.sh" >"$tmp/out" 2>&1 || got=$?
  if [ "$got" = "$want" ]; then
    echo "ok   - $label"
  else
    echo "FAIL - $label (want exit $want, got $got)"
    sed 's/^/       /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

ok='Clippy=completed/success'
win='Test (windows-latest)'
prune='Prune superseded Rust caches'

check 0 0 "every job succeeded" "$(jobs "$ok" "$win=completed/success")"
check 0 0 "a skipped job is fine" "$(jobs "$ok" "$win=completed/skipped")"
check 1 0 "a job failed (the #3429 case)" "$(jobs "$ok" "$win=completed/failure")"
grep -qF "$win" "$tmp/out" || { echo "FAIL - the failed job is named"; failures=$((failures + 1)); }
check 1 0 "a job was cancelled" "$(jobs "$ok" "$win=completed/cancelled")"
check 1 0 "a job timed out" "$(jobs "$ok" "$win=completed/timed_out")"
check 0 0 "a failed cache prune does not count" "$(jobs "$ok" "$prune=completed/failure")"
check 0 0 "a running cache prune is not waited for" "$(jobs "$ok" "$prune=in_progress/")"
check 1 0 "a job never settles" "$(jobs "$ok" "$win=in_progress/")"
check 0 60 "a job settles as success" "$(jobs "$ok" "$win=in_progress/")" "$(jobs "$ok" "$win=completed/success")"
check 1 60 "a job settles as failure" "$(jobs "$ok" "$win=in_progress/")" "$(jobs "$ok" "$win=completed/failure")"
check 1 0 "the lookup keeps failing" ERROR
check 0 60 "the lookup recovers" ERROR "$(jobs "$ok")"
check 1 0 "the list holds no other job" "$(jobs)"
check 1 0 "the list is cut short" "$(jobs "$ok" | jq -c '.total_count = 101')"
check 1 0 "the reply is not a job list" '{}'

# The fake run supplies the names, so check them against the workflow too.
require() {
  if grep -qF -- "$1" "$workflow"; then
    echo "ok   - $2"
  else
    echo "FAIL - $2 (missing '$1' in $workflow)"
    failures=$((failures + 1))
  fi
}
require "    name: CI pass" "the gate's own job name"
require "SELF_NAME: 'CI pass'" "the gate skips itself by that name"
require "    name: $prune" "the prune job's name"
require "IGNORED_NAME: '$prune'" "the gate skips the prune job by that name"
require 'actions: read' "CI pass may read the run's jobs"

[ "$failures" = 0 ] || { echo "$failures check(s) failed"; exit 1; }
