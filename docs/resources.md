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
CPU cost defaults to its configured `jobs` or one, capped at the usable
CPU budget. On a smaller host, `reserve_cpu` leaves at least one CPU
available. An explicit CPU ceiling must exceed the reserve. Unspecified memory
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

## Learning reservations from recent jobs

Start with `measure = true` to collect samples and review the recommendations
in `agentq resources`. To apply them automatically, enable learning in the
same table and restart the worker. This also enables measurement.

```toml
[resources]
learn = true
```

The estimator uses the most recent 20 distinct tickets of each kind within
the 128 retained samples. It considers only sampled commands that exited
successfully and belonged to one ticket. Failed commands, merged commands
with multiple tickets, and older records lacking kind attribution remain
visible in history. Several commands on one ticket contribute their largest
CPU and RSS values independently. Commands and arguments can be anything,
so use separate kinds for substantially different workloads.

With at least three eligible tickets the worker takes the 90th percentile
of each peak, rounding CPU up to whole cores. Each increase is capped at
the machine's scheduling budget. Declared costs remain floors, including
those that exceed the budget. GPU and disk settings stay explicit. When
no capacity is reserved, the live memory check uses the declared floor
because RSS can double-count shared pages. The full learned reservation
still counts against later admissions. A running reservation remains fixed
until its action finishes. The worker uses short-lived leases in the queue
directory for this when no shared coordinator is configured.

JSON reports include `recommendations` keyed by kind. Compare `declared`,
`observed_p90` (including eligible ticket count), `recommended` and
`effective`. A null observation indicates missing samples. Until enough
samples exist, the recommendation equals the declared cost. Disabling
`learn` restores declared costs. Learning changes admission decisions only
and never rewrites project settings or alters commands.
