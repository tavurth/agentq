# Config reference

[Project discovery](workflows.md) selects the configuration. Paths in it
are relative to its folder. See [resource budgets](resources.md), [socket
access](control.md) and [storage](database.md) for optional features.
Every
section but `kinds` is optional. Unknown keys are errors, and every error
names the file, the line and the key, then quotes the line
(`agentq.toml:7: kinds.test.estimate: unknown field ...`). With no file found,
the built-in defaults hold: the sections below at their defaults and one kind,
`[kinds.run]`, `mode = "script"`, `command = ["{args}"]`.

```toml
[project]
command = "agentq"        # the name messages tell agents to type
env_prefix = "AGENTQ"     # AGENTQ_AGENT, AGENTQ_DIR (state folder), AGENTQ_NO_AUTOSTART
state_dir = ".agentq"     # from the root

[runner]
idle_exit_s = 900         # the runner exits after this long with nothing to do
poll_ms = 500             # reconciliation interval alongside event wakeups
prune_logs_after_days = 7
board_recent = 12
ready_wait_s = 600        # longest a job waits on others' unready files
estimate_history = 5      # past runs kept, their median taken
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
gated = ["priority"]      # add "hold", "go", "switch NAME on", or an extension's actions
prompt_timeout_s = 60     # longest an asking agent waits on the owner's answer
request_ttl_s = 1800      # a request waiting for the owner's terminal expires
refusal_cooldown_s = 600  # after a refusal the agent may not ask again for this long
words_max = 200           # an agent's reason is cut to this

[readiness]
quiet_s = 45              # a changed file must be untouched this long
parse_rust = true         # tier 1 for .rs (the `rust` feature)
brackets = ["js", "ts"]   # tier 1 for these extensions: ()[]{} matched outside
                          # //, # and /* */ comments and quoted strings
parser_timeout_s = 30     # a parser command killed past it; the file let through

[readiness.parsers]       # tier 1 by the project's own parser, per extension:
ts = ["npx", "tsc", "--noEmit", "{file}"]        # run on a changed file from the
py = ["python3", "-m", "py_compile", "{file}"]   # root; {file} appended when absent.
                          # A nonzero exit: not ready, the first output line the
                          # reason, told to its owner. Cached until the file or
                          # this config changes; a parser that cannot start is
                          # warned of once and its files let through.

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

[limits]                  # limits that follow each job's estimate (README, "Limits")
warn_after = 3.0          # overdue past this many times its estimate; 0: never
warn_floor_s = 120        # never overdue before this
stop_after = 0.0          # stopped past this many times a strong estimate; 0: never
stop_floor_s = 300        # never stopped on the multiple before this
strong_runs = 2           # passed runs of the same request that make an estimate strong
tell = "owner"            # told besides the requester (`notices --agent owner`); "": no one
blocked_tell_s = 900      # a job held by another agent's broken file: tell and its claimer told again
blocked_max_s = 3600      # ... and failed, its errors put to their files; 0: never

[kinds.NAME]
mode = "script"           # script | cargo | binary | custom
about = "one line for the kinds list"
lane = "light"
priority = 50             # higher starts first; ties by ticket
timeout_s = 600           # killed past it whatever the estimate; 0: never
limits = { stop_after = 0.0 }   # its own [limits] values, any of the first five
estimate_s = 30           # the guess before it is timed
jobs = 4                  # CARGO_BUILD_JOBS for every process
env = { RUST_LOG = "warn" }
command = ["scripts/check.sh", "--quiet", "{args}"]   # script; also {root} {ticket} {results} {binary}
cargo = "test"            # cargo: test | check | build
batchable = true          # cargo: merge requests of one shape
binary = { package = "app", bin = "app", release = true }   # binary; a script's or handler's, built first
default_needs = "built"   # binary: built | any | crates=A,B | fingerprint=HASH
packages = ["app"]        # crates a script compiles: others' unready sources there hold it
prebuild = ["test", "--no-run", "--lib"]   # script: its own cargo build, run by the queue first (README)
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
hold_unless = ["--data"]  # under any hold, it waits unless the request carries one of these
handler = "NAME"          # custom: the extension that runs it
binary_needs = "any"      # custom: the freshness its binary needs whatever the request says
also_binaries = []        # binaries a custom handler reads, recorded when built

[switches.NAME]           # an owner's on/off choice jobs read (`switch NAME on|off`)
about = "what turning it on lets jobs do"

[extensions.NAME]         # an extension's own settings (`Rules::extension`)
```

With no `[cargo]` section a script reads the whole tree unless its kind says
`reads`, so another agent's unready claim anywhere holds it.

## Batched binaries

A `binary` kind with a `batch` rule runs queued asks in one process: the
binary gets `FLAG FILE`, one ask a line with its arguments split by tabs, and
prints `== ask N: start` and `== ask N: exit CODE` around each. Each requester
gets the shared start-up lines, its own section, its own exit and the files its
section names. An ask the process never reached runs again alone.

## A program as a kind's handler

A script or binary job is told its request in its environment, so a
project's own program can do what a handler would without a build of
agentq: `{PREFIX}_JOB_TICKET`, `_JOB_AGENT`, `_JOB_KIND`, `_JOB_NEEDS` (its
`--needs`, on a binary), `_JOB_RESULTS` (its results folder), `_JOB_STATE`
(the state folder), `_JOB_HOLD` (the hold's reason, while one is on),
`{PREFIX}_SWITCH_NAME` (`on` or `off`, every switch) and, for each of the
kind's `also_binaries` (from 0), `_JOB_ALSO_N` (its path),
`_JOB_ALSO_N_FINGERPRINT` (the queue's record of it) and `_JOB_ALSO_N_COVERS`
(`yes`, or `no: why`: its `--needs` judged against that binary). Lines the
program writes to `_JOB_RESULTS/notes` become the job's notes; its output is
the log and its exit the result. A script kind with a `binary` runs on it
like a binary kind (built first when its `--needs` asks), through its own
`command` with `{binary}`.
