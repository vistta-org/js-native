use crate::{
    files::{self, CHUNK_DIRECTORY},
    keys::{self, Key},
    queue::{self, Enqueue, Entry, Outcome, Resolved, Settled},
    sqlite::{Connection, SqliteError, SQLITE_AUTH, SQLITE_NOTADB},
    sync::{self, Page, SyncState, TableChange, TableDefinition, TableState},
    transfer::{check_cancel, Transfers},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// A partition locks when its last successful refresh is older than this.
pub const LOCK_AFTER_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const KEY_FILE: &str = "key";
const ACCOUNT_FILE: &str = "account";
const GATE_FILE: &str = "gate.json";
const CHOICES_FILE: &str = "offline.json";
const DATABASE_FILE: &str = "data.db";
const SCHEMA_VERSION: i64 = 4;

#[derive(Debug, Serialize)]
pub struct EngineError {
    pub code: &'static str,
    pub message: String,
}

impl EngineError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

pub(crate) fn io_error(error: std::io::Error) -> EngineError {
    let code = if error.kind() == std::io::ErrorKind::StorageFull { "disk-full" } else { "io" };
    EngineError::new(code, error.to_string())
}

pub(crate) fn sqlite_error(error: SqliteError) -> EngineError {
    // SQLITE_FULL
    let code = if error.code & 0xff == 13 { "disk-full" } else { "sqlite" };
    EngineError::new(code, error.message)
}

/// One server origin, account, and device. Each partition has its own key and database.
#[derive(Clone, Debug, Deserialize)]
pub struct Partition {
    pub origin: String,
    pub account: String,
    pub device: String,
}

impl Partition {
    pub fn id(&self) -> Result<String, EngineError> {
        digest(b"vistta.partition.v1", &[("origin", &self.origin), ("account", &self.account), ("device", &self.device)])
    }
}

/// Stored in every partition of the account on the origin, so `wipe_account` finds them without plaintext IDs.
fn account_tag(origin: &str, account: &str) -> Result<String, EngineError> {
    digest(b"vistta.account.v1", &[("origin", origin), ("account", account)])
}

fn digest(domain: &[u8], fields: &[(&str, &str)]) -> Result<String, EngineError> {
    let mut hash = Sha256::new();
    hash.update(domain);
    for (name, value) in fields {
        if value.is_empty() || value.contains('\0') {
            return Err(EngineError::new("invalid-argument", format!("Partition {name} is required")));
        }
        hash.update([0]);
        hash.update(value.as_bytes());
    }
    Ok(keys::hex(&hash.finalize()).to_string())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub exists: bool,
    pub locked: bool,
    pub open: bool,
    pub refreshed: Option<i64>,
    pub locks_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Serialize)]
pub struct Usage {
    pub database: u64,
    pub files: u64,
    /// The part of `files` in original copies.
    pub original: u64,
    /// The part of `files` in reduced copies.
    pub reduced: u64,
    pub tables: Option<BTreeMap<String, u64>>,
}

#[derive(Debug, Serialize)]
pub struct Wipe {
    pub existed: bool,
    pub complete: bool,
}

#[derive(Debug, Serialize)]
pub struct AccountWipe {
    pub wiped: u32,
    pub complete: bool,
}

#[derive(Deserialize, Serialize)]
struct Gate {
    refreshed: i64,
}

pub(crate) struct OpenPartition {
    pub(crate) database: Connection,
    pub(crate) chunk_key: Key,
}

pub(crate) type Partitions = HashMap<String, OpenPartition>;

pub struct Engine {
    pub(crate) root: PathBuf,
    partitions: Mutex<Partitions>,
    pub(crate) transfers: Transfers,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl Engine {
    pub fn new(root: PathBuf) -> Self {
        Self { root, partitions: Mutex::new(HashMap::new()), transfers: Transfers::default() }
    }

    pub fn status(&self, partition: &Partition, now: i64) -> Result<Status, EngineError> {
        let mut partitions = self.lock()?;
        self.status_locked(&mut partitions, partition, now)
    }

    /// Records a successful authenticated refresh. Creates the partition when it has no key.
    pub fn refresh(&self, partition: &Partition, now: i64) -> Result<Status, EngineError> {
        let mut partitions = self.lock()?;
        let id = partition.id()?;
        let tag = account_tag(&partition.origin, &partition.account)?;
        let directory = self.root.join(&id);
        if !directory.join(KEY_FILE).is_file() {
            partitions.remove(&id);
            // Data without a key is the rest of an interrupted wipe and cannot be decrypted.
            if directory.exists() {
                fs::remove_dir_all(&directory).map_err(io_error)?;
            }
            fs::create_dir_all(&directory).map_err(io_error)?;
            // The tag comes before the key, so `wipe_account` finds every partition that has a key.
            write_durable(&directory.join(ACCOUNT_FILE), tag.as_bytes())?;
            let master = keys::random_key().map_err(|message| EngineError::new("io", message))?;
            let wrapped = keys::wrap(&master, id.as_bytes()).map_err(keystore_error)?;
            write_durable(&directory.join(KEY_FILE), &wrapped)?;
        }
        let gate = serde_json::to_vec(&Gate { refreshed: now }).map_err(|error| EngineError::new("io", error.to_string()))?;
        write_durable(&directory.join(GATE_FILE), &gate)?;
        self.with_open(&mut partitions, partition, now, |_| Ok(()))?;
        self.status_locked(&mut partitions, partition, now)
    }

    /// Opens an existing partition unless the gate locks it. Never creates one.
    pub fn open(&self, partition: &Partition, now: i64) -> Result<Status, EngineError> {
        let mut partitions = self.lock()?;
        let status = self.status_locked(&mut partitions, partition, now)?;
        if status.exists && !status.locked {
            self.with_open(&mut partitions, partition, now, |_| Ok(()))?;
        }
        self.status_locked(&mut partitions, partition, now)
    }

    pub fn close(&self, partition: &Partition) -> Result<bool, EngineError> {
        let mut partitions = self.lock()?;
        let id = partition.id()?;
        self.transfers.cancel_partition(&id);
        Ok(partitions.remove(&id).is_some())
    }

    /// Deletes the wrapped key first, then the data. Data left after a failure cannot be decrypted.
    pub fn wipe(&self, partition: &Partition) -> Result<Wipe, EngineError> {
        let mut partitions = self.lock()?;
        let id = partition.id()?;
        self.transfers.cancel_partition(&id);
        partitions.remove(&id);
        let directory = self.root.join(&id);
        let existed = directory.exists();
        let complete = remove_partition(&directory)?;
        Ok(Wipe { existed, complete })
    }

    /// Wipes every partition of the account on the origin, each like `wipe`.
    pub fn wipe_account(&self, origin: &str, account: &str) -> Result<AccountWipe, EngineError> {
        let mut partitions = self.lock()?;
        let tag = account_tag(origin, account)?;
        let mut result = AccountWipe { wiped: 0, complete: true };
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(result),
            Err(error) => return Err(io_error(error)),
        };
        for entry in entries {
            let directory = entry.map_err(io_error)?.path();
            if fs::read(directory.join(ACCOUNT_FILE)).ok().as_deref() != Some(tag.as_bytes()) {
                continue;
            }
            if let Some(id) = directory.file_name().and_then(|name| name.to_str()) {
                self.transfers.cancel_partition(id);
                partitions.remove(id);
            }
            result.complete &= remove_partition(&directory)?;
            result.wiped += 1;
        }
        Ok(result)
    }

    /// Runs one read-only statement on the partition database.
    pub fn query(&self, partition: &Partition, sql: &str, params: &[Value], now: i64) -> Result<QueryResult, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| {
            let rows = open.database.select_read_only(sql, params).map_err(|error| {
                let code = if error.code & 0xff == SQLITE_AUTH { "query-denied" } else { "query-failed" };
                EngineError::new(code, error.message)
            })?;
            Ok(QueryResult { columns: rows.columns, rows: rows.rows })
        })
    }

    /// Creates a synchronized table, or compares it with the stored definition and adds or rebuilds it.
    pub fn define_table(&self, partition: &Partition, definition: &TableDefinition, now: i64) -> Result<TableChange, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| sync::define_table(&open.database, definition))
    }

    pub fn drop_table(&self, partition: &Partition, kind: &str, now: i64) -> Result<bool, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| sync::drop_table(&open.database, kind))
    }

    pub fn sync_state(&self, partition: &Partition, now: i64) -> Result<SyncState, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| sync::sync_state(&open.database))
    }

    pub fn set_table_error(&self, partition: &Partition, kind: &str, error: &str, now: i64) -> Result<(), EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| sync::set_table_error(&open.database, kind, error))
    }

    pub fn apply_page(&self, partition: &Partition, page: &Page, now: i64) -> Result<TableState, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| sync::apply_page(&open.database, page))
    }

    /// Stores the operation and applies its local effects in one transaction.
    pub fn enqueue(&self, partition: &Partition, request: &Enqueue, now: i64) -> Result<Entry, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| queue::enqueue(&open.database, request))
    }

    pub fn operations(
        &self,
        partition: &Partition,
        state: Option<&str>,
        limit: Option<usize>,
        now: i64,
    ) -> Result<Vec<Entry>, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| queue::operations(&open.database, state, limit))
    }

    pub fn settle_operation(
        &self,
        partition: &Partition,
        operation_id: &str,
        outcome: &Outcome,
        now: i64,
    ) -> Result<Settled, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| queue::settle(&open.database, operation_id, outcome))
    }

    pub fn resolve_operation(
        &self,
        partition: &Partition,
        operation_id: &str,
        action: &str,
        revision: Option<i64>,
        now: i64,
    ) -> Result<Resolved, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| queue::resolve(&open.database, operation_id, action, revision))
    }

    /// Stored in plain text without a key, so they can be read while the partition is locked.
    pub fn offline_choices(&self, partition: &Partition) -> Result<Vec<String>, EngineError> {
        let _partitions = self.lock()?;
        let directory = self.root.join(partition.id()?);
        if !directory.join(KEY_FILE).is_file() {
            return Ok(Vec::new());
        }
        match fs::read(directory.join(CHOICES_FILE)) {
            Ok(text) => serde_json::from_slice(&text).map_err(|error| EngineError::new("io", error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(io_error(error)),
        }
    }

    pub fn set_offline_choices(&self, partition: &Partition, choices: &[String]) -> Result<Vec<String>, EngineError> {
        let _partitions = self.lock()?;
        let directory = self.root.join(partition.id()?);
        if !directory.join(KEY_FILE).is_file() {
            return Err(EngineError::new("missing", "The partition does not exist"));
        }
        if choices.iter().any(|choice| choice.is_empty()) {
            return Err(EngineError::new("invalid-argument", "Offline choices must not be empty"));
        }
        let mut choices = choices.to_vec();
        choices.sort();
        choices.dedup();
        let text = serde_json::to_vec(&choices).map_err(|error| EngineError::new("io", error.to_string()))?;
        write_durable(&directory.join(CHOICES_FILE), &text)?;
        Ok(choices)
    }

    /// File sizes need no key. Table sizes are reported only while the partition is unlocked.
    pub fn usage(&self, partition: &Partition, now: i64) -> Result<Usage, EngineError> {
        let mut partitions = self.lock()?;
        let directory = self.root.join(partition.id()?);
        let database = [DATABASE_FILE, "data.db-wal", "data.db-shm"]
            .iter()
            .map(|name| fs::metadata(directory.join(name)).map(|metadata| metadata.len()).unwrap_or(0))
            .sum();
        let chunks = directory.join(CHUNK_DIRECTORY);
        let files = directory_size(&chunks);
        let original = directory_size(&chunks.join("original"));
        let reduced = directory_size(&chunks.join("reduced"));
        let status = self.status_locked(&mut partitions, partition, now)?;
        let tables = if status.exists && !status.locked {
            Some(self.with_open(&mut partitions, partition, now, |open| {
                let rows = open
                    .database
                    .select("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY name", &[])
                    .map_err(sqlite_error)?;
                Ok(rows
                    .rows
                    .into_iter()
                    .filter_map(|row| Some((row[0].as_str()?.to_string(), row[1].as_u64()?)))
                    .collect())
            })?)
        } else {
            None
        };
        Ok(Usage { database, files, original, reduced, tables })
    }

    /// Encrypts one file chunk with the partition chunk key. Rust callers only; content does not reach JavaScript.
    pub fn seal_chunk(&self, partition: &Partition, chunk_id: &str, plain: &[u8], now: i64) -> Result<Vec<u8>, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| {
            keys::seal_chunk(&open.chunk_key, chunk_id, plain).map_err(|message| EngineError::new("io", message))
        })
    }

    pub fn open_chunk(
        &self,
        partition: &Partition,
        chunk_id: &str,
        sealed: &[u8],
        now: i64,
    ) -> Result<Zeroizing<Vec<u8>>, EngineError> {
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| {
            keys::open_chunk(&open.chunk_key, chunk_id, sealed).map_err(|message| EngineError::new("unreadable", message))
        })
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, Partitions>, EngineError> {
        self.partitions
            .lock()
            .map_err(|_| EngineError::new("unavailable", "Device engine state is unavailable"))
    }

    /// Locks for a step of a transfer. Close and wipe cancel under this lock, so a cancelled step cannot reopen.
    pub(crate) fn lock_unless(&self, cancel: Option<&AtomicBool>) -> Result<MutexGuard<'_, Partitions>, EngineError> {
        let partitions = self.lock()?;
        check_cancel(cancel)?;
        Ok(partitions)
    }

    fn status_locked(&self, partitions: &mut Partitions, partition: &Partition, now: i64) -> Result<Status, EngineError> {
        let id = partition.id()?;
        let directory = self.root.join(&id);
        let exists = directory.join(KEY_FILE).is_file();
        let refreshed = if exists { read_gate(&directory) } else { None };
        let locked = exists && is_expired(refreshed, now);
        if !exists || locked {
            partitions.remove(&id);
        }
        Ok(Status {
            exists,
            locked,
            open: partitions.contains_key(&id),
            refreshed,
            locks_at: refreshed.map(|time| time + LOCK_AFTER_MS),
        })
    }

    /// Applies the gate on every call, so a partition locks while it is open.
    pub(crate) fn with_open<T>(
        &self,
        partitions: &mut Partitions,
        partition: &Partition,
        now: i64,
        action: impl FnOnce(&OpenPartition) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        self.with_open_id(partitions, &partition.id()?, now, action)
    }

    pub(crate) fn with_open_id<T>(
        &self,
        partitions: &mut Partitions,
        id: &str,
        now: i64,
        action: impl FnOnce(&OpenPartition) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let directory = self.root.join(id);
        if !directory.join(KEY_FILE).is_file() {
            partitions.remove(id);
            return Err(EngineError::new("missing", "The partition does not exist"));
        }
        if is_expired(read_gate(&directory), now) {
            partitions.remove(id);
            return Err(EngineError::new("locked", "The partition is locked until the next successful refresh"));
        }
        if !partitions.contains_key(id) {
            let open = open_partition(&directory, id)?;
            partitions.insert(id.to_string(), open);
        }
        action(&partitions[id])
    }
}

fn open_partition(directory: &Path, id: &str) -> Result<OpenPartition, EngineError> {
    let wrapped = fs::read(directory.join(KEY_FILE)).map_err(io_error)?;
    let master = keys::unwrap(&wrapped, id.as_bytes()).map_err(keystore_error)?;
    let database_key = keys::derive(&master, id, keys::DATABASE_INFO);
    let chunk_key = keys::derive(&master, id, keys::CHUNK_INFO);
    let database = Connection::open(&directory.join(DATABASE_FILE)).map_err(sqlite_error)?;
    let keying = Zeroizing::new(format!(
        "PRAGMA cipher = 'chacha20'; PRAGMA key = 'raw:hex:{}';",
        keys::hex(database_key.as_ref()).as_str()
    ));
    database.execute_batch(&keying).map_err(sqlite_error)?;
    let version = database.select("PRAGMA user_version", &[]).map_err(|error| {
        if error.code & 0xff == SQLITE_NOTADB {
            EngineError::new("unreadable", "The partition key does not open the database")
        } else {
            sqlite_error(error)
        }
    })?;
    database
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA trusted_schema = OFF;")
        .map_err(sqlite_error)?;
    let version = version.rows.first().and_then(|row| row[0].as_i64()).unwrap_or(0);
    if version < SCHEMA_VERSION {
        sync::upgrade(&database, version, SCHEMA_VERSION)?;
    }
    files::remove_orphans(&database, directory)?;
    Ok(OpenPartition { database, chunk_key })
}

fn keystore_error(message: String) -> EngineError {
    if keys::keystore_available() {
        EngineError::new("keystore-failed", message)
    } else {
        EngineError::new("keystore-unavailable", message)
    }
}

/// Deletes the wrapped key first. Returns false when data remains; it cannot be decrypted.
fn remove_partition(directory: &Path) -> Result<bool, EngineError> {
    let key = directory.join(KEY_FILE);
    if key.exists() {
        fs::remove_file(&key).map_err(io_error)?;
    }
    Ok(!directory.exists() || fs::remove_dir_all(directory).is_ok())
}

fn read_gate(directory: &Path) -> Option<i64> {
    let text = fs::read(directory.join(GATE_FILE)).ok()?;
    serde_json::from_slice::<Gate>(&text).ok().map(|gate| gate.refreshed)
}

fn is_expired(refreshed: Option<i64>, now: i64) -> bool {
    refreshed.map_or(true, |time| now - time > LOCK_AFTER_MS)
}

fn write_durable(path: &Path, contents: &[u8]) -> Result<(), EngineError> {
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary).map_err(io_error)?;
    file.write_all(contents).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    drop(file);
    fs::rename(&temporary, path).map_err(io_error)
}

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => directory_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map(|metadata| metadata.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::files::{FileContent, FileFilter, FileKey, FILE_CHUNK, MAX_TRANSFER};
    use serde_json::json;

    const T0: i64 = 1_800_000_000_000;
    const MARKER: &str = "PLAINTEXT-MARKER-4c1d";

    fn partition(device: &str) -> Partition {
        Partition { origin: "https://server.example".into(), account: "account-1".into(), device: device.into() }
    }

    fn execute(engine: &Engine, partition: &Partition, sql: &str) {
        let mut partitions = engine.lock().unwrap();
        engine
            .with_open(&mut partitions, partition, T0, |open| open.database.execute_batch(sql).map_err(sqlite_error))
            .unwrap();
    }

    fn seed(engine: &Engine, partition: &Partition) {
        execute(
            engine,
            partition,
            &format!(
                "CREATE TABLE notes (id TEXT PRIMARY KEY, title TEXT, size INTEGER);
                 CREATE VIRTUAL TABLE notes_fts USING fts5(title);
                 INSERT INTO notes VALUES ('n1', '{MARKER} alpha', 3), ('n2', 'beta', 5);
                 INSERT INTO notes_fts (rowid, title) SELECT rowid, title FROM notes;"
            ),
        );
    }

    fn files(directory: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fs::read_dir(directory)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().is_file())
            .map(|entry| (entry.path(), fs::read(entry.path()).unwrap()))
            .collect()
    }

    #[test]
    fn partition_ids_separate_accounts_and_devices() {
        assert_ne!(partition("a").id().unwrap(), partition("b").id().unwrap());
        assert_eq!(partition("a").id().unwrap().len(), 64);
        let invalid = Partition { account: String::new(), ..partition("a") };
        assert_eq!(invalid.id().unwrap_err().code, "invalid-argument");
    }

    #[test]
    fn refresh_creates_an_encrypted_partition() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        assert!(!engine.status(&device, T0).unwrap().exists);
        assert_eq!(engine.open(&device, T0).unwrap().open, false);

        let status = engine.refresh(&device, T0).unwrap();
        assert!(status.exists && status.open && !status.locked);
        assert_eq!(status.locks_at, Some(T0 + LOCK_AFTER_MS));
        seed(&engine, &device);

        let result = engine
            .query(&device, "SELECT n.id FROM notes_fts JOIN notes n ON n.rowid = notes_fts.rowid WHERE notes_fts MATCH ?", &[json!("beta")], T0)
            .unwrap();
        assert_eq!(result.rows, vec![vec![json!("n2")]]);
        let mode = engine.query(&device, "SELECT ?, ?, ?, ?, ? AS last", &[json!("x"), json!(2), json!(null), json!(true), json!(1.5)], T0).unwrap();
        assert_eq!(mode.columns.last().unwrap(), "last");
        assert_eq!(mode.rows[0], vec![json!("x"), json!(2), json!(null), json!(1), json!(1.5)]);

        let directory = root.path().join(device.id().unwrap());
        let written = files(&directory);
        assert!(written.iter().any(|(path, _)| path.ends_with("data.db-wal")));
        for (path, contents) in &written {
            assert!(!contents.windows(MARKER.len()).any(|window| window == MARKER.as_bytes()), "{path:?} has plaintext");
            assert!(!contents.starts_with(b"SQLite format 3"), "{path:?} has a SQLite header");
        }

        assert!(engine.close(&device).unwrap());
        for (path, contents) in files(&directory) {
            assert!(!contents.windows(MARKER.len()).any(|window| window == MARKER.as_bytes()), "{path:?} has plaintext");
        }
        assert!(engine.open(&device, T0).unwrap().open);
        assert_eq!(engine.query(&device, "SELECT count(*) FROM notes", &[], T0).unwrap().rows[0][0], json!(2));
    }

    #[test]
    fn queries_may_only_read() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        seed(&engine, &device);
        for sql in [
            "INSERT INTO notes VALUES ('n3', 'x', 1)",
            "DELETE FROM notes",
            "CREATE TABLE other (id)",
            "PRAGMA key = 'raw:hex:00'",
            "PRAGMA user_version",
            "ATTACH DATABASE 'copy.db' AS copy",
            "SELECT sqlite3mc_codec_data('cipher_salt')",
            "SELECT SQLITE3MC_VERSION()",
        ] {
            assert_eq!(engine.query(&device, sql, &[], T0).unwrap_err().code, "query-denied", "{sql}");
        }
        assert_eq!(engine.query(&device, "SELECT 1; SELECT 2", &[], T0).unwrap_err().code, "query-failed");
        assert_eq!(engine.query(&device, "SELECT ?", &[], T0).unwrap_err().code, "query-failed");
        assert_eq!(engine.query(&device, "SELECT ?", &[json!([1])], T0).unwrap_err().code, "query-failed");
        assert!(engine.query(&device, "SELECT 1; -- end", &[], T0).is_ok());
        assert!(engine
            .query(&device, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3) SELECT count(*) FROM n", &[], T0)
            .is_ok());
        assert_eq!(engine.query(&device, "SELECT count(*) FROM notes", &[], T0).unwrap().rows[0][0], json!(2));
    }

    #[test]
    fn locks_after_seven_days_without_refresh() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        seed(&engine, &device);
        let sealed = engine.seal_chunk(&device, "file:1:0", b"content", T0).unwrap();

        let late = T0 + LOCK_AFTER_MS;
        assert!(engine.query(&device, "SELECT 1", &[], late).is_ok());
        let late = late + 1;
        assert_eq!(engine.query(&device, "SELECT 1", &[], late).unwrap_err().code, "locked");
        assert_eq!(engine.open_chunk(&device, "file:1:0", &sealed, late).unwrap_err().code, "locked");
        let status = engine.open(&device, late).unwrap();
        assert!(status.exists && status.locked && !status.open);
        let usage = engine.usage(&device, late).unwrap();
        assert!(usage.database > 0 && usage.tables.is_none());

        assert!(engine.refresh(&device, late).unwrap().open);
        assert_eq!(engine.query(&device, "SELECT count(*) FROM notes", &[], late).unwrap().rows[0][0], json!(2));
        assert_eq!(engine.open_chunk(&device, "file:1:0", &sealed, late).unwrap().as_slice(), b"content");
        assert!(engine.usage(&device, late).unwrap().tables.unwrap().contains_key("notes"));
    }

    #[test]
    fn wipe_deletes_the_key_first() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        seed(&engine, &device);
        let directory = root.path().join(device.id().unwrap());

        let wipe = engine.wipe(&device).unwrap();
        assert!(wipe.existed && wipe.complete);
        assert!(!directory.exists());
        assert_eq!(engine.query(&device, "SELECT 1", &[], T0).unwrap_err().code, "missing");
        assert!(!engine.wipe(&device).unwrap().existed);

        engine.refresh(&device, T0).unwrap();
        seed(&engine, &device);
        engine.close(&device).unwrap();
        fs::remove_file(directory.join(KEY_FILE)).unwrap();
        assert!(!engine.status(&device, T0).unwrap().exists);
        engine.refresh(&device, T0).unwrap();
        assert_eq!(engine.query(&device, "SELECT count(*) FROM sqlite_schema WHERE name = 'notes'", &[], T0).unwrap().rows[0][0], json!(0));
    }

    #[test]
    fn wipe_account_removes_only_that_account_on_that_origin() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let other_account = Partition { account: "account-2".into(), ..partition("a") };
        let other_origin = Partition { origin: "https://other.example".into(), ..partition("a") };
        for device in [&partition("a"), &partition("b"), &other_account, &other_origin] {
            engine.refresh(device, T0).unwrap();
        }
        seed(&engine, &partition("a"));
        for (path, contents) in files(&root.path().join(other_account.id().unwrap())) {
            for id in ["account-2", "other.example"] {
                assert!(!contents.windows(id.len()).any(|window| window == id.as_bytes()), "{path:?} has {id}");
            }
        }

        let wipe = engine.wipe_account("https://server.example", "account-1").unwrap();
        assert_eq!((wipe.wiped, wipe.complete), (2, true));
        assert!(!root.path().join(partition("a").id().unwrap()).exists());
        assert_eq!(engine.query(&partition("a"), "SELECT 1", &[], T0).unwrap_err().code, "missing");
        assert!(!engine.status(&partition("b"), T0).unwrap().exists);
        assert!(engine.status(&other_account, T0).unwrap().open);
        assert!(engine.status(&other_origin, T0).unwrap().open);
        assert_eq!(engine.wipe_account("https://server.example", "account-1").unwrap().wiped, 0);
        assert_eq!(engine.wipe_account("https://server.example", "").unwrap_err().code, "invalid-argument");
        assert_eq!(Engine::new(root.path().join("none")).wipe_account("https://server.example", "account-1").unwrap().wiped, 0);
    }

    #[test]
    fn a_partition_cannot_read_another_partition_database() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let (first, second) = (partition("a"), partition("b"));
        engine.refresh(&first, T0).unwrap();
        seed(&engine, &first);
        engine.refresh(&second, T0).unwrap();
        engine.close(&first).unwrap();
        engine.close(&second).unwrap();

        let source = root.path().join(first.id().unwrap());
        let target = root.path().join(second.id().unwrap());
        for name in [DATABASE_FILE, "data.db-wal", "data.db-shm"] {
            let _ = fs::remove_file(target.join(name));
            if source.join(name).exists() {
                fs::copy(source.join(name), target.join(name)).unwrap();
            }
        }
        assert_eq!(engine.open(&second, T0).unwrap_err().code, "unreadable");

        fs::copy(source.join(KEY_FILE), target.join(KEY_FILE)).unwrap();
        assert_eq!(engine.open(&second, T0).unwrap_err().code, "keystore-failed");
    }

    fn bookmarks(version: &str) -> TableDefinition {
        serde_json::from_value(json!({
            "type": "bookmarks",
            "version": version,
            "fields": {
                "title": { "type": "string", "shareCustomValues": true },
                "tags": { "type": "object" },
                "pinned": { "type": "boolean" },
                "folder": { "type": "ref" },
                "secret": { "type": "string", "serverOnly": true }
            }
        }))
        .unwrap()
    }

    fn record(id: i64, title: &str) -> serde_json::Value {
        json!({
            "id": id, "user": 1, "created": "2026-12-01T00:00:00.000Z", "updated": "2026-12-01T00:00:00.000Z",
            "title": title, "tags": ["a"], "pinned": true, "folder": null,
            "shared": false, "canWrite": true, "canShare": false, "canDelete": true
        })
    }

    fn apply(engine: &Engine, device: &Partition, page: serde_json::Value) -> Result<TableState, EngineError> {
        let mut fields = json!({ "type": "bookmarks", "epoch": "e1", "more": false });
        fields.as_object_mut().unwrap().extend(page.as_object().unwrap().clone());
        engine.apply_page(device, &serde_json::from_value(fields).unwrap(), T0)
    }

    fn titles(engine: &Engine, device: &Partition) -> Vec<Vec<serde_json::Value>> {
        engine.query(device, "SELECT id, title FROM bookmarks ORDER BY id", &[], T0).unwrap().rows
    }

    fn count(engine: &Engine, device: &Partition, sql: &str) -> serde_json::Value {
        engine.query(device, sql, &[], T0).unwrap().rows[0][0].clone()
    }

    #[test]
    fn pages_apply_by_sequence_and_a_full_pull_deletes_unseen_rows() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        assert_eq!(engine.define_table(&device, &bookmarks("v1"), T0).unwrap(), TableChange::Created);
        let state = engine.sync_state(&device, T0).unwrap();
        assert_eq!(state.epoch, None);
        assert_eq!(state.tables["bookmarks"], TableState { version: "v1".into(), cursor: None, full: true, error: None });
        let incremental = json!({ "full": false, "from": [0, 0], "changes": [], "cursor": [0, 0] });
        assert_eq!(apply(&engine, &device, incremental).unwrap_err().code, "stale-cursor");

        let first = apply(&engine, &device, json!({ "full": true, "from": null, "more": true, "cursor": [5, 3], "changes": [
            { "id": 1, "seq": 3, "record": record(1, "one") },
            { "id": 2, "seq": 4, "record": record(2, "two") },
            { "id": 3, "seq": 5, "removed": true }
        ] }));
        assert_eq!(first.unwrap(), TableState { version: "v1".into(), cursor: Some([5, 3]), full: true, error: None });
        let last = apply(&engine, &device, json!({ "full": true, "from": [5, 3], "cursor": [6, 4], "changes": [
            { "id": 4, "seq": 6, "record": record(4, "four") }
        ] }));
        assert!(!last.unwrap().full);
        let rows = engine.query(&device, "SELECT id, title, tags, pinned, folder, \"canWrite\", \"canShare\" FROM bookmarks WHERE id = 1", &[], T0);
        assert_eq!(rows.unwrap().rows, vec![vec![json!(1), json!("one"), json!("[\"a\"]"), json!(1), json!(null), json!(1), json!(0)]]);
        assert_eq!(engine.query(&device, "SELECT secret FROM bookmarks", &[], T0).unwrap_err().code, "query-failed");
        assert_eq!(count(&engine, &device, "SELECT count(*) FROM _t_bookmarks"), json!(3));

        let stale = json!({ "full": false, "from": [5, 3], "changes": [], "cursor": [9, 9] });
        assert_eq!(apply(&engine, &device, stale).unwrap_err().code, "stale-cursor");
        let invalid = json!({ "full": false, "from": [6, 4], "cursor": [8, 2], "changes": [
            { "id": 1, "seq": 7, "record": record(1, "uno") },
            { "id": 2, "seq": 8, "record": { "id": 2, "pinned": "yes" } }
        ] });
        assert_eq!(apply(&engine, &device, invalid).unwrap_err().code, "invalid-argument");
        assert_eq!(titles(&engine, &device)[0], vec![json!(1), json!("one")]);
        apply(&engine, &device, json!({ "full": false, "from": [6, 4], "cursor": [8, 2], "changes": [
            { "id": 1, "seq": 7, "record": record(1, "uno") },
            { "id": 2, "seq": 8, "removed": true }
        ] }))
        .unwrap();
        assert_eq!(titles(&engine, &device), vec![vec![json!(1), json!("uno")], vec![json!(4), json!("four")]]);
        assert_eq!(count(&engine, &device, "SELECT count(*) FROM _t_bookmarks"), json!(2));

        // A full pull keeps a row with a higher sequence and deletes the rows that it did not send.
        apply(&engine, &device, json!({ "full": true, "from": null, "cursor": [3, 1], "changes": [
            { "id": 1, "seq": 3, "record": record(1, "old") }
        ] }))
        .unwrap();
        assert_eq!(titles(&engine, &device), vec![vec![json!(1), json!("uno")]]);
    }

    #[test]
    fn a_list_field_is_stored_as_json_and_answers_has() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        let table = serde_json::from_value(json!({ "type": "data_1", "version": "data-1", "fields": { "f_1": { "type": "list" } } })).unwrap();
        engine.define_table(&device, &table, T0).unwrap();
        let change = |id: i64, values: serde_json::Value| {
            json!({ "id": id, "seq": id, "record": { "id": id, "user": 1, "f_1": values,
                "created": "2026-12-01T00:00:00.000Z", "updated": "2026-12-01T00:00:00.000Z" } })
        };
        let page = json!({ "type": "data_1", "epoch": "e1", "more": false, "full": true, "from": null, "cursor": [3, 3],
            "changes": [change(1, json!([1, 2])), change(2, json!([12])), change(3, json!(null))] });
        engine.apply_page(&device, &serde_json::from_value(page).unwrap(), T0).unwrap();

        // The SQL that sdk/query.js compiles for `has`.
        let has = "SELECT id FROM data_1 WHERE EXISTS (SELECT 1 FROM json_each(CAST(f_1 AS TEXT)) AS j WHERE j.value = ?) ORDER BY id";
        assert_eq!(engine.query(&device, has, &[json!(2)], T0).unwrap().rows, vec![vec![json!(1)]]);
        assert_eq!(engine.query(&device, has, &[json!(12)], T0).unwrap().rows, vec![vec![json!(2)]]);
        assert_eq!(count(&engine, &device, "SELECT f_1 FROM data_1 WHERE id = 1"), json!("[1,2]"));
    }

    #[test]
    fn an_epoch_change_restarts_every_table() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        engine.define_table(&device, &bookmarks("v1"), T0).unwrap();
        let folders = serde_json::from_value(json!({ "type": "folders", "version": "f1", "fields": { "name": { "type": "string" } } })).unwrap();
        engine.define_table(&device, &folders, T0).unwrap();
        apply(&engine, &device, json!({ "full": true, "from": null, "cursor": [10, 1], "changes": [
            { "id": 1, "seq": 10, "record": record(1, "one") }
        ] }))
        .unwrap();

        let page = json!({ "type": "folders", "epoch": "e2", "full": true, "from": null, "changes": [], "cursor": [0, 0], "more": false });
        engine.apply_page(&device, &serde_json::from_value(page).unwrap(), T0).unwrap();
        let state = engine.sync_state(&device, T0).unwrap();
        assert_eq!(state.epoch.as_deref(), Some("e2"));
        assert_eq!((state.tables["bookmarks"].cursor, state.tables["bookmarks"].full), (None, true));
        let stale = json!({ "epoch": "e2", "full": false, "from": [10, 1], "changes": [], "cursor": [10, 1] });
        assert_eq!(apply(&engine, &device, stale).unwrap_err().code, "stale-cursor");
        apply(&engine, &device, json!({ "epoch": "e2", "full": true, "from": null, "cursor": [2, 1], "changes": [
            { "id": 1, "seq": 2, "record": record(1, "new") }
        ] }))
        .unwrap();
        assert_eq!(titles(&engine, &device), vec![vec![json!(1), json!("new")]]);
    }

    #[test]
    fn definition_changes_add_columns_rebuild_or_pause_a_table() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        // A partition from schema version 1 gets the sync tables when it opens.
        execute(&engine, &device, "DROP TABLE _sync; DROP TABLE _tables; PRAGMA user_version = 1;");
        engine.close(&device).unwrap();
        assert_eq!(engine.define_table(&device, &bookmarks("v1"), T0).unwrap(), TableChange::Created);
        assert_eq!(engine.define_table(&device, &bookmarks("v1"), T0).unwrap(), TableChange::Same);
        apply(&engine, &device, json!({ "full": true, "from": null, "cursor": [1, 1], "changes": [
            { "id": 1, "seq": 1, "record": record(1, "one") }
        ] }))
        .unwrap();

        engine.set_table_error(&device, "bookmarks", "version", T0).unwrap();
        let next = json!({ "full": false, "from": [1, 1], "changes": [], "cursor": [1, 1] });
        assert_eq!(apply(&engine, &device, next.clone()).unwrap_err().code, "table-paused");
        engine.define_table(&device, &bookmarks("v1"), T0).unwrap();
        assert_eq!(engine.sync_state(&device, T0).unwrap().tables["bookmarks"].error.as_deref(), Some("version"));
        assert_eq!(engine.set_table_error(&device, "other", "version", T0).unwrap_err().code, "missing-table");

        let mut added = bookmarks("v2");
        added.fields.insert("note".into(), serde_json::from_value(json!({ "type": "string" })).unwrap());
        assert_eq!(engine.define_table(&device, &added, T0).unwrap(), TableChange::Added);
        assert_eq!(engine.sync_state(&device, T0).unwrap().tables["bookmarks"], TableState { version: "v2".into(), cursor: Some([1, 1]), full: false, error: None });
        assert_eq!(engine.query(&device, "SELECT id, title, note FROM bookmarks", &[], T0).unwrap().rows, vec![vec![json!(1), json!("one"), json!(null)]]);
        apply(&engine, &device, next).unwrap();

        let mut changed = added.clone();
        changed.version = "v3".into();
        changed.fields.get_mut("title").unwrap().options.clear();
        assert_eq!(engine.define_table(&device, &changed, T0).unwrap(), TableChange::Rebuilt);
        assert!(titles(&engine, &device).is_empty());
        let state = engine.sync_state(&device, T0).unwrap();
        let state = &state.tables["bookmarks"];
        assert_eq!((state.cursor, state.full), (None, true));
        let mut limited = changed.clone();
        limited.version = "v4".into();
        limited.offline = json!({ "fields": ["title"] });
        assert_eq!(engine.define_table(&device, &limited, T0).unwrap(), TableChange::Rebuilt);
        assert_eq!(engine.query(&device, "SELECT tags FROM bookmarks", &[], T0).unwrap_err().code, "query-failed");

        for definition in [
            json!({ "type": "bookmarks", "version": "v5", "fields": { "secret": { "type": "string", "serverOnly": true } }, "offline": { "fields": ["secret"] } }),
            json!({ "type": "_t_bookmarks", "version": "v5", "fields": {} }),
            json!({ "type": "bookmarks", "version": "v5", "fields": { "x\"y": { "type": "string" } } }),
            json!({ "type": "bookmarks", "version": "v5", "fields": { "id": { "type": "number" } } }),
            json!({ "type": "bookmarks", "version": "v5", "fields": { "data": { "type": "blob" } } }),
        ] {
            let definition = serde_json::from_value(definition.clone()).unwrap();
            assert_eq!(engine.define_table(&device, &definition, T0).unwrap_err().code, "invalid-argument");
        }
        assert!(engine.drop_table(&device, "bookmarks", T0).unwrap());
        assert!(!engine.drop_table(&device, "bookmarks", T0).unwrap());
        assert_eq!(count(&engine, &device, "SELECT count(*) FROM sqlite_schema WHERE name LIKE '%bookmarks%'"), json!(0));
        assert_eq!(apply(&engine, &device, json!({ "full": true, "from": null, "changes": [], "cursor": [0, 0] })).unwrap_err().code, "missing-table");
    }

    #[test]
    fn offline_choices_need_no_key() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        assert!(engine.offline_choices(&device).unwrap().is_empty());
        assert_eq!(engine.set_offline_choices(&device, &["notes".into()]).unwrap_err().code, "missing");
        engine.refresh(&device, T0).unwrap();
        let choices = engine.set_offline_choices(&device, &["notes".into(), "bookmarks".into(), "notes".into()]).unwrap();
        assert_eq!(choices, vec!["bookmarks", "notes"]);

        let late = T0 + LOCK_AFTER_MS + 1;
        assert!(engine.status(&device, late).unwrap().locked);
        assert_eq!(engine.offline_choices(&device).unwrap(), vec!["bookmarks", "notes"]);
        assert_eq!(engine.define_table(&device, &bookmarks("v1"), late).unwrap_err().code, "locked");
        engine.wipe(&device).unwrap();
        assert!(engine.offline_choices(&device).unwrap().is_empty());
    }

    /// A partition with bookmarks 1 and 2 at sequences 1 and 2.
    fn synced(engine: &Engine) -> Partition {
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        engine.define_table(&device, &bookmarks("v1"), T0).unwrap();
        apply(engine, &device, json!({ "full": true, "from": null, "cursor": [2, 2], "changes": [
            { "id": 1, "seq": 1, "record": record(1, "one") },
            { "id": 2, "seq": 2, "record": record(2, "two") }
        ] }))
        .unwrap();
        device
    }

    fn operation(operation_id: &str, action: &str, id: i64, data: Value) -> Value {
        json!({ "operationId": operation_id, "table": "bookmarks", "action": action, "id": id, "revision": 1, "version": "v1", "data": data })
    }

    fn put(id: i64, title: &str) -> Value {
        json!({ "table": "bookmarks", "id": id, "record": record(id, title) })
    }

    fn enqueue(engine: &Engine, device: &Partition, operation: Value, effects: Value) -> Result<Entry, EngineError> {
        let request = serde_json::from_value(json!({ "operation": operation, "effects": effects })).unwrap();
        engine.enqueue(device, &request, T0)
    }

    fn settle(engine: &Engine, device: &Partition, operation_id: &str, outcome: Value) -> Result<Settled, EngineError> {
        engine.settle_operation(device, operation_id, &serde_json::from_value(outcome).unwrap(), T0)
    }

    fn entries(engine: &Engine, device: &Partition) -> Vec<(String, &'static str)> {
        let entries = engine.operations(device, None, None, T0).unwrap();
        entries.into_iter().map(|entry| (entry.operation_id, entry.state)).collect()
    }

    fn rows(engine: &Engine, device: &Partition) -> Value {
        json!(engine.query(device, "SELECT id, title, _pending FROM bookmarks ORDER BY id", &[], T0).unwrap().rows)
    }

    #[test]
    fn enqueue_is_atomic_and_idempotent_and_survives_pulls() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);

        let bad = json!([put(1, "local"), { "table": "bookmarks", "id": 2, "record": { "id": 2, "pinned": "yes" } }]);
        assert_eq!(enqueue(&engine, &device, operation("a", "update", 1, json!({})), bad).unwrap_err().code, "invalid-argument");
        assert!(entries(&engine, &device).is_empty());
        assert_eq!(rows(&engine, &device), json!([[1, "one", 0], [2, "two", 0]]));

        let effects = json!([put(1, "local"), { "table": "bookmarks", "id": 2, "removed": true }]);
        let stored = enqueue(&engine, &device, operation("a", "update", 1, json!({ "title": "local" })), effects).unwrap();
        assert_eq!(stored.state, "queued");
        let again = enqueue(&engine, &device, operation("a", "update", 1, json!({})), json!([put(1, "other")])).unwrap();
        assert_eq!(again.operation.data, json!({ "title": "local" }));
        assert_eq!(entries(&engine, &device).len(), 1);
        assert_eq!(rows(&engine, &device), json!([[1, "local", 1]]));

        apply(&engine, &device, json!({ "full": false, "from": [2, 2], "cursor": [4, 2], "changes": [
            { "id": 1, "seq": 3, "record": record(1, "server") },
            { "id": 2, "seq": 4, "record": record(2, "server two") }
        ] }))
        .unwrap();
        assert_eq!(rows(&engine, &device), json!([[1, "local", 1]]));
        assert_eq!(count(&engine, &device, "SELECT f_title FROM _t_bookmarks WHERE id = 1"), json!("server"));

        assert_eq!(engine.drop_table(&device, "bookmarks", T0).unwrap_err().code, "queued-operations");
        let mut changed = bookmarks("v2");
        changed.fields.get_mut("title").unwrap().options.clear();
        assert_eq!(engine.define_table(&device, &changed, T0).unwrap(), TableChange::Rebuilt);
        assert_eq!(rows(&engine, &device), json!([[1, "local", 1]]));
        apply(&engine, &device, json!({ "full": true, "from": null, "cursor": [0, 0], "changes": [] })).unwrap();
        apply(&engine, &device, json!({ "epoch": "e2", "full": true, "from": null, "cursor": [0, 0], "changes": [] })).unwrap();
        assert_eq!(rows(&engine, &device), json!([[1, "local", 1]]));
        engine.close(&device).unwrap();
        assert_eq!(entries(&engine, &device), vec![("a".to_string(), "queued")]);
    }

    #[test]
    fn a_refused_outcome_pauses_the_operation_until_it_is_resolved() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        assert_eq!(settle(&engine, &device, "a", json!({ "outcome": "conflict" })).unwrap_err().code, "missing-operation");

        for outcome in ["conflict", "forbidden", "not-found", "invalid", "schema"] {
            enqueue(&engine, &device, operation("a", "update", 1, json!({})), json!([put(1, "first")])).unwrap();
            enqueue(&engine, &device, operation("b", "update", 1, json!({})), json!([put(1, "second")])).unwrap();
            let settled = settle(&engine, &device, "a", json!({ "outcome": outcome, "detail": 1 })).unwrap();
            let entry = settled.entry.unwrap();
            assert_eq!((entry.state, entry.outcome), ("paused", Some(json!({ "outcome": outcome, "detail": 1 }))));
            assert_eq!(entries(&engine, &device), vec![("a".to_string(), "paused"), ("b".to_string(), "waiting")]);
            assert_eq!(engine.operations(&device, Some("waiting"), Some(1), T0).unwrap()[0].operation_id, "b");
            assert_eq!(rows(&engine, &device)[0], json!([1, "second", 1]));
            for id in ["a", "b"] {
                assert_eq!(engine.resolve_operation(&device, id, "discard", None, T0).unwrap().discarded, vec![id]);
            }
            assert_eq!(rows(&engine, &device)[0], json!([1, "one", 0]));
        }
        assert_eq!(settle(&engine, &device, "a", json!({ "outcome": "maybe" })).unwrap_err().code, "invalid-argument");

        enqueue(&engine, &device, operation("a", "update", 1, json!({})), json!([put(1, "first")])).unwrap();
        enqueue(&engine, &device, operation("b", "update", 1, json!({})), json!([put(1, "second")])).unwrap();
        assert_eq!(engine.resolve_operation(&device, "a", "retry", None, T0).unwrap_err().code, "not-paused");
        settle(&engine, &device, "a", json!({ "outcome": "conflict" })).unwrap();
        let retried = engine.resolve_operation(&device, "a", "retry", Some(5), T0).unwrap().entry.unwrap();
        assert_ne!(retried.operation_id, "a");
        assert_eq!((retried.state, retried.operation.revision, retried.outcome), ("queued", Some(5), None));
        let all = engine.operations(&device, None, None, T0).unwrap();
        assert_eq!((all[0].operation_id.clone(), all[1].operation.revision), (retried.operation_id, Some(5)));
    }

    #[test]
    fn an_applied_outcome_stores_the_record_by_sequence_and_drops_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        enqueue(&engine, &device, operation("a", "update", 1, json!({})), json!([put(1, "first")])).unwrap();
        enqueue(&engine, &device, operation("b", "update", 1, json!({})), json!([put(1, "second")])).unwrap();
        let mut applied = record(1, "applied");
        applied["revision"] = json!(2);
        let settled = settle(&engine, &device, "a", json!({ "outcome": "applied", "seq": 3, "record": applied })).unwrap();
        assert!(settled.entry.is_none() && settled.replaced.is_none());
        let left = engine.operations(&device, None, None, T0).unwrap();
        assert_eq!((left.len(), left[0].operation.revision), (1, Some(2)));
        assert_eq!(rows(&engine, &device)[0], json!([1, "second", 1]));
        assert_eq!(count(&engine, &device, "SELECT f_title FROM _t_bookmarks WHERE id = 1"), json!("applied"));
        settle(&engine, &device, "b", json!({ "outcome": "applied", "seq": 4, "record": record(1, "final") })).unwrap();
        assert_eq!(rows(&engine, &device)[0], json!([1, "final", 0]));

        // A cursor past the entry already has a newer state, here a removal.
        enqueue(&engine, &device, operation("c", "update", 2, json!({})), json!([put(2, "mine")])).unwrap();
        apply(&engine, &device, json!({ "full": false, "from": [2, 2], "cursor": [9, 2], "changes": [
            { "id": 2, "seq": 9, "removed": true }
        ] }))
        .unwrap();
        settle(&engine, &device, "c", json!({ "outcome": "applied", "seq": 8, "record": record(2, "old") })).unwrap();
        assert_eq!(rows(&engine, &device), json!([[1, "final", 0]]));

        enqueue(&engine, &device, operation("d", "delete", 1, json!({})), json!([{ "table": "bookmarks", "id": 1, "removed": true }])).unwrap();
        settle(&engine, &device, "d", json!({ "outcome": "applied", "seq": 10 })).unwrap();
        assert_eq!(rows(&engine, &device), json!([]));
        assert!(entries(&engine, &device).is_empty());
    }

    #[test]
    fn an_insert_with_its_assignment_is_sent_and_leaves_no_temporary_rows() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        let assignments = json!({ "type": "assignments", "version": "s1", "fields": { "record": { "type": "ref" } } });
        engine.define_table(&device, &serde_json::from_value(assignments).unwrap(), T0).unwrap();
        let assigned = json!({ "table": "assignments", "id": -1, "record": { "id": -1, "record": -1 } });
        enqueue(&engine, &device, operation("a", "insert", -1, json!({ "title": "new" })), json!([put(-1, "new"), assigned])).unwrap();
        assert_eq!(entries(&engine, &device), vec![("a".to_string(), "queued")]);
        assert_eq!(count(&engine, &device, "SELECT record FROM assignments"), json!(-1));

        settle(&engine, &device, "a", json!({ "outcome": "applied", "seq": 3, "record": record(7, "new") })).unwrap();
        assert_eq!(rows(&engine, &device), json!([[1, "one", 0], [2, "two", 0], [7, "new", 0]]));
        assert_eq!(count(&engine, &device, "SELECT COUNT(*) FROM assignments"), json!(0));
    }

    #[test]
    fn an_applied_insert_replaces_the_temporary_id_everywhere() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        let lists = serde_json::from_value(json!({ "type": "lists", "version": "l1", "fields": { "items": { "type": "refs" } } })).unwrap();
        engine.define_table(&device, &lists, T0).unwrap();

        enqueue(&engine, &device, operation("a", "insert", -1, json!({ "title": "new" })), json!([put(-1, "new")])).unwrap();
        enqueue(&engine, &device, operation("b", "update", -1, json!({})), json!([put(-1, "edited")])).unwrap();
        let mut child = record(-2, "child");
        child["folder"] = json!(-1);
        enqueue(&engine, &device, operation("c", "insert", -2, json!({ "folder": -1 })), json!([{ "table": "bookmarks", "id": -2, "record": child }])).unwrap();
        let list = json!({ "operationId": "d", "table": "lists", "action": "insert", "id": -3, "version": "l1", "data": { "items": [1, -1] } });
        enqueue(&engine, &device, list, json!([{ "table": "lists", "id": -3, "record": { "id": -3, "items": [1, -1] } }])).unwrap();
        let states: Vec<_> = entries(&engine, &device).into_iter().map(|entry| entry.1).collect();
        assert_eq!(states, ["queued", "waiting", "waiting", "waiting"]);
        assert_eq!(enqueue(&engine, &device, operation("e", "insert", -1, json!({})), json!([])).unwrap_err().code, "temporary-id-in-use");

        let settled = settle(&engine, &device, "a", json!({ "outcome": "applied", "seq": 3, "record": record(7, "new") })).unwrap();
        let replaced = settled.replaced.unwrap();
        assert_eq!((replaced.table.as_str(), replaced.from, replaced.to), ("bookmarks", -1, 7));
        let left = engine.operations(&device, None, None, T0).unwrap();
        assert!(left.iter().all(|entry| entry.state == "queued"));
        assert_eq!((left[0].operation.id, left[1].operation.data.clone()), (7, json!({ "folder": 7 })));
        assert_eq!(left[2].operation.data, json!({ "items": [1, 7] }));
        assert_eq!(rows(&engine, &device), json!([[-2, "child", 1], [1, "one", 0], [2, "two", 0], [7, "edited", 1]]));
        assert_eq!(count(&engine, &device, "SELECT folder FROM bookmarks WHERE id = -2"), json!(7));
        assert_eq!(count(&engine, &device, "SELECT items FROM lists"), json!("[1,7]"));
        let late = enqueue(&engine, &device, operation("f", "update", -1, json!({})), json!([put(-1, "late")])).unwrap();
        assert_eq!((late.operation.id, late.effects[0].id), (7, 7));
        assert_eq!(enqueue(&engine, &device, operation("g", "insert", -1, json!({})), json!([])).unwrap_err().code, "temporary-id-in-use");

        enqueue(&engine, &device, operation("h", "update", 2, json!({ "folder": -2 })), json!([])).unwrap();
        let resolved = engine.resolve_operation(&device, "c", "discard", None, T0).unwrap();
        assert_eq!((resolved.discarded, resolved.paused), (vec!["c".to_string()], vec!["h".to_string()]));
    }

    #[test]
    fn personal_revision_is_stored_and_follows_applied_operations() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        let personal = |title: &str, revision: i64| {
            let mut value = record(1, title);
            value["personalRevision"] = json!(revision);
            value
        };
        let effect = |title: &str| json!([{ "table": "bookmarks", "id": 1, "record": personal(title, 1) }]);
        enqueue(&engine, &device, operation("a", "personal", 1, json!({})), effect("mine")).unwrap();
        enqueue(&engine, &device, operation("b", "update", 1, json!({})), effect("edited")).unwrap();
        let other = json!({ "operationId": "b", "outcome": "applied" });
        assert_eq!(settle(&engine, &device, "a", other).unwrap_err().code, "invalid-argument");
        let outcome = json!({ "operationId": "a", "outcome": "applied", "id": 1, "seq": 3, "record": personal("mine", 2) });
        settle(&engine, &device, "a", outcome).unwrap();
        let sql = "SELECT title, \"personalRevision\", _pending FROM bookmarks WHERE id = 1";
        assert_eq!(engine.query(&device, sql, &[], T0).unwrap().rows[0], vec![json!("edited"), json!(2), json!(1)]);
        settle(&engine, &device, "b", json!({ "outcome": "applied", "seq": 4, "record": personal("edited", 2) })).unwrap();
        assert_eq!(engine.query(&device, sql, &[], T0).unwrap().rows[0], vec![json!("edited"), json!(2), json!(0)]);

        enqueue(&engine, &device, operation("c", "insert", -1, json!({})), json!([put(-1, "new")])).unwrap();
        settle(&engine, &device, "c", json!({ "outcome": "applied", "id": 7 })).unwrap();
        assert!(entries(&engine, &device).is_empty());

        let mut reserved = bookmarks("v2");
        reserved.fields.insert("personalRevision".into(), serde_json::from_value(json!({ "type": "number" })).unwrap());
        assert_eq!(engine.define_table(&device, &reserved, T0).unwrap_err().code, "invalid-argument");
    }

    #[test]
    fn viewer_requests_must_come_from_the_app() {
        use crate::files::trusted_source;
        assert!(trusted_source(None, None, None));
        assert!(trusted_source(Some("http://tauri.localhost"), Some("http://tauri.localhost/"), None));
        assert!(trusted_source(None, Some("tauri://localhost/index.html"), None));
        assert!(trusted_source(Some("http://localhost:1420"), None, Some("http://localhost:1420")));
        for source in ["null", "https://evil.example", "http://tauri.localhost.evil.example", "http://localhost:1420"] {
            assert!(!trusted_source(Some(source), None, None), "{source}");
            assert!(!trusted_source(None, Some(source), None), "{source}");
        }
    }

    #[test]
    fn an_older_partition_upgrades_without_losing_rows() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        execute(
            &engine,
            &device,
            "DROP VIEW bookmarks; DROP TABLE _l_bookmarks; DROP TABLE _queue; DROP TABLE _ids; DROP TABLE _files;
             CREATE VIEW bookmarks AS SELECT id, f_title AS title FROM _t_bookmarks WHERE _removed = 0;
             ALTER TABLE _t_bookmarks DROP COLUMN personal_revision; PRAGMA user_version = 2;",
        );
        engine.close(&device).unwrap();
        assert_eq!(rows(&engine, &device), json!([[1, "one", 0], [2, "two", 0]]));
        // The next full pull fills `personalRevision`.
        let state = engine.sync_state(&device, T0).unwrap();
        assert_eq!((state.tables["bookmarks"].cursor, state.tables["bookmarks"].full), (None, false));
        let mut current = record(1, "one");
        current["personalRevision"] = json!(3);
        apply(&engine, &device, json!({ "full": true, "from": null, "cursor": [2, 2], "changes": [
            { "id": 1, "seq": 1, "record": current },
            { "id": 2, "seq": 2, "record": record(2, "two") }
        ] }))
        .unwrap();
        assert_eq!(count(&engine, &device, "SELECT \"personalRevision\" FROM bookmarks WHERE id = 1"), json!(3));
        assert!(entries(&engine, &device).is_empty());
    }

    #[test]
    fn a_partition_without_the_journal_upgrades_with_its_queued_rows() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = synced(&engine);
        enqueue(&engine, &device, operation("a", "update", 1, json!({})), json!([put(1, "local")])).unwrap();
        execute(&engine, &device, "DROP TABLE _journal; PRAGMA user_version = 3;");
        engine.close(&device).unwrap();

        let rule = serde_json::from_value(json!({ "type": "rule" })).unwrap();
        assert_eq!(engine.journal(&device, "1", rule, T0).unwrap(), json!(null));
        assert_eq!(rows(&engine, &device), json!([[1, "local", 1], [2, "two", 0]]));
        assert_eq!(entries(&engine, &device), vec![("a".to_string(), "queued")]);
    }

    const CHUNK: usize = FILE_CHUNK as usize;

    fn file_key(file: &str, profile: &str) -> FileKey {
        FileKey { file_id: file.into(), version_id: "v1".into(), profile: profile.into() }
    }

    fn content(bytes: &[u8]) -> FileContent {
        FileContent { size: bytes.len() as u64, sha256: keys::hex(&Sha256::digest(bytes)).to_string(), content_type: Some("image/png".into()) }
    }

    fn bytes(length: usize, seed: u8) -> Vec<u8> {
        (0..length).map(|index| (index % 251) as u8 ^ seed).collect()
    }

    fn publish(engine: &Engine, device: &Partition, key: &FileKey, data: &[u8]) -> PathBuf {
        engine.begin_file(device, key, &content(data), T0).unwrap();
        for (index, part) in data.chunks(2 * CHUNK).enumerate() {
            engine.write_file(device, key, (index * 2 * CHUNK) as u64, part, T0).unwrap();
        }
        assert!(engine.commit_file(device, key, T0).unwrap().complete);
        let path = engine.file_path(device, key, T0).unwrap().unwrap();
        let category = if key.profile == "original" { "original" } else { "reduced" };
        engine.root.join(device.id().unwrap()).join(CHUNK_DIRECTORY).join(category).join(path.split_once('.').unwrap().1)
    }

    fn read(engine: &Engine, device: &Partition, key: &FileKey, offset: usize, length: usize) -> Result<Vec<u8>, &'static str> {
        engine.read_file(device, key, offset as u64, length as u64, T0).map(|bytes| bytes.to_vec()).map_err(|error| error.code)
    }

    #[test]
    fn file_ranges_cover_empty_boundary_and_final_chunks() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        for (name, size) in [("empty", 0), ("exact", 2 * CHUNK), ("tail", 2 * CHUNK + 5)] {
            let (key, data) = (file_key(name, "original"), bytes(size, 1));
            publish(&engine, &device, &key, &data);
            assert_eq!(read(&engine, &device, &key, size, 10).unwrap(), Vec::<u8>::new());
            assert_eq!(read(&engine, &device, &key, size + 1, 1), Err("invalid-range"));
            assert_eq!(read(&engine, &device, &key, 0, MAX_TRANSFER as usize + 1), Err("invalid-range"));
            assert_eq!(read(&engine, &device, &key, 0, MAX_TRANSFER as usize).unwrap(), data);
            if size > 0 {
                assert_eq!(read(&engine, &device, &key, CHUNK - 3, 6).unwrap(), data[CHUNK - 3..CHUNK + 3]);
                assert_eq!(read(&engine, &device, &key, CHUNK, CHUNK).unwrap(), data[CHUNK..2 * CHUNK]);
                assert_eq!(read(&engine, &device, &key, size - 4, 100).unwrap(), data[size - 4..]);
            }
        }
    }

    #[test]
    fn staged_writes_resume_and_publish_only_verified_content() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        let (key, data) = (file_key("f", "original"), bytes(CHUNK * 2 + 7, 1));
        let info = engine.begin_file(&device, &key, &content(&data), T0).unwrap();
        assert!(!info.complete && info.written == 0);
        assert_eq!(engine.write_file(&device, &key, 0, &data[..5], T0).unwrap_err().code, "invalid-argument");
        engine.write_file(&device, &key, 0, &data[..CHUNK], T0).unwrap();
        assert_eq!(engine.commit_file(&device, &key, T0).unwrap_err().code, "incomplete");
        assert_eq!(read(&engine, &device, &key, 0, 1), Err("missing-file"));
        assert_eq!(engine.file_path(&device, &key, T0).unwrap(), None);

        // An interrupted write leaves part of a chunk, which the resumed write replaces.
        let directory = root.path().join(device.id().unwrap()).join(CHUNK_DIRECTORY).join("original");
        let staged = fs::read_dir(&directory).unwrap().next().unwrap().unwrap().path();
        fs::OpenOptions::new().append(true).open(&staged).unwrap().write_all(&[9; 100]).unwrap();
        engine.close(&device).unwrap();
        assert_eq!(engine.begin_file(&device, &key, &content(&data), T0).unwrap().written, FILE_CHUNK);
        assert_eq!(engine.write_file(&device, &key, 0, &data[..CHUNK], T0).unwrap_err().code, "invalid-offset");
        engine.write_file(&device, &key, FILE_CHUNK, &data[CHUNK..], T0).unwrap();
        assert!(engine.commit_file(&device, &key, T0).unwrap().complete);
        assert!(engine.commit_file(&device, &key, T0).unwrap().complete);
        assert!(engine.begin_file(&device, &key, &content(&data), T0).unwrap().complete);
        assert_eq!(read(&engine, &device, &key, CHUNK, CHUNK + 7).unwrap(), data[CHUNK..]);

        // A wrong hash deletes the staged copy and keeps the published one.
        let mut wrong = content(&bytes(10, 2));
        wrong.sha256 = content(b"other").sha256;
        engine.begin_file(&device, &key, &wrong, T0).unwrap();
        engine.write_file(&device, &key, 0, &bytes(10, 2), T0).unwrap();
        assert_eq!(engine.commit_file(&device, &key, T0).unwrap_err().code, "hash-mismatch");
        assert_eq!(read(&engine, &device, &key, 0, 4).unwrap(), data[..4]);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);

        engine.begin_file(&device, &file_key("g", "original"), &content(&data), T0).unwrap();
        assert!(engine.abort_file(&device, &file_key("g", "original"), T0).unwrap());
        publish(&engine, &device, &file_key("f", "small"), b"small");
        fs::write(directory.join("orphan"), b"x").unwrap();
        engine.close(&device).unwrap();
        let filter = |file: &str| FileFilter { file_id: Some(file.into()), version_id: None, profile: None };
        assert_eq!(engine.list_files(&device, &filter("f"), T0).unwrap().len(), 2);
        assert!(!directory.join("orphan").exists());
        let usage = engine.usage(&device, T0).unwrap();
        assert_eq!((usage.original, usage.reduced, usage.files), (data.len() as u64 + 120, 45, data.len() as u64 + 165));
        assert_eq!(engine.delete_files(&device, &filter("f"), T0).unwrap(), 2);
        assert_eq!(engine.usage(&device, T0).unwrap().files, 0);
    }

    #[test]
    fn changed_stored_chunks_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        let (first, second) = (file_key("first", "original"), file_key("second", "original"));
        let first_path = publish(&engine, &device, &first, &bytes(2 * CHUNK, 1));
        let second_path = publish(&engine, &device, &second, &bytes(2 * CHUNK, 2));
        let original = fs::read(&first_path).unwrap();
        let sealed = original.len() / 2;

        let reordered = [&original[sealed..], &original[..sealed]].concat();
        for changed in [reordered, original[..sealed].to_vec(), original[..original.len() - 1].to_vec(), fs::read(&second_path).unwrap()] {
            fs::write(&first_path, changed).unwrap();
            assert_eq!(read(&engine, &device, &first, 0, 10), Err("unreadable"));
        }
        fs::write(&first_path, &original).unwrap();
        assert!(read(&engine, &device, &first, 0, 10).is_ok());
    }

    #[test]
    fn locked_and_wiped_stores_return_nothing() {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        let device = partition("a");
        engine.refresh(&device, T0).unwrap();
        let key = file_key("f", "original");
        publish(&engine, &device, &key, b"0123456789");
        let path = engine.file_path(&device, &key, T0).unwrap().unwrap();

        let served = engine.serve_file(&path, None, false, T0);
        assert_eq!((served.status, served.body.as_slice()), (200, &b"0123456789"[..]));
        for (range, status, body) in [("bytes=2-4", 206, "234"), ("bytes=-3", 206, "789"), ("bytes=8-", 206, "89"), ("bytes=10-", 416, "")] {
            let served = engine.serve_file(&path, Some(range), false, T0);
            assert_eq!((served.status, served.body.as_slice()), (status, body.as_bytes()), "{range}");
        }
        assert!(engine.serve_file(&path, None, true, T0).body.is_empty());
        let beyond = engine.serve_file(&path, Some("bytes=20-30"), false, T0);
        assert!(beyond.headers.contains(&("Content-Range", "bytes */10".to_string())));
        let suffix = engine.serve_file(&path, Some("bytes=-30"), false, T0);
        assert!(suffix.headers.contains(&("Content-Range", "bytes 0-9/10".to_string())));
        for key in [file_key("..\\..\\x", "original"), file_key("f", "original")] {
            assert_eq!(engine.file_path(&device, &key, T0).unwrap().is_some(), key.file_id == "f");
        }
        assert_eq!(engine.begin_file(&device, &file_key("f", "..\\x"), &content(b"x"), T0).unwrap_err().code, "invalid-argument");
        assert_eq!(engine.serve_file(&format!("{}.{}", "0".repeat(64), "0".repeat(32)), None, false, T0).status, 404);
        assert_eq!(engine.serve_file("../key", None, false, T0).status, 404);

        let late = T0 + LOCK_AFTER_MS + 1;
        assert_eq!(engine.serve_file(&path, None, false, late).status, 403);
        assert_eq!(engine.read_file(&device, &key, 0, 1, late).unwrap_err().code, "locked");
        assert_eq!(engine.begin_file(&device, &key, &content(b"x"), late).unwrap_err().code, "locked");
        assert_eq!(engine.file_path(&device, &key, late).unwrap_err().code, "locked");

        engine.wipe(&device).unwrap();
        assert_eq!(engine.serve_file(&path, None, false, T0).status, 404);
        assert_eq!(read(&engine, &device, &key, 0, 1), Err("missing"));
        engine.refresh(&device, T0).unwrap();
        assert_eq!(read(&engine, &device, &key, 0, 1), Err("missing-file"));
    }
}
