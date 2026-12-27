//! Offline, single-transaction import. Publish by renaming the closed
//! database only after every record and index has committed successfully.
use super::*;
use crate::store::Store;
use std::fs::{self, OpenOptions};
use std::path::Path;

impl Store {
    /// Open an existing database or bootstrap an empty queue. Converting
    /// existing JSON state always requires an explicit migration.
    pub fn open_redb(root: &Path) -> std::result::Result<Self, String> {
        Self::make_dirs(root)?;
        let mut store = Store::at(root);
        let path = root.join(FILE);
        if !path.try_exists().map_err(|e| e.to_string())? {
            initialise(&store, false).map_err(|e| format!("initialise {}: {e}", path.display()))?;
        }
        let db = Queue::open(root).map_err(|e| format!("open {}: {e}", path.display()))?;
        store.database = Some(Arc::new(db));
        Ok(store)
    }

    /// Convert a stopped JSON queue. Its original job files remain intact.
    pub fn migrate_redb(root: &Path) -> std::result::Result<String, String> {
        Self::make_dirs(root)?;
        let path = root.join(FILE);
        let n = initialise(&Store::at(root), true).map_err(|e| format!("migrate to {}: {e}", path.display()))?;
        Ok(format!("Migrated {n} tickets to {}. Original JSON files retained.", path.display()))
    }
}

fn initialise(store: &Store, import: bool) -> Result<usize> {
    let path = store.path(FILE);
    let runner = OpenOptions::new().write(true).truncate(false).create(true).open(store.path("runner.lock"))?;
    runner.try_lock().map_err(|e| format!("stop the existing runner before migration ({e})"))?;
    let _guard = store.lock()?;
    if path.try_exists()? {
        if import {
            return Err("queue.redb already exists, refusing to overwrite it".into());
        }
        return Ok(0);
    }
    let mut tickets = Vec::new();
    for entry in fs::read_dir(store.path("jobs"))? {
        let p = entry?.path();
        if p.extension().is_some_and(|ext| ext == "json") {
            tickets.push(p);
        }
    }
    if !import {
        let message = "existing queue state found. Stop the runner and run migrate before enabling redb";
        if !tickets.is_empty() {
            return Err(message.into());
        }
        for name in [
            "next_ticket",
            "next_batch",
            "hold.json",
            "durations.jsonl",
            "events.jsonl",
            "claims.json",
            "switches.json",
            "binaries.json",
        ] {
            if store.path(name).try_exists()? {
                return Err(message.into());
            }
        }
    }
    tickets.sort_by_key(|p| crate::job::ticket_number(&p.file_stem().unwrap_or_default().to_string_lossy()));
    let tmp = store.path(&format!("queue.{}.migrating", std::process::id()));
    OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = import_records(store, &tmp, &tickets).and_then(|()| {
        fs::rename(&tmp, &path)?;
        Ok(tickets.len())
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn import_records(store: &Store, path: &Path, tickets: &[std::path::PathBuf]) -> Result<()> {
    let db = builder().create(path)?;
    let tx = db.begin_write()?;
    tx.open_table(JOBS)?;
    tx.open_table(PENDING)?;
    tx.open_table(ACTIVE)?;
    tx.open_table(AGENT)?;
    tx.open_table(GROUP)?;
    tx.open_table(REQUEST)?;
    {
        let mut events = tx.open_table(EVENTS)?;
        for (cursor, event) in store.events(0)? {
            events.insert(cursor, serde_json::to_vec(&event)?.as_slice())?;
        }
    }
    state::import(&tx, store)?;
    let mut next_ticket = 1;
    let mut next_batch = 1;
    for p in tickets {
        let job: Job = serde_json::from_slice(&fs::read(p)?).map_err(|e| format!("read {}: {e}", p.display()))?;
        if p.file_stem() != Some(std::ffi::OsStr::new(&job.ticket)) {
            return Err(format!("ticket mismatch in {}", p.display()).into());
        }
        next_ticket = next_ticket.max(number(&job.ticket, 't')?.checked_add(1).ok_or("ticket overflow")?);
        for b in [&job.batch, &job.built_in].into_iter().flatten() {
            next_batch = next_batch.max(number(b, 'b')?.checked_add(1).ok_or("batch overflow")?);
        }
        put(&tx, &job, true)?;
    }
    for (folder, prefix, next) in [("results", 't', &mut next_ticket), ("batches", 'b', &mut next_batch)] {
        for entry in fs::read_dir(store.path(folder))? {
            if let Ok(n) = number(&entry?.file_name().to_string_lossy(), prefix) {
                *next = (*next).max(n.checked_add(1).ok_or("counter overflow")?);
            }
        }
    }
    for (key, floor) in [("next_ticket", next_ticket), ("next_batch", next_batch)] {
        let value = optional(store, key)?
            .map(|s| s.trim().parse::<u64>())
            .transpose()
            .map_err(|e| format!("read {key}: {e}"))?
            .unwrap_or(1);
        tx.open_table(COUNTERS)?.insert(key, value.max(floor))?;
    }
    tx.open_table(COUNTERS)?.insert("schema", SCHEMA)?;
    if let Some(text) = optional(store, "hold.json")? {
        serde_json::from_str::<Hold>(&text).map_err(|e| format!("read hold.json: {e}"))?;
        tx.open_table(SETTINGS)?.insert("hold", text.as_bytes())?;
    }
    {
        let mut timings = tx.open_table(TIMINGS)?;
        if let Some(text) = optional(store, "durations.jsonl")? {
            for (i, line) in text.lines().enumerate() {
                serde_json::from_str::<Timing>(line).map_err(|e| format!("durations.jsonl:{}: {e}", i + 1))?;
                timings.insert(i as u64 + 1, line.as_bytes())?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn optional(store: &Store, name: &str) -> Result<Option<String>> {
    match fs::read_to_string(store.path(name)) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {name}: {e}").into()),
    }
}
