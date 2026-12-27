# One worker, clients on several systems

Run the worker on macOS or Linux. Install the client on Windows, Linux
or macOS. The client needs OpenSSH on PATH. The login account on the
worker needs a POSIX shell and agentq on its non-interactive PATH. Check
the host key and configure authentication using your normal SSH setup.

Choose a project registered on the worker with `--project NAME` or pass
`--config` with the absolute configuration path on the worker. The client
does no local discovery. Project names refer to the login account's
registry. The worker uses that account's existing queue permissions.

```sh
agentq remote build-host --project studio where
agentq remote build-host --project studio submit --agent ada test
agentq remote build-host --project studio wait t1
agentq remote build-host --project studio resources --json
```

A job uses the working tree and tools on the worker. Sync source files
separately. Logs and artifacts remain there. The client preserves argument
boundaries, forwards output and returns SSH's exit code. A lost connection
can mean an uncertain outcome. Inspect the board before resubmitting.
Forwarding and terminal allocation are disabled. Use a trusted host and
a dedicated login with appropriate permissions. SSH login itself grants
the permissions of that account. Socket roles apply only across accounts.

For example, a Python worker can use this configuration without Cargo,
a Rust toolchain or language-specific queue extensions at runtime.

```toml
[control]
database = "redb"

[resources]
learn = true

[lanes.work]
slots = 2

[kinds.test]
mode = "script"
lane = "work"
command = ["python3", "-m", "unittest", "{args}"]
```

## Checking a worker

Run `python3 tools/bench.py target/release/agentq` from the agentq checkout
to measure a disposable queue with three lanes and 20 short Python jobs.
It reports worker CPU time, excluding jobs, and elapsed time separately.
Set `--database json` to compare storage, or `--measure` for sampling.
The system's ps clock has finite resolution. A zero delta means less than
one tick was observed. Increase `--idle` for longer intervals.

On a disposable Linux CI host with passwordless sudo access to nobody,
`tools/test-roles.sh target/debug/agentq` exercises peer credentials and
role boundaries in an isolated queue. For an actual desktop account,
use `agentq where` and `agentq doctor` from that account in the project.
