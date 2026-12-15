# Changelog

## Unreleased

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
