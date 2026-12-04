//! Plugin-level persistent KV. Each plugin opens named stores; each store
//! is a JSON file in the plugin's `state_dir` containing `{ version,
//! data }`. Migrations transform the `data` object atomically when the
//! file's `version` doesn't match the requested `version`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug)]
pub enum PersistError {
    Changed,
    Io(io::Error),
    Json(serde_json::Error),
    NoMigration { from: u32, to: u32 },
    MigrationFailed { from: u32, to: u32, message: String },
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => write!(
                f,
                "the store changed during this operation; reopen it and retry"
            ),
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Json(e) => write!(f, "json: {e}"),
            Self::NoMigration { from, to } => {
                write!(f, "no migration from version {from} to {to}")
            }
            Self::MigrationFailed { from, to, message } => {
                write!(f, "migration {from}->{to} failed: {message}")
            }
        }
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for PersistError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for PersistError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

pub type MigrationFn = Box<dyn Fn(Value) -> Value + Send + Sync>;

pub struct Migration {
    pub from: u32,
    pub to: u32,
    pub transform: MigrationFn,
}

impl Migration {
    pub fn new<F: Fn(Value) -> Value + Send + Sync + 'static>(from: u32, to: u32, f: F) -> Self {
        Self {
            from,
            to,
            transform: Box::new(f),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreFile {
    pub version: u32,
    pub data: Value,
}

pub struct PersistStore {
    path: PathBuf,
    version: u32,
}

impl StoreFile {
    pub fn empty(version: u32) -> Self {
        Self {
            version,
            data: json!({}),
        }
    }
}

impl PersistStore {
    pub fn open(
        path: impl AsRef<Path>,
        target_version: u32,
        migrations: &[Migration],
    ) -> Result<Self, PersistError> {
        let path = path.as_ref();
        let initial = store_snapshot(path)?;
        let mut file = initial
            .clone()
            .unwrap_or_else(|| StoreFile::empty(target_version));
        while file.version < target_version {
            let m = migrations
                .iter()
                .find(|m| m.from == file.version && m.to > m.from && m.to <= target_version)
                .ok_or(PersistError::NoMigration {
                    from: file.version,
                    to: target_version,
                })?;
            file.data = (m.transform)(file.data);
            file.version = m.to;
        }
        if file.version != target_version {
            return Err(PersistError::NoMigration {
                from: file.version,
                to: target_version,
            });
        }
        Self::open_migrated(path, initial.as_ref(), &file)
    }

    pub fn open_migrated(
        path: &Path,
        initial: Option<&StoreFile>,
        file: &StoreFile,
    ) -> Result<Self, PersistError> {
        match initial {
            None => {
                let _lock = lock_store(path)?;
                match read_store(path)? {
                    None => write_store_atomic(path, file)?,
                    Some(latest) if latest.version == file.version => {}
                    Some(_) => return Err(PersistError::Changed),
                }
            }
            Some(before) if before != file => commit_snapshot(path, initial, file)?,
            Some(_) => {}
        }
        Ok(Self {
            path: path.to_owned(),
            version: file.version,
        })
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    fn current(&self) -> Result<StoreFile, PersistError> {
        read_store(&self.path)?
            .filter(|file| file.version == self.version)
            .ok_or(PersistError::Changed)
    }

    pub fn get_value(&self, key: &str) -> Result<Option<Value>, PersistError> {
        // Writers replace the JSON file atomically, so a reader sees one complete version.
        Ok(self.current()?.data.get(key).cloned())
    }

    fn edit(&self, update: impl FnOnce(&mut Value)) -> Result<(), PersistError> {
        let _lock = lock_store(&self.path)?;
        let mut file = self.current()?;
        update(&mut file.data);
        write_store_atomic(&self.path, &file)
    }

    pub fn set_value(&self, key: &str, value: Value) -> Result<(), PersistError> {
        self.edit(|data| set_key(data, key, value))
    }

    pub fn delete_value(&self, key: &str) -> Result<(), PersistError> {
        self.edit(|data| {
            if let Some(map) = data.as_object_mut() {
                map.remove(key);
            }
        })
    }
}

pub fn set_key(data: &mut Value, key: &str, value: Value) {
    if !data.is_object() {
        *data = json!({});
    }
    data[key] = value;
}

// Lock a stable sibling. Replacing the JSON file must not replace its lock.
// No Lua callback or migration runs while this file is locked.
fn lock_store(path: &Path) -> Result<fs::File, PersistError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let guard = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("json.lock"))?;
    guard.lock()?;
    Ok(guard)
}

fn read_store(path: &Path) -> Result<Option<StoreFile>, PersistError> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn store_snapshot(path: &Path) -> Result<Option<StoreFile>, PersistError> {
    let _lock = lock_store(path)?;
    match read_store(path) {
        Err(PersistError::Json(_)) => {
            backup_corrupt_file(path)?;
            Ok(None)
        }
        other => other,
    }
}

/// Transactions and migrations run against a snapshot. Fail on a conflicting
/// write instead of replaying arbitrary plugin code or overwriting its result.
pub fn commit_snapshot(
    path: &Path,
    initial: Option<&StoreFile>,
    file: &StoreFile,
) -> Result<(), PersistError> {
    let _lock = lock_store(path)?;
    let latest = read_store(path)?;
    if latest.as_ref() != initial {
        return Err(PersistError::Changed);
    }
    if latest.as_ref() != Some(file) {
        write_store_atomic(path, file)?;
    }
    Ok(())
}

fn write_store_atomic(path: &Path, file: &StoreFile) -> Result<(), PersistError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(existing) = fs::metadata(path) {
        tmp.as_file().set_permissions(existing.permissions())?;
    }
    serde_json::to_writer_pretty(tmp.as_file_mut(), file)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| PersistError::Io(e.error))?;
    Ok(())
}

pub fn backup_corrupt_file(path: &Path) -> Result<(), PersistError> {
    let backup = next_corrupt_backup_path(path);
    fs::rename(path, backup)?;
    Ok(())
}

/// First unused `json.corrupt[.N]` sibling of `path`, so repeated
/// corruptions never clobber a prior backup. Shared by the sibling
/// JSON stores (secrets, settings).
pub fn next_corrupt_backup_path(path: &Path) -> PathBuf {
    for idx in 0..1000 {
        let candidate = if idx == 0 {
            path.with_extension("json.corrupt")
        } else {
            path.with_extension(format!("json.corrupt.{idx}"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_extension("json.corrupt.last")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn opens_empty_creates_default() {
        let dir = tempdir().unwrap();
        let store = PersistStore::open(dir.path().join("state.json"), 1, &[]).unwrap();
        assert_eq!(store.version(), 1);
        assert!(store.get_value("missing").unwrap().is_none());
    }

    #[test]
    fn set_then_get_round_trips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let store = PersistStore::open(&path, 1, &[]).unwrap();
        store.set_value("n", json!(42)).unwrap();
        assert_eq!(store.get_value("n").unwrap(), Some(json!(42)));

        let store2 = PersistStore::open(&path, 1, &[]).unwrap();
        assert_eq!(store2.get_value("n").unwrap(), Some(json!(42)));
    }

    #[test]
    fn concurrent_handles_preserve_each_others_keys() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let store = PersistStore::open(path, 1, &[]).unwrap();
                    store.set_value(&index.to_string(), json!(index)).unwrap();
                });
            }
        });
        let data = read_store(&path).unwrap().unwrap().data;
        for index in 0..8 {
            assert_eq!(data[index.to_string()], json!(index));
        }
    }

    #[test]
    fn initial_persist_migration_runs() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"version":1,"data":{"count":5}}"#).unwrap();

        let store = PersistStore::open(
            &path,
            2,
            &[Migration::new(1, 2, |old: serde_json::Value| {
                json!({ "n": old.get("count").cloned().unwrap_or(json!(0)) })
            })],
        )
        .unwrap();
        assert_eq!(store.version(), 2);
        assert_eq!(store.get_value("n").unwrap(), Some(json!(5)));
    }

    #[test]
    fn missing_migration_path_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, r#"{"version":1,"data":{}}"#).unwrap();
        let r = PersistStore::open(&path, 3, &[]);
        assert!(r.is_err(), "no migration from 1->3 should error");
    }
}
