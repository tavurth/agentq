//! Settings and binary builds. Claim sets and switch maps are each
//! read and replaced as a unit. Binary records are indexed by path and
//! commit alongside their generation, so unrelated tickets do not wake
//! a held build.
use super::*;
use crate::fingerprint::Built;
use crate::store::{read_json, read_state, save_json, warn_once, Store};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

const BUILDS: TableDefinition<&str, &[u8]> = TableDefinition::new("builds");
const VERSION: &str = "builds_version";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildVersion {
    File(u64, u64, i64, i64, u64),
    Generation(u64),
}

impl BuildVersion {
    pub(crate) fn file(path: &Path) -> Option<Self> {
        let m = std::fs::metadata(path).ok()?;
        Some(Self::File(m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len()))
    }
}

impl Store {
    pub(crate) fn read_setting<T: DeserializeOwned + Default>(
        &self,
        name: &str,
        what: &str,
    ) -> std::result::Result<T, String> {
        let Some(db) = &self.database else {
            return read_state(&self.path(name), what);
        };
        db.setting(name).map_err(|e| format!("read {what} from redb: {e}"))
    }

    pub(crate) fn load_setting<T: DeserializeOwned + Default>(&self, name: &str, what: &str) -> T {
        self.read_setting(name, what).unwrap_or_else(|e| {
            warn_once(&e);
            T::default()
        })
    }

    pub(crate) fn save_setting<T: Serialize>(
        &self,
        name: &str,
        value: &T,
        doing: &str,
    ) -> std::result::Result<(), String> {
        if let Some(db) = &self.database {
            db.save_setting(name, value).map_err(|e| format!("{doing} redb: {e}"))
        } else {
            self.check_mode()?;
            save_json(&self.path(name), value, doing)
        }
    }

    /// Cache witnesses must sample this before loading the build record.
    /// No stamp means that the normal planner must run again.
    pub fn builds_version(&self) -> Option<BuildVersion> {
        match &self.database {
            Some(db) => read(db.version()),
            None => BuildVersion::file(&self.path("binaries.json")),
        }
    }

    pub(crate) fn builds(&self) -> BTreeMap<String, Built> {
        match &self.database {
            Some(db) => read(db.builds()),
            None => read_json(&self.path("binaries.json")).unwrap_or_default(),
        }
    }

    pub(crate) fn build(&self, path: &str) -> Option<Built> {
        match &self.database {
            Some(db) => read(db.build(path)),
            None => self.builds().remove(path),
        }
    }

    pub(crate) fn save_build(&self, binary: &str, built: Built) -> std::result::Result<(), String> {
        if let Some(db) = &self.database {
            return db.save_build(binary, &built).map_err(|e| format!("save build {binary} to redb: {e}"));
        }
        self.check_mode()?;
        let path = self.path("binaries.json");
        let mut all: BTreeMap<String, Built> = read_state(&path, "the binaries' builds")?;
        all.insert(binary.into(), built);
        save_json(&path, &all, "save the binaries' builds to")
    }
}

impl Queue {
    fn setting<T: DeserializeOwned + Default>(&self, name: &str) -> Result<T> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(SETTINGS)?;
        Ok(table.get(name)?.map(|v| serde_json::from_slice(v.value())).transpose()?.unwrap_or_default())
    }
    fn save_setting<T: Serialize>(&self, name: &str, value: &T) -> Result<()> {
        let tx = self.db.begin_write()?;
        tx.open_table(SETTINGS)?.insert(name, serde_json::to_vec(value)?.as_slice())?;
        tx.commit()?;
        Ok(())
    }

    fn version(&self) -> Result<Option<BuildVersion>> {
        let tx = self.db.begin_read()?;
        let counters = tx.open_table(COUNTERS)?;
        Ok(counters.get(VERSION)?.map(|v| BuildVersion::Generation(v.value())))
    }

    fn builds(&self) -> Result<BTreeMap<String, Built>> {
        let tx = self.db.begin_read()?;
        let mut out = BTreeMap::new();
        for row in tx.open_table(BUILDS)?.iter()? {
            let (path, value) = row?;
            out.insert(path.value().to_owned(), serde_json::from_slice(value.value())?);
        }
        Ok(out)
    }

    fn build(&self, path: &str) -> Result<Option<Built>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(BUILDS)?;
        Ok(table.get(path)?.map(|v| serde_json::from_slice(v.value())).transpose()?)
    }

    fn save_build(&self, path: &str, built: &Built) -> Result<()> {
        let tx = self.db.begin_write()?;
        tx.open_table(BUILDS)?.insert(path, serde_json::to_vec(built)?.as_slice())?;
        {
            let mut counters = tx.open_table(COUNTERS)?;
            let previous = counters.get(VERSION)?.ok_or("missing build generation")?.value();
            counters.insert(VERSION, previous.checked_add(1).ok_or("build generation exhausted")?)?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn import(tx: &WriteTransaction, store: &Store) -> Result<()> {
    let claims: crate::claims::Claims = store.read_setting("claims.json", "the claims")?;
    let switches: BTreeMap<String, crate::switch::State> = store.read_setting("switches.json", "the switches")?;
    tx.open_table(SETTINGS)?.insert("claims.json", serde_json::to_vec(&claims)?.as_slice())?;
    tx.open_table(SETTINGS)?.insert("switches.json", serde_json::to_vec(&switches)?.as_slice())?;
    let builds: BTreeMap<String, Built> = read_state(&store.path("binaries.json"), "the binaries' builds")?;
    let mut table = tx.open_table(BUILDS)?;
    for (binary, built) in builds {
        table.insert(binary.as_str(), serde_json::to_vec(&built)?.as_slice())?;
    }
    tx.open_table(COUNTERS)?.insert(VERSION, 0)?;
    Ok(())
}
