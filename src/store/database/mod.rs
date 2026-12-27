//! Single-writer queue storage. Live tickets, secondary indexes and events
//! are committed in the same redb transaction. Logs and collected artifacts
//! continue to have ordinary filesystem paths.
mod migrate;
mod state;
pub use state::BuildVersion;

use std::ops::Bound::{Excluded, Unbounded};
use std::path::Path;
use std::sync::{Arc, Mutex};

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition, WriteTransaction};
use serde_json::Value;

use super::{Hold, Timing};
use crate::job::Job;

pub(super) const FILE: &str = "queue.redb";
const SCHEMA: u64 = 1;
const COUNTERS: TableDefinition<&str, u64> = TableDefinition::new("counters");
const JOBS: TableDefinition<u64, &[u8]> = TableDefinition::new("jobs");
const PENDING: TableDefinition<u64, ()> = TableDefinition::new("pending");
const ACTIVE: TableDefinition<u64, ()> = TableDefinition::new("active");
const AGENT: TableDefinition<(&str, u64), ()> = TableDefinition::new("agent");
const GROUP: TableDefinition<(&str, u64), ()> = TableDefinition::new("group");
const REQUEST: TableDefinition<(&str, u64), ()> = TableDefinition::new("passed_request");
const SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("settings");
const TIMINGS: TableDefinition<u64, &[u8]> = TableDefinition::new("timings");
const EVENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("events");

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub(super) struct Queue {
    db: Database,
    pending: Mutex<Option<Arc<[Job]>>>,
}

fn number(ticket: &str, prefix: char) -> Result<u64> {
    let n: u64 = ticket.strip_prefix(prefix).ok_or_else(|| format!("invalid id {ticket:?}"))?.parse()?;
    if n == 0 || ticket != format!("{prefix}{n}") {
        return Err(format!("invalid id {ticket:?}").into());
    }
    Ok(n)
}

fn builder() -> redb::Builder {
    let mut b = Database::builder();
    b.set_cache_size(8 * 1024 * 1024);
    b
}

fn passed_key(job: &Job) -> Result<String> {
    Ok(serde_json::to_string(&(&job.kind, &job.args))?)
}

fn put(tx: &WriteTransaction, job: &Job, importing: bool) -> Result<()> {
    let n = number(&job.ticket, 't')?;
    let bytes = serde_json::to_vec(job)?;
    let mut table = tx.open_table(JOBS)?;
    let old = table.insert(n, bytes.as_slice())?.map(|row| serde_json::from_slice::<Job>(row.value())).transpose()?;
    if let Some(old) = &old {
        if importing {
            return Err(format!("duplicate ticket {}", job.ticket).into());
        }
        tx.open_table(AGENT)?.remove((old.agent.as_str(), n))?;
        if let Some(group) = old.workflow.group.as_deref() {
            tx.open_table(GROUP)?.remove((group, n))?;
        }
        if old.status == crate::job::Status::Passed {
            tx.open_table(REQUEST)?.remove((passed_key(old)?.as_str(), n))?;
        }
        tx.open_table(ACTIVE)?.remove(n)?;
        tx.open_table(PENDING)?.remove(n)?;
    }
    tx.open_table(AGENT)?.insert((job.agent.as_str(), n), ())?;
    if let Some(group) = job.workflow.group.as_deref() {
        tx.open_table(GROUP)?.insert((group, n), ())?;
    }
    match job.status {
        crate::job::Status::Queued => {
            tx.open_table(PENDING)?.insert(n, ())?;
        }
        crate::job::Status::Building | crate::job::Status::Running => {
            tx.open_table(ACTIVE)?.insert(n, ())?;
        }
        crate::job::Status::Passed => {
            tx.open_table(REQUEST)?.insert((passed_key(job)?.as_str(), n), ())?;
        }
        _ => {}
    }
    if let Some(event) = super::events::transition(old.as_ref(), job, importing) {
        let mut events = tx.open_table(EVENTS)?;
        let id = events.last()?.map_or(0, |(key, _)| key.value()).checked_add(1).ok_or("event overflow")?;
        events.insert(id, serde_json::to_vec(&event)?.as_slice())?;
    }
    Ok(())
}

impl Queue {
    pub(super) fn open(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        let db = builder().open(&path)?;
        if db.begin_read()?.open_table(COUNTERS)?.get("schema")?.map(|v| v.value()) != Some(SCHEMA) {
            return Err(format!("unsupported schema in {}", path.display()).into());
        }
        Ok(Self { db, pending: Mutex::default() })
    }

    pub(super) fn next(&self, counter: &str) -> Result<u64> {
        let tx = self.db.begin_write()?;
        let n = {
            let mut counters = tx.open_table(COUNTERS)?;
            let n = counters.get(counter)?.ok_or("missing queue counter")?.value();
            counters.insert(counter, n.checked_add(1).ok_or("queue counter exhausted")?)?;
            n
        };
        tx.commit()?;
        Ok(n)
    }

    pub(super) fn job(&self, ticket: &str) -> Result<Option<Job>> {
        let n = number(ticket, 't')?;
        let tx = self.db.begin_read()?;
        let jobs = tx.open_table(JOBS)?;
        Ok(jobs.get(n)?.map(|v| serde_json::from_slice(v.value())).transpose()?)
    }

    pub(super) fn save(&self, jobs: &[Job]) -> Result<()> {
        let tx = self.db.begin_write()?;
        for job in jobs {
            put(&tx, job, false)?;
        }
        let mut cache = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        tx.commit()?;
        *cache = None;
        Ok(())
    }

    pub(super) fn select(&self, keep: impl Fn(&Job) -> bool) -> Result<Vec<Job>> {
        let tx = self.db.begin_read()?;
        let mut out = Vec::new();
        for row in tx.open_table(JOBS)?.iter()? {
            let job = serde_json::from_slice(row?.1.value())?;
            if keep(&job) {
                out.push(job);
            }
        }
        Ok(out)
    }

    pub(super) fn pending(&self) -> Result<Arc<[Job]>> {
        let mut cache = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(jobs) = cache.as_ref() {
            return Ok(jobs.clone());
        }
        let tx = self.db.begin_read()?;
        let mut out = Vec::new();
        for index in [PENDING, ACTIVE] {
            for row in tx.open_table(index)?.iter()? {
                out.push(fetch(&tx, row?.0.value())?);
            }
        }
        out.sort_by_key(Job::number);
        let jobs: Arc<[Job]> = out.into();
        *cache = Some(jobs.clone());
        Ok(jobs)
    }

    pub(super) fn agent(&self, name: &str) -> Result<Vec<Job>> {
        self.index(AGENT, [name])
    }
    pub(super) fn group(&self, name: &str) -> Result<Vec<Job>> {
        self.index(GROUP, [name])
    }
    pub(super) fn past_runs(&self, jobs: &[Job]) -> Result<Vec<Job>> {
        let keys = jobs
            .iter()
            .filter(|j| j.status.active() && j.expect_s.is_none())
            .map(passed_key)
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        self.index(REQUEST, keys.iter().map(String::as_str))
    }

    fn index<'a>(
        &self,
        index: TableDefinition<(&str, u64), ()>,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<Job>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(index)?;
        let mut out = Vec::new();
        for key in keys {
            for row in table.range((key, 0)..=(key, u64::MAX))? {
                out.push(fetch(&tx, row?.0.value().1)?);
            }
        }
        Ok(out)
    }

    pub(super) fn events(&self, since: u64) -> Result<Vec<(u64, Value)>> {
        let tx = self.db.begin_read()?;
        let mut out = Vec::new();
        for row in tx.open_table(EVENTS)?.range((Excluded(since), Unbounded))? {
            let (id, value) = row?;
            out.push((id.value(), serde_json::from_slice(value.value())?));
        }
        Ok(out)
    }

    pub(super) fn hold(&self) -> Result<Option<Hold>> {
        let tx = self.db.begin_read()?;
        let settings = tx.open_table(SETTINGS)?;
        Ok(settings.get("hold")?.map(|v| serde_json::from_slice(v.value())).transpose()?)
    }

    pub(super) fn set_hold(&self, hold: Option<&Hold>) -> Result<()> {
        let tx = self.db.begin_write()?;
        if let Some(h) = hold {
            tx.open_table(SETTINGS)?.insert("hold", serde_json::to_vec(h)?.as_slice())?;
        } else {
            tx.open_table(SETTINGS)?.remove("hold")?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn timings(&self) -> Result<Vec<Timing>> {
        let tx = self.db.begin_read()?;
        let mut out = Vec::new();
        for row in tx.open_table(TIMINGS)?.iter()? {
            out.push(serde_json::from_slice(row?.1.value())?);
        }
        Ok(out)
    }

    pub(super) fn add_timing(&self, t: &Timing) -> Result<()> {
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(TIMINGS)?;
            let id = table.len()? + 1;
            table.insert(id, serde_json::to_vec(t)?.as_slice())?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn fetch(tx: &redb::ReadTransaction, n: u64) -> Result<Job> {
    let jobs = tx.open_table(JOBS)?;
    let row = jobs.get(n)?.ok_or("ticket missing from queue index")?;
    Ok(serde_json::from_slice(row.value())?)
}

pub(super) fn read<T: Default>(r: Result<T>) -> T {
    r.unwrap_or_else(|e| {
        super::warn_once(&format!("read queue.redb: {e}"));
        T::default()
    })
}
