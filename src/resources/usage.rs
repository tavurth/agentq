//! On-demand process accounting, plus optional samples of child process
//! groups while they run. The regular one-second watchdog supplies the clock.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::config::Rules;
use crate::exec::{Exec, Exit, RealExec, RunSpec};
use crate::store::{now, read_state, warned, write_json, Store};
use serde::{Deserialize, Serialize};

pub(super) const FILE: &str = "resource_peaks.json";
const KEEP: usize = 128;

#[derive(Default, Serialize)]
pub(super) struct Usage {
    pub processes: usize,
    pub cpu_percent: f64,
    pub rss_bytes: u64,
}

impl Usage {
    fn add(&mut self, p: &Process) {
        self.processes += 1;
        self.cpu_percent += p.cpu;
        self.rss_bytes = self.rss_bytes.saturating_add(p.rss);
    }
}

struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    cpu: f64,
    rss: u64,
}

fn parse(line: &str) -> Option<Process> {
    let mut fields = line.split_whitespace();
    Some(Process {
        pid: fields.next()?.parse().ok()?,
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        cpu: fields.next()?.parse().ok()?,
        rss: fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?,
    })
}

fn processes() -> Option<Vec<Process>> {
    let child = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-axo", "pid=,ppid=,pgid=,pcpu=,rss="])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let probe = child.id() as i32;
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).lines().filter_map(parse).filter(|p| p.pid != probe).collect())
}

/// Traverse only descendants of this runner. The dedicated process
/// groups let us sample jobs separately even in concurrent lanes.
fn descendants(rows: &[Process], pid: i32) -> Option<(Usage, Usage)> {
    let mut runner = Usage::default();
    runner.add(rows.iter().find(|p| p.pid == pid)?);
    let mut children = BTreeMap::<i32, Vec<&Process>>::new();
    for row in rows {
        children.entry(row.parent).or_default().push(row);
    }
    let mut jobs = Usage::default();
    let mut todo = vec![pid];
    let mut seen = BTreeSet::from([pid]);
    while let Some(parent) = todo.pop() {
        for p in children.remove(&parent).unwrap_or_default() {
            if seen.insert(p.pid) {
                jobs.add(p);
                todo.push(p.pid);
            }
        }
    }
    Some((runner, jobs))
}

pub(super) fn live(pid: Option<i32>) -> Option<(Usage, Usage)> {
    let pid = pid.filter(|p| *p > 0)?;
    descendants(&processes()?, pid)
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Peak {
    /// Successful, individually attributable commands only. Earlier records
    /// predate this attribution and remain available for inspection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub tickets: Vec<String>,
    pub program: String,
    pub finished: f64,
    pub samples: usize,
    pub cpu_percent: f64,
    pub rss_bytes: u64,
}

pub(super) fn history(store: &Store) -> Result<Vec<Peak>, String> {
    read_state(&store.path(FILE), "sampled resource peaks")
}

struct Meter {
    store: Store,
    totals: Mutex<BTreeMap<String, super::profile::Usage>>,
    running: Mutex<BTreeMap<i32, Peak>>,
}

impl Meter {
    fn finish(&self, pid: i32, passed: bool, measured: Option<(f64, u64)>) -> Result<(), String> {
        // Serialize read-modify-write with other command completions.
        let mut running = self.running.lock().expect("resource sampler");
        let Some(mut item) = running.remove(&pid) else { return Ok(()) };
        {
            let mut totals = self.totals.lock().expect("command totals");
            for ticket in &item.tickets {
                let total = totals.entry(ticket.clone()).or_default();
                if let Some((cpu, rss)) = measured
                    && item.tickets.len() == 1
                {
                    total.cpu_s += cpu;
                    total.peak_rss_bytes = total.peak_rss_bytes.max(rss).max(item.rss_bytes);
                } else {
                    total.shared = true;
                }
            }
        }
        if item.samples == 0 {
            return Ok(());
        }
        item.finished = now();
        if passed && let [ticket] = item.tickets.as_slice() {
            item.kind = self.store.job(ticket).map(|job| job.kind);
        }
        let path = self.store.path(FILE);
        let mut peaks: Vec<Peak> = read_state(&path, "sampled resource peaks")?;
        peaks.insert(0, item);
        peaks.truncate(KEEP);
        write_json(&path, &peaks)
    }
}

impl Exec for Meter {
    fn run(&self, spec: &RunSpec) -> Exit {
        let mut child = None;
        let mut measured = None;
        let exit = RealExec::observed(
            spec,
            |pid| {
                child = Some(pid);
                let tickets = spec
                    .cancel_when
                    .iter()
                    .filter_map(|path| Some(path.parent()?.file_name()?.to_str()?.to_owned()))
                    .collect();
                let program =
                    std::path::Path::new(&spec.program).file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.running
                    .lock()
                    .expect("resource sampler")
                    .insert(pid, Peak { tickets, program, ..Peak::default() });
            },
            |cpu, rss| measured = Some((cpu, rss)),
        );
        if let Some(pid) = child {
            warned(self.finish(pid, exit.passed(), measured));
        }
        exit
    }

    fn completed(&self, job: &crate::job::Job, rules: &Rules) {
        // Serialize the profile read-modify-write across all lanes.
        let mut totals = self.totals.lock().expect("command totals");
        let Some(mut usage) = totals.remove(&job.ticket) else { return };
        if job.status != crate::job::Status::Passed || usage.shared {
            return;
        }
        let path = self.store.results(&job.ticket).join("gpu_seconds");
        if path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() <= 64) {
            usage.gpu_s = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.);
        }
        warned(super::profile::History::save(&self.store, rules, job, usage));
    }

    fn observe(&self) {
        if self.running.lock().expect("resource sampler").is_empty() {
            return;
        }
        let Some(rows) = processes() else { return };
        let mut groups = BTreeMap::<i32, Usage>::new();
        for p in &rows {
            groups.entry(p.group).or_default().add(p);
        }
        for (pid, peak) in self.running.lock().expect("resource sampler").iter_mut() {
            if let Some(u) = groups.get(pid) {
                peak.samples += 1;
                peak.cpu_percent = peak.cpu_percent.max(u.cpu_percent);
                peak.rss_bytes = peak.rss_bytes.max(u.rss_bytes);
            }
        }
    }
}

pub(crate) fn executor(rules: &Rules, store: &Store) -> Box<dyn Exec> {
    if rules.resources.as_ref().is_some_and(|b| b.measure || b.learn) {
        Box::new(Meter { store: store.clone(), running: Mutex::default(), totals: Mutex::default() })
    } else {
        Box::new(RealExec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_only_the_runner_tree_even_out_of_order() {
        let rows: Vec<_> = ["3 2 2 90.5 32", "9 1 9 23 800", "1 0 1 4 120", "2 1 2 1.5 9", "4 3 2 55 15"]
            .into_iter()
            .filter_map(parse)
            .collect();
        let (runner, jobs) = descendants(&rows, 2).unwrap();
        assert_eq!((runner.cpu_percent, runner.rss_bytes), (1.5, 9 * 1024));
        assert_eq!((jobs.processes, jobs.cpu_percent, jobs.rss_bytes), (2, 145.5, 47 * 1024));
        assert!(descendants(&rows, 77).is_none());
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;
    use crate::job::Job;

    #[test]
    fn short_processes_survive_restart_and_missing_gpu_is_unknown() {
        let dir = std::env::temp_dir().join(format!("agentq-profiles-{}", std::process::id()));
        let store = Store::open(&dir).unwrap();
        let rules = Rules::parse(&format!("{}\n[resources]\nlearn=true", crate::config::DEFAULTS), "test").unwrap();
        for ticket in ["t1", "t2", "t3"] {
            let exec = executor(&rules, &store);
            let mut job = Job::new(ticket, "a", "run", vec!["secret-command".into()], None, now());
            job.started = Some(now());
            let out = store.results(ticket);
            let spec = RunSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), if ticket == "t3" { "exit 1" } else { "exit 0" }.into()],
                cwd: dir.clone(),
                env: vec![],
                timeout_s: 10,
                log: out.join("log"),
                stdout: None,
                cancel_when: vec![out.join("cancel")],
                stop_when: vec![],
            };
            if ticket == "t2" {
                std::fs::write(out.join("gpu_seconds"), "0.125").unwrap();
            }
            let result = exec.run(&spec);
            job.finish(&result, now());
            exec.completed(&job, &rules);
        }
        let report = crate::resources::report(&store, &rules, true).unwrap();
        assert!(!report.contains("secret-command"));
        let json: serde_json::Value = serde_json::from_str(&report).unwrap();
        let records = json["command_profiles"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["closest"], serde_json::json!(["t1", 100]));
        assert_eq!(records[0]["usage"]["gpu_s"], 0.125);
        assert!(records[1]["usage"]["gpu_s"].is_null());
        assert!(records[0]["usage"]["cpu_s"].as_f64().unwrap() >= 0.);
        assert!(records[0]["wall_s"].as_f64().unwrap() > 0.);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
