//! A runner advertises its root while holding the queue lock. A stale
//! record after a crash cannot select a queue without a matching live PID.
use super::*;
use crate::runner::Runner;
use std::fs;

#[derive(serde::Serialize, Deserialize)]
struct Entry {
    root: PathBuf,
    config: PathBuf,
    state: PathBuf,
    pid: u32,
}

fn directories() -> impl Iterator<Item = PathBuf> {
    let user = user_dir().map(|p| p.join("active"));
    let shared = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.with_file_name("agentq-active"))
        .filter(|p| p.is_dir());
    user.into_iter().chain(shared)
}

#[derive(Default)]
pub(crate) struct Registration(Vec<PathBuf>);

impl Drop for Registration {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn publish(runner: &Runner) -> Registration {
    let mut guard = Registration::default();
    let entry = Entry {
        root: runner.root.clone(),
        config: crate::app::RUNNER_CONFIG.get().cloned().unwrap_or_default(),
        state: runner.store.root.canonicalize().unwrap_or_else(|_| runner.store.root.clone()),
        pid: std::process::id(),
    };
    let Ok(bytes) = serde_json::to_vec(&entry) else { return guard };
    let file = format!("{}.json", blake3::hash(entry.state.as_os_str().as_encoded_bytes()));
    for dir in directories() {
        if !runner.rules.control.shared() && Some(dir.clone()) != user_dir().map(|p| p.join("active")) {
            continue;
        }
        let path = dir.join(&file);
        let result = fs::create_dir_all(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))
            .and_then(|()| crate::store::write_atomic(&path, &bytes));
        if crate::store::warned(result).is_some() {
            guard.0.push(path);
        }
    }
    guard
}

pub(super) fn find(key: &str) -> Result<Option<PathBuf>, String> {
    let mut found = BTreeMap::new();
    for dir in directories() {
        let files = match fs::read_dir(&dir) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(bytes) = fs::read(path) else { continue };
            let Ok(entry) = serde_json::from_slice::<Entry>(&bytes) else { continue };
            if entry.root.file_name().and_then(|n| n.to_str()) != Some(key) {
                continue;
            }
            let Ok(lock) = fs::File::open(entry.state.join("runner.lock")) else { continue };
            if matches!(lock.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
                && fs::read_to_string(entry.state.join("runner.pid")).ok().and_then(|s| s.trim().parse().ok())
                    == Some(entry.pid)
            {
                found.insert(entry.state.clone(), entry);
            }
        }
    }
    if found.len() > 1 {
        return Err(format!(
            "ambiguous project {key:?}, choose --config PATH or a state directory: {:?}",
            found.keys()
        ));
    }
    Ok(found.into_values().next().map(|entry| {
        let _ = LIVE_STATE.set(entry.state);
        if entry.config.as_os_str().is_empty() {
            let _ = LIVE_ROOT.set(entry.root);
        }
        entry.config
    }))
}
