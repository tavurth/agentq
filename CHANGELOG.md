# Changelog

## Unreleased

- Added `wait --progress` and a quiet reminder for repeated ticket checks.

- Added opt-in resource learning and scheduling simulation over recorded jobs.
- Added an OpenSSH client for Windows, Linux and macOS.
- Check desktop authentication availability only for pending requests.

- Added executable-based and named project discovery, diagnostics and
  ticket event replay. Place global selectors before the command and
  submission options before the kind so job arguments pass through intact.
- Added success and completion dependencies, group cancellation, pending
  replacement and opt-in sharing.
- Added queue control via a local socket, event wakeups, shared resource
  reservations, interactive yielding and optional process measurements.
- Added offline migration to indexed redb storage. JSON remains the default.
- Runner recovery now finishes interrupted cancellations. Pending jobs and
  cached build waits avoid repeatedly scanning completed history and sources.

- Agent names are checked everywhere, not only when an agent asks the owner:
  1 to 32 of `A-Z a-z 0-9 _ - .`, at the command line's own check (`cli::asker`,
  so `submit`, `claim`, `notices`, `priority`, `hold`, `go`, `switch` and the
  rest) and as a backstop in `notices` itself. A name is also a file name
  (`notices/{agent}`), and one like `../jobs/t1.json` could once read, delete
  or append to files outside the state folder; it cannot now.
- Notices are kept like email: reading marks them seen (`notices/seen.json`
  holds each file's line count), nothing is deleted, and `notices --all` shows
  the whole archive. `submit`, `claim` and `wait` still show an agent's news,
  but a lost output no longer loses the message. The archive is pruned with
  the logs (`runner.prune`).
- A waiting job's file is no longer rewritten as the seconds pass: the reason
  is saved with the wait's start (`Job::waiting_since`), and the seconds so
  far are added where the line is shown (the board, `result`).
- The brackets readiness check ignores quoted strings and `#` comments as
  well as `//` ones, so a `"{"` in a string or a URL no longer marks a
  healthy file not ready.
- Estimates are medians, not means (`estimate::median`), in the ETAs and in
  the strong estimates the limits stop jobs against: one slow run on a busy
  machine does not move them.
- `board --json`, `claims --json` and `result TICKET --json` print the state
  as JSON, for an agent to read rather than parse the text.
- Readiness tier 1 by the project's own parser: `[readiness.parsers]` maps
  an extension to a command run on each changed file (`{file}` replaced by
  its path from the root, appended when absent). A nonzero exit marks the
  file not ready, the first line of its output the reason, told to its
  owner; a command that cannot start or runs past `readiness.parser_timeout_s`
  is warned of once and the file let through, so a missing or hung parser
  never holds the queue. Results are cached by the file's time and size.
- The brackets check also ignores `/* */` block comments.
- The parse cache is invalidated when the readiness config changes: it once
  answered a new parser with an old parser's fault.

- Install: the README now clones with git and runs `cargo install --path`.
  `cargo install --git` cannot fetch this repository, whose object IDs are
  SHA-256 (cargo makes its local copy as SHA-1, with or without
  `net.git-fetch-with-cli`).
- Fixed: `notices` ran two kinds of news together on one line (`notice:
  crates/a releasednotice: t3 stopped`) when an agent had both.
- Agents' notices are kept by one module, `notices` (`Channel`, `tell`,
  `take`, `take_lines`, `all_for`); each module's `notices_for` stays.
  `claims::stale::notice_lines` is now `notices::lines` (the old path still
  resolves). `store::notices_dir` is gone.
- `readiness::Block::is_fault`, and `plan::Action::tickets` and `builds`.
- Errors instead of panics: a queue file or folder that cannot be opened,
  read or written ends the command with one message and exit code 2 (it was
  an `expect` panic and a backtrace, such as "the queue's state.lock
  opens"). The message says what agentq was doing, the path, the system's
  error in words and the fix: for a refused permission the account running
  agentq, the owners and modes of the file and its folder, and the `chmod`
  that lets it in (`-R g+w` on the state folder for a queue shared between
  accounts); a full disk, a read-only disk, a missing state folder and a
  file in a folder's place each get their own. `store::describe` makes
  these messages; `warn_once`, `or_warn` and `warned` warn once on stderr.
- A state file that cannot be read (unreadable, or not the JSON agentq
  writes) is no longer read as empty and then written over by the next
  change: the change fails naming it, and readers warn once. New
  `load_to_change` on `Claims`, `Grants` and `Requests`, and
  `store::read_state` / `load_state`. A `next_ticket` counter that cannot
  be read is an error, not counted again from 1 over older jobs.
- Write failures that were ignored now warn once with the path: notices,
  released claims, job log headers, the readiness and hash caches, the
  runner's pid and dialog state, results folders. `cancel` fails when it
  cannot leave the stop request; `go` fails when the hold cannot be lifted.
  A failed write no longer leaves its temporary copy behind.
- The runner carries on past a job file it cannot write, saying it once in
  `runner.log` with the ticket and path; while the state lock fails no job
  starts and work resumes once it can. A runner that cannot be started is
  warned of by `submit` and `wait`. `board` finds a runner whose lock file
  belongs to another account (opened to read).
- Config errors name the file, the line and the key, and quote the line:
  `agentq.toml:7: kinds.run.estimate: unknown field ...`; a config that
  cannot be read says why, with the owner and mode.
- Library changes for these: `Store::lock`, `next_ticket`, `next_batch`,
  `write_job`, `set_hold`, `add_timing`, `update` (now
  `Result<Option<Job>, String>`), `Claims::save`, `Grants::save`,
  `Requests::save` and `update`, `fingerprint::save_record`,
  `claims::stale::sweep`, `Runner::recover` and `Runner::serve` return a
  `Result`. `Rules::load` and `Rules::parse` are unchanged but for their
  messages.

- A script kind's own build (`prebuild`, for each of its `packages`) is run
  by the queue first with cargo's JSON messages: its errors are put to their
  files' claimers. When every error is in files other agents claim, the job
  waits (`Job::blocked`) instead of failing, is tried again when a file or
  its claim changes or its claimer says `ready`, is listed on the board under
  `breaking others' jobs`, and its claimers are told in their notices (now
  also shown by `wait`). `limits.blocked_tell_s` and `blocked_max_s` bound
  the wait. A script naming `packages` is now held by other agents' unready
  sources in them (it was held only by run-time files), and one with no
  `prebuild` gets tier 4's `cargo check` like a build.

- Limits that follow each job's estimate (`[limits]`, a kind's `limits`): a
  job past `warn_after` times its estimate is marked overdue on the board, in
  its result and in notices to its requester and the owner; past `stop_after`
  times a strong estimate (`--expect`, or `strong_runs` passed runs of the
  same request) and `stop_floor_s` it is stopped and recorded as `stopped: N
  times its estimate of S s (the kind's limit is T s)`. `submit --expect`.
  `RunSpec` has `stop_when` and `Exit` has `Stopped`: a handler building its
  own `RunSpec` adds `stop_when: vec![]` (or its ticket's `Runner::stop_file`).

- Works with no `agentq.toml`: built-in defaults with one lane and a `run`
  kind that queues any command line, rooted at the enclosing git repository.
- A script kind whose command is only `{args}` refuses a request with none.
- The runner puts agents' waiting requests to the owner's dialog itself, one
  at a time, when it runs in the owner's session; the board says when it
  cannot. A LaunchAgent for that is documented.
- The dialog's reason is one short line ("ada asks: priority for 30m"); the
  agent's words stay on the board and in `requests`.
- Touch ID's "not interactive" error leaves the request waiting instead of
  counting as a refusal.
- Generic hooks for a project's own handler program: script and binary
  jobs are told their request, results and state folders, the hold, the
  switches and how their `--needs` stands against `also_binaries` in
  `{PREFIX}_JOB_*` variables, and lines written to `{results}/notes` become
  their notes. A script kind may run on a `binary` (`{binary}` in its
  command), built first like a binary kind's.
- `hold_unless`: a kind whose jobs wait under any hold unless the request
  carries one of these flags.
- The owner's switches: `[switches.NAME]` and `switch NAME on|off`, gated
  as `switch NAME on` / `off`, shown on the board, told to every job.
- The config reference moved to `docs/config.md`.
- Fixed: a path beside the root whose name starts with the root's
  (`/repo-utils` beside `/repo`) lost its first characters in claims, crate
  folders and compile errors.
- The library's modules are grouped into folders: `runner::{job, build,
  batch, cargo, serve, slots}`, `claims::stale`, `readiness::check`,
  `cargo::{args, json, attribute}`, `cli::claims`, `config::kind`; the old
  flat paths (`run_job`, `stale`, `cargo_args`, ...) are gone. `append` is
  `store::append` (`run_cargo::append` still resolves).

## 0.1.0 (2026-12-16)

First release.

- A job queue for many coding agents on one machine: tickets, `wait`,
  results and whole logs, estimates from past runs, a board.
- Lanes with slots, configured per project in `agentq.toml`; job kinds as
  scripts (command templates), cargo requests, built binaries or custom
  handlers from a project's own build (`Extension`).
- File claims with `ready` / `unready`, readiness found from the files
  (Rust parsed, brackets matched, quiet time), stale claims released.
- Optional cargo support: requests of one shape merged into one invocation,
  test binaries run per requester, binary fingerprints from dep-info,
  compile errors put to the agent claiming the file.
- The owner's controls: `hold` / `go`, time-limited `priority`, and a gate
  on configured commands through an approver (Touch ID or password on
  macOS, polkit, sudo, a terminal code). Agents may ask; their requests go
  to an approver that needs the owner's presence or wait for the owner's
  `approve` / `refuse`, rate-limited and expiring.
- A runner that starts on the first submit, exits when idle and hands over
  to a rebuilt binary of itself.
