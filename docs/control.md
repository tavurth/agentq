# Runner control

The worker account runs `agentq run`. The client and runner select the
same project and state directory. Use `agentq where` to check the client,
then `agentq doctor` to inspect the runner. `--config PATH` and
`--project NAME` go before the command. A job may pass its own
`--config` argument after its kind.

The runner listens on a local Unix socket. It checks the kernel's peer
UID with `getpeereid` on macOS and `SO_PEERCRED` on Linux. A client
checks that the peer UID owns the queue's state directory. No password,
TCP service or client-supplied UID is involved. Both ends check the
project, protocol and storage mode. The server checks its loaded config
against the client's digest and the current file before accepting writes.

## Share a queue with a desktop account

Find the account numbers with `id -u NAME`. Example settings for a
worker sharing its existing JSON queue with two other accounts follow.
Replace the example UIDs with the actual numbers for this machine.

```toml
[control]
database = "json"
owner_uids = [501]
reader_uids = [503]
```

- The queue account runs the worker and retains the normal CLI, including
  submits, job execution, approval requests and extensions.
- Readers may inspect the board, watch, resources, kinds, individual
  results, reasons, history, stats, groups, events, replay and diagnostics.
  These may expose job arguments and file paths. Grant access only to
  trusted users.
- Owners may also issue `hold`, `pause`, `go`, `yield`, `cancel` and
  `cancel-group`. The configured approval gate still applies. An owner
  hold must omit `--agent` and the agent environment variable.
- Other accounts cannot submit commands, approve requests, run extensions,
  start or stop the worker, or fetch arbitrary logs over the socket.
  A reader claiming an owner name cannot acquire the owner's UID.

Keep the worker executable, configuration and state writable only by the
worker. Grant client accounts read access to the config and directory
traversal to the endpoint, or provide an equivalent controlled setup.
Local permissions on existing files still apply independently of the
socket. Review previously granted group permissions and ACLs before
relying on a restricted role. A JSON queue with no configured roles keeps
legacy direct file access across accounts where the filesystem permits it.

In shared mode the runner stays up when idle. Start it as the worker
before other accounts connect. An owner approval requiring a desktop
dialog should use the existing owner-session backend. A detached redb
runner has no client terminal for terminal-code approval. Same-account
JSON clients keep local terminal approvals.

## Storage and restart

The default is JSON. To move existing state into redb, run these steps
as the worker account. First confirm that all clients and the executable
are upgraded. Stop older clients from writing during migration.

1. Run `agentq pause` and wait for active jobs to finish.
2. Run `agentq stop`. It refuses to interrupt running jobs. An older
   worker without a control socket must exit before migration.
3. Back up the state directory and run `agentq migrate`. Migration is
   exclusive and retains the original JSON ticket files.
4. Set `database = "redb"` under `[control]`, start `agentq run` and check
   the board. Use `agentq go` when ready to lift the pause.

For a new empty queue, choosing redb before the first start is enough.
Redb clients connect to the single database owner. The worker account
automatically starts it if needed. With `AGENTQ_NO_AUTOSTART` set and
no runner, a single local command may open the database exclusively.
The retained JSON files describe the state at migration, not subsequent
redb updates. Restoring a pre-migration backup loses later changes.

For a configuration change, pause and stop before editing. Restart to
load the new configuration. A stale service rejects operations under
changed rules. The runner account can still diagnose, hold, pause and
stop it with the same project and state path.

## Wakeups and failure handling

A successful submission, control change or job completion wakes sleeping
lanes. A generation counter covers the interval between deciding to sleep
and entering the wait. In file mode, kqueue on macOS and inotify on Linux
also observe the jobs directory. Scheduled checks remain for deadlines,
source freshness and filesystems without notifications.

The endpoint is `control.sock` under the state directory, or a UID and
path-derived socket in the system temporary directory for long paths.
The server bounds request size to 1 MiB and concurrency to 64 clients.
Each request carries the caller's agent identity on its own thread.
A long `wait` reconnects in bounded intervals and preserves the job exit
code. Losing a response after a write is ambiguous. Check the board
before resubmitting because the client does not retry mutating requests.

## Waiting and reminders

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
an updated runner.

The socket worker sends a brief stderr tip on the fourth check in 30 seconds
across tickets in the same agent session (`wait`, `why`, `result`) or the fourth `board` in that
window. It then stays quiet for five minutes for that key. There is no
delay or penalty. JSON requests, internal wait retries and watch streams
do not count. Clients without a connected runner receive no tip.

The key uses the account, agent name when set, session and ticket or board.
Set `AGENTQ_SESSION` to a distinct value for each agent session if the
terminal shares its session ID. Otherwise the client uses a thread ID,
terminal session ID or OS session. Only a short hash is sent as a hint.
The runner keeps a bounded in-memory history and never uses it for access.
