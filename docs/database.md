# Queue storage

JSON remains the default. Use redb when a single runner serves a growing
queue through its control socket. A new, empty queue can start directly
with this setting in the project's `agentq.toml`.

```toml
[control]
database = "redb"
```

The runner opens `queue.redb` exclusively in the existing state directory.
Clients use the runner to read or change tickets. Jobs, holds, counters,
claims, switches, binary build records, run durations and transition events
live in that database. Publishing a job
updates the pending, active, agent, group and passed-request indexes and
any transition event in the same transaction. Read-only lane polls share
the pending list until the next successful job write. Each saved build
updates a generation in the same transaction. A held request checks this
generation before reusing a reason to wait, so a new build can unblock
work without a source edit.

Logs, collected files, cancellation signals and other auxiliary state
(including grants, notices and derived parser and source hash caches) keep their
filesystem locations. Back up the entire state directory with the runner
stopped. Use the same state directory for clients and runner.

## Convert a JSON queue

1. Stop submitting, let active jobs finish, then stop the runner. Close
   other clients, including older executables. Save a snapshot of the
   state directory and the project configuration.
2. Run `agentq --config agentq.toml migrate` from the project root under
   the account that will own the runner. This command checks the runner
   lock, takes the state lock, and creates the database in a single
   transaction. It will refuse to replace an existing database.
3. Enable the setting above. Start the new runner with
   `agentq --config agentq.toml run`. In another terminal confirm the
   hold, queued tickets and recent results with `agentq board` before
   resuming submissions.

Conversion imports all ticket files, even completed jobs, and preserves
the next counters or advances them past IDs already in use. Existing
transition rows are imported with their original cursors. One additional
event per imported job records its current state with `imported = true`.
History from before transition tracking began cannot be reconstructed.

A malformed ticket, timing or counter aborts conversion. The final database
appears only when all records were committed and the temporary database
was closed. Correct the reported input and rerun the command. A queue
containing previous JSON jobs never converts itself on startup.

## Roll back

The converted JSON files stay in place
as they were at conversion. File-mode commands refuse to operate while
`queue.redb` exists. To return to the conversion point before new work
starts, stop the runner, move the database aside, restore the original
configuration and verify the queue. If work has already resumed, stop all
clients and the runner, keep a separate copy of the newer state and
restore the full pre-conversion snapshot. This loses subsequent changes
from the restored view and can make old queued requests runnable again.
There is no reverse synchronization into the old JSON files.

## Event cursors

An event cursor is an opaque increasing number within a queue. Pass the
last cursor seen to retrieve newer events. JSON mode seeks directly to
that point in `events.jsonl`. Its transition log is best effort because a
ticket and its event are separate files. The ticket is authoritative if
an append fails. Redb mode looks up the cursor in an ordered table and
commits transitions with each ticket. Preserve the log or database when
consumers need to resume from a previous cursor.
