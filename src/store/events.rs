//! JSON queues append one line per transition. The cursor is the byte just
//! past the newline, so following a quiet queue costs no history scan.
use crate::job::Job;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::path::Path;

pub(super) fn transition(old: Option<&Job>, job: &Job, importing: bool) -> Option<Value> {
    if old.is_some_and(|o| o.status == job.status && o.waiting == job.waiting && o.cancel == job.cancel) {
        return None;
    }
    let at = if importing { job.finished.or(job.started).unwrap_or(job.submitted) } else { super::now() };
    Some(json!({"at": at, "ticket": job.ticket, "agent": job.agent, "kind": job.kind,
            "status":job.status, "waiting":job.waiting, "cancel":job.cancel,
            "group":job.workflow.group, "imported":importing}))
}

pub(super) fn read(path: &Path, since: u64) -> Result<Vec<(u64, Value)>, String> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(super::describe("read events from", path, &e)),
    };
    let err = |e| super::describe("read events from", path, &e);
    if since >= file.metadata().map_err(err)?.len() {
        return Ok(Vec::new());
    }
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(since)).map_err(err)?;
    let mut cursor = since;
    let mut rows = Vec::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let size = reader.read_until(b'\n', &mut bytes).map_err(err)?;
        if bytes.last() != Some(&b'\n') {
            break;
        }
        cursor += size as u64;
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(event) if event.is_object() => rows.push((cursor, event)),
            // A non-cursor seek can land in the middle of a row.
            _ if since != 0 && cursor == since + size as u64 => continue,
            _ => return Err(format!("invalid queue event in {} at byte {}", path.display(), cursor - size as u64)),
        }
    }
    Ok(rows)
}
