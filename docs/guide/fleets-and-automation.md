# Fleets and automation

> Squads of agents, review loops, limits, scheduling, monitors, deep research and the run lifecycle.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## Fleets

- **Fixed step graphs for fleets** — add a `procedure:` to `fleet.yaml` (each
  step names an `id`, a `member`, a `task` and optional `depends_on`) and the
  fleet runs exactly that graph instead of asking the router to plan. A typo'd
  member, a missing dependency or a cycle is rejected when the fleet loads or
  runs — never quietly turned into a broadcast to everyone. A step may set
  `on_failure: skip` so one failed branch does not take the rest of the run
  down with it: the step is still recorded as failed, and every step that
  depends on it is told so instead of quietly missing its output. The
  default (`abort`) ends the run at the first failure, as before; `retry`
  re-runs the step once.
- **One agent works, another reviews it** — `mur fleet review --main <agent>
  --reviewer <agent> "<task>"` runs round after round until the reviewer
  approves, blocks, or a limit trips. Findings get IDs from the system, not
  the model, and a malformed reply gets one retry before the session stops as
  `blocked`. Before it creates anything it checks that both agents answer on
  their socket and that each one's `hitl.timeout_secs` outlasts the stuck
  window, and lists every problem with its fix. `mur fleet review-setup`
  builds that pair for you: it creates or reconciles a main agent and a
  reviewer (default names `coach` / `reviewer`, models picked from
  `models.yaml`, a different one for the reviewer by default), installs a role
  prompt on each, raises `hitl.timeout_secs` to the stuck window, denies the
  reviewer the edit tools, starts both and runs the same checks. Re-running it
  never deletes an agent, never lowers a timeout, and keeps a hand-edited
  prompt unless you confirm (`--overwrite-prompts` in scripts, with
  `--no-interactive`); from murmur, `!mur fleet review-setup` hands over the
  terminal for the wizard. You see every message and
  press Enter to send it. When the main
  agent rejects the same finding twice, the session waits for your ruling
  instead of stopping: `/rule drop F3 <why>` closes it, `/rule fix F3 <how>`
  makes it binding (main can no longer reject it), `/abandon` ends the
  session, and `q` leaves it paused. A ruling is shown to both agents in
  their next turn, and you can also type `/rule` at any send prompt. While a
  review prompt waits for you, a MURMUR command or skill (`/help`,
  `/brainstorming`) or a bare `/` is not taken as the answer: it is put back
  in the input with a hint, so it can no longer be read as "no". To steer
  without ruling, type `/note <text>` at a send prompt to tell both agents, or
  `@<agent> <text>` to tell one; the message is rebuilt and shown again with
  the note in it, so what you send is what you saw. Notes are recorded only
  when you press Enter; `q` drops them. The
  reviewer can't `approve` while a high-severity finding is still disputed,
  and an approval that leaves one open prints a warning first. A crash
  or an agent that stops answering leaves it paused, and `mur fleet
  review-resume review-…` picks it up after the last finished round — at the
  ruling prompt, if one is still owed. Sessions are hidden
  from `mur fleet list` unless you pass `--include-review`, and their channels
  stay as an audit record until `mur fleet prune-reviews --older-than <age>`
  clears the finished ones, or `mur fleet prune-reviews --id <session>`
  erases one named session now, whatever its age (a running one is refused).
  The same loop runs inside a murmur chat:
  `/review --main <agent> --reviewer <agent> <task>` starts it in the chat
  (`--auto` is refused there for now — run it without), bare `/review` lists
  the paused and crashed sessions you can pick up, and `/review resume
  <session>` continues one. While a member's turn runs, the footer reads
  `Esc pause after turn · Esc Esc abort`; at the send prompt it reads
  `Enter send · text adds a note · /stop stops`. One Esc lets the running
  turn finish and pauses before the next
  send (`⏸ after turn`); a second Esc cancels the turn, its reply is marked
  `discarded, not sent`, and resuming sends that turn again. When a review
  member wants a tool, the usual approval panel opens with that member's name
  — only *once* or *deny*, never a session-wide approval, and Esc, a timeout
  or the review ending all count as deny. Known limit: the member remembers
  that answer for the same call (same tool and input) for 7 days, even in a
  later review, and does not ask again
  ([#1783](https://github.com/mur-run/mur/issues/1783)).
- **Loop settings that can't quietly mean something else** — a fleet loop ends
  when its job queue drains, when a member emits an agreed marker on a line of
  its own, or when the router judges it done: the first line of its reply is
  `DONE` and nothing else, and none of the words `CONTINUE`, `NOT` and
  `INCOMPLETE` appears in it. Bold or quotes around `DONE`, a full stop, a ✅
  after it and a closed `<think>` block before it are fine. Any other reply, or
  one that was cut off, runs another iteration; if its first line mentions
  `DONE`, or it was cut off, the log says why. The settlement card MUR adds
  under a reply is not read as part of it, but a command that is still running,
  edits that did not reach the project, or a tool that failed or was refused in
  the router's turn also run another iteration. A
  marker-mode synthesis is judged as a report, so a failed tool behind it does
  not matter, but one that was cut off does not count; after two in a row the
  run ends as `report-cut-off`, and what was written is on the channel if it
  could be recorded. A router turn in between that failed, or whose stop reason
  this version cannot read, neither adds to that count nor resets it. One
  shorter than
  `loop.min_synthesis_chars` (default 200; `0` disables) does not count either,
  so a run that only produced a preamble keeps going. Nor does a research
  report that cites numbers it never lists; after
  `loop.max_unsourced_reports` of them (default 2; `0` removes the bound) the
  run keeps the last report, names the unresolved citations and ends as
  `unsourced`, not as converged. `mur fleet set-loop` refuses a
  value that would be silently reinterpreted: a calendar date is not a deadline,
  a cron expression that can never fire is not a schedule. A `cron:` or
  `interval:` trigger also needs a `done_when` the loop can check itself,
  `marker:<TEXT>` or `queue-empty`: without one `set-loop` refuses the trigger,
  the daemon does not start the fleet, and `mur fleet status <name>` gives the
  reason and the command that fixes it. A fleet that ends on a marker and
  reports briefly also needs `--min-synthesis-chars 0`, or it can repeat the
  work until a limit stops it. `mur fleet stop`
  still ends everything, and ends it now: member turns in flight are
  cancelled, no further step starts, and the run is recorded `stopped` rather
  than `done`.
- **Pause a run, resume the same run** — `mur fleet pause <name>` halts a
  running loop and keeps it resumable: `mur fleet resume
  <name>` continues under the same run id, with the same spend, the same
  consumed deadline and the same claimed job, and work already paid for is not
  redone. By default `pause` lets every member turn in flight finish first,
  so nothing is cancelled or repeated, and it takes effect only when the
  slowest turn ends, so unlike `stop` it is not immediate. `pause --now`
  halts as promptly as `stop` by cancelling those turns instead: they re-run
  from their start on resume, their tokens are lost, and what they already
  did (file edits, commits, pushes, comments) is not rolled back and may be
  done again. A `--now` already pending for a run is not softened by a later
  plain `pause`; the later one becomes `--now` too, until resume or stop. **Mixed versions:** the run reads the pause request, so the
  graceful guarantee needs the *running* fleet to be on the same `mur` as the
  `pause` (or later). A run started by an older `mur`, still running after
  you upgrade the CLI or the Hub, cancels its turns on any pause, exactly as
  `--now` does; let it finish, or `stop` and re-run it, before relying on a
  graceful pause. Likewise, two pauses of one run written by a `mur` older
  than 2.112.0 cannot be told apart, so resume may clear the later one along
  with the earlier; have every `mur` that pauses the fleet on 2.112.0 or
  later. Paused time does not count against the deadline, and a resumed run
  never gets wider limits than it had: its original limits come from the
  signed `run_paused` events on the fleet's channel (the tightest of them),
  not from the checkpoint the run itself wrote. With no signed pause to vouch
  for them, resume warns and uses the checkpoint tightened by `fleet.yaml`;
  under `MUR_CHANNEL_REQUIRE_SIG=1` it refuses instead, and `mur fleet stop`
  ends the run. A channel that cannot be read, or whose signing authority
  cannot be loaded to verify those events, also refuses the resume, with or
  without `MUR_CHANNEL_REQUIRE_SIG`. A channel that reads but fails its
  integrity check (a line that no longer parses, a broken chain, a signed head
  that does not hold) may have lost the tightest pause, so resume warns and
  takes the tightest limits of the pauses still readable and the checkpoint;
  under `MUR_CHANNEL_REQUIRE_SIG=1` it refuses.
  `--detach` resumes in the background
  (log in `~/.mur/fleet-state/<fleet>/runs/<run_id>/resume.log`). `stop` still wins: it ends a
  paused run for good. `mur fleet list` marks a paused fleet `▮`; the Hub and
  murmur's `/deep-research pause|resume` reach the same commands.
- **Cancel one job, keep the run** — `mur fleet cancel <name> <job-id>` takes
  a job id or a unique prefix of one (`mur fleet jobs <name>` lists them). A
  queued job is marked `canceled` before any run claims it. A running job is
  asked to end: the live run sees the request, closes the job as `canceled`
  and moves on to its next job, one-shot runs included. The command waits up
  to 60 s and reports one of three outcomes — canceled, finished first (the
  job ended on its own before the cancel landed, and the request is cleared),
  or still running (the request stays and the run honors it at its next
  check). It refuses a job whose fleet is stopped, a job held by a paused run
  (`resume` or `stop` it first), and a job that reads `running` with no live
  run behind it (`mur fleet jobs <name>` reconciles those). It prompts for
  y/N unless `--yes`. In murmur, `/cancel <fleet> <job-id>` does the same
  without the prompt and reports the outcome as a note while you keep typing.
- **Bounded, not budgeted** — three knobs, one schema at every scope:
  `deadline`, `stuck`, `cost_usd` in `config.yaml` → `fleet.yaml` → `profile.yaml`,
  inner scope replacing the outer. Nothing else stops a run: iteration caps and
  token budgets are gone, and a stale `hitl.max_iterations` is loaded, ignored,
  and named once at start. A turn you are watching in `murmur` has no hard stop
  — the stuck clock warns, you press Esc. Unattended work (`mur agent send`,
  schedules, fleet loops, daemon auto-run) stops on its deadline — built-in 30m
  for a task, 1h for a fleet run — or after 10m with no real progress (a file
  write, a channel event, a tool call that differs from the last one), and a
  delegated member inherits the fleet's *remaining* clock, not a fresh one. A
  cost cap applies only to a metered model; a local fleet is bounded by its
  deadline. A one-shot `mur fleet run` checks the cap against actual billable
  spend, including a delegated turn whose connection failed: the member is
  asked what it spent, a turn still running is cancelled and its final usage
  waited for (up to 2 minutes, or the run's remaining deadline), and a spend
  that still can't be learned is posted to the run's channel as
  `spend unknown` rather than counted as zero in silence.
  `mur limits <fleet|agent>` prints every bound in force and which
  scope set it; every stop reaches the settlement card with its reason and the
  one-line remedy.
- **A goal for one run, without editing the fleet** — `mur fleet run <name>
  --loop --goal "<text>"` loops toward that goal instead of the standing one
  in `fleet.yaml`, which is left untouched. A `done_when: queue-empty` fleet
  runs it once, after the queued jobs. An agent's `fleet_run` tool does
  the same with `goal`; its new `job` field is the one-shot task (passing
  `goal` alone used to run it as a one-shot job).
- **`parallel_jobs` from a sandboxed agent goes through the daemon** — the
  agent signs the request with its own key and `mur-daemon` launches the run,
  so a write-grant approval it parks is signed and you can answer it (it used
  to land unsigned and could never be approved). Needs `mur daemon start`.
  Only agents in `parallel_jobs.targets` can be named; set
  `parallel_jobs.requesters` in `~/.mur/config.yaml` to limit who may ask
  (empty = any agent). An agent's `yes: true` is ignored: approvals go to you.
  A batch can carry a `deadline` (`30m`, `2h`): when it passes, jobs still
  running are cancelled and the rest never start. Set
  `parallel_jobs.deadline` in `~/.mur/config.yaml` to cap every batch; an agent
  can ask for less, never for more. There is no built-in cap. Each member's own
  limit still applies.
- **`mur job stop <run-id>` stops the run** — for a `parallel_jobs` batch or a
  workflow, no further step starts and member turns in flight are cancelled,
  within about a second. The run ends `stopped`, or `failed` if a member
  refused the cancel, because its turn may still be running. A shell step that
  is already running finishes first. A fleet's run is stopped with `mur fleet
  stop <name>`; `mur job stop` says so and changes nothing. A run started by a
  MUR older than this release only gets its record marked.
- **One agent can ask another a question** — the `ask` tool posts a signed
  `Ask` to a channel and the other agent answers in a restricted turn: it has
  `read_file` and nothing else, and it can read only the paths **both** agents
  may read, so asking never widens what the asker can see. The answer is
  posted to the same channel, signed by the agent that wrote it. Both sides
  must allow it: the asker may address only agents in its
  `communication.sends_to`, and the answerer accepts the dial only from agents
  in its `communication.accepts_from`. Deny the `ask` tool in a profile to
  turn it off for that agent. Three limits: the answerer's **memory is not
  scoped** (an answer can reflect what it remembers, whatever the file scope);
  it is **macOS only** for now; and an agent running on a CLI backend refuses
  to answer. `consult.ask_expiry_secs`
  (default 600) sets how long an `Ask` stays answerable. Upgrade every MUR
  binary first: one older than v2.99.0 can drop its own next event after an
  `Ask`.
- **A peer may talk to an agent, not operate it** — `communication.accepts_from`
  decides who may message an agent (`message/send`, `agent/card`, `skills/get`,
  `channel/delegate`, consult). It does not decide who may control it.
  `tools/list` and `tools/call` are served only to the agent's own processes.
  The owner's controls — `secret/set`, `secret/delete`, `model/set`,
  `effort/set`, `memory/reload`, `tasks/get`, `tasks/list`, `tasks/cancel`,
  `turn/steer`, `turn/background`, `hitl/list`, `hitl/forget`, `hitl/pending` — need a proof that
  the caller is you. The `mur` CLI and MUR Hub attach it; a sealed agent cannot,
  because the key sits in `secrets/`, which it cannot read. One exception: the
  agent that submitted a task may `tasks/get` and `tasks/cancel` that task, so
  `mur fleet stop` still cancels member turns when the router is a sealed
  agent. A refused call returns `-32011`. Upgrade the CLI, MUR Hub and the
  agents together: a CLI or Hub older than v2.103.0 sends no proof, so an
  upgraded agent refuses its owner controls. The proof covers the agent, the
  method and the exact arguments, expires after 60 seconds, and is accepted
  once, so an agent that intercepts one cannot reuse it or change what it does.
  **Upgrade note:** from the release after v2.107.0, agents refuse the older
  proof format, so an older CLI or Hub gets "update the Hub and the `mur`
  CLI". The other way round, a new CLI or Hub will not send owner controls to
  an agent still running the old runtime: it says so and asks you to run
  `mur agent restart <name>`. Restart running agents after upgrading.
  Known limit: [#2497](https://github.com/mur-run/mur/issues/2497) (a sibling
  agent can claim another agent's submitter rights).
- **Long work returns a handle; liveness is a heartbeat** — `fleet_run` and
  `parallel_jobs` answer `{run_id, status: dispatched}` within a second and
  you poll `mur_job_status <run_id>` (or `mur fleet status`); the result lands
  in the fleet's channel, and the MCP per-call timeout stays 120 s on purpose.
  A running turn beats `turn/heartbeat` every 30 s, so the dial gives a
  beating peer 90 s of silence before calling it `stopped responding` — and a
  router that thinks for ten minutes is alive the whole time. `needs:` in
  `fleet.yaml` names the tools the work requires; a member missing one fails
  at dispatch (`cannot start: <agent> has no write_file — mur agent perm
  tool-allow …`) instead of after its budget, and any `not authorized:`
  refusal withdraws that tool for the rest of the turn instead of being
  retried.
- **Proposing a change to a fleet** — `~/.mur/fleets/` is read-only to
  agents, because `fleet.yaml` holds the roster, limits, schedule and standing
  HITL approvals (the kill-switch is separate: the `.stopped` sentinel that
  `mur fleet stop` writes beside it). A member that wants to change its fleet
  calls `fleet_propose` with the whole proposed file and a reason; the file is
  parsed with the same loader a run uses, so a broken proposal fails at once
  instead of sitting in a queue. `mur fleet proposal list` shows what is
  waiting, `mur fleet proposal show <agent> <id>` prints the reason and a diff,
  and `accept` / `decline` settle it. At most 64 proposal files are read per
  agent: `list` names an agent that has more and how many were not read,
  `fleet_propose` refuses to add another, and `mur fleet proposal decline
  <agent> --all` discards everything that agent left. Accept refuses a proposal whose base
  `fleet.yaml` has changed since it was written, one that renames the fleet or
  moves its channel, one that adds or removes members (use `mur fleet add` /
  `mur fleet remove`, which keep the signed channel in step), and one that no
  longer loads. A change to `router`, `limits`, `hitl`, `parallel`,
  `requires_programs` or the `loop` schedule and caps also needs
  `--allow-sensitive`. The previous file is kept under
  `fleets/<name>/history/`, and a run already in progress keeps the definition
  it started with. Accept holds the fleet lock every `mur fleet` edit takes; a
  hand edit made outside MUR is caught if it lands before the final re-read,
  but one landing in the instant between that re-read and the rename can
  still be overwritten. The proposal directory is opened once and read through
  that handle, so an agent cannot swap it for a symlink (or, on Windows, a
  junction) mid-read. On Windows this needs Windows 10 1607 / Server 2016 or
  later.

---

## Runs, schedules and safety rails

- **Runs that report their own failures** — an agent handing a job to a fleet
  used to hit a kernel refusal on a binary its profile plainly allowed: the
  sandbox resolved the name by scanning the exec directories when the agent
  started, while the spawn resolved it through `PATH` minutes later, and a
  package upgrade in between was enough to make those two different files. The
  grant and the spawn now read one derivation, so they cannot disagree. What
  came back from a failed run was just as thin — six steps marked `failed` and
  not one reason, leaving agent logs as the only route to a cause. Every
  terminal step now records why, `mur job status` and `mur fleet status` print
  it, and a step that fails with nothing to say says that. Delegation fan-out is
  bounded on the ordinary path too, not only under the experimental worktree
  flag: members share one local gateway and one upstream quota, so an uncapped
  fan-out is a self-DoS (`MUR_FLEET_FANOUT` raises the bound; it clamps rather
  than unbounds).
- **Schedules that fire when they say they will** — `mur workflow schedule set`
  takes a flat workflow *or* a workflow skill, and resolves the name against
  both when you create the schedule, so a name it accepts is a name that will
  run. The listed zone is the one launchd and cron actually use — local, not a
  hardcoded `UTC` label that had people shift a working schedule by their own
  offset. And the job inherits the `PATH` of the shell that created it, so a
  step calling `mysql` or `gh` reaches the binaries you just tested it against
  rather than the four directories a scheduler hands out.
- **Approvals that wait for you, not the other way round** — a run nobody is
  watching used to spend the full five-minute approval window discovering
  exactly that, then fail the step and kill the request, so approving it the
  next morning released nothing. Now the request is parked: the step is
  **blocked** rather than failed, independent branches still finish, and the
  loop stops instead of re-asking the same question every iteration. Approve
  whenever you get to it — Hub's *Needs You* card or `mur channel approve` —
  and the next run continues from there, because approvals are matched on the
  action's content hash, not a per-call id. Change the action and the old
  approval no longer covers it. The request shows the exact command, with its
  variables filled in, and that text is kept in the channel log and sent to a
  paired phone without redaction. Don't pass a token or password through a
  workflow variable or `{{input}}`; have the command read it from the
  environment or a file when it runs. A fleet can state its own policy in
  `fleet.yaml`: `hitl.mode: defer | wait | deny`, and
  `hitl.auto_approve_tiers: [write]` to take standing responsibility for a
  tier — capped at `write`, because spend, destructive and privileged actions
  cost more than noticing afterwards can undo. Your explicit *no* to an action
  outranks a standing grant for its tier, and every auto-approval is still
  written to the channel, so "what did it do without asking me?" always has an
  answer.
- **A run status that can't outlive the run** — every fleet or workflow run
  writes one record, and `mur job status` / `mur fleet status` both read that
  one record through one derivation. A run whose orchestrator died reports
  **dead** the moment you ask instead of claiming to be running until a timeout
  expires; a long run is not falsely failed while it is still working; and a
  record rebuilt from the channel admits its heartbeat is unknown rather than
  printing a stale pid as fact. A run whose process died without recording a
  result, and whose last heartbeat is past the grace window (15 min at the
  default heartbeat), reads **abandoned** on every surface — `mur job status`,
  `mur job list`, `mur fleet status`, `mur_job_status` and `mur monitor` alike —
  with a note that this is not a failure verdict. An unreadable record is
  reported as unreadable, never as a run that never existed.
- **Settlement** — a turn that changed anything ends with a card the runtime
  draws from its own tool records, not from the model's summary: what was
  **verified** (a command ran and passed), what was **changed** (files edited,
  nothing run), what was **blocked**, and whether the turn stopped early. The
  verified row is printed even when it's empty — `✔ verified (nothing ran — no
  evidence this works)` — so "all fixed" over an empty column reads as the
  contradiction it is. The same ledger rides along as JSON, so `mur agent send`,
  fleet steps and Hub get the accounting without scraping prose.
- **Capability routing** — an agent blocked by the sandbox doesn't hand the job
  back to you: the denial names the fleets that actually hold that binary, and
  the agent delegates. `mur agent who --can cargo` shows the same picture,
  derived from what the kernel enforces rather than from a list anyone
  maintains — including the capable fleets you haven't authorized yet, and the
  command that authorizes them.
- **Brokered `git push`** — off by default (`git_push.enabled: false` in
  `~/.mur/config.yaml`). An agent never holds push credentials: it drops a
  signed request in `~/.mur/agents/<agent>/inbox/git-push/`, and `murmurd`
  verifies it against the agent's on-disk key, checks it against the
  enrollment you registered with `mur git-push enroll`, and parks it as
  `pending_approval`. Nothing is pushed until a human allows that exact
  action on the approval channel; an allow granted before the enrollment was
  revoked or re-enrolled ends as `policy_changed` and pushes nothing. Status
  lands in `~/.mur/git-push/status/<agent>/<request_id>.yaml`. Rejections carry
  a `code`: `agent_not_allowlisted` (agent missing from `git_push.agents`),
  `not_enrolled`, `enrollment_unavailable`, or `internal_error` (a bug in the
  broker; the request was dropped, see the `murmurd` log).
  `mur git-push doctor` warns when
  the broker is on with an empty `git_push.agents`, or when that list names an
  agent that does not exist. An `https://` endpoint needs a login:
  `--username <user> --secret <path>`, where the token file is `0600`, owned
  by you, and under `~/.mur/secrets/` (enroll refuses, and writes nothing, if
  the broker could not open it). An `https://` endpoint with no credential is
  refused unless you pass `--allow-unauthenticated`, for a remote that takes
  anonymous pushes; otherwise the push would only fail after you had spent an
  approval on it. `mur git-push list` shows the username, never the token.
  By default that one login serves both phases, so the push token is opened
  for the read-only fetch that runs before a human approves. To keep it
  unopened until then, add a second, read-only login:
  `--read-username <user> --read-secret <path>` (same file rules; it needs
  `--username`/`--secret`, and a different token). mur only selects which
  file is opened for each phase; it cannot check what the host lets a token
  do, so making the read token read-only is up to you. Enroll never writes a
  secret, and it refuses a read token that is the same as the push token
  (same file, a link, or equal contents). Adding, changing or removing the
  read login is a policy change: pending pushes end as `policy_changed`.
  `mur git-push doctor` notes an https enrollment that still shares one login.
- **Deletion safety** — destructive file actions go through a trash with a
  cancel window and explicit restore (`mur agent trash`); nothing is
  hard-deleted on a timer.
- **Auditability** — every action lands in an append-only JSONL ledger;
  **MUR Commander** (companion crate) adds an Ed25519-signed constitution and a
  hash-chained audit log for cross-network fleets.
- **Governed distribution** — agents, fleets, and **capabilities** (bundled MCP
  servers + skills + program requirements, `mur capability install`) carry pinned
  provenance under a strict *never-shadow* rule: an imported plugin or bundled
  skill can never silently override a builtin. `mur skill doctor` flags drift and
  de-pins stale vendored copies; imported add-ons re-verify on `mur agent addon reimport`.
- **Enforced MCP pins** — an agent **refuses to start** when an MCP server's
  binary no longer matches the hash pinned at install, or isn't signed.
  `mur agent mcp inspect <agent>` shows pinned vs current; `mur agent mcp pin
  <agent> <server>` re-approves; `mur doctor` reports drift across every agent
  before you meet it as a failed startup. MUR's own bundled MCP server re-pins
  itself when MUR upgrades, and interpreter-launched servers (`npx …`, `python
  -m …`) are reported as unprotected rather than enforced — hashing the
  interpreter breaks on unrelated runtime upgrades without covering what it runs.
  With both the CLI and the Hub app installed, `mur doctor` also warns about an
  entry pinned to the *other* install's `mur` by absolute path — it breaks the
  day that install updates; the bare name resolves to each runtime's own copy.
- **A reminder that actually fires** — ask an agent to remind you at ten
  tomorrow and it used to write a note in a list with no clock, which expired
  quietly three weeks later. An agent cannot create its own schedule — its
  entries live in a `profile.yaml` the sandbox denies it, deliberately, so a
  running agent cannot widen its own permissions and restart into them. So it
  asks: `mur agent schedule proposals <agent>` shows what it asked for, in its
  own words alongside the cron, **when it would fire in your timezone, and which
  of the two it is** — `fires once, on …` or `first fires …, and repeats` —
  because `0 10 1 9 *` tells a reviewer nothing about whether the agent
  understood "tomorrow". That distinction is load-bearing: cron has no year
  field, so a request for one morning can only be written as an annual
  recurrence, and without a bound it would arrive again every September. `accept`
  turns it into a real entry on the real scheduler, bound included.
  Once its date has passed, `mur agent schedule list` marks the entry
  `(expired)` and reads the agent's schedule channel to say what became of it:
  *fired* (its reply is there), *missed* (the agent was down at the time and
  posted a notice), or *no firing recorded* (the agent has not started since —
  never guessed as missed). `mur agent schedule prune <agent>` removes those spent
  one-offs (the agent itself cannot: it may not write its own profile).
  Recurring entries and unreadable bounds are never pruned.
- **An outstanding-work list that ages and checks itself** — agents record what
  they left undone, and that list used to only grow: it once carried items about
  a release six versions old next to a breakfast reminder three weeks past. A
  reported item now goes stale after two weeks — dropped from the default view,
  counted in the summary line, still there under `mur open --all`. Stale
  *demotes*; nothing deletes what a person recorded because a timer said so.
  `mur open --check` goes further and runs the item's own `next` command, for
  the subset that only looks (`ls`, `test -f`, `git log`); anything that would
  act, or that needs a shell, is refused whole rather than trimmed to its safe
  prefix. The result ranks the list and says how much of it could be answered —
  `checked 1 of 4 reported items` — because a check that reports nothing about
  its own reach is indistinguishable from one that found nothing wrong.
- **A router that can't hand your work to a model that can't do it** — Smart
  background routing runs low-stakes turns on a cheaper model. It also, until
  now, handed image recognition to a text-tier model: the picker ranked
  candidates by price and never asked whether they could see. Nothing catches
  that afterwards — the cascade escalates on a *malformed* reply, and a
  confidently wrong recognition is perfectly well-formed — and the decision
  caption only renders in Hub chat, which background turns never reach. So a
  router may now only substitute a model that can serve the request: price
  orders the eligible set, it doesn't decide who's in it. Silence about vision
  counts as absence of it, because that failure is silent; silence about tools
  doesn't, because a tool-incapable model is refused loudly and the chain simply
  advances. Explicit choices are never filtered — your `model_ref`, your pinned
  re-run — they're yours to get wrong. Smart is now **off by default**
  (`mur model smart on`), and per agent it's genuinely three-state:
  `mur agent smart <name> follow|on|off`, where `follow` means follow. The
  toggle used to lie in the other direction too — an agent with no fallback
  chain never ran Smart at all, whatever the setting said. And the decisions
  are no longer write-only: `mur agent routing <name> --downgrades-only` reads
  them back out of the telemetry that was always being written, marking with
  `↓` the turns MUR chose the model for you. The gate stops the failure MUR can
  recognise; no automated check can tell you the cheap model was simply *worse*
  at something without paying to run the turn twice. That's what looking is for.

---

## Deep research, simplified

```
mur deep-research setup        # one-time wizard: model, workers, budget, egress consent
mur deep-research              # status panel
mur deep-research "question"   # preflight (start workers, re-pin gateway) + guarded run
```

Rerun `mur deep-research setup` after upgrading MUR: it brings existing workers to
the current settings and tells you which ones need a restart. Workers read whole
pages in bounded chunks because the gateway's `fetch` results are exempt from
compression. `mur agent mcp add --force research-gateway` drops that exemption
until you rerun `setup`.

A long page arrives in parts of 20,000 characters by default. When the result
carries `next_start_index`, the worker is told to call `fetch` again from there
and pass the previous `content_digest` as `expect_digest`; `content_changed`
means the page changed between reads, and the worker is told to start over. `MUR_RESEARCH_MAX_FETCH_CHARS` sets
the part size (`0` removes the cap). `search` results are not exempt: large ones
are compressed, and the worker opens them with `mur_retrieve`.

`fetch` also reads PDFs that have a text layer, up to 20 MB and 1,000 pages. A
scanned or password-protected PDF fails with the reason. When pages gave no
text, the end of the file is missing, or the PDF has more than 3 MB of text, the
text starts with a note saying so. A character the PDF's fonts do not identify,
such as some math symbols, is shown as `�` and counted in that note.
Numbers from charts and footnotes can appear in the middle of the text.

`provision` / `run` remain as the flag-based advanced path. Egress is only ever granted in `setup`/`provision --grant-egress` (explicit consent); the smart run never touches grants.

### Rendered pages and sources

Pages that need JavaScript are rendered in Lightpanda first. If that returns an
error or almost no text, the worker retries in the Chromium that
`mur browser setup` installs (macOS and Linux). Workers set up before 2.116.6
need `mur deep-research setup` once more to use it, and again after each
Chromium upgrade. `mur deep-research doctor` says whether the fallback is
installed and which workers may not run it.

A report counts as finished only when every numbered citation has a URL in its
source list. If a run ends without that, the saved report opens with a warning.
The check is that a URL is there, not that it supports the claim.

### Search provider keys

Research search works with no key at all (it scrapes DuckDuckGo's HTML
endpoint). A provider key is a reliability upgrade — DDG rate-limits a busy
fleet from one IP and answers with an anti-bot challenge instead of results.

```
mur deep-research secret --brave       # Brave Search (default if no flag given)
mur deep-research secret --tavily      # Tavily
mur deep-research secret --serpapi     # SerpApi
mur deep-research secret --firecrawl   # Firecrawl
mur deep-research secret --list        # which providers have a key (never prints one)
mur deep-research secret --tavily --clear
```

The key is read from the terminal **without echo**, or from stdin when piped
(`echo "$KEY" | mur deep-research secret --tavily`). It is never accepted as a
command-line argument — argv is visible to every process via `ps` and lands in
your shell history.

What gets stored where: the key goes into the **OS keychain**, and only a
reference to it (`keychain:mur/tavily`) is written to
`~/.mur/config.yaml` under `research_gateway.tavily_api_key_ref`. The secret
itself never enters the file, so the config stays safe to sync, diff and paste
into a bug report.

Configure more than one and search tries them in order — Brave first, then
Tavily, SerpApi, Firecrawl — falling through to the next on any failure, and
finally to keyless DuckDuckGo. A bad key degrades search; it never blacks it
out. Each provider also honours an env override
(`MUR_RESEARCH_BRAVE_KEY`, `MUR_RESEARCH_TAVILY_KEY`, …) which wins over
config.yaml.

Restart any running research workers for a new key to take effect.

**If macOS shows a Keychain prompt when a research worker starts, enter your
login password and choose Always Allow.** The worker reads its search keys at
startup, before its sandbox closes. If the prompt goes unanswered, the worker
starts without that key and later automatic restarts do not ask again. Choose
Always Allow, then run `mur agent restart <worker>` to use the key.

`mur deep-research secret --list` saying `could not read the keychain, so the
key may still be there` means the read was refused, for example because the
Keychain is locked. It does not mean the key is missing, so unlock the Keychain
and check again before entering the key a second time.

Inside a murmur chat the same three verbs are a slash command, and they render on
your screen without costing the agent a turn — the transcript it sees stays clean:

```
/deep-research                 # status panel
/deep-research ask <question>  # start a run, progress streams while you keep typing
/deep-research <question>      # `ask` is optional — any other text is the question
/deep-research stop            # end it (outcome = stopped)
```

`/research` is the same command, and `/deep-research setup` is the one verb the
slash form does not run: it points you at `mur deep-research setup` in a
terminal, because the wizard asks for egress consent.

Agents reach it through the built-in `fleet_run` tool rather than the CLI. It
never holds the call open for the length of a run — it dispatches and answers
with a handle, always:

```
fleet_run {fleet: "deep-research", goal: "<question>"}
→ {"run_id": "fleet-deep-research-019bd4c1-…", "status": "dispatched", …}
mur_job_status fleet-deep-research-019bd4c1-…
→ run … — state: running, liveness: alive
  progress: iteration 2 · 3✓ 0✗ 2 pending · spend $0.31/$2.00
```

`mur_job_status` answers from the run record, and attaches that `progress:` line
from the fleet's progress file only when the file's own `run_id` matches the id
you asked about — so an earlier run's progress is never reported as this one's.
A preflight that failed before any run record existed is not a `mur_job_status`
answer at all (it says `no run recorded`); it shows up in the bare
`mur deep-research` panel, which reads the progress file directly.

Runs report progress: each step prints `✓ s2 research dr_worker_2 $0.08 42s` as it
completes, every iteration ends with a summary (`iteration 2 done: 3✓ 0✗ 2 pending ·
spend $0.31/$2.00 · model claude_haiku`), and the bare `mur deep-research` panel shows
the in-flight run (per-phase counts, running steps, spend vs budget) or the last run's
outcome. Progress lives in `~/.mur/fleet-state/deep-research/.run_progress.json` (best-effort;
never affects the run).

---

## Durable monitors

Work that outlives the turn that started it — a CI run, a MUR fleet run, a Codex
or Claude Code subprocess — gets a monitor that keeps checking until the source
gives a real answer, across daemon restarts:

```
mur monitor add --file wait-for-ci.yaml   # validates, probes once, registers
mur monitor list                          # what still needs attention
mur monitor list --json                   # same, full ids, for jq / xargs
mur monitor show <id> --history           # evidence + append-only history
mur monitor cancel <id>                   # stop watching (never cancels the work)
mur monitor retry <id>                    # bring an exhausted monitor back
mur monitor delete <id>                   # erase one monitor and its evidence
mur monitor prune --older-than 7d         # erase finished monitors idle that long
```

Nothing is erased automatically — old evidence is exactly what you come back
for, so `prune` is a verb you run, not a reaper that runs behind you. It only
takes monitors that have *stopped*: `completed` by default, `exhausted` with
`--include-exhausted`, never one still being watched no matter how old. Pair it
with `--dry-run` first to see the list.

When something notable happens — a monitor stalls, crosses its soft deadline,
settles, goes unhealthy, or gives up — MUR says so once, in the daemon log and
(opt-in, `notifications.desktop: true`) as a desktop notification. Routine
polling says nothing. Each message names the monitor, its source, what is
known, when the next check is, and the single next step.

`unknown` — the API rate-limited us, the run is not found yet, the process is
gone without an exit record — is reported as exactly that, never as `failed`.
A private GitHub repository answers "not found" to anyone without a credential,
so a monitor on one needs `source.credential_ref` (for example `env:NAME`);
when the first check gets no answer, `mur monitor add` prints the reason.
Deadlines (stalled 20m · soft 3h · hard 8h) count from when the work really
started. Full surface notes: `docs/architecture/runtime-overview.md` (the `mur monitor` section).

Inside a murmur session the footer shows `monitor(n)` only when something
needs attention — exhausted, parked awaiting an action, stalled, or
unhealthy, never for ordinary healthy polling. `Ctrl+T` or `Alt+M` prints
the same list `mur monitor list` prints into the transcript.

A monitor can act on what it finds, not just report it. Recording evidence,
rescheduling the next check, and sending the notification happen on their
own. Anything that would change something outside MUR stops and asks first:
`mur monitor show <id>` prints the exact `mur channel approve monitor-<id>
<hitl-id>` line that releases it, the request is pinned to that one action,
and approving a different action never releases it. The wait has no clock —
a parked approval does not expire and does not count against anything.
Remediation itself does have a limit: MUR stops after
`policy.max_remediation_attempts` (default 3) remedies that did not fix
anything and marks the monitor `exhausted` rather than retrying forever. A
remedy that worked is not counted against that cap — succeeding is not
giving up — though a monitor still owing another gated action can reach the
cap on that one.
Kicking off downstream work and applying a known remedy are recognized
action types but do not execute yet — approving one is recorded, and MUR
says plainly that this build cannot carry it out, rather than pretending it
did.

Rerunning a failed CI job does execute — the one write action this build
carries out — but only for a GitHub Actions monitor, and only if its spec
grants a second credential, `source.write_credential_ref`, kept separate
from the read-only `credential_ref` used to observe the run: `mur monitor
add` refuses a spec that asks for `rerun` without one, at creation rather
than after someone approves it, because approving an action isn't the same
as consenting to a standing capability — and if the grant is there but
doesn't resolve on this machine, `add` says so then, instead of letting you
discover it after approving a remedy. It still stops and asks first like
any write-tier action, reruns only the jobs that failed rather than the
whole run, and the new run it starts is **not** itself monitored — register
a second monitor if you want that one watched too. A rerun MUR could not
even dispatch is a failed remediation attempt, not a verdict on the
original work. Monitors created before this release are unaffected: the
grant is checked when a monitor is added, so nothing already in the database
is refused or upgraded after the fact — an older monitor that asks for
`rerun` without a grant keeps running and its rerun is refused if anyone
approves one. MUR has no command for editing a monitor in place; cancel it
and add it again with the grant.

When the rules run out, MUR can ask a model what to do — **off by default**
(`monitor_resolver.enabled` in `config.yaml`), because a background daemon
that starts sending your monitor's context to a model on its own schedule,
with nobody watching, is not something an upgrade should decide for you.
While it is off nothing in that path runs and no request leaves the machine.

Switched on, it is consulted in exactly two situations, both of them "the
structured rules could not settle this": every remedy the spec listed for
that failure failed, or the spec listed none at all. It gets one consultation
per observation cycle — not per tick — and what it is shown is redacted
through the same chokepoint everything else MUR writes passes through.

What comes back is not trusted with much. It may name one of three verbs —
`notify`, `collect_logs`, `rerun` — and a reply naming anything else is
discarded whole rather than downgraded to something safe. It cannot state a
risk level: the tier still comes from the fixed table keyed on the action
type, so a model proposing `rerun` gets the same pinned approval request you
would get from a spec that asked for one, and you approve it the same way.
A consultation that fails or is refused is recorded and changes nothing —
the monitor settles without advice, because failing to get advice is not the
same as the work failing.

A `mur fleet run` registers its own monitor for you automatically. When
registration can't complete right away, the run still proceeds — it names
the run id and says whether tracking is queued to retry or has given up,
never leaving you thinking it is watched when it isn't. A queued
registration that keeps failing eventually gives up too; because there is no
monitor yet to show that on, look for it in the daemon log.
