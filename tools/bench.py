"""Run a disposable script queue. Report runner CPU separately from its jobs."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def cpu(pid):
    # BSD time is mm:ss.xx, Linux uses hh:mm:ss. Use the same process at
    # both endpoints. The worker's child CPU never enters this counter.
    raw = subprocess.check_output(["ps", "-p", str(pid), "-o", "time="], text=True).strip()
    total = 0.0
    for field in raw.split(":"):
        total = total * 60 + float(field)
    return total


def bench(binary, idle, count, database, measure):
    env = {k: v for k, v in os.environ.items() if not k.startswith("AGENTQ_")}
    env["AGENTQ_NO_AUTOSTART"] = "1"
    with tempfile.TemporaryDirectory(prefix="aq-", dir="/tmp") as tmp:
        root = Path(tmp).resolve()
        config = root / "agentq.toml"
        config.write_text(f"""
[control]
database = "{database}"
[runner]
idle_exit_s = {idle + 60}
poll_ms = 500
[owner]
approver = "auto"
gated = ["priority"]
[lanes.work]
slots = 2
[lanes.io]
[lanes.other]
[resources]
measure = {str(measure).lower()}
[kinds.script]
mode = "script"
lane = "work"
command = [{json.dumps(sys.executable)}, "-c", "print(6 * 7)"]
""")
        cmd = [str(binary), "--config", str(config)]

        def run(*args):
            return subprocess.check_output(cmd + list(args), cwd=root, env=env, timeout=30, text=True)

        worker = subprocess.Popen(cmd + ["run"], cwd=root, env=env, stdout=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 10
            while not (root / ".agentq/control.sock").exists():
                if worker.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("worker did not start")
                time.sleep(.02)
            run("doctor")
            start = time.monotonic()
            before = cpu(worker.pid)
            time.sleep(idle)
            mid = cpu(worker.pid)
            ready = time.monotonic()
            tickets = [run("submit", "--agent", "bench", "script").splitlines()[0] for _ in range(count)]
            for ticket in tickets:
                run("wait", ticket, "--timeout", "25")
            after = cpu(worker.pid)
            end = time.monotonic()
            run("stop")
            if worker.wait(timeout=5):
                raise RuntimeError("worker failed")
            print(json.dumps(dict(database=database, jobs=count, measure=measure,
                                  idle_seconds=round(ready-start, 3),
                                  idle_cpu_seconds=round(mid-before, 3),
                                  idle_core_percent=round(100*(mid-before)/(ready-start), 3),
                                  work_seconds=round(end-ready, 3),
                                  work_cpu_seconds=round(after-mid, 3))))
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--idle", type=int, default=30)
    parser.add_argument("--jobs", type=int, default=20)
    parser.add_argument("--database", choices=["json", "redb"], default="redb")
    parser.add_argument("--measure", action="store_true")
    options = parser.parse_args()
    if min(options.idle, options.jobs) < 1:
        parser.error("idle and jobs must be positive")
    bench(options.binary.resolve(), options.idle, options.jobs, options.database, options.measure)
