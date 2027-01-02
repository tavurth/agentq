//! Recent successful requests, separate from per-process reservation peaks.
use crate::config::Rules;
use crate::job::Job;
use crate::store::{read_state, warned, write_json, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

// At five seconds of combined work a profile ties an unknown command.
// This avoids giving even a very expensive job a head start over new work.
const NEUTRAL: f64 = 15.;
const FILE: &str = "command_profiles.json";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Usage {
    pub cpu_s: f64,
    pub peak_rss_bytes: u64,
    pub gpu_s: Option<f64>,
    #[serde(skip)]
    pub shared: bool,
}

#[derive(Serialize, Deserialize)]
struct Signature {
    family: u64,
    exact: u64,
    tokens: Vec<u64>,
}

fn hash(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(blake3::hash(bytes).as_bytes()[..8].try_into().unwrap())
}

impl Signature {
    fn new(j: &Job, rules: &Rules) -> Self {
        let kind = rules.kinds.get(&j.kind);
        let program = kind.filter(|k| k.command.first().is_some_and(|s| s == "{args}")).and(j.args.first());
        let family = hash(format!("{kind:?}/{program:?}/{:?}", j.needs).as_bytes());
        let exact = hash(&serde_json::to_vec(&j.args).unwrap());
        let tokens = j.args.iter().take(64).map(|s| hash(s.as_bytes())).collect();
        Self { family, exact, tokens }
    }

    fn similarity(&self, other: &Self) -> u32 {
        if self.family != other.family {
            return 0;
        }
        if self.exact == other.exact {
            return 100;
        }
        let same = self.tokens.iter().zip(&other.tokens).filter(|(a, b)| a == b).count();
        (100 * same / self.tokens.len().max(other.tokens.len()).max(1)).min(99) as u32
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    ticket: String,
    kind: String,
    signature: Signature,
    wall_s: f64,
    usage: Usage,
    closest: Option<(String, u32)>,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct History(Vec<Record>);

impl History {
    pub(super) fn read(store: &Store) -> Result<Self, String> {
        read_state(&store.path(FILE), "command profiles")
    }

    // Contention retries usually see the same atomically replaced file.
    pub(crate) fn load(store: &Store, rules: &Rules) -> Arc<Self> {
        if !rules.resources.as_ref().is_some_and(|b| b.learn) {
            return Arc::default();
        }
        struct Snapshot {
            path: std::path::PathBuf,
            modified: std::time::SystemTime,
            inode: u64,
            history: Arc<History>,
        }
        use std::os::unix::fs::MetadataExt;
        static CACHE: Mutex<Option<Snapshot>> = Mutex::new(None);
        let path = store.path(FILE);
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(meta) = path.metadata() else { return Arc::default() };
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let inode = meta.ino();
        if let Some(old) = cache.as_ref()
            && old.path == path
            && old.modified == modified
            && old.inode == inode
        {
            return old.history.clone();
        }
        let history = Arc::new(warned(Self::read(store)).unwrap_or_default());
        *cache = Some(Snapshot { path, modified, inode, history: history.clone() });
        history
    }

    pub(super) fn summary(&self) -> String {
        let mut out = String::new();
        for r in self.0.iter().take(5) {
            let gpu = r.usage.gpu_s.map_or_else(|| "unknown".into(), |v| format!("{v:.3}s"));
            let near = r.closest.as_ref().map_or_else(String::new, |(t, s)| format!(", {s}% match to {t}"));
            out.push_str(&format!(
                "\n  {} {}: {:.2}s elapsed, {:.3}s CPU, GPU {gpu}, {} MiB RSS{near}",
                r.ticket,
                r.kind,
                r.wall_s,
                r.usage.cpu_s,
                r.usage.peak_rss_bytes >> 20
            ));
        }
        if out.is_empty() {
            out
        } else {
            format!("\nrecent command profiles:{out}")
        }
    }

    pub(super) fn save(store: &Store, rules: &Rules, job: &Job, usage: Usage) -> Result<(), String> {
        let (Some(start), Some(end)) = (job.started, job.finished) else { return Ok(()) };
        if end <= start || usage.shared {
            return Ok(());
        }
        let path = store.path(FILE);
        let mut history: Self = read_state(&path, "command profiles")?;
        let signature = Signature::new(job, rules);
        let closest = history.matches(&job.kind, &signature).first().map(|(score, r)| (r.ticket.clone(), *score));
        history.0.insert(
            0,
            Record {
                ticket: job.ticket.clone(),
                kind: job.kind.clone(),
                signature,
                wall_s: end - start,
                usage,
                closest,
            },
        );
        history.0.truncate(256);
        write_json(&path, &history)
    }

    fn matches(&self, kind: &str, signature: &Signature) -> Vec<(u32, &Record)> {
        let mut hits: Vec<_> = self
            .0
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| (signature.similarity(&r.signature), r))
            .filter(|(s, _)| *s > 0)
            .collect();
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        hits
    }

    pub(crate) fn predict(&self, j: &Job, rules: &Rules) -> Option<Prediction> {
        if self.0.is_empty() {
            return None;
        }
        let sig = Signature::new(j, rules);
        let hits = self.matches(&j.kind, &sig);
        let score = hits.first()?.0;
        if score < 70 {
            return None;
        }
        let group: Vec<_> = hits.iter().take_while(|(s, _)| *s == score).take(5).map(|(_, r)| *r).collect();
        let median =
            |get: fn(&Record) -> f64| crate::estimate::median(&mut group.iter().map(|r| get(r)).collect::<Vec<_>>());
        let secs = median(|r| r.wall_s);
        let cpu = median(|r| r.usage.cpu_s);
        let gpu = group.iter().all(|r| r.usage.gpu_s.is_some()).then(|| median(|r| r.usage.gpu_s.unwrap()));
        let mut bonus = NEUTRAL;
        let minimum = if score == 100 { 2 } else { 3 };
        if group.len() >= minimum && j.expect_s.is_none() {
            // Bounded head start in seconds. A warm family breaks close ties.
            let gpu_cost = gpu.unwrap_or_else(|| {
                // A reservation is only a scheduling hint, never a measured value.
                match rules.kinds.get(&j.kind).map(super::Request::from_kind).unwrap_or_default().gpu {
                    super::Gpu::None => 0.,
                    super::Gpu::Shared | super::Gpu::Exclusive => secs,
                }
            });
            bonus = 30. / (1. + (secs + cpu + gpu_cost) / 5.);
            if self
                .0
                .iter()
                .find(|r| rules.kinds.get(&r.kind).map(|k| k.lane()) == rules.kinds.get(&j.kind).map(|k| k.lane()))
                .is_some_and(|r| r.kind == j.kind && sig.similarity(&r.signature) >= 70)
            {
                bonus += 2.;
            }
        }
        Some(Prediction { secs, bonus, score, count: group.len() })
    }

    pub(crate) fn sort(&self, jobs: &mut [&Job], rules: &Rules, first: &BTreeSet<String>, now: f64) {
        if self.0.is_empty() {
            return;
        }
        jobs.sort_by_cached_key(|j| {
            let p = rules.kinds.get(&j.kind).map_or(0, |k| k.priority());
            let old = now - j.submitted >= 32.;
            let bonus = if old { 0. } else { self.predict(j, rules).map_or(NEUTRAL, |p| p.bonus) };
            (
                !first.contains(&j.agent),
                std::cmp::Reverse(p),
                !old,
                if old { 0 } else { ((j.submitted - bonus) * 1000.) as i64 },
                j.number(),
            )
        });
    }
}

pub(crate) struct Prediction {
    pub secs: f64,
    bonus: f64,
    score: u32,
    count: usize,
}

impl Prediction {
    pub(crate) fn estimate(&self) -> crate::estimate::Estimate {
        crate::estimate::Estimate {
            secs: self.secs,
            from: format!("{} successful runs at {}% command similarity", self.count, self.score),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Rules;

    fn job(id: &str, arg: &str, t: f64) -> Job {
        Job::new(id, id, "run", vec!["render".into(), "scene".into(), "--view".into(), arg.into()], None, t)
    }
    fn add(h: &mut History, j: &Job, rules: &Rules, secs: f64, cpu: f64) {
        h.0.push(Record {
            ticket: format!("t{}", h.0.len() + 10),
            kind: j.kind.clone(),
            signature: Signature::new(j, rules),
            wall_s: secs,
            usage: Usage { cpu_s: cpu, ..Default::default() },
            closest: None,
        });
    }

    #[test]
    fn short_work_can_pass_but_priority_and_age_win() {
        let r = Rules::defaults().unwrap();
        let slow = job("t1", "slow", 1.);
        let fast = job("t2", "fast", 2.);
        let mut h = History::default();
        let order = |h: &History, first: BTreeSet<String>, now| {
            let mut jobs = vec![&slow, &fast];
            h.sort(&mut jobs, &r, &first, now);
            jobs[0].ticket.clone()
        };
        add(&mut h, &fast, &r, 1., 1.);
        assert_eq!(order(&h, Default::default(), 3.), "t1");
        add(&mut h, &fast, &r, 1., 1.);
        for _ in 0..2 {
            add(&mut h, &slow, &r, 1., 100.);
        }
        assert_eq!(order(&h, Default::default(), 3.), "t2");
        assert_eq!(order(&h, Default::default(), 33.), "t1");
        assert_eq!(order(&h, BTreeSet::from(["t1".into()]), 3.), "t1");
    }

    #[test]
    fn familiar_expensive_work_does_not_jump_unknown_work() {
        let r = Rules::defaults().unwrap();
        let unknown = job("t1", "first", 1.);
        let heavy = job("t2", "second", 2.);
        let mut h = History::default();
        for _ in 0..2 {
            add(&mut h, &heavy, &r, 60., 80.);
        }
        let mut jobs = vec![&unknown, &heavy];
        h.sort(&mut jobs, &r, &Default::default(), 3.);
        assert_eq!(jobs[0].ticket, "t1");
    }

    #[test]
    fn similar_args_supply_a_median_but_exact_and_program_boundaries_win() {
        let r = Rules::defaults().unwrap();
        let mut h = History::default();
        for (arg, secs) in [("x", 1.), ("y", 50.), ("z", 2.)] {
            add(&mut h, &job("t1", arg, 1.), &r, secs, 1.);
        }
        let mut j = job("t2", "w", 1.);
        let p = h.predict(&j, &r).unwrap();
        assert_eq!((p.score, p.secs), (75, 2.));
        assert!(p.bonus > NEUTRAL);
        j.args[3] = "y".into();
        assert_eq!(h.predict(&j, &r).unwrap().secs, 50.);
        j.args[0] = "other".into();
        assert!(h.predict(&j, &r).is_none());
    }
}
