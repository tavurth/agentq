//! One wait session, with one timeout and one exit status across all completions.
use super::*;
use std::collections::HashSet;

pub(crate) struct Tickets {
    pub pending: Vec<String>,
    all: bool,
    exit: i32,
}

impl Tickets {
    pub fn parse(mut args: Vec<String>) -> Result<Self, String> {
        let all = args.iter().any(|s| s == "--all");
        if all && args.iter().any(|s| s == "--any") {
            return Err("choose --any or --all".into());
        }
        args.retain(|s| s != "--any" && s != "--all");
        let mut seen = HashSet::new();
        args.retain(|s| seen.insert(s.clone()));
        if args.is_empty() {
            return Err("which ticket?".into());
        }
        for t in &args {
            if !t.strip_prefix('t').is_some_and(|n| n.parse::<u64>().is_ok_and(|v| v > 0 && v.to_string() == n)) {
                return Err(format!("invalid ticket {t}"));
            }
        }
        Ok(Self { pending: args, all, exit: 0 })
    }

    pub fn read(&self, store: &Store) -> Result<Vec<Job>, String> {
        self.pending.iter().map(|t| store.job(t).ok_or_else(|| format!("no ticket {t}"))).collect()
    }

    pub fn completed(jobs: &[Job]) -> Option<&Job> {
        jobs.iter()
            .filter(|j| j.status.done())
            .min_by(|a, b| a.finished.unwrap_or_default().total_cmp(&b.finished.unwrap_or_default()))
    }

    pub fn accept(&mut self, ticket: &str, text: String, code: i32) -> Result<Option<(String, i32)>, String> {
        let i = self.pending.iter().position(|t| t == ticket).ok_or("unexpected wait result")?;
        self.pending.remove(i);
        if self.exit == 0 {
            self.exit = code;
        }
        if !self.all || self.pending.is_empty() {
            return Ok(Some((text, self.exit)));
        }
        println!("{text}");
        Ok(None)
    }
}

pub(crate) fn summary(store: &Store, jobs: &[Job], rules: &Rules) -> String {
    jobs.iter().map(|j| progress(store, j, rules)).collect::<Vec<_>>().join("\n")
}

pub(crate) fn timed_out(jobs: &[Job]) -> String {
    jobs.iter().map(|j| format!("{} {}", j.ticket, j.status.word())).collect::<Vec<_>>().join("\n")
}

pub(crate) fn local(
    store: &Store,
    mut tickets: Tickets,
    timeout: Option<f64>,
    rules: Option<&Rules>,
) -> Result<(String, i32), String> {
    let start = std::time::Instant::now();
    let mut previous = String::new();
    loop {
        let jobs = tickets.read(store)?;
        if let Some(job) = Tickets::completed(&jobs) {
            let (text, code) = wait(store, &job.ticket, Some(0.))?;
            if let Some(result) = tickets.accept(&job.ticket, text, code)? {
                return Ok(result);
            }
            continue;
        }
        if let Some(rules) = rules {
            let line = summary(store, &jobs, rules);
            if previous != line {
                eprintln!("{line}");
                previous = line;
            }
        }
        let left = timeout.unwrap_or(f64::INFINITY) - start.elapsed().as_secs_f64();
        if left <= 0. {
            return Ok((timed_out(&jobs), 124));
        }
        std::thread::sleep(Duration::from_secs_f64(left.min(0.5)));
    }
}
