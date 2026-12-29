# Browser automation — repeatable browser task

Fixed workflow for a routine, repeatable browser task (not a test): check
`browser status`, record with `--mode automation`, **always dry-run the
action plan for a human before the first real run**, then execute. Automation
carries no assertions — a failed step is retried up to twice and then
reported, never silently treated as a pass.

## Consumes

- **auth mode** (`references/auth.md`) — for the login profile, when the
  target site needs one.
- Task 2's domain allowlist (`mur_browser::guard::check`) — enforced by
  `mur browser replay` on every navigation; this mode never tries to route
  around it.
- `mur browser replay --dry-run` (Task 4) — checks the run against the
  profile allowlist without launching a browser, so the plan can be reviewed
  before anything executes.

## The fixed workflow

1. `mur browser status` — read the `profiles:` and `runs:` lines.
2. If the target site needs a profile and it is missing or unhealthy, stop
   and hand off to **auth mode**. Do not attempt login yourself.
3. Record:
   ```
   mur browser record --run <name> --mode automation --profile <site>
   ```
4. **Before the first real run, always dry-run it:**
   ```
   mur browser replay <name> --dry-run
   ```
   This checks every navigation against the profile's domain allowlist
   without launching a browser. Show the resulting action plan to the human
   and wait for their go-ahead — do not chain straight into a real run.
5. Only after that sign-off, run it for real:
   ```
   mur browser replay <name>
   ```

## Recordings that cannot be replayed

`mur browser replay` refuses a run, also with `--dry-run`, when:

- **An action is missing.** If the recorder answers an action with "This
  recording is now incomplete and cannot be replayed", the action worked but
  is not in the steps, and the run lists it under `missing:`. Do not repeat
  the action. Record the run again; use a target that is unique on the page
  without counting (`.nth(1)`, `:nth-child(3)`). A recording has no step for
  a drag, a file upload, going back, switching tabs, a dialog, a double or
  right click, selecting several options, or `browser_type` with `slowly`, so
  a flow that needs one cannot be replayed. Use `browser_navigate` instead of going back.
- **An action failed halfway.** A click can place an order and then time out
  because the page hangs, and a drag or a script can fail after it changed the
  page. The run is then marked incomplete too. Look at the page before you try
  again: the action may have worked. A wrong target or a disabled button does
  not mark the run; an address that cannot be opened does, because a server may
  have got the request and redirected to it.
- **It contains a password.** Passwords are never written down. Log in once
  through **auth mode** and record with that `--profile`.

`browser_fill_form` is refused while recording and fills in nothing. Fill the
fields one at a time with `browser_type`, `browser_click` and
`browser_select_option`.

If `actions.yaml` cannot be written, the recorder says so and moves the older
file to `actions.yaml.stale`, so there is nothing to replay until a later
action is saved.

A note without "cannot be replayed" keeps the run usable. After
`browser_evaluate` it means replay will not run that script: use it to read
the page, not to change it.

## Mode is always `automation`

`--mode automation` is what this mode is for — it skips the healed-step
budget check (`ReplayReport::budget_exceeded`, D4) that `mode: test` enforces,
because there is no fixed assertion set to hold a budget against. Never pass
`--mode test` from this mode; that mode belongs to **testing**.

## Parallel runs and `storageState`

When running more than one automation worker against the same profile:

- The saved `storageState` (the encrypted profile under
  `mur browser auth`) is loaded **read-only** by every worker. Nothing this
  mode does may write back to the profile's state file.
- Each worker gets its **own browser context** — never share a live browser
  context across workers, even against the same profile.
- Cookie or storage changes that happen during a run are runtime-only and are
  **never** written back to the saved profile. If the site rotates a session
  token mid-run, that is expected churn, not something to persist.

## No assertions, bounded retries

Automation mode has no pass/fail assertions the way testing mode does. A
step either completes or it does not:

- On a step failure, retry the run up to **2 times total**.
- After 2 retries, stop and report the failure with whatever detail
  `mur browser replay` printed (which step, what error). Do not guess at a
  fix and do not re-record.
- Never decide on your own that a run "should count as" successful because
  it looked close. There is no verdict to lean on here — report exactly what
  happened.

## Never list

- **Never** perform an irreversible action — payment, deletion, submission —
  unless the human has explicitly told you to, in this conversation, this
  turn. A step recorded earlier that happens to be irreversible does not
  carry standing permission to run it again unattended.
- **Never** attempt to navigate outside the profile's allowed domains.
  Task 2's guard (`mur_browser::guard::check`) enforces this in
  `mur browser replay` already — if a step gets rejected for being
  off-allowlist, that is the guard working as intended. Do not add
  `--allow-domain` to the profile, retry with a different profile, or
  otherwise try to get around it. Report the rejection instead.
- **Never** enter credentials yourself — that is auth mode's one rule,
  inherited here unchanged.
