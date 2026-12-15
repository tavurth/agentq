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

[Why](#why) · [Install](#install) · [Quick start](#quick-start) · [Commands](#commands) ·
[Config reference](#config-reference) · [Extensions](#extensions) · [Platform status](#platform-status) ·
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
  also checked without asking: Rust parsed, brackets matched, quiet for a while.
- **Estimates.** Every job says when it should start and how long it takes,
  from past runs.
- **The owner.** `hold` / `go` pause new work; `priority` puts one agent's
  jobs first for a while; commands the config gates need the owner's approval,
  and agents may ask for them.
- **Cargo, optionally.** With a `[cargo]` section: requests of one shape merge
  into one cargo invocation (`cargo test --no-run` once, then each requester's
  test binaries run apart with its own filter), binaries are fingerprinted from
  cargo's dep-info so a run builds only when its sources moved, and compile
  errors are put to the file and the agent claiming it.
- **Plain files.** State is a folder of JSON files written whole and renamed,
  under one lock. No server, no socket, no daemon to install. The runner starts
  on the first submit, exits when idle, and hands over to a rebuilt binary of
  itself when idle.

## Install

```sh
cargo install --git https://github.com/tavurth/agentq
```

Needs Rust 1.97 or later, on macOS or Linux.

## Quick start

With no config at all, agentq runs on built-in defaults: one lane, a `run`
kind that queues any command line, and its state in `.agentq/` at the root of
the enclosing git repository (or the current folder):

```sh
agentq submit --agent ada run cargo test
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

## Commands

```text
submit --agent NAME [--needs N] KIND [ARGS]   queue a job; ticket first, then its ETA
wait TICKET [--timeout S]     its result when done; exits with the job's code (124: still running)
result TICKET / log TICKET    its result now / its whole log
cancel TICKET                 dropped if queued, stopped if running
board                         hold, runner, claims, requests, running, queued with ETAs, recent
kinds                         the kinds and their lanes
claim --agent NAME PATHS... [--next WHAT --in 15m]
unready / ready --agent NAME [PATHS]
release --agent NAME [PATHS]  drop claims (all, and the plan, with no paths)
claims [--stale]              who claims what; --stale: when each would be released
notices --agent NAME          files found not ready, claims released, requests decided
hold [--reason WHY] / go      pause new work in the held lanes / lift it
priority AGENT [--for 30m]    the owner: AGENT's jobs start first (ends by itself)
priority --agent ME --for 30m --why WHY   an agent asks for its own
priority off [AGENT]          the owner ends one or all; an agent may end its own
requests                      requests put to the owner, the last day
approve ID / refuse ID [--why W]   the owner decides a waiting request
fingerprint KIND|BINARY       a cargo binary's sources now and its last build
run / prune                   the runner (submit starts it) / old logs dropped
```

## Config reference

`agentq.toml` is found in the current folder or a parent (or `--config PATH`,
`AGENTQ_CONFIG`); paths in it are from its folder, the project root. Every
section but `kinds` is optional. Unknown keys are errors. With no file found,
the built-in defaults hold: the sections below at their defaults and one kind,
`[kinds.run]`, `mode = "script"`, `command = ["{args}"]`.

```toml
[project]
command = "agentq"        # the name messages tell agents to type
env_prefix = "AGENTQ"     # AGENTQ_AGENT, AGENTQ_DIR (state folder), AGENTQ_NO_AUTOSTART
state_dir = ".agentq"     # from the root

[runner]
idle_exit_s = 900         # the runner exits after this long with nothing to do
poll_ms = 500
prune_logs_after_days = 7
board_recent = 12
ready_wait_s = 600        # longest a job waits on others' unready files
estimate_history = 5      # past runs averaged
max_attempts = 2          # starts of a job whose runner died under it
test_slots = 1            # requesters of a merged cargo test whose binaries run at once

[lanes.build]             # absent: the lanes the kinds name, one slot each
slots = 1

[hold]
lanes = ["build", "gpu"]  # empty: every lane
max_s = 0                 # a hold lifts by itself after this; 0: never

[priority]
default_s = 3600
max_s = 14400

[claims]                  # releasing claims left behind
untouched_s = 1800
no_plan_s = 7200
sweep_s = 60

[owner]
approver = "auto"         # auto | touch-id | polkit | sudo | tty | none
gated = ["priority"]      # add "hold", "go", or an extension's actions
prompt_timeout_s = 60     # longest an asking agent waits on the owner's answer
request_ttl_s = 1800      # a request waiting for the owner's terminal expires
refusal_cooldown_s = 600  # after a refusal the agent may not ask again for this long
words_max = 200           # an agent's reason is cut to this

[readiness]
quiet_s = 45              # a changed file must be untouched this long
parse_rust = true         # tier 1 for .rs (the `rust` feature)
brackets = ["js", "ts"]   # tier 1 for these extensions: ()[]{} matched

[cargo]                   # present: the cargo modes are on
lane = "build"
target_dir = "target"
check_before_build = false   # one nice `cargo check` of others' changed crates first
check_jobs = 2
check_nice = 10
runtime_dirs = ["data", "assets"]   # folder names read at run time, never compiled
shared_runtime = []       # paths every run reads at run time

[outside]                 # heavy programs run outside the queue, on the board
programs = ["cargo"]
ignore = ["cargo metadata"]
owner_flags = []          # a command line with one of these is the owner's

[defaults]                # what a kind takes when it does not say
lane = "main"
priority = 0
timeout_s = 3600
estimate_s = 60

[kinds.NAME]
mode = "script"           # script | cargo | binary | custom
about = "one line for the kinds list"
lane = "light"
priority = 50             # higher starts first; ties by ticket
timeout_s = 600           # killed past it; 0: never
estimate_s = 30           # the guess before it is timed
jobs = 4                  # CARGO_BUILD_JOBS for every process
env = { RUST_LOG = "warn" }
command = ["scripts/check.sh", "--quiet", "{args}"]   # script; also {root} {ticket} {results}
cargo = "test"            # cargo: test | check | build
batchable = true          # cargo: merge requests of one shape
binary = { package = "app", bin = "app", release = true }   # binary
default_needs = "built"   # binary: built | any | crates=A,B | fingerprint=HASH
packages = ["app"]        # crates a script compiles, for readiness
reads = ["web", "docs"]   # paths a job reads: others' unready claims there hold it
artifact_dirs = ["target/shots"]   # new files there are linked into the result
artifact_ext = ["png"]
out_flag = "--out"        # the request's own output folder, collected too
require_flags = ["--workdir"]
forbid_flags = ["--window"]
untimed_args = ["--threads", "2"]   # added unless the request carries timed_flag
timed_flag = "--timed"
batch = { flag = "--batch", max = 6, require = [], forbid = [] }   # binary: asks share one process
hint = "said after a request of this kind is queued"
handler = "NAME"          # custom: the extension that runs it
binary_needs = "any"      # custom: the freshness its binary needs whatever the request says
also_binaries = []        # binaries a custom handler reads, recorded when built

[extensions.NAME]         # an extension's own settings (`Rules::extension`)
```

With no `[cargo]` section a script reads the whole tree unless its kind says
`reads`, so another agent's unready claim anywhere holds it.

### Batched binaries

A `binary` kind with a `batch` rule runs queued asks in one process: the
binary gets `FLAG FILE`, one ask a line with its arguments split by tabs, and
prints `== ask N: start` and `== ask N: exit CODE` around each. Each requester
gets the shared start-up lines, its own section, its own exit and the files its
section names. An ask the process never reached runs again alone.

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

- macOS and Linux: the queue is plain Rust over files and processes; CI
  runs the tests on both.
- **Touch ID** (macOS) has approved real requests by hand; its availability
  check runs in the tests. If it misbehaves, set `owner.approver = "tty"`.
- **polkit** and **sudo** approvers are compiled only; neither has been run
  against a real polkit agent or sudo prompt yet.
- The terminal-code approver and the pending-request flow are exercised by
  the tests and by hand.

## The owner's gate and its threat model

Agents run as the owner's own user. Nothing a process of that user can read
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
- **Ungated by default.** `hold` and `go` are not gated (an agent may pause
  the queue for a measurement); add them to `owner.gated` to gate them.

## State

Everything lives in the state folder: `jobs/T.json` (one a ticket),
`results/T/` (its log and collected files), `batches/`, `claims.json`,
`hold.json`, `priority.json`, `requests.json`, `binaries.json` (cargo
fingerprints), `durations.jsonl` (timings), `notices/`, `runner.lock` and
`runner.pid`. Any script can read them; change them only through agentq.

## Building

```sh
cargo build --release              # the `agentq` binary
cargo test
cargo build --no-default-features  # no syn: Rust files are not parsed for readiness
```

On macOS the gate links LocalAuthentication through `objc2` and `block2`.
Licence: MIT; see `LICENSE`.
