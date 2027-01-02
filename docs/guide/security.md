# Security and permissions

> Sandbox, network and SSH grants, the browser, and how approvals are kept honest.
>
> Part of the [MUR guide](../../README.md) · back to the [README](../../../../README.md)

## Sandbox, network and credentials

- **Kernel sandbox** per OS — Landlock + seccomp (Linux), SBPL (macOS), Job
  Object (Windows) — plus a DNS-resolver guard that filters network egress.
- **Agents hand work to each other through one shared area** — every agent
  can read `~/.mur/shared/`, and each can write only its own
  `shared/<agent>/` subtree; everything else an agent owns stays private. The
  `ask` tool checks the paths in a question against the recipient's read
  access before sending, and refuses a private path with the shared one
  suggested instead of copying anything. Old runs are swept whole once nothing
  in them has changed for `shared.retention` (default `7d`); `mur shared prune
  --dry-run` shows what would go, plus any run kept because its age could
  not be read.
- **See who may reach what** — `mur agent network <agent>` (or `/browser
  status` in the chat) prints one table: the agent's own outbound rule, which
  governs only MUR's own connections, and every MCP server's. A server with no
  network policy shows as *any host (port-limited only)*, flagged, because the
  OS sandbox filters by port, not host. `mur doctor` reports stored host
  entries that are not hostnames (a sentence pasted into `/browser live`, say);
  `mur doctor --fix` previews and removes them, and flags a server left with no
  hosts instead of quietly changing its mode.
- **A remote MCP server's credential stays with its own host** — each remote
  (HTTP) MCP server's client may only reach the host in its `url` and its
  OAuth token endpoint, fixed when it connects. Its bearer token is never sent
  anywhere else, including after a redirect, on the session-close request, or
  during a token refresh; loopback is admitted only when the server's own
  `url` is on loopback. **Behavior changes:** a server that redirects to a host
  outside that set now fails to connect, even when the agent's outbound mode
  is unrestricted; and an agent with `network.outbound.mode: off` now refuses
  to connect its remote MCP servers, saying why, instead of letting them
  through. `mur agent doctor` lists every enabled remote server on an `off`
  agent with the fix: set the mode to `restricted` (each server's own host is
  still admitted for its client) or disable the server.
- **Lend one ssh key for one host** — `mur agent ssh allow <agent> --key
  SHA256:<fp> --host github.com` lets the agent sign with that key from your
  own ssh-agent, for that host only, and every signature still goes through
  HITL. The agent talks to a proxy socket, never to your ssh-agent: the proxy
  checks the key, the host key the client verified, and that it is the same
  SSH session, and refuses on any error. `--host` scans the host key once for
  you to confirm and writes a pinned `known_hosts`; scripts pass `--host-key
  SHA256:<fp> --yes` instead. The scan waits up to 30s for the server's
  banner; a host that is slower (sshd doing reverse DNS on the client is the
  usual cause) can raise it with `MUR_SSH_KEYSCAN_TIMEOUT=<seconds>` (capped
  at 3600; `0` or garbage falls back to the default). `mur agent ssh list` (`--json`) shows the grants,
  `revoke` takes them back. `mur agent status` says whether the proxy is a
  real boundary for that agent (`ssh_proxy: boundary`) or audit-only, with
  the reason. `--generate` grants the agent its own dedicated key instead:
  it is kept where the agent cannot read it and never added to your
  ssh-agent; the runtime holds it in a private ssh-agent that nothing else
  can reach. **Limits:** a key of yours stays in your ssh-agent;
  unrestricted-network agents and Linux are audit-only; on Windows the proxy
  does not start; detection covers only the socket the proxy uses. Commit
  signing (SSHSIG), `ssh -A`, and `ssh-add -h` keys are not supported. For git, HTTPS via
  `gh auth setup-git` is still the simpler path.
  In `mur agent cli`, `/ssh <host[:port]> [user]` does the same in a card:
  pick (or `ssh-add`) a key, compare the scanned host key against your own
  `known_hosts` — a changed key is refused until you paste the fingerprint —
  and Approve writes the grant and restarts the agent once. When the agent
  calls `ssh_request` the card opens by itself and resumes its work after;
  bare `/ssh` lists the grants and the requests still waiting.
  In MUR Hub the agent's Permissions tab has an SSH block: grants with their
  signing state, the agent's pending `ssh_request`s in its own words, and
  "Add host", which opens the same key → host → summary card as murmur's
  `/ssh`. A pending request also shows in "Needs you".
  **A dedicated key per agent:** the card (or `mur agent ssh allow <agent>
  --generate --host <host> [--install --user <login>]`) can make an ed25519
  key for that agent alone, kept at `~/.mur/secrets/ssh/<agent>/` where a
  sealed agent cannot read it, and never added to your ssh-agent: at every
  start the runtime loads it into a private ssh-agent that only the runtime
  can reach. Every signature still goes through the same proxy, key→host
  policy and HITL as your own keys. Install puts its public key in
  the host's `authorized_keys` using your own login; if that fails, the grant
  is kept and the restart waits for Retry, Copy line, or Restart anyway.
  Offered only to agents sandboxed on every run; `ssh_setup.generate_key:
  false` in `~/.mur/config.yaml` turns it off. `mur agent remove --purge`
  deletes the key with the agent; without `--purge` the key is kept with its data.
- **Grant a host when it is blocked** — when the browser is refused a host, the
  chat shows *this time* / *always* / *no* choices after the turn. *This time*
  lets it through until the agent restarts and writes nothing; *always* shows
  the change, saves it to the profile and applies it to the running agent with
  no restart. The blocked request fails right away and is not replayed: retry
  the page. Outside the chat, paste `/browser allow <host>` (`--session` for
  this time only). Hosts on a research-mode deny list are never offered. Live
  grants need the same approval token as a tool approval, so the agent cannot
  grant itself a host.
- **Rerunning `/browser live` adds hosts** — `/browser live <host>...` adds
  the named hosts to the browser's allow-list and keeps the ones already
  there, including those granted with `/browser allow`, so attaching a
  `--profile` no longer drops them; the summary names what was kept. **Behavior
  change:** to narrow the list to exactly the hosts you name, add `--replace`.
- **A reachable site can still be logged out** — allowing a host opens the
  network, not a session: the browser only carries cookies when its entry was
  set up with `/browser live <hosts> --profile <site>`. When it was not and
  `mur browser auth` saved a profile for that host, `/browser allow` says so
  and offers the exact `/browser live … --profile <site>` command;
  `/browser status` shows which profile the browser launches with (or
  `none`).
- **Two saved logins for one host are both left out** — one browser session
  cannot hold two logins for the same host. When two bound profiles turn out
  to share one (often a common sign-in site), the browser starts with the
  other profiles and those two sites open logged out. The agent is told which
  profiles and which host, `mur browser status` flags the binding, and the two
  saved logins are kept as they were. Logging in again does not help: rerun
  `/browser live <hosts> --profile <site>` naming only the profiles to keep.
- **Use a saved login in testing and automation** — `/browser testing` and
  `/browser automation` take `--profile <site>` directly, with no detour
  through `/browser live`. Leave it off and the request names a URL that
  exactly one saved profile covers, and that profile is used (the chat says
  which). If several cover it, none is picked and the chat lists them. If
  the URL's host is not on the browser's allow-list, the chat asks
  *this time* / *always* / *no* before the run starts instead of letting the
  first page load fail.
- **Find a recorded run** — `/browser list [keyword]... [--tag <tag>]` shows
  the `mur browser list` table in the chat, newest first. Keywords match a
  run's name, description, tags, domain, and step intents. Once the browser
  skill is attached, the `/browser` menu stops offering `--add`.
- **Passwords stay out of recordings** — text typed into a password field is
  saved as a `{{secret:…}}` placeholder, and test and automation recordings no
  longer save page snapshots unless you pass `--snapshot-mode`. Replay refuses
  a run that contains a placeholder; save the login with `mur browser auth` and
  use `--profile` instead. Recordings made before 2.116.6 are not rewritten, so
  delete any that captured a password.
- **A recording with a gap is not replayed** — since 2.116.6, a test or
  automation recording is marked incomplete, and replay and export refuse it,
  when a step worked but cannot be saved (a drag, a file upload, going back,
  switching tabs, a dialog, a double or right click) or when a step failed and
  may already have changed the page, such as a click that placed an order and
  then timed out. Look at the page before trying again, then record the run
  again. A wrong target or a disabled button does not mark the run; an address
  that cannot be opened does, even if it was only mistyped. Waits and
  `browser_evaluate` scripts are not replayed: the agent gets a note when one
  succeeds, and the run stays usable. Recordings made before 2.116.6 are not
  checked and can still skip steps silently, so record important ones again.
- **Edit an MCP server without restarting the agent** — changing an existing
  server's `args`, `timeout_secs`, or network `allow_hosts` / `deny_hosts` in
  `profile.yaml` (or rerunning `/browser live` with new hosts or a new
  `--profile`) takes effect on the agent's next turn: the server is restarted
  with the new settings, a call still running on the old one finishes there,
  and the old one's egress token stops working once that call is done. The
  browser's open tab is closed and a new one opened. If the edit adds or
  removes tools, that turn's reply names them. A changed `command` also
  hot-applies, but only with a pin (`binary_sha256`) that verifies, a valid
  signature, and an exec path the sandbox already allows. Still a restart:
  adding or removing a server, `url`, `auth`, the network `mode`, a new
  filesystem or spawn grant, and any `command` or `args` change on an
  interpreter-launched server (`node`, `python`, …). The reply says when a
  restart is needed and carries a restart chip (murmur and the Hub), and
  `mur agent doctor` lists refused edits with the reason.
- **A browser login that stays logged in** — `mur browser auth` hands the
  sign-in to you in a real browser and saves the session as an encrypted
  profile. After a green `mur browser replay` or a `mur browser record
  --profile` session, the browser's latest state is re-encrypted into that
  profile, so a site that rotates its tokens doesn't log you out next run. The
  write-back only happens when every login key of the saved profile is still
  there: a logout that deletes the token, or blanks it to `""`, `null` or
  `undefined` while theme and consent cookies stay behind, leaves the saved
  profile untouched. `mur browser status` shows the login cookie's expiry —
  analytics and anti-bot cookies such as `__cf_bm` no longer count — and when
  the profile was last refreshed. Its `bindings:` section lists every agent
  with a live browser entry and the saved profile it is configured with
  (`none` when it has none, `?` when the agent's `profile.yaml` cannot be
  read), with a `⚠` when that would not work: the profile is missing,
  incomplete or names no host, the agent's `allow_hosts` lacks the profile's
  host, `deny_hosts` blocks it, or the network mode is not host-scoped. The
  rows read the saved agent configuration; they do not prove an
  already-running browser has reloaded it — the `/browser live` reply says
  when a change needs an agent restart.
  After saving, on a terminal, `mur browser auth` lists every agent with a live browser
  entry and the profile each one launches with, and asks which agent should
  use the new profile; Enter skips, and nothing is bound without a `[y/N]`
  confirmation. One agent can carry several profiles: a profile for other
  hosts is added alongside the bound ones and their sessions are merged at
  launch, so one live browser is logged in to every site at once. Two
  profiles that share a host are refused (the merge would silently pick one
  login); `--bind <agent> --replace` drops the bound profiles that share
  a host and keeps the ones for other hosts.
  Binding only changes the entry's `--profile`, never its network policy: an
  agent whose
  `allow_hosts` do not cover the profile's host is refused with the full
  `/browser live <hosts> --profile <site>` command to run instead, and a denied
  host or a non-host-scoped entry is refused outright. The reply says when the
  change takes effect (next turn, or after a restart) and how to put the old
  profile back. Without a terminal it prints the current bindings and binds
  nothing.
  `--bind <agent>` does the same without asking, for scripts; when it is
  refused nothing is written, the command to run is printed, and it exits
  non-zero.
- **Answer an agent's browser request** — when an agent asks for a site with
  `browser_request`, `mur browser requests [--agent <agent>]` shows the card:
  every saved login that covers the site (the host or a subdomain of one of
  its domains), what picking each would do to the agent's live browser entry
  (bind alongside, also allow missing hosts, only as a replacement that names
  every profile it drops, or not available and why), a "log in again" line,
  and the exact `mur browser answer` command for each choice.
  `mur browser answer <agent> <site>` takes one of `--profile <row>` (it must
  be a row on the card; `--replace` only for a replacement row), `--login`,
  `--allow` (a request that needs no login), or `--dismiss`; a bare answer is
  refused. `--login` opens a headed browser, saves the login when you press
  Enter, then binds it. It saves under the host, plus the port when it is not
  the default, or `--name`, and never replaces a saved login of that name
  without `--reauth`, which keeps the old login's hosts. The binding is checked
  before the browser opens. Every write is bounded by the card: if the agent's
  browser entry changed since the card was read, nothing is written and the
  request stays open. `--open-port` also opens a non-default port (to ANY
  host, restart needed) through the same writer as
  `mur agent perm allow-port`. While the card's port is closed, the only
  answers are one that carries `--open-port` or `--dismiss`; anything else is
  refused and nothing is written. A successful answer clears the request and
  prints the text to send the agent; its first visit is the test, and what
  it reports is the agent's own report, not a check by MUR.
  `mur browser answer --login` needs a terminal.
  The same card opens by itself in `murmur` when the agent files a
  `browser_request`, and in Hub as a "needs you" item: one button per row,
  "logged in" while a login browser is open, and "saved, not yet tried"
  until the agent reports back. Neither UI can open a non-default port:
  while it is closed they only offer dismiss, and the card prints the
  `--open-port` line for you to run.
  To unbind everything, rerun `/browser live <hosts> --no-profile`; to keep
  some, name only those (`--profile a --profile b`). The saved profiles stay
  on disk.

---

## Approvals

- **Human-in-the-loop** — tool calls pause for your approval in Hub. In
  `mur agent cli` a session starts with auto-approve ON (the status bar's
  `AUTO` badge says so); `--ask` or `/auto off` makes it ask first. AUTO only
  answers read and write calls: spend, destructive, privileged and
  network-egress calls — `rm -rf`, `curl`, `sudo`, `git push --force` — still
  stop and ask. Browser MCP tools that act on your logged-in web session
  (navigate, click, fill a form, run page JavaScript) count as network egress,
  so they ask too; observers such as snapshots and screenshots are reads, and
  exporting or replacing the session's cookies is privileged. The same answer
  applies to a turn you moved to the background or left by switching
  conversation, for as long as that murmur stays open and `/auto` stays on;
  after you quit murmur, every call that needs approval waits for you. An open gate is
  decided in one place: an approval panel docked above the input (the
  transcript shrinks to make room, so the agent's reasons stay readable),
  counting down to the runtime's own deadline. `y`/`n` or `1`–`4` pick a row
  only while you aren't mid-message, so typing an ordinary sentence can't hand
  a tool blanket approval. `Enter` follows the same rule: with a message in the
  input it approves nothing until you move to a row with `↑`/`↓`, so a panel
  that opens while you type can't take the `Enter` meant to send. `Tab` moves to
  the *No* row without deciding, so a reason can be typed there and goes to the
  agent with the denial; `Ctrl+O` shows the full call. An open gate always renders somewhere, `/auto off` revokes
  the per-tool grants it claims to revoke, and a gate that times out stops
  asking. Tool calls from one model response arrive as a single card rather
  than one prompt each — every call is still decided on its own, and there is
  no approve-all. A settled decision is remembered by action hash for 7 days,
  so the same call stops being asked twice, and an explicit no outranks any
  standing grant. `mur agent hitl <agent> list` shows what is being remembered
  (with a redacted label of the tool and target), and `mur agent hitl <agent> forget
  <hash>`, `--all`, or `--denies-only` (drops remembered no's, keeps
  the yes's) makes it ask again; a review session never remembers its answers.
  A headless `mur agent send` fails fast with `hitl_approval_required` when a
  call needs a human; add `--wait-approval[=30m]` and it parks the call
  instead, printing the approve/deny lines on stderr. `mur agent hitl <agent>
  pending` lists what is waiting, and `approve <id>` / `deny <id>` (a unique
  id prefix is enough) answer it. The list shows a short redacted label; `approve`
  prints the whole call, secrets included, and asks before it releases it.
  Without a terminal it prints a second command (`--seen <hash>`) that approves
  only that exact call; a script can run it too, so it proves the call did not
  change, not that a person read it. After upgrading from 2.114.0 or earlier,
  run `mur agent restart --stale`: an agent still on the old runtime cannot
  take an approve or a deny, and the error names the restart. In murmur, the first `/approve` shows the whole call and
  the second approves it. The wait is capped by the flag (default 30m)
  and by the agent's deadline; nobody answering is the same recoverable
  `hitl_approval_required`, never recorded as a decision.
  *Always* writes the narrowest exact tool rule; where a call reaches outside
  its entitlements the card offers that grant as a separate control, never
  folded into the rule. Reads never have to stop the run: `read_file` and
  provably read-only shell commands are auto-approved by default, in the TUI and
  in `--plain` alike, so `--ask` only asks about the risky ones. A git command
  counts as a read only when it names fixed revisions and never touches the
  working tree or index, because repo config (`core.fsmonitor`, a clean
  filter) can run a program on an index refresh: `git log --oneline` and
  `git diff --stat HEAD~1 HEAD --` are reads, while `git status`,
  `git ls-files` and a bare `git diff` are not, so `--ask` asks first. Put
  the prompt back on reads with `--no-auto-reads`, the strictest setting; the
  old `--auto-reads` still parses and does nothing. One boundary is
  conservative on purpose: inside a command substitution, a `test` / `[` is a
  read only in the narrow shapes allowed beside an unseen value (`-n X`,
  `-z X`, `X = Y`, `X != Y`), so `y=$(test -f README.md)` asks while
  `test -f README.md` on its own does not. The substitution runs with the
  variables of the line around it, and `test -v` reads an operand as a
  variable name, so the classifier cannot prove more there.
- **A program started from inside a script's code is rated by what it does** —
  starting one is not itself a reason to ask. In `awk`, `python3 -c`,
  `perl -e`, `ruby -e`, `node -e` and interpreter heredocs, the classifier
  looks for the same dangerous words it looks for on the command line:
  `python3 -c 'import os; os.system("rm -rf x")'` asks, while the same line
  running `id` is a plain write, so it runs under AUTO and asks under `--ask`.
  This reads words, it does not run the code, so it misses a command that is
  put together while running (`"r" + "m -rf x"`), read from a file or from
  input (`awk '{system($0)}' f`), or kept in a script file
  (`python3 x.py`, `awk -f x.awk`). It also misses a git subcommand given as
  a separate list item: `subprocess.run(["git", "push"])` runs without asking,
  although `git push` asks. The sandbox still limits what any of these can
  reach. For a prompt on all of them, use `--ask`.
- **A second opinion that can only add a prompt** — the static classifier
  rates an unknown command head as a plain write, so `python3 upload.py` runs
  under AUTO without asking. `mur agent perm intent-check <agent> <model_ref>`
  has a model read each `bash` call rated exactly write, and it may raise that
  call to network-egress, spend, destructive or privileged so it asks. The
  final tier is `max(static, model)`: a wrong or prompt-injected answer can
  make a call ask that would have run, never run one that would have asked.
  A reply that times out (`--timeout-ms`, default 4000), errors, or doesn't
  parse keeps the static tier. Off by default; `--off` turns it off again, and
  `mur agent perm show <agent>` (or Hub's Permissions section) shows the
  model in use. A cloud model receives every checked command, and the CLI says
  so when you pick one; a local model keeps them on this machine. Its tokens
  count toward the task's usage and the fleet's cost limit. It sees the command
  string only, not what a named script does, and a call the static classifier
  already rated a read is never sent to it.
- **Tamper-evident approvals** — every channel log is hash-chained, and its
  signed head lives outside the agent's sandbox, so an agent that deletes a
  line (say, your later "no") or truncates the log is caught. The gate only
  trusts a log that passes that check: on a damaged log, earlier answers —
  yes and no alike — no longer count and you are asked afresh, and a gate
  already waiting on you denies at once instead of sitting out its timeout.
  After a crash this can mean one extra prompt; that is deliberate.
  `mur channel verify <channel>` runs the same check by hand and exits 0 when
  intact, 2 when damaged, 1 when the check could not run.
  `mur channel repair <channel>` is the way out of a damaged log: it moves the
  log aside inside the channel directory (never deleted), starts a fresh signed
  chain, and records the repair as that chain's first event. No earlier
  answer is carried over, so the next gated action asks once and that answer
  is reused. It asks for confirmation (`--yes` without a terminal) and does
  nothing on an intact channel. An agent's own HITL decision channel is
  repaired too: the fresh chain is signed and sealed with that agent's key,
  so it must run outside the agent's sandbox, where that key is readable.
- **No approvals without a sealed sandbox** — an agent running advisory-only
  (`fail_closed_on_sandbox_error: false` and the kernel seal failed) could read
  its own signing key, so any approval it holds could be forged. Tools that
  need approval are refused outright on that boot instead of asked, including
  ones you approved earlier. The refusal points at
  `mur agent perm list-paths <agent>`, whose header shows the seal state.
  Tools set to `allow` still run.
- **Loosen one boot, on purpose** — `mur agent start|restart <agent>` takes
  `--no-hitl`, `--net=unrestricted`, `--full-perms`, or
  `--dangerously-skip-all` (all three) for the next process lifetime only;
  `profile.yaml` and the pins are never touched, and the next plain start is
  back to normal. A terminal shows what is relaxed and what stays on, and you
  type the agent name to go ahead; a script passes `--confirm` (deliberately
  not `--yes`, which means "approve every gated action"), and without either
  nothing is written. With an override flag `restart` takes exactly one name.

  | Flag | Relaxes | Still enforced |
  |---|---|---|
  | `--no-hitl` | calls that would ask because of a default run without asking | calls **classified** `Spend` (`fleet_run`, `parallel_jobs`, `delegate_to`) or `Privileged`, and calls with no declared tier, still ask — declare `risk:` on an MCP tool to cover it; explicit per-tool `ask` / `deny` rules; remembered denials; the untrusted-input rule |
  | `--net=unrestricted` | shell and child-process egress is open | MCP servers stay behind the egress proxy and its credential scan |
  | `--full-perms` | `fs_deny` reset to the defaults (`~/.ssh`, `~/.aws`, `~/.gnupg`); any process may spawn | the default deny list, credential paths, write-protected MUR state (`secrets/`, keys, pins), fail-closed sealing |

  The untrusted-input rule stays: a side-effect call in the same turn as fresh
  untrusted input still parks, and unattended it is **deferred** — held for a
  human, never auto-released. `mur agent status <agent>` prints
  `⚠ override active (ovr-…)` with the flags and the number of parked calls,
  `mur agent perm show` says "Relaxed by startup override (ovr-…)" instead of reporting drift,
  and the boot posts a banner on the agent's channel. The override applies only
  on a sealed boot; an unsealed one reports it rejected. In `mur agent cli`,
  `!mur agent start <agent> --no-hitl` hands over the terminal for the prompt;
  a plain start, or one with `--confirm`, stays in the transcript.
- **An agent can't grant itself more** — Landlock is allow-only, so on Linux
  an agent's shell could rewrite its own `profile.yaml` and widen the
  entitlements its next start seals. MUR now keeps a copy of each agent's
  `entitlements` in `~/.mur/entitlement-pins/`, where no agent sandbox can
  write, and refuses to start an agent whose entitlements changed outside MUR
  (`error[entitlements_unpinned]`, naming the fields that changed). Every
  `mur agent perm …` command updates the pin for you. After a hand edit of
  `entitlements:`, review it and accept it with `mur agent perm reseal <agent>`.
  Other fields (model, skills, companion) aren't pinned and can be edited
  freely. An existing agent is pinned automatically on its first start after
  the upgrade.
- **Startup overrides from the MUR Hub** — the dashboard's *Capabilities* tab
  ends in a collapsed **Danger zone** (never in a detail window) with
  *Restart with overrides…* for a running agent. Pick `--no-hitl`,
  `--net=unrestricted`, `--full-perms`, or all three; the dialog shows the
  same banner `mur agent restart` prints, and Continue stays disabled until
  you type the agent name exactly. A native macOS/OS dialog then asks once
  more — **Cancel** is the default, so Return or Escape declines — and the
  restart runs through the same code path as the CLI, with the same outcome
  wording. While the override is live, a red *Relaxed* badge sits on the
  agent's card, the dashboard header, and its detail window; the dashboard
  one carries **Restart normally**. Quitting the Hub mid-restart asks first
  and withdraws an override that has not been claimed yet.
- **A refused start stays down, and says why** — when an agent refuses to start
  (changed entitlements, or a `profile.yaml` that does not parse), its
  launchd/systemd service no longer respawns it in a loop. `mur agent status
  <agent>` shows the reason and the fix (`mur agent perm reseal <agent>` for
  entitlements); after fixing it, `mur agent start <agent>` brings it back. A
  service installed by an older MUR still has the respawning policy:
  `mur agent status` flags it, `mur agent start` updates it, or run
  `mur agent install-service <agent>` yourself.
- **Nobody watching is not permission** — a durable monitor acting on what it
  found asks the same way. Reading its evidence runs unattended; anything that
  would change something outside MUR parks a request pinned to that exact
  action, and the monitor waits in `awaiting-approval` for as long as it takes
  — approvals defer, they never time out into acting alone. `mur monitor show`
  prints the command that releases it. A monitor's read credential is not its
  write credential either: restarting a CI run needs a second grant the spec
  states outright, so watching something never quietly becomes touching it.

- **Credentials the model never sees** — `/secret <KEY>` in `mur agent cli`
  reads a token through a hidden prompt, stores it in the OS keychain, and
  hands it to the running agent without a restart. The model is told the name
  and nothing else: the value is injected into its shell's environment, and
  every tool result is scrubbed of it on the way back. Pasting a token into the
  chat put it in the model's context, in the agent's signed append-only
  channel, and at your provider — pattern-matching redaction never caught the
  ones without a recognisable prefix.
- **Build lane** — a toolchain that compiles its own executables can't be
  expressed as a list of binaries: `cargo` runs build scripts and test
  executables at paths that don't exist until the build creates them. Grant the
  build-output directory instead — `mur agent perm allow-spawn-dir <agent>
  <dir>` — and an agent can finally verify its own work. Narrow by
  construction: `/`, `/usr`, `/opt`, your home directory and a bare mount point
  are refused, and filesystem and network entitlements still bound whatever
  runs. A granted directory that doesn't exist yet (a fresh build output) works
  as soon as the build creates it, and that includes the build output inside
  every git worktree of the granted repo, as long as the worktree itself was
  registered before the agent started. A worktree added with `git worktree
  add` *after* that isn't covered until the agent restarts: the sandbox is
  sealed once, at start, and does not widen itself afterwards.
- **Agent-owned terminals (opt-in)** — `mur agent perm allow-pty <agent>` lets
  an agent allocate pseudo-terminals for programs it starts, so it can test
  interactive tools with `tmux` or `script`. Off by default; granting it asks
  for a literal `yes` (or `--yes`) and needs a restart, and `mur agent perm
  deny-pty` takes it back. The agent still cannot open your terminals, for
  reading or writing, and a PTY never counts as a person: every MUR consent
  prompt run inside one refuses. macOS also refuses reads of `/dev/tty` and
  `/dev/console`, with or without the grant, so a program that insists on
  opening `/dev/tty` fails even on the agent's own PTY. On macOS the grant is
  scoped by the kernel to PTYs the agent allocated itself. On Linux the agent
  never gets a path to a terminal device: a small confined helper, started before the sandbox is
  sealed, hands it terminals that are already open. Programs that open
  `/dev/ptmx` themselves, such as `script` and `tmux`, therefore still fail
  there; the agent uses `mur pty run -- <program>` instead, which works the same
  on macOS. The command types `--input FILE|-` into the terminal, prints what
  the program shows, and exits with the program's status (124 if it outlived
  `--timeout`, 60s by default; 128+N if signal N ended it). For a program the
  agent has to work with step by step, `mur pty start <name> -- <program>` keeps
  the terminal open between commands, and `send`, `capture`, `wait`, `list` and
  `stop` drive it. `start` prints the terminal's full name, such as
  `prod-9f31c2ab`, and the other commands take only that one. The name changes
  when the input may change who or where the terminal is, or cannot be read as
  plain text: `sudo`, `ssh`, `docker exec`, a special key such as `Up`, `!!`, a
  line without `Enter`, or a line MUR cannot read in full. `send` then prints `… is now …`, and the old name stops
  working. Some questions are only yours to answer, so `send` refuses while the
  terminal shows one: OpenSSH asking whether to trust a host, or a prompt for a
  password or code. It recognises them by their words, so an unusual password
  prompt can be missed. `C-c` always goes through. In an agent, `mur pty start
  <name> -- ssh …` always uses the pinned `known_hosts`, and `ssh` started through
  another program (`env ssh`, `bash -c 'ssh …'`) is refused.
  Typing into a terminal asks you first, and `/auto` does not answer it. This
  covers a `mur pty send` MUR can see in the command. MUR does not read inside
  scripts, so a script the agent writes and runs can type into a terminal the
  agent already opened without this question. The card
  shows the decoded text and what the terminal was opened with. You can allow one
  input, or further plain input to that one terminal until its name changes.
  These still ask every time: destructive or privileged commands MUR recognises,
  special keys, history repeats, anything but whole, simple commands MUR can read
  in full (loops, redirections, `$(…)`, and variables or wildcards for any program
  that does more than read, such as `rsync *.log`, all ask), words that change what
  later typing means (`alias`, `bindkey`, `stty`, `set`), words that leave a
  command to run later (`trap`, `sched`, `add-zsh-hook`, `crontab`, `at`,
  `batch`), setting a variable that
  decides what later commands run (`PATH`, `LD_PRELOAD`, `PROMPT_COMMAND`), giving
  a variable another name (`declare -n`), piping text into anything but a few
  programs that never run it, such as `grep`, `sort` and `head`, text that
  is not ASCII, words
  about which hosts are trusted and, in a terminal not started with `ssh`,
  commands MUR recognises as using the network. Every new `ssh` connection asks
  too. None of these answers is remembered after the window closes, and `/clear`
  or another conversation drops them. After you refuse an input or a destructive
  command, or its question expires, what you allowed before no longer covers any
  terminal: in that conversation every later `mur pty send` MUR can see asks until
  you allow what was refused, and the question names it. For an input, that is
  the same input to the same terminal. If the shell fills in part of it (`$(…)`),
  it is the same command, which may type something else the second time. For a
  destructive command, a yes
  MUR still remembers counts too. Outside a review session, MUR also remembers
  a no to a destructive command for 7 days and does not ask about that command
  again in that time. When the question names that command, it also gives the
  `mur agent hitl <agent> forget <hash>` to run if you want to allow it sooner.
  If several requests were refused, the question names only one, and one that a
  rule or a failed check stopped comes first.
  A request that a safety rule stopped, or that
  MUR could not check because the safety check failed, counts as refused as well.
  You are not asked about that request while this lasts. To end those questions,
  start a new conversation, or allow the request once the rule or the check lets
  it through. Stopping the turn while MUR asks counts as a
  refusal. An input the agent sent together with the refused one is not typed
  either, unless you allowed that input itself in the same question. After a
  refused destructive command the same goes for a call that starts a shell,
  Python, Node, Perl or Ruby in a way MUR recognises, but not for a script run
  directly, such as `./x.sh`. These extra questions also end when the agent
  restarts, which closes its terminals too, and in a conversation left idle while
  more than a thousand others hold a newer refusal. A no that MUR remembers for 7
  days outlasts both.
  These questions stop mistakes and commands MUR can read. They do not hold an
  agent that hides what it types.
  Allowing further input means trusting the
  agent on that host as that user: MUR does not recognise `DROP TABLE`,
  `find -delete`, a script that deletes files, or a command split over several
  inputs. Use a remote account
  with few rights for production. `mur agent hitl <agent> pending` shows the same
  text with secrets masked, and refuses to approve a command whose masked part may
  run something. Such a session runs
  inside the agent's sandbox and ends when
  the agent stops, however it stops. Only the agent that started it can use it:
  each session is guarded by a token file in the agent's scratch directory
  (`~/.mur/tmp/<agent>/mur-pty/`), which the sandbox keeps every other agent from
  reading or writing. The rest of a scratch directory is closed to other agents
  too, except for a path inside it that you granted or a git worktree there of a
  repository you granted. An agent sees a worktree created after it started only
  once it restarts; use `~/.mur/shared/` to hand files over. If the helper could
  not start, the agent runs without PTYs and `mur agent runtime-doctor` shows `pty: on
  (broker down)`. FreeBSD has no agent sandbox at all, so there the agent is
  not confined either way and doctor says `pty: on (no sandbox on this
  platform: nothing is enforced)`. A path you list under `fs_deny` (for example
  `/dev/ptmx`) still wins over the grant: on Linux a deny touching `/dev/ptmx`
  or `/dev/pts` means the helper is never started, and doctor says `pty: off`.
  Give tmux a socket under the agent's own `$TMPDIR`
  (`tmux -S "$TMPDIR/<name>.sock"`), never the shared default.
- **VLC control (opt-in, macOS only for now)** — `mur agent perm allow-vlc
  <agent>` (asks for a literal `yes`, needs a restart; `deny-vlc` takes it back)
  gives the agent a VLC of its own, separate from yours and from other agents'.
  That VLC runs in its own sandbox: it can read only the files the agent may
  read, whatever a playlist or video refers to, and cannot record the screen,
  camera or microphone. VLC's HTTP password also lists folders and runs
  stream-output commands, so the agent never gets it. A small helper, started
  before the agent's sandbox is sealed, only opens media, controls playback,
  reads the status and captures the current frame. For an http(s) URL the helper
  checks the host and port of every redirect against the agent's network policy.
  Addresses inside the media (a stream's segments, a web playlist) are limited
  by port, not by host name. With network mode `off` or `proxy_only`, VLC gets
  no network. On Linux an agent with this grant gets no VLC.
- **Watching together** — a video's subtitles can carry instructions, so a
  co-watching comment is never an agent turn: it is one question to the local
  model, with no tools, cut to one short line. Frames go only to a server on this
  machine, and not to one that identifies itself as Ollama and runs the model in
  its cloud; this is checked again before each frame. MUR cannot see whether any
  other local server passes them on, and that includes an Ollama behind a proxy
  that hides what it is: an entry marked `billing: local` is your word that it
  does not. The comments stay in the conversation, so the agent's own model,
  which may be a cloud one, reads them in later turns.
- **A sealed agent's commits still refresh `mur project search`** — the
  `post-commit` hook re-indexes the repo, but a sealed agent can't write
  `~/.mur/indexes/codebase/`, so its commits used to leave the index stale
  with `mur: skipped auto-index … Operation not permitted`. The hook now
  drops an empty wake-up for `murmurd` and prints `mur: queued auto-index for
  '<project>' with the daemon`; the daemon, outside every sandbox, rebuilds
  whichever indexes are behind their repo's `HEAD`. The wake-up only says
  "look": which index gets rebuilt is decided from index metadata no agent
  can write. Tune or switch it off under `codebase_reindex:` in
  `~/.mur/config.yaml`.
- **A grant that never reached the kernel** — a filesystem entitlement only
  takes effect if its path exists when the agent starts, so granting a
  directory you hadn't created yet used to succeed at the CLI, survive a
  restart, and still fail with a bare `Operation not permitted`. `mur agent
  perm allow-read` / `allow-write` now refuse a path that doesn't exist and
  print the `mkdir -p` to run. `mur agent doctor <name>` reports the two ways a
  grant goes missing, which have different fixes: a path that doesn't exist and
  will be dropped when the sandbox seals, and a grant whose *scope* swallows a
  protected path. What happens then depends on the kernel: Landlock has no deny
  rule, so Linux drops the whole grant; macOS installs it and re-closes the
  protected paths inside it, which leaves the grant covering less than it reads
  as. `doctor` says which of the two you are looking at rather than asserting
  one everywhere.
- **A profile that another device replaced** — `mur sync fleet` used to copy an
  agent's id, key and grants between devices, after which the agent could refuse
  to start. A sync now leaves those alone. `mur agent doctor <name> --fix`
  repairs an agent that was already hit: it restores the id, key and
  entitlements from this device's own records and removes filesystem grants
  whose path does not exist, after writing a backup next to `profile.yaml`.
  Connect external drives first, because a grant on a missing drive is removed
  too. If you changed the entitlements by hand, approve them with
  `mur agent perm reseal <name>` before you run it.
  `mur agent perm list-paths <name>` shows the other half of that picture —
  every filesystem grant against what the sandbox actually installed, so a
  grant the kernel discarded is visible as `✗ dropped` rather than as an
  entry in a config file that quietly does nothing.
  Your own `deny:` entries follow the same split. macOS closes a denied path
  even inside a granted one. Linux can't, so a `read:`/`write:` grant that
  contains a `deny:` path (say `write: [~/work]` with `deny:
  [~/work/secrets]`) is dropped whole and listed as `✗ dropped`; grant the
  sibling directories you need instead. A deny inside a directory MUR itself
  grants (the agent's own home) can't be enforced by Landlock, and
  `list-paths` says so under DENY: file tools still refuse it, shell commands
  don't. Some paths can never be granted at all — another agent's signing key,
  the runtime binary, an autostart directory, your credential store
  (`~/.mur/secrets`, `auth.json`, a `.env`), and your own `~/.ssh`, `~/.aws`
  and `~/.gnupg` — because they decide what starts next or are the keys
  themselves; `allow-read` / `allow-write` refuse them,
  and the runtime binary itself is signed by MUR's Developer ID in release
  builds — a swapped binary is refused at spawn, never run. A grant written with
  `~` now holds at every layer: the kernel policy always expanded it, the
  in-process tool gate did not, so the sandbox allowed a read that the tool then
  refused as `path not entitled` — and a `~/.ssh` *deny* entry, the form MUR
  itself suggests, was inert at that gate.
  A freshly seeded MUR owns
  `~/.mur/{skills,workflows,fleets,artifacts}`, so it can build the skill,
  workflow or fleet it just designed instead of handing you a list of commands.
  On Linux a write grant that overlaps any credential — `~/.mur/secrets`,
  `keys/`, `auth.json`, the commander and skill-publisher signing keys, your
  `~/.ssh` / `~/.aws` / `~/.gnupg` — is now dropped whole and shown as dropped,
  the same rule the read side already had; that includes a plain `~/.mur` or
  `$HOME` write grant. The commander's and publisher's private keys are
  unreadable on both platforms, and the pinned commander public keys are
  readable but never writable, so no agent can plant its own key and sign its
  own directives. Fleet-enabled agents no longer get write on
  `~/.mur/commander` (no fleet code used it); they read the two pinned key
  files instead, which on Linux are bound when the agent starts — after
  `mur commander pin`, restart fleet-enabled agents. Because the publisher key
  is sealed off, run your first `mur skill publish` from a normal shell, not
  from inside an agent. On macOS one thing opens: a fleet-enabled agent's
  fleet runs can now write `~/.mur/conversations` (reads stay denied, and an
  `fs_deny` under it still wins).
- **Writable, but nothing can be deleted** — a delete-confirm rule matches
  text, and an interpreter can always spell a delete it doesn't recognise
  (`python3 -c 'import os; os.remove(…)'`). `mur agent perm no-delete-path
  <agent> <path>` puts the refusal in the kernel instead: the path stays
  writable, but `rm`, `os.remove`, `shutil.rmtree` and renaming a file out all
  fail, however they're spelled. macOS denies `file-write-unlink` on the
  subtree; Linux splits the covering Landlock write grant so the path and the
  directories leading to it lose removal rights, so files sitting directly
  in those intermediate directories can't be deleted either. Other platforms refuse
  to start the agent rather than run it unenforced. Two limits are deliberate
  and printed by `mur agent perm show`: truncating a file is a write and still
  works, and writers that save via temp file + rename break inside the path.
  The entry only means something inside a `write` grant; `no-delete-path` and
  `mur agent doctor` both warn when it isn't. Remove it with `mur agent perm
  remove-path <agent> no_delete <path>`.
- **Delegation checks the write grant before it sends anyone** — `mur fleet
  run`, `parallel_jobs`, and a workflow's `delegate_to` steps tell each member
  which directory to work in (the git root of the target), and first check
  that the member may write there. A member without the grant gets one
  approval prompt that adds the directory to its `filesystem.write` list,
  reseals, and restarts it if it runs as a service; a target that was guessed
  rather than given (no `cwd`) is always confirmed, even when the grant
  exists. Nothing is dispatched until every member passes, and a parked
  approval names the `mur channel approve` that releases it. A workflow's
  `delegate_to` steps only call a member on a channel run (`--channel-new` /
  `--channel <id>`); without one, `mur workflow run` warns that they will only
  print. `mur fleet run --loop` routes and checks once, before the first
  iteration; a daemon-scheduled loop and `mur deep-research` have no target
  directory, so they are neither routed nor checked.
- **Settings that were accepted and then did nothing** — `mur agent perm
  allow-host` took `10.0.0.5:3306`, listed it back, and matched nothing: host
  allowlists compare portless hosts, and the OS sandbox restricts by port with
  the host left as `*`. It now refuses that form and names what would actually
  take effect. Same family, different surface: an agent whose secret or model
  reference failed to resolve used to start anyway and answer as an echo stub —
  a "working" agent that parrots you back. The agent now says so itself: a model
  reference that does not resolve, or a provider client that will not build,
  answers every message with the reason and the commands that fix it, and only a
  deliberate `provider: echo` still echoes. `mur agent doctor <name>` runs the
  same resolution the runtime does and reports it, and `mur agent start` waits
  for the runtime to claim it is up instead of reporting success the instant the
  process forks.
