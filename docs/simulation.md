# Comparing schedules

Use `agentq replay --simulate` to try a scheduling change on recorded
work. It reads tickets and the current rules. It never submits requests,
runs their programs, updates the rules or changes reservations.

```sh
agentq replay --simulate
agentq replay --simulate --slots 2 --cpu 8 --memory-mib 16384
agentq replay --simulate --slots 2 --policy shortest --json
```

For example, two encoding requests arrive together and take ten and four
seconds on one lane. With one slot the last one finishes at 14 seconds.
With two slots it finishes at 10 seconds if both fit. If each requires two
CPUs, a three-CPU budget keeps them sequential. With one slot, starting the
shorter request first cuts the longer of the two waits from ten to four
seconds and leaves the completion time unchanged.

## Reading the comparison

- **Observed** uses recorded submission, start and finish times.
- **Modeled** schedules those arrivals using configured lane widths and current
  kind priorities. Only explicit CPU and memory limits apply, after
  subtracting the corresponding owner reserves.
- **Projected** uses the same model with the options below. The change in
  elapsed time and p95 wait is relative to the modeled baseline. Negative
  changes indicate less time.

Elapsed seconds span the first submission to the final completion,
including gaps in arrivals. Wait is measured per ticket, including any
time spent waiting on prerequisites. P95 uses nearest rank. Peak actions
counts simultaneous batches and standalone runs. An action finishing just
as another starts frees its slot first. Times resolve to microseconds.

| Option | Effect on the projection |
| --- | --- |
| `--slots N` | Allow up to N simultaneous actions **per lane**. |
| `--cpu N` | Set total usable CPU units across all lanes. |
| `--memory-mib N` | Set total usable reserved memory across all lanes, in MiB. |
| `--policy priority` | Higher kind priority first, then ticket number. This is the default. |
| `--policy fifo` | Earlier ticket number first. |
| `--policy shortest` | Shortest recorded duration first, then ticket number. This assumes perfect foreknowledge. |
| `--json` | Include both scenarios, all three sets of measurements and coverage counts. Memory limits are in bytes. |

Numeric options take positive integers. CPU and memory overrides already
exclude any owner reserve. A missing configured limit is uncapped unless
overridden. An action larger than the projected budget gives an error
naming a ticket. If only the baseline is infeasible, the projection still
runs and JSON reports `baseline_error`.

## Scope and limits

The simulator uses finished tickets with ordered timestamps and kinds
that still exist. This includes failed and cancelled runs with measured
times. It reports how many tickets it skipped. Shared results consume
no extra slot. A dependent follows the original execution. Completion
and success prerequisites retain the recorded outcome. Prerequisites
outside the timed set use their recorded finish as a fixed release time.
Missing prerequisites and dependency cycles are errors.

A recorded batch stays together and waits for all its members to arrive.
Its duration spans the first member start to the last finish. It takes
one slot in each member lane and the largest declared reservation in each
dimension. Its highest priority and earliest ticket set its ordering.
The scheduler admits the highest-ranked ready action that fits, including
lower-ranked work while a larger request waits. Exclusive GPU requests
exclude other GPU users. Only one heavy disk action can run at once.

This model holds service times constant. It treats a multi-stage job as
one interval, so a slower machine, changed batch composition, competition
for resources, readiness checks, owner holds and outside activity can
all make real results differ. It uses declared costs without consulting
live capacity or learned measurements. Check how closely the baseline
matches observations before interpreting any projected improvement.

Ordinary `replay --until ID` still reconstructs event states. Simulation
uses the full ticket history, including imported jobs for which individual
transitions may be unavailable. The two modes are separate.
