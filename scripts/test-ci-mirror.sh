#!/usr/bin/env bash
# Run the `Mirror the PR's real CI run` step of .github/workflows/ci.yml against
# a fake `gh`. The script under test is extracted from the workflow itself, so
# this cannot drift from what CI executes. Needs bash, awk and jq.
set -euo pipefail

cd "$(dirname "$0")/.."
workflow=.github/workflows/ci.yml
step="Mirror the PR's real CI run"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/mur-ci-mirror.XXXXXX")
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
' "$workflow" >"$tmp/mirror.sh"
[ -s "$tmp/mirror.sh" ] || { echo "step '$step' not found in $workflow"; exit 1; }

# Fake `gh api`: canned JSON for the two endpoints the step may read. An
# exported function, so nothing has to be executed out of the temp dir.
gh() {
  case "$2" in
    */actions/workflows/ci.yml/runs\?*)
      printf '{"workflow_runs":[{"id":1,"status":"completed","conclusion":"%s","display_title":"CI","created_at":"2000-01-01T00:00:00Z"}]}\n' "$FAKE_CONCLUSION"
      ;;
    */pulls/7)
      case "$FAKE_PR_HEAD" in
        ERROR) echo "gh: HTTP 502" >&2; return 1 ;;
        MISSING) echo '{}' ;;
        *) printf '{"head":{"sha":"%s"}}\n' "$FAKE_PR_HEAD" ;;
      esac
      ;;
    *) echo "unexpected gh call: $*" >&2; return 2 ;;
  esac
}
export -f gh

failures=0
# check <expected exit> <real run conclusion> <PR's current head> <label>
check() {
  local want=$1 got=0
  FAKE_CONCLUSION=$2 FAKE_PR_HEAD=$3 \
    REPO=o/r HEAD_SHA=aaaa PR_NUMBER=7 CURRENT_RUN_ID=2 \
    EDIT_RUN_NAME='CI (title/body edit)' FIND_TIMEOUT_SECS=0 POLL_SECS=0 \
    bash "$tmp/mirror.sh" >"$tmp/out" 2>&1 || got=$?
  if [ "$got" = "$want" ]; then
    echo "ok   - $4"
  else
    echo "FAIL - $4 (want exit $want, got $got)"
    sed 's/^/       /' "$tmp/out"
    failures=$((failures + 1))
  fi
}

check 0 success   aaaa    "real run succeeded"
check 0 cancelled bbbb    "cancelled and the PR head moved: superseded"
check 1 cancelled aaaa    "cancelled with no new push"
check 1 failure   aaaa    "real failure"
check 1 failure   bbbb    "real failure on a superseded head"
check 1 timed_out bbbb    "timeout on a superseded head"
check 1 cancelled ERROR   "cancelled and the PR lookup fails"
check 1 cancelled MISSING "cancelled and the PR has no head sha"

# The fake run supplies PR_NUMBER and needs no token, so check the wiring too.
require() {
  if grep -qF -- "$1" "$workflow"; then
    echo "ok   - $2"
  else
    echo "FAIL - $2 (missing '$1' in $workflow)"
    failures=$((failures + 1))
  fi
}
require 'PR_NUMBER: ${{ github.event.pull_request.number }}' "step receives the PR number"
require 'pull-requests: read' "CI pass may read the PR"

[ "$failures" = 0 ] || { echo "$failures check(s) failed"; exit 1; }
