# Choosing a project and scheduling related work

## Find the intended queue

Run `agentq where` first. It shows the executable, project root, selected
config, state directory, runner PID when available, control socket and caller
UID without starting a worker. For a script, use `agentq where --json`.

Use `agentq studio` to see the studio board from any directory.
Use `agentq studio watch` or `agentq studio board --json` for other views.
Built-in commands win name collisions. Use `--project NAME` in that case.
A shared installation can also provide an `agentq-projects.toml` beside the
real executable in the same format as the user registry below. User entries
win and only the user registry can set a default.

After explicit registry entries, names match a running queue by its project
folder name, then `$HOME/src/NAME/agentq.toml`. Two live matches require
an explicit selection. Runners publish temporary records under `active/`
beside the user registry. For cross-account discovery, an administrator can
create a trusted `agentq-active/` directory beside the real executable,
writable only by the runner account and readable by the intended clients.
Only queues configured for shared control publish there.

Place **one** explicit selector before the command. The first matching
source wins.

1. `--config PATH` or `--project NAME` (including the shorthand).
2. `AGENTQ_CONFIG`, then `AGENTQ_PROJECT`.
3. The nearest `agentq.toml` in the working directory or a parent.
4. The nearest `agentq.toml` above the executable's actual location.
5. The optional default in the user's registry.
6. Built-in rules rooted at the enclosing Git repository or working directory.

If steps 3 and 4 identify different configurations, inspection uses the
working directory. Commands that change state require an explicit choice.
The runner inherits the chosen config. Project-specific environment
overrides such as `AGENTQ_DIR` still apply.

Store named projects in `$XDG_CONFIG_HOME/agentq/projects.toml`, falling
back to `$HOME/.config/agentq/projects.toml`. Each value is an absolute
configuration filename. Omit `default` to keep the built-in fallback.

```toml
default = "studio"
[projects]
studio = "/work/studio/agentq.toml"
tools = "/work/tools/agentq.toml"
```

```sh
agentq --project studio where
agentq --project tools doctor
```

Only use configurations you trust. Project rules can run programs.

## Order a pipeline

Queue options belong before the kind. Everything after it is passed to the
job, including flags that happen to have queue option names.

```sh
agentq submit --agent ada --group nightly compile
# Suppose the first line printed t10.
agentq submit --agent ada --group nightly --after-success t10 test
# Suppose the second submission printed t11.
agentq submit --agent ada --group nightly --after t10,t11 report
agentq group nightly
agentq why t11
```

Each kind must exist in the project config. Dependencies can refer only to
existing, earlier tickets in that queue. They can span lanes and agents.
Repeat either option or separate IDs with commas.

* `--after` waits for every named ticket to finish, including failure or
  cancellation. This is useful for cleanup and reporting.
* `--after-success` requires all the named tickets to pass. A failure or
  cancellation cancels the dependent and records the reason.
* `cancel t10 --cascade` also cancels outstanding dependent work.
  `cancel-group nightly` affects unfinished tickets in the group across agents.
  Add `--cascade` to include downstream work outside the group.
* `--replace-pending preview` supersedes queued work with the same agent,
  kind and key. Already running work continues. A replacement gets a new
  ticket. Existing dependency edges remain attached to their original ticket.

## Share a pending request

Only enable sharing for a kind where identical arguments can safely use
one result across requesters. Leave this off for commands with side effects,
per-agent output, agent-specific inputs or commands reading ticket IDs.

```toml
[kinds.validate]
mode = "script"
command = ["scripts/validate", "{args}"]
deduplicate = true
```

The runner matches queued requests before execution, including arguments,
freshness requirements, declared durations and dependencies. Requests already
running or carrying replacement keys are excluded. Both tickets retain
their identities and groups. Followers receive the original exit, log when
available and references to its collected images. A failed result is shared.
If the original ticket is cancelled, the remaining requests can run
independently. Cancelling a follower leaves the original alone.

## Observe and diagnose

```sh
agentq watch
agentq watch --once --json
agentq history --agent ada --limit 20
agentq stats --today --group nightly
agentq events --follow
agentq events --since 42 --json
agentq replay --until 42
```

`watch` prints only changed snapshots of unfinished work. `events` lists
ticket transitions. Its JSON form is an array of cursor/event pairs, or one
pair per line when following. Cursors are local to the queue. `replay`
reduces recorded transitions to the latest state of each ticket at or before
a cursor, without executing commands. It cannot infer unrecorded history or
recreate the machine's resource conditions. See [storage](database.md).

History is newest ticket first. Statistics group tickets by kind and count
each status. Mean elapsed time uses tickets with both a start and finish.
Shared results without their own run do not contribute a second duration.
`--today` selects requests submitted since midnight in the runner's local
time zone.

`doctor` checks runner liveness, configuration and executable timestamps,
the control endpoint, queue permissions and inconsistent tickets. Exit 1
indicates findings. Connection, configuration and command errors exit 2.
Use `where` from the client account to check which project it selected.
`why` reports the latest scheduling explanation and dependencies. For
resource waits see [resource admission](resources.md).
