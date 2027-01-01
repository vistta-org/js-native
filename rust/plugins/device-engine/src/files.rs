//! Encrypted app-storage copies of files. Each copy is one file of fixed-size sealed chunks under `chunks/`; its
//! IDs, size, and hash are in the partition database, where a row with `complete = 1` is a published copy.

use crate::{
    engine::{io_error, sqlite_error, Engine, EngineError, Partition},
    keys::{self, Key},
    sqlite::Connection,
    sync::{invalid, run, transaction},
    transfer::check_cancel,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use zeroize::Zeroizing;

/// The plaintext size of every chunk except the last.
pub const FILE_CHUNK: u64 = 1024 * 1024;
/// The largest write, range read, or ranged viewer response.
pub const MAX_TRANSFER: u64 = 4 * FILE_CHUNK;
/// The nonce and tag that sealing adds to a chunk.
const OVERHEAD: u64 = 40;
const MAX_SIZE: u64 = 1 << 50;
/// The largest viewer response without a range, which is held in memory.
const MAX_WHOLE: u64 = 256 * FILE_CHUNK;
const ORIGINAL: &str = "original";
const REDUCED: &str = "reduced";

pub(crate) const CHUNK_DIRECTORY: &str = "chunks";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileKey {
    pub file_id: String,
    pub version_id: String,
    /// `original` or the name of a reduced profile.
    pub profile: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContent {
    pub size: u64,
    /// SHA-256 of the plaintext, in hex.
    pub sha256: String,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileFilter {
    #[serde(default)]
    pub file_id: Option<String>,
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    pub file_id: String,
    pub version_id: String,
    pub profile: String,
    pub size: u64,
    pub sha256: String,
    pub content_type: Option<String>,
    pub complete: bool,
    /// The plaintext bytes that are stored. A resumed write continues here.
    pub written: u64,
}

/// A response of the viewer URL.
pub struct Served {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

struct Stored {
    key: FileKey,
    name: String,
    size: u64,
    sha256: String,
    content_type: Option<String>,
    complete: bool,
}

/// What is needed to read or write a copy without the engine lock.
struct Sealer {
    partition: String,
    chunk_key: Key,
    path: PathBuf,
}

impl Sealer {
    /// Binds a chunk to its partition, file, version, profile, position, and whether it ends the file.
    fn chunk_id(&self, stored: &Stored, index: u64) -> String {
        let last = index + 1 == chunk_count(stored.size);
        let FileKey { file_id, version_id, profile } = &stored.key;
        serde_json::json!(["vistta.file.v1", self.partition, file_id, version_id, profile, index, last]).to_string()
    }

    fn seal(&self, stored: &Stored, index: u64, plain: &[u8]) -> Result<Vec<u8>, EngineError> {
        keys::seal_chunk(&self.chunk_key, &self.chunk_id(stored, index), plain).map_err(|message| EngineError::new("io", message))
    }

    /// The plaintext of `start..end`. A file with missing or extra bytes is unreadable.
    fn read(&self, stored: &Stored, start: u64, end: u64) -> Result<Zeroizing<Vec<u8>>, EngineError> {
        let mut file = fs::File::open(&self.path).map_err(file_error)?;
        if file.metadata().map_err(file_error)?.len() != sealed_size(stored.size) {
            return Err(unreadable("The stored file has the wrong length"));
        }
        let mut plain = Zeroizing::new(Vec::with_capacity((end - start) as usize));
        let mut index = start / FILE_CHUNK;
        // An empty file still has one chunk, which a read authenticates.
        while index == 0 && stored.size == 0 || index * FILE_CHUNK < end {
            let offset = index * FILE_CHUNK;
            let length = FILE_CHUNK.min(stored.size - offset);
            let mut sealed = vec![0; (length + OVERHEAD) as usize];
            file.seek(SeekFrom::Start(index * (FILE_CHUNK + OVERHEAD))).map_err(file_error)?;
            file.read_exact(&mut sealed).map_err(file_error)?;
            let chunk = keys::open_chunk(&self.chunk_key, &self.chunk_id(stored, index), &sealed).map_err(unreadable)?;
            let from = start.saturating_sub(offset).min(length) as usize;
            let to = (end - offset).min(length) as usize;
            plain.extend_from_slice(&chunk[from..to]);
            index += 1;
            if stored.size == 0 {
                break;
            }
        }
        Ok(plain)
    }
}

impl Engine {
    /// Starts or resumes a staged write. A published copy with the same content is returned as `complete`.
    pub fn begin_file(&self, partition: &Partition, key: &FileKey, content: &FileContent, now: i64) -> Result<FileInfo, EngineError> {
        self.begin_file_unless(None, partition, key, content, now)
    }

    pub(crate) fn begin_file_unless(
        &self,
        cancel: Option<&AtomicBool>,
        partition: &Partition,
        key: &FileKey,
        content: &FileContent,
        now: i64,
    ) -> Result<FileInfo, EngineError> {
        check_key(key)?;
        let sha256 = content.sha256.to_ascii_lowercase();
        if sha256.len() != 64 || keys::unhex(&sha256).is_err() || content.size > MAX_SIZE {
            return Err(invalid("A file needs its size and the SHA-256 of its content in hex"));
        }
        let mut partitions = self.lock_unless(cancel)?;
        let directory = self.root.join(partition.id()?);
        self.with_open(&mut partitions, partition, now, |open| {
            let same = |stored: &Stored| stored.size == content.size && stored.sha256 == sha256;
            if let Some(stored) = find(&open.database, key, true)?.filter(same) {
                let written = written(&path(&directory, &stored), stored.size);
                if written == stored.size && path(&directory, &stored).is_file() {
                    return Ok(info(stored, written));
                }
                remove(&open.database, &directory, &stored)?;
            }
            if let Some(stored) = find(&open.database, key, false)? {
                if same(&stored) {
                    let written = written(&path(&directory, &stored), stored.size);
                    return Ok(info(stored, written));
                }
                remove(&open.database, &directory, &stored)?;
            }
            let random = keys::random_key().map_err(|message| EngineError::new("io", message))?;
            let stored = Stored {
                key: key.clone(),
                name: keys::hex(&random[..16]).to_string(),
                size: content.size,
                sha256: sha256.clone(),
                content_type: content.content_type.clone(),
                complete: false,
            };
            let file = path(&directory, &stored);
            fs::create_dir_all(file.parent().unwrap_or(&directory)).map_err(file_error)?;
            run(
                &open.database,
                "INSERT INTO _files (file, version, profile, complete, name, size, sha256, content_type) \
                 VALUES (?, ?, ?, 0, ?, ?, ?, ?)",
                &[
                    Value::from(key.file_id.as_str()),
                    Value::from(key.version_id.as_str()),
                    Value::from(key.profile.as_str()),
                    Value::from(stored.name.as_str()),
                    Value::from(stored.size),
                    Value::from(stored.sha256.as_str()),
                    stored.content_type.as_deref().map_or(Value::Null, Value::from),
                ],
            )?;
            fs::File::create(&file).map_err(file_error)?;
            Ok(info(stored, 0))
        })
    }

    /// Appends to a staged write at `offset`, which must be the stored length. Every write but the last has a
    /// multiple of `FILE_CHUNK` bytes. Returns the new stored length.
    pub fn write_file(&self, partition: &Partition, key: &FileKey, offset: u64, bytes: &[u8], now: i64) -> Result<u64, EngineError> {
        self.write_file_unless(None, partition, key, offset, bytes, now)
    }

    pub(crate) fn write_file_unless(
        &self,
        cancel: Option<&AtomicBool>,
        partition: &Partition,
        key: &FileKey,
        offset: u64,
        bytes: &[u8],
        now: i64,
    ) -> Result<u64, EngineError> {
        check_key(key)?;
        let length = bytes.len() as u64;
        if length == 0 || length > MAX_TRANSFER {
            return Err(invalid(format!("A write needs 1 to {MAX_TRANSFER} bytes")));
        }
        let mut partitions = self.lock_unless(cancel)?;
        let id = partition.id()?;
        let directory = self.root.join(&id);
        self.with_open(&mut partitions, partition, now, |open| {
            let stored = find(&open.database, key, false)?.ok_or_else(missing)?;
            let sealer = Sealer { partition: id.clone(), chunk_key: open.chunk_key.clone(), path: path(&directory, &stored) };
            let current = written(&sealer.path, stored.size);
            if offset != current {
                return Err(EngineError::new("invalid-offset", format!("The write must start at {current}")));
            }
            let end = offset + length;
            if end > stored.size || (length % FILE_CHUNK != 0 && end != stored.size) {
                return Err(invalid("A write must end on a chunk boundary or at the end of the file"));
            }
            // Creates the staged file again when it was lost.
            let mut file =
                fs::OpenOptions::new().write(true).create(true).truncate(false).open(&sealer.path).map_err(file_error)?;
            let start = offset / FILE_CHUNK * (FILE_CHUNK + OVERHEAD);
            // Drops the rest of an interrupted chunk.
            file.set_len(start).map_err(file_error)?;
            file.seek(SeekFrom::Start(start)).map_err(file_error)?;
            for (position, chunk) in bytes.chunks(FILE_CHUNK as usize).enumerate() {
                let sealed = sealer.seal(&stored, offset / FILE_CHUNK + position as u64, chunk)?;
                file.write_all(&sealed).map_err(file_error)?;
            }
            Ok(end)
        })
    }

    /// Verifies the plaintext hash and publishes the staged copy. A failed verification deletes it.
    pub fn commit_file(&self, partition: &Partition, key: &FileKey, now: i64) -> Result<FileInfo, EngineError> {
        self.commit_file_unless(None, partition, key, now)
    }

    pub(crate) fn commit_file_unless(
        &self,
        cancel: Option<&AtomicBool>,
        partition: &Partition,
        key: &FileKey,
        now: i64,
    ) -> Result<FileInfo, EngineError> {
        check_key(key)?;
        let id = partition.id()?;
        let directory = self.root.join(&id);
        let (stored, sealer) = {
            let mut partitions = self.lock_unless(cancel)?;
            let found = self.with_open(&mut partitions, partition, now, |open| {
                let stored = match find(&open.database, key, false)? {
                    Some(stored) => stored,
                    None => find(&open.database, key, true)?.ok_or_else(missing)?,
                };
                let sealer = Sealer { partition: id.clone(), chunk_key: open.chunk_key.clone(), path: path(&directory, &stored) };
                Ok((stored, sealer))
            })?;
            let (stored, sealer) = found;
            if stored.complete {
                return Ok(info_complete(stored));
            }
            if written(&sealer.path, stored.size) != stored.size {
                return Err(EngineError::new("incomplete", "The staged file does not have all its bytes"));
            }
            if stored.size == 0 {
                fs::write(&sealer.path, sealer.seal(&stored, 0, &[])?).map_err(file_error)?;
            }
            (stored, sealer)
        };

        // Hashing a large file takes long, so other commands run meanwhile.
        let verified = verify(&sealer, &stored, cancel);

        let mut partitions = self.lock_unless(cancel)?;
        self.with_open(&mut partitions, partition, now, |open| {
            if find(&open.database, key, false)?.map(|current| current.name) != Some(stored.name.clone()) {
                return Err(missing());
            }
            if let Err(error) = verified {
                if !matches!(error.code, "io" | "disk-full" | "cancelled") {
                    remove(&open.database, &directory, &stored)?;
                }
                return Err(error);
            }
            let old = find(&open.database, key, true)?;
            transaction(&open.database, || {
                if let Some(old) = &old {
                    run(&open.database, "DELETE FROM _files WHERE name = ?", &[Value::from(old.name.as_str())])?;
                }
                run(&open.database, "UPDATE _files SET complete = 1 WHERE name = ?", &[Value::from(stored.name.as_str())])?;
                Ok(())
            })?;
            // A file that stays open is removed when the partition opens next.
            if let Some(old) = old {
                let _ = fs::remove_file(path(&directory, &old));
            }
            Ok(info_complete(stored))
        })
    }

    /// Deletes a staged write. A published copy stays.
    pub fn abort_file(&self, partition: &Partition, key: &FileKey, now: i64) -> Result<bool, EngineError> {
        check_key(key)?;
        let mut partitions = self.lock()?;
        let directory = self.root.join(partition.id()?);
        self.with_open(&mut partitions, partition, now, |open| {
            let Some(stored) = find(&open.database, key, false)? else { return Ok(false) };
            remove(&open.database, &directory, &stored)?;
            Ok(true)
        })
    }

    /// Up to `length` bytes of a published copy from `offset`; fewer at the end of the file.
    pub fn read_file(
        &self,
        partition: &Partition,
        key: &FileKey,
        offset: u64,
        length: u64,
        now: i64,
    ) -> Result<Zeroizing<Vec<u8>>, EngineError> {
        self.read_file_unless(None, partition, key, offset, length, now)
    }

    pub(crate) fn read_file_unless(
        &self,
        cancel: Option<&AtomicBool>,
        partition: &Partition,
        key: &FileKey,
        offset: u64,
        length: u64,
        now: i64,
    ) -> Result<Zeroizing<Vec<u8>>, EngineError> {
        check_key(key)?;
        if length > MAX_TRANSFER {
            return Err(EngineError::new("invalid-range", format!("A read returns at most {MAX_TRANSFER} bytes")));
        }
        let id = partition.id()?;
        let directory = self.root.join(&id);
        let (stored, sealer) = {
            let mut partitions = self.lock_unless(cancel)?;
            self.with_open(&mut partitions, partition, now, |open| {
                let stored = find(&open.database, key, true)?.ok_or_else(missing)?;
                let sealer = Sealer { partition: id.clone(), chunk_key: open.chunk_key.clone(), path: path(&directory, &stored) };
                Ok((stored, sealer))
            })?
        };
        if offset > stored.size {
            return Err(EngineError::new("invalid-range", "The offset is past the end of the file"));
        }
        sealer.read(&stored, offset, stored.size.min(offset + length))
    }

    /// Published and staged copies.
    pub fn list_files(&self, partition: &Partition, filter: &FileFilter, now: i64) -> Result<Vec<FileInfo>, EngineError> {
        self.list_files_unless(None, partition, filter, now)
    }

    pub(crate) fn list_files_unless(
        &self,
        cancel: Option<&AtomicBool>,
        partition: &Partition,
        filter: &FileFilter,
        now: i64,
    ) -> Result<Vec<FileInfo>, EngineError> {
        let mut partitions = self.lock_unless(cancel)?;
        let directory = self.root.join(partition.id()?);
        self.with_open(&mut partitions, partition, now, |open| {
            Ok(select(&open.database, filter)?
                .into_iter()
                .map(|stored| {
                    let written = if stored.complete { stored.size } else { written(&path(&directory, &stored), stored.size) };
                    info(stored, written)
                })
                .collect())
        })
    }

    /// Deletes every copy of a file, or of one version or profile of it. Returns the number of deleted copies.
    pub fn delete_files(&self, partition: &Partition, filter: &FileFilter, now: i64) -> Result<usize, EngineError> {
        if filter.file_id.is_none() {
            return Err(invalid("fileId is required"));
        }
        let mut partitions = self.lock()?;
        let directory = self.root.join(partition.id()?);
        self.with_open(&mut partitions, partition, now, |open| {
            let found = select(&open.database, filter)?;
            for stored in &found {
                remove(&open.database, &directory, stored)?;
            }
            Ok(found.len())
        })
    }

    /// The path of the viewer URL of a published copy: the partition ID and the random name of the stored file,
    /// which cannot be guessed. Null when there is no published copy.
    pub fn file_path(&self, partition: &Partition, key: &FileKey, now: i64) -> Result<Option<String>, EngineError> {
        check_key(key)?;
        let mut partitions = self.lock()?;
        let id = partition.id()?;
        self.with_open(&mut partitions, partition, now, |open| {
            Ok(find(&open.database, key, true)?.map(|stored| format!("{id}.{}", stored.name)))
        })
    }

    /// Answers a viewer request for a path of `file_path`, with the gate and byte ranges.
    pub fn serve_file(&self, request: &str, range: Option<&str>, head: bool, now: i64) -> Served {
        self.try_serve(request, range, head, now).unwrap_or_else(|error| Served {
            status: match error.code {
                "locked" => 403,
                "missing" | "missing-file" => 404,
                _ => 500,
            },
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    fn try_serve(&self, request: &str, range: Option<&str>, head: bool, now: i64) -> Result<Served, EngineError> {
        let is_hex = |text: &str, length: usize| text.len() == length && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        let (id, name) = request
            .split_once('.')
            .filter(|(id, name)| is_hex(id, 64) && is_hex(name, 32))
            .ok_or_else(missing)?;
        let directory = self.root.join(id);
        let (stored, sealer) = {
            let mut partitions = self.lock()?;
            self.with_open_id(&mut partitions, id, now, |open| {
                let rows = run(
                    &open.database,
                    &format!("{SELECT} WHERE name = ? AND complete = 1"),
                    &[Value::from(name)],
                )?;
                let stored = rows.into_iter().next().map(from_row).ok_or_else(missing)?;
                let sealer = Sealer { partition: id.into(), chunk_key: open.chunk_key.clone(), path: path(&directory, &stored) };
                Ok((stored, sealer))
            })?
        };

        let size = stored.size;
        let (content_type, sandbox) = viewer_type(stored.content_type.as_deref());
        let mut headers = vec![
            ("Content-Type", content_type),
            ("Accept-Ranges", "bytes".to_string()),
            ("Cache-Control", "no-store".to_string()),
            ("X-Content-Type-Options", "nosniff".to_string()),
        ];
        if sandbox {
            headers.push(("Content-Security-Policy", "sandbox".to_string()));
        }
        let (status, start, end) = match range.and_then(|range| parse_range(range, size)) {
            None if size > MAX_WHOLE && !head => return Ok(Served { status: 413, headers, body: Vec::new() }),
            None => (200, 0, size),
            Some(None) => {
                headers.push(("Content-Range", format!("bytes */{size}")));
                return Ok(Served { status: 416, headers, body: Vec::new() });
            }
            Some(Some((start, end))) => {
                let end = end.min(start + MAX_TRANSFER);
                headers.push(("Content-Range", format!("bytes {start}-{}/{size}", end - 1)));
                (206, start, end)
            }
        };
        headers.push(("Content-Length", (end - start).to_string()));
        let body = if head { Vec::new() } else { std::mem::take(&mut *sealer.read(&stored, start, end)?) };
        Ok(Served { status, headers, body })
    }
}

/// Whether a viewer request comes from the app: the bundled frontend, the dev server, or the viewer itself.
/// Media elements can send neither header; then only the unguessable path protects the file.
pub(crate) fn trusted_source(origin: Option<&str>, referer: Option<&str>, dev_origin: Option<&str>) -> bool {
    const APP: [&str; 6] = [
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
        "vistta-file://localhost",
        "http://vistta-file.localhost",
        "https://vistta-file.localhost",
    ];
    let trusted = |value: &str| APP.contains(&value) || dev_origin == Some(value);
    // A referer is a URL; its origin ends at the first `/` after the host.
    let referer = referer.map(|url| {
        let host = url.find("://").map_or(0, |index| index + 3);
        url[host..].find('/').map_or(url, |end| &url[..host + end])
    });
    origin.map_or(true, trusted) && referer.map_or(true, trusted)
}

/// Removes files that no row names: the rest of an interrupted delete or publish.
pub(crate) fn remove_orphans(database: &Connection, directory: &Path) -> Result<(), EngineError> {
    let names: HashSet<String> = database
        .select("SELECT name FROM _files", &[])
        .map_err(sqlite_error)?
        .rows
        .into_iter()
        .filter_map(|row| row[0].as_str().map(str::to_string))
        .collect();
    for category in [ORIGINAL, REDUCED] {
        let Ok(entries) = fs::read_dir(directory.join(CHUNK_DIRECTORY).join(category)) else { continue };
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(|name| !names.contains(name)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

fn verify(sealer: &Sealer, stored: &Stored, cancel: Option<&AtomicBool>) -> Result<(), EngineError> {
    let file = fs::OpenOptions::new().write(true).open(&sealer.path).map_err(file_error)?;
    file.sync_all().map_err(file_error)?;
    let mut hash = Sha256::new();
    let mut offset = 0;
    loop {
        check_cancel(cancel)?;
        let end = stored.size.min(offset + FILE_CHUNK);
        hash.update(sealer.read(stored, offset, end)?.as_slice());
        offset = end;
        if offset == stored.size {
            break;
        }
    }
    if keys::hex(&hash.finalize()).as_str() != stored.sha256 {
        return Err(EngineError::new("hash-mismatch", "The content does not have the expected SHA-256"));
    }
    Ok(())
}

const SELECT: &str = "SELECT file, version, profile, name, size, sha256, content_type, complete FROM _files";

fn from_row(row: Vec<Value>) -> Stored {
    let text = |index: usize| row[index].as_str().unwrap_or_default().to_string();
    Stored {
        key: FileKey { file_id: text(0), version_id: text(1), profile: text(2) },
        name: text(3),
        size: row[4].as_u64().unwrap_or_default(),
        sha256: text(5),
        content_type: row[6].as_str().map(str::to_string),
        complete: row[7].as_i64() == Some(1),
    }
}

fn find(database: &Connection, key: &FileKey, complete: bool) -> Result<Option<Stored>, EngineError> {
    let rows = run(
        database,
        &format!("{SELECT} WHERE file = ? AND version = ? AND profile = ? AND complete = ?"),
        &[
            Value::from(key.file_id.as_str()),
            Value::from(key.version_id.as_str()),
            Value::from(key.profile.as_str()),
            Value::from(complete as i64),
        ],
    )?;
    Ok(rows.into_iter().next().map(from_row))
}

fn select(database: &Connection, filter: &FileFilter) -> Result<Vec<Stored>, EngineError> {
    let value = |value: &Option<String>| value.as_deref().map_or(Value::Null, Value::from);
    let rows = run(
        database,
        &format!(
            "{SELECT} WHERE file = COALESCE(?, file) AND version = COALESCE(?, version) AND profile = COALESCE(?, profile) \
             ORDER BY file, version, profile, complete"
        ),
        &[value(&filter.file_id), value(&filter.version_id), value(&filter.profile)],
    )?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// The row goes first; a file that cannot be deleted is removed when the partition opens next.
fn remove(database: &Connection, directory: &Path, stored: &Stored) -> Result<(), EngineError> {
    run(database, "DELETE FROM _files WHERE name = ?", &[Value::from(stored.name.as_str())])?;
    let _ = fs::remove_file(path(directory, stored));
    Ok(())
}

fn path(directory: &Path, stored: &Stored) -> PathBuf {
    let category = if stored.key.profile == ORIGINAL { ORIGINAL } else { REDUCED };
    directory.join(CHUNK_DIRECTORY).join(category).join(&stored.name)
}

fn chunk_count(size: u64) -> u64 {
    size.div_ceil(FILE_CHUNK).max(1)
}

fn sealed_size(size: u64) -> u64 {
    size + chunk_count(size) * OVERHEAD
}

/// The plaintext length of the whole chunks on disk.
fn written(path: &Path, size: u64) -> u64 {
    let length = fs::metadata(path).map(|metadata| metadata.len()).unwrap_or(0);
    if length >= sealed_size(size) {
        size
    } else {
        (length / (FILE_CHUNK + OVERHEAD) * FILE_CHUNK).min(size)
    }
}

fn info(stored: Stored, written: u64) -> FileInfo {
    FileInfo {
        file_id: stored.key.file_id,
        version_id: stored.key.version_id,
        profile: stored.key.profile,
        size: stored.size,
        sha256: stored.sha256,
        content_type: stored.content_type,
        complete: stored.complete,
        written,
    }
}

fn info_complete(stored: Stored) -> FileInfo {
    let size = stored.size;
    info(Stored { complete: true, ..stored }, size)
}

fn check_key(key: &FileKey) -> Result<(), EngineError> {
    let id = |text: &str| !text.is_empty() && text.len() <= 256 && !text.contains('\0');
    let profile = !key.profile.is_empty()
        && key.profile.len() <= 64
        && key.profile.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte));
    if id(&key.file_id) && id(&key.version_id) && profile {
        Ok(())
    } else {
        Err(invalid("A file needs a fileId, a versionId, and a profile"))
    }
}

/// Stored files are untrusted: only media, PDF, and plain text keep their type, and all but PDF are sandboxed, so
/// that no file runs script in an origin that the app trusts. The PDF viewer does not work in a sandbox.
fn viewer_type(content_type: Option<&str>) -> (String, bool) {
    let value = content_type.unwrap_or_default().to_ascii_lowercase();
    let safe = value.bytes().all(|byte| byte.is_ascii_graphic() || byte == b' ')
        && (["image/", "video/", "audio/", "text/plain"].iter().any(|prefix| value.starts_with(prefix))
            || value == "application/pdf");
    let pdf = value == "application/pdf";
    (if safe { value } else { "application/octet-stream".into() }, !pdf)
}

/// One byte range as `start..end`. `None` ignores the header; `Some(None)` cannot be satisfied.
fn parse_range(range: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let (first, last) = range.strip_prefix("bytes=")?.trim().split_once('-')?;
    let (start, end) = if first.is_empty() {
        let suffix: u64 = last.parse().ok()?;
        (size - suffix.min(size), size)
    } else {
        let start: u64 = first.parse().ok()?;
        let end = if last.is_empty() {
            size
        } else {
            let last: u64 = last.parse().ok()?;
            if last < start {
                return None;
            }
            last.saturating_add(1).min(size)
        };
        (start, end)
    };
    Some((start < size && start < end).then_some((start, end)))
}

fn missing() -> EngineError {
    EngineError::new("missing-file", "The file has no such copy")
}

fn unreadable(message: impl Into<String>) -> EngineError {
    EngineError::new("unreadable", message)
}

fn file_error(error: std::io::Error) -> EngineError {
    io_error(error)
}
