# Resource admission

Use `agentq resources` to see the machine, the scheduling budget, and each
active reservation. `agentq resources --json` includes the one-minute load
average, memory in bytes and the participating projects. The board and
`agentq why TICKET` explain waits.

Lane rules still apply. Add a `[resources]` table or a kind's resources
to enable the additional admission checks. Without either, the runner
skips machine probes unless asked to yield or report resources.

```toml
[resources]
cpu = 8
memory = "16 GiB"
reserve_cpu = 2
reserve_memory = "2 GiB"

[kinds.preview]
mode = "script"
command = ["scripts/preview", "{args}"]

[kinds.preview.resources]
cpu = 3
memory = "4 GiB"
gpu = "exclusive"
disk = "heavy"
```

With eight available CPUs and at least 16 GiB RAM, this leaves six CPUs
and 14 GiB for queued jobs. Omit a ceiling to use the detected capacity.
Each job reserves its kind's declared cost. With no per-kind table, the
CPU cost defaults to its configured `jobs` or one. Unspecified memory
is zero. Memory accepts bytes or whole numbers with B, KiB, MiB, GiB or
TiB. A merged action pays the largest request in each dimension once.
Size the request for the peak of the whole invocation, including any
parallel tests. The budget governs starts. It does not impose kernel
limits or automatically tune worker counts.

* A request must fit the remaining CPU and memory budgets. The runner
  also checks current memory headroom after the reserve, using Linux
  MemAvailable or macOS free plus inactive pages. These are estimates.
* GPU use can be `none`, `shared` or `exclusive`. Exclusive work waits
  for other GPU users and vice versa. Disk can be `normal` or `heavy`.
  Only one heavy disk operation can run at a time.
* A lighter request can pass a request that cannot fit. A request
  larger than the total budget stays queued until the policy changes.
  After editing the config, restart the runner to load the new rules.

## Several projects on one machine

Set `resources.coordinator` to the **same absolute directory** in each
participating project. Use a dedicated, trusted local directory under the
runner's account and matching budgets across projects. The coordinator
uses a short file lock for admission and one lock per live reservation,
released on completion or process exit. Other projects can see the queue
path, ticket IDs and declared costs. It stores no command lines. Jobs in
projects without this option reserve capacity only in their own queue.

## Giving the owner room

`agentq yield` lets existing work finish and admits at most one light
job at a time. Builds, binary jobs, scripts that compile, jobs asking for
more than one CPU, GPU work and heavy disk operations wait. Declare
resource costs for heavy scripts. `agentq yield off` clears the manual
request without lifting a hold. `agentq go` clears the manual yield
and hold together. Interactive yielding can still apply.

To trigger the same behavior when an outside program runs, configure
the executable names and exact argument tokens to look for.

```toml
[outside]
programs = ["viewer"]
owner_flags = ["--interactive"]

[owner]
yield_on_interactive = true
resume_after_s = 15
```

The runner samples visible processes when a lane has potential work.
Lanes share each sample for one second. The grace interval runs from
the last observation of an interactive process. An explicit hold stays
in effect through every activity change.

## Observing actual use

`agentq resources` samples the live runner and its visible descendants
using `ps`. CPU percentages use the platform's averaging window and can
exceed 100% on several cores. RSS sums process resident sizes, so memory
shared between processes can appear more than once. JSON uses bytes.
Absent readings mean there is no visible runner or no sample.

To keep measured peaks, set `measure = true` in `[resources]`. The
watchdog samples active process groups about once a second with one
`ps` invocation across all lanes. Idle queues make no sampling calls.
Each finished command with samples contributes a record under
`resource_peaks.json` in queue state. Human reports show the last five
records and JSON reports show up to 128. Short commands or brief spikes
can escape sampling. Use these observations to tune kind reservations.
