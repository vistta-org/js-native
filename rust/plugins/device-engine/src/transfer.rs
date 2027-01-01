//! Downloads and uploads of file content between the server of a partition and its encrypted store. A transfer is
//! authorized by a server ticket, holds the engine lock only for local steps, and stops on close, wipe, or a
//! locked gate. It does not retry; the caller decides.

use crate::{
    engine::{now, Engine, EngineError, Partition},
    files::{FileContent, FileFilter, FileInfo, FileKey, FILE_CHUNK, MAX_TRANSFER},
};
use reqwest::{header, redirect, Client, RequestBuilder, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    cell::Cell,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const MAX_RUNNING: usize = 3;
const MAX_JOBS: usize = 64;
/// The largest part of a download per request, and the upload chunk of the server.
const SEGMENT: u64 = 8 * FILE_CHUNK;
/// How soon a waiting transfer sees a cancel or a locked gate.
const TICK: Duration = Duration::from_millis(200);
const IDLE_LIMIT: Duration = Duration::from_secs(60);
const CHUNK_LIMIT: Duration = Duration::from_secs(10 * 60);
const TICKET_HEADER: &str = "x-transfer-ticket";

#[derive(Deserialize)]
pub struct Download {
    pub url: String,
    pub ticket: String,
    pub key: FileKey,
    #[serde(flatten)]
    pub content: FileContent,
}

#[derive(Deserialize)]
pub struct Upload {
    pub url: String,
    pub ticket: String,
    pub key: FileKey,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Progress {
    pub transferred: u64,
    pub size: u64,
}

struct Job {
    partition: String,
    key: FileKey,
    cancelled: AtomicBool,
    running: AtomicBool,
}

impl Job {
    fn is(&self, partition: &str, key: &FileKey) -> bool {
        self.partition == partition
            && self.key.file_id == key.file_id
            && self.key.version_id == key.version_id
            && self.key.profile == key.profile
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// The queued and running transfers, oldest first.
#[derive(Default)]
pub(crate) struct Transfers(Mutex<Vec<Arc<Job>>>);

impl Transfers {
    fn jobs(&self) -> MutexGuard<'_, Vec<Arc<Job>>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn cancel_partition(&self, partition: &str) {
        for job in self.jobs().iter().filter(|job| job.partition == partition) {
            job.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), EngineError> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::SeqCst)) {
        return Err(EngineError::new("cancelled", "The transfer was cancelled"));
    }
    Ok(())
}

/// One registered transfer; dropping it frees its place.
struct Transfer<'a> {
    engine: &'a Engine,
    partition: &'a Partition,
    job: Arc<Job>,
    checked: Cell<Instant>,
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.engine.transfers.jobs().retain(|job| !Arc::ptr_eq(job, &self.job));
    }
}

impl<'a> Transfer<'a> {
    /// Registers the transfer and waits for one of the running places.
    async fn start(engine: &'a Engine, partition: &'a Partition, key: &FileKey) -> Result<Self, EngineError> {
        let id = partition.id()?;
        let transfer = {
            let _partitions = engine.lock()?;
            let mut jobs = engine.transfers.jobs();
            if jobs.len() >= MAX_JOBS || jobs.iter().any(|job| !job.cancelled() && job.is(&id, key)) {
                return Err(EngineError::new("busy", "The copy is already transferring or too many transfers wait"));
            }
            let job =
                Arc::new(Job { partition: id, key: key.clone(), cancelled: false.into(), running: false.into() });
            jobs.push(job.clone());
            Self { engine, partition, job, checked: Cell::new(Instant::now()) }
        };
        loop {
            transfer.gate()?;
            {
                let jobs = engine.transfers.jobs();
                let running = jobs.iter().filter(|job| job.running.load(Ordering::SeqCst)).count();
                let next = jobs.iter().find(|job| !job.running.load(Ordering::SeqCst) && !job.cancelled());
                if running < MAX_RUNNING && next.is_some_and(|job| Arc::ptr_eq(job, &transfer.job)) {
                    transfer.job.running.store(true, Ordering::SeqCst);
                    break;
                }
            }
            tokio::time::sleep(TICK).await;
        }
        Ok(transfer)
    }

    fn cancel(&self) -> Option<&AtomicBool> {
        Some(&self.job.cancelled)
    }

    /// Fails when the transfer is cancelled or the partition locked or gone.
    fn gate(&self) -> Result<(), EngineError> {
        let mut partitions = self.engine.lock_unless(self.cancel())?;
        self.engine.with_open(&mut partitions, self.partition, now(), |_| Ok(()))?;
        self.checked.set(Instant::now());
        Ok(())
    }

    fn check(&self) -> Result<(), EngineError> {
        check_cancel(self.cancel())?;
        if self.checked.get().elapsed() < TICK {
            return Ok(());
        }
        self.gate()
    }

    /// Runs a network step, which a cancel or a locked gate drops.
    async fn watch<T>(&self, limit: Duration, step: impl Future<Output = reqwest::Result<T>>) -> Result<T, EngineError> {
        let mut step = std::pin::pin!(step);
        let started = Instant::now();
        loop {
            self.check()?;
            match tokio::time::timeout(TICK, &mut step).await {
                Ok(result) => {
                    self.check()?;
                    return result.map_err(network);
                }
                Err(_) if started.elapsed() >= limit => {
                    return Err(EngineError::new("offline", "The server stopped responding"));
                }
                Err(_) => {}
            }
        }
    }

    /// Sends a request with the ticket. A conflict is returned; other failures are typed errors.
    async fn send(&self, limit: Duration, request: RequestBuilder, ticket: &str) -> Result<Response, EngineError> {
        let mut ticket = header::HeaderValue::from_str(ticket)
            .map_err(|_| EngineError::new("invalid-argument", "The ticket is not valid"))?;
        ticket.set_sensitive(true);
        self.gate()?;
        let response = self.watch(limit, request.header(TICKET_HEADER, ticket).send()).await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::CONFLICT {
            return Ok(response);
        }
        let code = match status.as_u16() {
            300..=399 => "redirect",
            401 => "ticket-expired",
            403 | 404 => "access-lost",
            410 => "upload-expired",
            412 | 416 => "changed-version",
            _ => "server-error",
        };
        Err(EngineError::new(code, format!("The server answered {}", status.as_u16())))
    }

    async fn json<T: DeserializeOwned>(&self, mut response: Response) -> Result<T, EngineError> {
        let mut body = Vec::new();
        while let Some(bytes) = self.watch(IDLE_LIMIT, response.chunk()).await? {
            body.extend_from_slice(&bytes);
            if body.len() > 64 * 1024 {
                break;
            }
        }
        serde_json::from_slice(&body).map_err(|_| server_error())
    }
}

#[derive(Deserialize)]
struct Remote {
    offset: u64,
    size: u64,
}

#[derive(Deserialize)]
struct Appended {
    offset: u64,
}

impl Engine {
    /// Downloads into a staged copy, which a later call resumes, and publishes it after verification.
    pub async fn download_file(
        &self,
        partition: &Partition,
        download: &Download,
        progress: &(dyn Fn(Progress) + Sync),
    ) -> Result<FileInfo, EngineError> {
        let url = check_url(&download.url, &partition.origin)?;
        let key = &download.key;
        let transfer = Transfer::start(self, partition, key).await?;
        let info = self.begin_file_unless(transfer.cancel(), partition, key, &download.content, now())?;
        let (size, mut written) = (info.size, info.written);
        progress(Progress { transferred: written, size });
        if info.complete {
            return Ok(info);
        }
        let client = client(&url)?;
        let etag = format!("\"{}\"", info.sha256);
        while written < size {
            let end = size.min(written + SEGMENT);
            let request = client
                .get(url.clone())
                .header(header::RANGE, format!("bytes={written}-{}", end - 1))
                .header(header::IF_RANGE, &etag);
            let mut response = transfer.send(IDLE_LIMIT, request, &download.ticket).await?;
            let value = |name| response.headers().get(name).and_then(|value| value.to_str().ok());
            if value(header::ETAG) != Some(etag.as_str()) {
                return Err(EngineError::new("changed-version", "The server has other content for this version"));
            }
            // A server without range support sends everything; the stored part is skipped.
            let (until, mut skip) = match response.status() {
                StatusCode::OK => (size, written),
                StatusCode::PARTIAL_CONTENT
                    if value(header::CONTENT_RANGE) == Some(&format!("bytes {written}-{}/{size}", end - 1)) =>
                {
                    (end, 0)
                }
                _ => return Err(server_error()),
            };
            let mut buffer = Zeroizing::new(Vec::with_capacity(2 * FILE_CHUNK as usize));
            while let Some(bytes) = transfer.watch(IDLE_LIMIT, response.chunk()).await? {
                let skipped = skip.min(bytes.len() as u64);
                skip -= skipped;
                let bytes = &bytes[skipped as usize..];
                if written + (buffer.len() + bytes.len()) as u64 > until {
                    return Err(EngineError::new("integrity", "The server sent more than the file size"));
                }
                buffer.extend_from_slice(bytes);
                while buffer.len() as u64 >= FILE_CHUNK {
                    let whole = (buffer.len() as u64 / FILE_CHUNK * FILE_CHUNK).min(MAX_TRANSFER) as usize;
                    written = self.write_file_unless(transfer.cancel(), partition, key, written, &buffer[..whole], now())?;
                    buffer.drain(..whole);
                    progress(Progress { transferred: written, size });
                }
            }
            if written + (buffer.len() as u64) != until {
                return Err(EngineError::new("offline", "The download ended early"));
            }
            if !buffer.is_empty() {
                written = self.write_file_unless(transfer.cancel(), partition, key, written, &buffer, now())?;
                progress(Progress { transferred: written, size });
            }
        }
        self.commit_file_unless(transfer.cancel(), partition, key, now()).map_err(|error| match error.code {
            "hash-mismatch" => EngineError::new("integrity", error.message),
            _ => error,
        })
    }

    /// Sends a published copy to an upload session, from the offset of the server.
    pub async fn upload_file(
        &self,
        partition: &Partition,
        upload: &Upload,
        progress: &(dyn Fn(Progress) + Sync),
    ) -> Result<Progress, EngineError> {
        let url = check_url(&upload.url, &partition.origin)?;
        let key = &upload.key;
        let transfer = Transfer::start(self, partition, key).await?;
        let filter = FileFilter {
            file_id: Some(key.file_id.clone()),
            version_id: Some(key.version_id.clone()),
            profile: Some(key.profile.clone()),
        };
        let size = self
            .list_files_unless(transfer.cancel(), partition, &filter, now())?
            .into_iter()
            .find(|info| info.complete)
            .ok_or_else(|| EngineError::new("missing-file", "The file has no such copy"))?
            .size;
        let client = client(&url)?;
        let status = || async {
            let response = transfer.send(IDLE_LIMIT, client.get(url.clone()), &upload.ticket).await?;
            let remote: Remote = transfer.json(response).await?;
            if remote.size != size || remote.offset > size {
                return Err(EngineError::new("changed-version", "The upload session is for other content"));
            }
            Ok(remote.offset)
        };
        let mut offset = status().await?;
        let mut conflicts = 0;
        progress(Progress { transferred: offset, size });
        while offset < size {
            let length = SEGMENT.min(size - offset);
            let mut body = Vec::with_capacity(length as usize);
            while (body.len() as u64) < length {
                let read = (length - body.len() as u64).min(MAX_TRANSFER);
                let from = offset + body.len() as u64;
                let part = self.read_file_unless(transfer.cancel(), partition, key, from, read, now())?;
                if part.is_empty() {
                    return Err(EngineError::new("unreadable", "The local copy ended early"));
                }
                body.extend_from_slice(&part);
            }
            let request = client
                .patch(url.clone())
                .header("upload-offset", offset)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(body);
            let response = transfer.send(CHUNK_LIMIT, request, &upload.ticket).await?;
            if response.status() == StatusCode::CONFLICT {
                conflicts += 1;
                if conflicts > 3 {
                    return Err(server_error());
                }
                offset = status().await?;
            } else {
                let next = transfer.json::<Appended>(response).await?.offset;
                if next <= offset || next > size {
                    return Err(server_error());
                }
                offset = next;
            }
            progress(Progress { transferred: offset, size });
        }
        Ok(Progress { transferred: offset, size })
    }

    /// Stops the queued or running transfer of a copy. A staged download stays for a later call.
    pub fn cancel_transfer(&self, partition: &Partition, key: &FileKey) -> Result<bool, EngineError> {
        let id = partition.id()?;
        let _partitions = self.lock()?;
        let mut found = false;
        for job in self.transfers.jobs().iter().filter(|job| job.is(&id, key)) {
            found |= !job.cancelled.swap(true, Ordering::SeqCst);
        }
        Ok(found)
    }
}

/// Only the origin of the partition receives a ticket or content.
fn check_url(url: &str, origin: &str) -> Result<Url, EngineError> {
    let invalid = || EngineError::new("foreign-origin", "The URL is not on the server of the partition");
    let url = Url::parse(url).map_err(|_| invalid())?;
    let origin = Url::parse(origin).map_err(|_| invalid())?.origin();
    if !matches!(url.scheme(), "http" | "https") || url.origin() != origin || !url.username().is_empty() {
        return Err(invalid());
    }
    Ok(url)
}

#[cfg_attr(not(target_os = "android"), allow(unused_variables))]
fn client(url: &Url) -> Result<Client, EngineError> {
    // Fails only when a provider is already installed, which then serves.
    // Deprecated for lack of post-quantum key exchange; aws-lc-rs has it but needs more build tools.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let builder = Client::builder().redirect(redirect::Policy::none()).connect_timeout(Duration::from_secs(30));
    // Elsewhere the platform verifier checks certificates against the system store, as the webview does.
    #[cfg(target_os = "android")]
    let builder = {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let trust = crate::keys::network_trust(host).map_err(|message| EngineError::new("io", message))?;
        if url.scheme() == "http" && !trust.cleartext {
            return Err(EngineError::new("cleartext-denied", "The app does not permit plain HTTP to this server"));
        }
        let mut usable = rustls::RootCertStore::empty();
        let certificates = trust
            .certificates
            .into_iter()
            .filter(|der| usable.add(der.clone().into()).is_ok())
            .filter_map(|der| reqwest::Certificate::from_der(&der).ok());
        builder.tls_certs_only(certificates)
    };
    builder.build().map_err(network)
}

fn network(error: reqwest::Error) -> EngineError {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message = format!("{message}: {cause}");
        source = cause.source();
    }
    EngineError::new("offline", message)
}

fn server_error() -> EngineError {
    EngineError::new("server-error", "The server sent an unexpected answer")
}

#[cfg(all(test, windows))]
#[path = "transfer_tests.rs"]
mod tests;
