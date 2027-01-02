# agentq

[![CI](https://github.com/tavurth/agentq/actions/workflows/ci.yml/badge.svg)](https://github.com/tavurth/agentq/actions/workflows/ci.yml)

agentq is one job queue for many coding agents sharing one machine. An agent
submits a heavy job (a build, a test run, a GPU render, a lint), gets a ticket
at once and keeps working; one runner merges and runs the requests in lanes
and hands each agent its own result, log and exit code. Agents claim the files
they edit, so nobody's build trips over someone else's half-written change,
and the owner can pause the queue, give one agent priority, and approve what
agents may not do alone with a finger on Touch ID.

![agentq board: three agents' claims (one unready), a running build, two tests waiting on the unready files, one agent with the owner's priority and another's priority request waiting for the owner](docs/board.png)

[Why](#why) · [Install](#install) · [Quick start](#quick-start) ·
[Find a queue](#find-a-queue) · [Non-Rust projects](#non-rust-projects) · [Commands](#commands) ·
[Config reference](docs/config.md) · [Extensions](#extensions) · [Platform status](#platform-status) ·
[The owner's gate](#the-owners-gate-and-its-threat-model) · [State](#state) · [Building](#building)

## Why

Run five coding agents in one working tree and they all build at once: they
fight over one `target` folder and one build lock, compile the same crates
many times over, saturate the GPU and make the owner's own window crawl, and
fail on each other's half-saved files, then spend their time debugging errors
that are not theirs. agentq puts every heavy job behind one runner:

- **Lanes.** Each kind of job runs in a lane (`build`, `gpu`, `light`, or
  whatever the project names); each lane runs `slots` things at once beside
  the others, so a long render never blocks a quick lint.
- **Claims and readiness.** Agents claim the files they edit and say when a
  change across files is whole (`unready` / `ready`). A job waits (up to a
  limit) on another agent's unready files in what it reads; changed files are
  also checked without asking: Rust parsed, the project's own parser run
  (`readiness.parsers`), brackets matched (outside comments and quoted
  strings), quiet for a while.
  A job whose build fails only in another agent's file waits for that file
  instead of failing, and the board names the file and its claimer.
- **Estimates.** Every job says when it should start and how long it takes,
  from past runs.
- **The owner.** `hold` cancels active work and pauses starts in held lanes, and `go` resumes queued work; `priority` puts one agent's
  jobs first for a while; commands the config gates need the owner's approval,
  and agents may ask for them.
- **Cargo, optionally.** With a `[cargo]` section: requests of one shape merge
  into one cargo invocation (`cargo test --no-run` once, then each requester's
  test binaries run apart with its own filter), binaries are fingerprinted from
  cargo's dep-info so a run builds only when its sources moved, and compile
  errors are put to the file and the agent claiming it.
- **Related jobs.** [Dependencies, groups and safe sharing](docs/workflows.md)
  let a pipeline wait on results, supersede old previews and inspect failures.
- **Machine budgets.** [Resource admission](docs/resources.md) lets several
  projects share CPU, memory, GPU and disk capacity and yield to an
  interactive program.
- **Local control.** The runner wakes on submissions and completions.
  [Unix socket roles](docs/control.md) let another account inspect or
  control a queue. JSON remains the default. [Optional redb storage](docs/database.md)
  adds transactional indexes and offline migration.

## Install

```sh
git clone https://github.com/tavurth/agentq
cargo install --path agentq
```

The repository uses SHA-256 object IDs, which cargo's own git fetcher
cannot clone yet: `cargo install --git` fails with "unknown remote object
format 'sha256'", and with `net.git-fetch-with-cli` it fails with
"mismatched algorithms: client sha1; server sha256", because cargo makes
its local copy as SHA-1 either way. A plain `git clone` works (tested with
git 2.55 and cargo 1.100).

Building from source needs Rust 1.97 or later. Run a worker on macOS or
Linux, or [use a Windows, Linux or macOS client](docs/remote.md).
A script-only installation can use `cargo install --path . --locked --no-default-features`.
The installed executable needs the tools your project runs.

Set `measure = true` under `[resources]` to record elapsed time, CPU time
and peak memory. Run `agentq resources` to see recent commands and how
closely they match previous runs. GPU time appears when the job reports it.

Set `learn = true` to enable measurement and [adaptive scheduling](docs/resources.md#command-history-and-queue-order).
The worker sizes reservations from sampled jobs and uses similar commands
to estimate run times. Lighter jobs can move ahead within a priority tier.
After 32 seconds, older tickets take precedence in ticket order.

Compare [scheduling policies](docs/simulation.md) on recorded history
before changing a live queue.

## Quick start

With no config at all, agentq runs on built-in defaults: one lane, a `run`
kind that queues any command line, and its state in `.agentq/` at the root of
the enclosing git repository (or the current folder):

```sh
agentq submit --agent ada run python3 -m unittest
```

For kinds of your own, write an `agentq.toml` in your project:

```toml
[kinds.test]
mode = "script"
command = ["npm", "test", "--", "{args}"]
estimate_s = 60

[kinds.lint]
mode = "script"
command = ["scripts/lint.sh"]
lane = "light"
estimate_s = 5
```

Keep the state out of git, then submit and wait:

```sh
echo .agentq/ >> .gitignore
T=$(agentq submit --agent ada test auth | head -1)   # the ticket is the first line
agentq wait $T                                       # its result; exits with its code
agentq board                                         # what runs, what waits, and when
```

Tell your agents the same three lines (in their instructions file, say):
submit heavy jobs with `agentq submit --agent NAME`, wait on the ticket, and
claim the files they edit:

```sh
agentq claim --agent ada src/auth --next "test auth" --in 15m
agentq unready --agent ada     # while a change spans several files
agentq ready --agent ada       # when it is whole again
```

Usually one ticket is enough. Start `agentq wait TICKET` once and resume
the same terminal session if your tool yields. Add `--progress` for queue
changes on stderr. Use `agentq why TICKET` to investigate a delay.

For several independent jobs, use one wait for the group.

```sh
agentq wait t1 t2 t3 --any  # first completed ticket (default)
agentq wait t1 t2 t3 --all  # print each result as it arrives
```

`--any` returns the earliest finished job's exit code. Other jobs continue.
Leave completed tickets out of the next wait. `--all` returns the first
nonzero exit code in completion order, or zero if all passed. Ties follow
argument order. Repeated IDs count once. `--timeout S` covers the whole
wait and exits 124 with the remaining statuses. Multi-ticket waits require
an updated runner. If a busy runner reports an unknown `wait-many` command,
let active jobs finish so it can switch to the new executable.

The socket runner gives a tip on the fourth `wait`, `why` or `result` in
30 seconds across all tickets in one agent session. It counts `board`
separately. Each reminder has a five-minute cooldown. Resuming a wait
doesn't count. See [waiting and reminders](docs/control.md#waiting-and-reminders).

Agents name themselves with `--agent NAME` or `AGENTQ_AGENT` (the prefix is
configurable). `agentq help` lists every command.

### An agent asks for priority

```sh
$ agentq priority --agent ada --for 30m --why "finishing the auth refactor before review"
ada has priority for 30m00s: its queued jobs start first in each lane; ...
```

With Touch ID the owner sees the system's dialog with one short line from
agentq itself, "ada asks: priority for 30m"; the agent's words are on the
board and in `requests`, not in the dialog. The agent waits up to a minute for
the answer. An agent's process often cannot show a dialog at all (it runs
outside the owner's login session, or in a sandbox); then the request waits,
and the runner puts it to the dialog itself as soon as it sees it, one request
at a time, provided the runner runs in the owner's session (see below). Where
no dialog can be shown anywhere (over SSH, say), the owner decides at their
terminal:

```sh
$ agentq priority --agent ada --for 30m --why "finishing the auth refactor"
agentq priority: asked the owner: request r1 waits for them (`agentq approve r1` or `agentq refuse r1` at their terminal), expires in 30m00s; ...
$ agentq approve r1            # the owner, at their own terminal
```

### The runner in the owner's session

The runner shows the dialog only if it was started inside the owner's login
session. A runner that `submit` started from an agent inherits the agent's
context, and the board then says it cannot show the dialog. On macOS, run the
runner as a LaunchAgent so it always starts in the owner's session, and stop
agents from starting their own (`AGENTQ_NO_AUTOSTART=1` in their environment).
Save this as `~/Library/LaunchAgents/dev.agentq.myproject.plist` with your
paths, then `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.agentq.myproject.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.agentq.myproject</string>
  <key>ProgramArguments</key>
  <array><string>/Users/YOU/.cargo/bin/agentq</string><string>run</string></array>
  <key>WorkingDirectory</key><string>/Users/YOU/src/myproject</string>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>30</integer>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>/Users/YOU/src/myproject/.agentq/runner.log</string>
</dict>
</plist>
```

launchd starts the runner again whenever it exits (idle, or replaced by a
rebuilt binary). `launchctl bootout gui/$(id -u)/dev.agentq.myproject` stops it.

## Find a queue

Each running agentq registers its project by the name of its root folder.
For a project called `studio`, run any of these from another directory.

```sh
agentq studio                   # show the board
agentq studio watch             # follow running and queued jobs
agentq studio where             # check the root, config and runner PID
agentq --project studio board   # explicit form
```

Registered aliases take precedence over live names. If two runners share
a name, use `--config PATH` to choose the project. Use `--project NAME`
when a folder name matches a command such as `watch`.

When no runner matches, agentq also looks for `$HOME/src/NAME/agentq.toml`.
For other locations or access from another account, see
[project discovery and shared installations](docs/workflows.md#find-the-intended-queue).

## Non-Rust projects

Everything but the `[cargo]` section works for any language: the lanes,
claims, readiness, estimates, limits and the owner's gate. A TypeScript or
Python project writes script kinds and gives its agents the same three
lines (submit, wait, claim):

```toml
[kinds.test]
mode = "script"
command = ["npm", "test", "--", "{args}"]
lane = "light"
estimate_s = 60

[kinds.lint]
mode = "script"
command = ["npx", "tsc", "--noEmit"]
estimate_s = 30

[readiness.parsers]
# the project's own parser, run on each changed file from the root and
# cached until the file or this config changes; a nonzero exit means the
# file is not ready, the first line of its output the reason:
ts = ["npx", "tsc", "--noEmit", "{file}"]
py = ["python3", "-m", "py_compile", "{file}"]
```

With no parser configured, `readiness.brackets` gives the cheap check
(brackets matched outside comments and quoted strings). What stays
cargo-only: merged builds, binary fingerprints, and compile errors routed
to the files' claimers. A project with its own build system can go further
with a custom kind handler (see [Extensions](#extensions)).

## Commands

```text
submit --agent NAME [--needs N] [--expect 20m] KIND [ARGS]   queue a job; ticket first, then its ETA
wait TICKET... [--any|--all] [--timeout S]  first result or stream all
result TICKET [--json] / log TICKET   its result now (--json: as JSON) / its whole log
cancel TICKET [--cascade]     cancel one request or also its dependents
group NAME / cancel-group NAME [--cascade]  show progress or cancel outstanding work
where / doctor / why TICKET   project selection, health, scheduling reasons
watch [--once]                unfinished tickets
history / stats               filter by --agent NAME, --group NAME, --today, --limit N
events [--since ID] [--follow]   ticket transitions
replay [--until ID]           recorded ticket states at an event cursor
resources                     capacity, reservations and measurements
pause [--reason WHY]          pause new starts in held lanes while active jobs finish
yield [on|off]                leave room for interactive work
stop                          stop an idle runner, preserving its queue
migrate                       offline conversion of JSON state to redb
board [--json]                hold, runner, claims, requests, running, queued with ETAs, recent
kinds                         the kinds and their lanes
claim --agent NAME PATHS... [--next WHAT --in 15m]
unready / ready --agent NAME [PATHS]
release --agent NAME [PATHS]  drop claims (all, and the plan, with no paths)
claims [--stale] [--json]     who claims what; --stale: when each would be released
notices --agent NAME [--all]  your news not yet seen (reading marks it seen, nothing is
                              deleted); --all: the whole archive kept
hold [--reason WHY] / go      owner cancels active jobs and pauses starts / lift it
switch [NAME [on|off]]        the owner's switches, which jobs read
priority AGENT [--for 30m]    the owner: AGENT's jobs start first (ends by itself)
priority --agent ME --for 30m --why WHY   an agent asks for its own
priority off [AGENT]          the owner ends one or all; an agent may end its own
requests                      requests put to the owner, the last day
approve ID / refuse ID [--why W]   the owner decides a waiting request
fingerprint KIND|BINARY       a cargo binary's sources now and its last build
run / prune                   the runner (submit starts it) / old logs dropped
```

## Limits that follow the estimate

Every running job is judged against its own estimate each second. Past
`limits.warn_after` times it (and `warn_floor_s`) it is overdue: the board says
`overdue 6m00s of ~37s`, its result and notes say against what, and its
requester and `limits.tell` (the owner) get a notice. Past `stop_after` times
it (and `stop_floor_s`) it is stopped, its exit recorded as `stopped: 30 times
its estimate of 37 s (the kind's limit is 3600 s)`, and its time is not kept
for estimates. Only a strong estimate stops a job: `--expect` at submit, or
the median of at least `strong_runs` passed runs of the same request (kind and
arguments). Anything else (other requests on the same packages, the kind's
runs, its guess) is weak and only warns. A merged build is judged by its
longest request's estimate, asks in one process by their sum, each
requester's test binaries by its own; a job on a built binary from its run,
not its binary's build. The kind's `timeout_s` stays the ceiling.

## A script's own build, and a file that breaks others' jobs

A script kind that compiles (a check script running `cargo test -p app --lib
FILTER`) names its crates in `packages` and its own build in `prebuild`, the
cargo command without `-p` (`["test", "--no-run", "--lib"]`). Before the
script runs, the queue runs that build once for each package with cargo's
JSON messages and the script's environment, so the script finds everything
built and pays nothing twice. Its errors are put to their files and the
agents claiming them, as in a cargo job, never left as the script's
`no result (exit 101)`:

- an error in the requester's own file or an unclaimed one fails the job:
  `failed to compile: crates/x/src/y.rs:42 (unclaimed): error[E0425]: ...`,
  then `the script did not run`;
- when every error is in files other agents claim, the job is not failed. It
  goes back to the queue, `waiting on canopy: crates/x/src/y.rs:42 (its build
  fails there; ...)`, and is tried again when one of those files changes (and
  has been quiet `readiness.quiet_s`), its claim changes, or its claimer says
  `ready`. The claimer is told at once (`notices`, its next `submit` and
  `wait`), and the board lists the file under `breaking others' jobs`. After
  `limits.blocked_tell_s` the claimer and `limits.tell` are told again; after
  `blocked_max_s` the job fails with the errors put to their files.

The same applies before: a script with `packages` is held by another agent's
unready or unparsed source in those crates (tiers 1 to 3), and without
`prebuild` by the `cargo check` of tier 4 when `check_before_build` is on.
A cargo job's merged build already fails no requester for another's crate.

## Config reference

Use `agentq where` to verify [project discovery](docs/workflows.md). The
working directory and executable location are both searched. You can also
select a configuration with `--config PATH` or `AGENTQ_CONFIG`. Paths in
the configuration are relative to its folder. See [the configuration
reference](docs/config.md) for lane rules, batched binaries and script
handlers.

## Extensions

A project with job kinds that are more than a command (asking a running
service, say) builds its own small binary around the library:

```rust
fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut setup = agentq::app::Setup::discover(&mut args).expect("agentq.toml");
    setup.extensions.push(Box::new(MyHandler));
    agentq::app::main_with(setup)
}
```

`agentq::extension::Extension` runs `mode = "custom"` kinds by `handler`
name, may hold them under a hold whatever their lane, and may add commands
(gated through `Cx::gate`) and board lines. The binary can have any name
(`[[bin]] name = "myq"`); set `project.command` to match.

## Platform status

- Windows builds the SSH client. The local worker requires Unix process
  groups and peer credentials. See [remote operation](docs/remote.md).

- Workers run on Linux and macOS. CI runs on Linux only, with both default
  and minimal features. Run native checks locally for platform-specific changes.
- **Touch ID** (macOS) has approved real requests by hand; its availability
  check runs in the tests. If it misbehaves, set `owner.approver = "tty"`.
- **polkit** and **sudo** approvers are compiled only; neither has been run
  against a real polkit agent or sudo prompt yet.
- The terminal-code approver and the pending-request flow are exercised by
  the tests and by hand.

## The owner's gate and its threat model

Agentq does not try to stop agents doing things. It tries to make sure nothing
consequential happens anonymously: the board names who claims what, a compile error
goes to the file's claimer, and a gated command is put to a named human: the dialog
says `ada asks: priority for 30m`, never `an agent asks`. The gate is accountability,
not a firewall: an agent may ask, and the owner answers.

By default, agents run as the owner's own user. Nothing a process of that user can read
or write tells an agent from the owner: a file, a flag, an environment
variable or a socket can all be made by the agent. So agentq does not try to
tell them apart by what they say. It asks for something only the owner's body
can give.

- **Who approves.** A gated command (`owner.gated`; by default `priority`) goes
  ahead only when the configured approver says yes.
  - `touch-id` (macOS, the default there): LocalAuthentication's device-owner
    policy. The system's own dialog asks for Touch ID, or the login password
    where there is no sensor. It names the request.
  - `polkit` (Linux, the default where `pkexec` is installed): `pkexec` runs
    `true` once a polkit agent has had an administrator authenticate; the
    request rides in the command line the dialog's details show. On most
    systems this is an administrator's password, so it suits a machine whose
    owner is its administrator.
  - `sudo`: `sudo -k` then `sudo -v` at the owner's terminal. Not counted as
    presence: a `NOPASSWD` rule would pass it with nobody there.
  - `tty`: a 4-digit code printed on the controlling terminal and typed back.
    It stops mistakes and agents granting themselves through a pipe, but an
    agent that makes a pseudo-terminal of its own could pass it.
  - `none`: nothing gated is ever approved.
- **An agent may ask.** `priority --agent ALI --for 30m --why "finishing the
  split"` puts the request to the owner through an approver that needs their
  presence (`touch-id`, `polkit`), never through the terminal code or `sudo`.
  The agent waits at most `prompt_timeout_s` and is granted or refused. Where
  the agent's process cannot show the dialog, the request waits and a runner
  in the owner's session puts it to the dialog, one at a time; approved, it
  runs as asked; refused or unanswered, it ends. Where no such approver can
  ask (no session, over SSH, `approver = "tty"`), the request waits on the
  board and in `requests` until the owner says `approve ID` or `refuse ID`
  at their terminal (confirmed by their own approver, the terminal code
  included, since that is the owner at their terminal), or it expires after
  `request_ttl_s`. The agent hears the outcome in `notices`.
- **Spam.** One open request an agent; after a refusal it may not ask again
  for `refusal_cooldown_s`.
- **What the owner is shown.** The facts (the asking agent, the command, how
  long) come from agentq, not from the agent: the dialog is that one short
  line. The agent's reason is shown only on the board, in `requests` and at
  the terminal, apart and marked as unchecked, cut to `words_max`, with
  control and direction-changing characters removed, so it cannot pass for
  the facts.
  Agent names that ask must be 1 to 32 of `A-Z a-z 0-9 _ - .`.
- **What this does not stop.** An agent can still edit the state files
  directly, kill the runner, or run builds outside the queue; the gate guards
  the commands, not the files. The board lists heavy programs run outside the
  queue (`[outside]`). The boundary that holds is the one the operating system
  draws: a finger on the sensor or a password in the system's dialog. The
  terminal code and `sudo` are conveniences for the owner, not a boundary.
- **Owner holds.** An owner hold requests cancellation of active tickets
  covered by the lane and kind rules. Queued tickets keep their places.
  `go` does not retry cancelled tickets. Holds with an agent identity
  (`--agent` or the agent environment variable) only pause new starts.
- **Ungated by default.** `hold` and `go` are not gated (an agent may pause
  the queue for a measurement); add them to `owner.gated` to gate them.

### Separate desktop and worker accounts

Leave the queue, runner, builds and project files with the worker account.
Run only the approval service from a trusted copy of agentq in the owner's
desktop login, with a trusted working directory and PATH. It starts before
project discovery and needs no access to the project. Use `id -u` in each
account to find its numeric UID.

For example, suppose the owner is UID 501 and workers are 502 and 503.
Use a dedicated directory owned by 501 with a shared group, mode 2750,
and trusted parent directories. The workers need traversal permission and
the socket must inherit the shared group. The service sets socket mode 0660.
On macOS a new directory under `/Users/Shared` may inherit `wheel`.
Check both entries with `ls -ldn`. As the owner, use `chgrp GROUP DIR`
before starting the listener, choosing a group both accounts belong to.
If the listener is already running, change the group on its socket too.
Keep directory write access exclusive to the owner.

In the owner's desktop terminal run

```sh
agentq owner-session --socket /shared/approvals/queue.sock --allow-uid 502 --allow-uid 503
```

Add this line inside the worker project's existing `[owner]` table, leaving
`approver` at `"auto"`.

```toml
session = { uid = 501, socket = "/shared/approvals/queue.sock" }
```

Both sides check peer UIDs on the local Unix socket. The desktop shows
the worker UID and a short description using macOS LocalAuthentication
or Linux polkit. The worker receives only the decision and executes the
approved command locally. Each queue may use its own socket. If the service
is offline, agent requests can wait and direct commands fail without a
worker terminal fallback. Stop the foreground service with Ctrl-C. Remove
its stale socket from the owner account after confirming it has stopped
before restarting. The service refuses to overwrite an existing path.

Allow only trusted workers. They supply the description and can trigger
dialogs. A worker able to edit its queue, configuration or binary can
bypass its own gate. This feature delegates prompts and grants no access
to files or other services across accounts.

## State

The default JSON queue keeps its state in the project state folder, including `jobs/T.json` (one a ticket),
`results/T/` (its log and collected files), `batches/`, `claims.json`,
`hold.json`, `priority.json`, `requests.json`, `binaries.json` (cargo
fingerprints), `durations.jsonl` (timings), `notices/` (each agent's news,
kept like email: reading marks it seen in `notices/seen.json`, nothing is
deleted, `notices --all` shows the archive), `runner.lock` and
`runner.pid`. Use agentq for changes. The runner also maintains a control
socket and a transition history. For a shared queue use [socket
roles](docs/control.md). See [storage and migration](docs/database.md)
before enabling redb.

### When a file fails

A command that cannot open, read or write one of these files stops with one
message and exit code 2, never a panic: what it was doing, the path, the
system's error, and the fix. A refused permission says which account runs
agentq, who owns the file and its folder and with what modes, and the
`chmod` to run (`chmod -R g+w` on the state folder for a queue shared
between accounts, with `umask 002` in each so later files stay shared); a
full disk, a read-only disk, a missing folder and a file where a folder
should be each say so. A state file that cannot be read is never written
over: the change fails and names it, while the board and other readers
warn once and show it empty. Writes that lose nothing the queue needs (a
log's header, a cache, a notice) warn once on stderr and carry on.

The runner, which lives long, does the same in `runner.log`: a job's file it
cannot write is said once with its ticket and path, and the runner carries
on; while the state lock cannot be taken no job starts, and work resumes by
itself once it can. Only a lock that fails as the runner starts stops it.

## Building

```sh
cargo build --release              # the `agentq` binary
cargo test
cargo build --no-default-features  # no syn: Rust files are not parsed for readiness
```

On macOS the gate links LocalAuthentication through `objc2` and `block2`.
Licence: MIT; see `LICENSE`.
