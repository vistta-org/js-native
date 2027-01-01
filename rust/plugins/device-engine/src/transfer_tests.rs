use super::*;
use crate::{engine::LOCK_AFTER_MS, keys};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
};
use tauri::async_runtime::block_on;

const MIB: usize = 1024 * 1024;

#[derive(Clone, Debug, Default)]
struct Call {
    method: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|header| header.0 == name).map(|header| header.1.as_str())
    }
}

#[derive(Default)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    /// Bytes of the body that are sent; the connection then closes, or stays open with `stall`.
    sent: Option<usize>,
    stall: bool,
}

struct Server {
    origin: String,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Server {
    fn new(handler: impl FnMut(&Call) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (log, handler) = (calls.clone(), Arc::new(Mutex::new(handler)));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, handler) = (log.clone(), handler.clone());
                thread::spawn(move || answer(stream, &log, &handler));
            }
        });
        Self { origin, calls }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn wait_for(&self, count: usize) {
        let started = Instant::now();
        while self.calls().len() < count {
            assert!(started.elapsed() < Duration::from_secs(20), "no request arrived");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn answer(stream: TcpStream, log: &Mutex<Vec<Call>>, handler: &Mutex<impl FnMut(&Call) -> Reply>) -> Option<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut call = Call { method: line.split(' ').next()?.to_string(), ..Call::default() };
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else { break };
        call.headers.push((name.to_ascii_lowercase(), value.to_string()));
    }
    call.body = vec![0; call.header("content-length").and_then(|value| value.parse().ok()).unwrap_or(0)];
    reader.read_exact(&mut call.body).ok()?;
    log.lock().unwrap().push(call.clone());
    let reply = (handler.lock().unwrap())(&call);
    let mut stream = reader.into_inner();
    let mut head = format!("HTTP/1.1 {} Status\r\nConnection: close\r\nContent-Length: {}\r\n", reply.status, reply.body.len());
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    stream.write_all(format!("{head}\r\n").as_bytes()).ok()?;
    stream.write_all(&reply.body[..reply.sent.unwrap_or(reply.body.len())]).ok()?;
    stream.flush().ok()?;
    if reply.stall {
        thread::sleep(Duration::from_secs(60));
    }
    Some(())
}

fn content(length: usize) -> Vec<u8> {
    (0..length).map(|index| (index * 31 % 251) as u8).collect()
}

fn sha256(data: &[u8]) -> String {
    keys::hex(&Sha256::digest(data)).to_string()
}

/// Serves `data` like the download route, with one range per request.
fn ranged(call: &Call, data: &[u8]) -> Reply {
    let etag = ("ETag", format!("\"{}\"", sha256(data)));
    let Some(range) = call.header("range") else {
        return Reply { status: 200, headers: vec![etag], body: data.to_vec(), ..Reply::default() };
    };
    let (start, end) = range.trim_start_matches("bytes=").split_once('-').unwrap();
    let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
    let range = ("Content-Range", format!("bytes {start}-{end}/{}", data.len()));
    Reply { status: 206, headers: vec![etag, range], body: data[start..=end].to_vec(), ..Reply::default() }
}

fn setup(server: &Server) -> (tempfile::TempDir, Arc<Engine>, Partition) {
    let root = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::new(root.path().into()));
    let partition = Partition { origin: server.origin.clone(), account: "account-1".into(), device: "a".into() };
    engine.refresh(&partition, now()).unwrap();
    (root, engine, partition)
}

fn key(file: &str) -> FileKey {
    FileKey { file_id: file.into(), version_id: "v1".into(), profile: "original".into() }
}

fn request(server: &Server, data: &[u8], file: &str) -> Download {
    Download {
        url: format!("{}/api/files/transfers/content", server.origin),
        ticket: "ticket-1".into(),
        key: key(file),
        content: FileContent { size: data.len() as u64, sha256: sha256(data), content_type: None },
    }
}

fn download(engine: &Engine, partition: &Partition, request: &Download) -> Result<FileInfo, &'static str> {
    block_on(engine.download_file(partition, request, &|_| {})).map_err(|error| error.code)
}

fn copies(engine: &Engine, partition: &Partition) -> Vec<FileInfo> {
    engine.list_files(partition, &FileFilter { file_id: None, version_id: None, profile: None }, now()).unwrap()
}

fn read(engine: &Engine, partition: &Partition, file: &str, length: usize) -> Vec<u8> {
    let mut data = Vec::new();
    while data.len() < length {
        let part = engine.read_file(partition, &key(file), data.len() as u64, MAX_TRANSFER, now()).unwrap();
        data.extend_from_slice(&part);
    }
    data
}

#[test]
fn a_truncated_download_resumes_and_is_published_after_verification() {
    let data = content(9 * MIB + 5);
    let served = data.clone();
    let mut requests = 0;
    let server = Server::new(move |call| {
        requests += 1;
        let mut reply = ranged(call, &served);
        if requests == 1 {
            reply.sent = Some(MIB + MIB / 2);
        }
        reply
    });
    let (_root, engine, partition) = setup(&server);
    let request = request(&server, &data, "f1");

    assert_eq!(download(&engine, &partition, &request).unwrap_err(), "offline");
    let staged = &copies(&engine, &partition)[0];
    assert_eq!((staged.complete, staged.written), (false, MIB as u64));
    assert!(engine.read_file(&partition, &key("f1"), 0, 1, now()).is_err());

    let reported = Mutex::new(Vec::new());
    let info = block_on(engine.download_file(&partition, &request, &|value| reported.lock().unwrap().push(value.transferred)))
        .unwrap();
    assert!(info.complete);
    assert_eq!(read(&engine, &partition, "f1", data.len()), data);
    let reported = reported.into_inner().unwrap();
    assert_eq!((reported.first(), reported.last()), (Some(&(MIB as u64)), Some(&(data.len() as u64))));

    let calls = server.calls();
    let ranges: Vec<_> = calls.iter().map(|call| call.header("range").unwrap()).collect();
    assert_eq!(
        ranges,
        [
            "bytes=0-8388607".to_string(),
            format!("bytes={MIB}-{}", 9 * MIB - 1),
            format!("bytes={}-{}", 9 * MIB, data.len() - 1),
        ]
    );
    assert_eq!(calls[1].header("if-range"), Some(format!("\"{}\"", sha256(&data)).as_str()));
    assert_eq!(calls[1].header("x-transfer-ticket"), Some("ticket-1"));

    download(&engine, &partition, &request).unwrap();
    assert_eq!(server.calls().len(), 3, "a published copy is not fetched again");
}

#[test]
fn a_wrong_hash_publishes_nothing() {
    let data = content(100);
    let expected = data.clone();
    let server = Server::new(move |call| {
        let mut reply = ranged(call, &expected);
        reply.body[0] ^= 1;
        reply
    });
    let (_root, engine, partition) = setup(&server);
    assert_eq!(download(&engine, &partition, &request(&server, &data, "f1")).unwrap_err(), "integrity");
    assert!(copies(&engine, &partition).is_empty());
}

#[test]
fn server_answers_become_typed_errors() {
    let answers = Arc::new(Mutex::new(Reply::default()));
    let next = answers.clone();
    let server = Server::new(move |_| std::mem::take(&mut *next.lock().unwrap()));
    let (_root, engine, partition) = setup(&server);
    let data = content(10);
    let request = request(&server, &data, "f1");
    for (status, code) in [
        (401, "ticket-expired"),
        (403, "access-lost"),
        (412, "changed-version"),
        (500, "server-error"),
        (206, "changed-version"),
    ] {
        *answers.lock().unwrap() = Reply { status, headers: vec![("ETag", "\"other\"".into())], ..Reply::default() };
        assert_eq!(download(&engine, &partition, &request).unwrap_err(), code, "{status}");
    }
    assert_eq!(copies(&engine, &partition)[0].written, 0);
}

#[test]
fn only_the_partition_origin_is_contacted() {
    let other = Server::new(|_| Reply { status: 200, ..Reply::default() });
    let target = format!("{}/elsewhere", other.origin);
    let server = Server::new(move |_| Reply { status: 302, headers: vec![("Location", target.clone())], ..Reply::default() });
    let (_root, engine, partition) = setup(&server);
    let data = content(10);

    let mut foreign = request(&server, &data, "f1");
    for url in [format!("{}/x", other.origin), server.origin.replace("http://", "http://user@"), "file:///x".into()] {
        foreign.url = url;
        assert_eq!(download(&engine, &partition, &foreign).unwrap_err(), "foreign-origin");
    }
    assert!(server.calls().is_empty());
    assert_eq!(download(&engine, &partition, &request(&server, &data, "f1")).unwrap_err(), "redirect");
    assert!(other.calls().is_empty());
}

#[test]
fn cancel_close_wipe_and_the_gate_stop_a_running_download() {
    let data = content(3 * MIB);
    let served = data.clone();
    let server = Server::new(move |call| {
        let reply = ranged(call, &served);
        let sent = Some((MIB + 10).min(reply.body.len() - 1));
        Reply { sent, stall: true, ..reply }
    });
    let (root, engine, partition) = setup(&server);

    let stop = |action: &dyn Fn()| {
        let before = server.calls().len();
        let (worker, device, request) = (engine.clone(), partition.clone(), request(&server, &data, "f1"));
        let running = thread::spawn(move || download(&worker, &device, &request).map(|_| ()));
        server.wait_for(before + 1);
        thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        action();
        let result = running.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        result.unwrap_err()
    };

    assert_eq!(stop(&|| assert!(engine.cancel_transfer(&partition, &key("f1")).unwrap())), "cancelled");
    assert!(!engine.cancel_transfer(&partition, &key("f1")).unwrap());
    assert!(!copies(&engine, &partition)[0].complete);
    assert_eq!(stop(&|| assert!(engine.close(&partition).unwrap())), "cancelled");
    assert!(!engine.status(&partition, now()).unwrap().open, "a stopped transfer does not reopen the partition");

    let lock = || drop(engine.refresh(&partition, now() - LOCK_AFTER_MS - 1).unwrap());
    assert_eq!(stop(&lock), "locked");
    engine.refresh(&partition, now()).unwrap();

    assert_eq!(stop(&|| assert!(engine.wipe(&partition).unwrap().complete)), "cancelled");
    assert!(!root.path().join(partition.id().unwrap()).exists());
}

#[test]
fn a_few_transfers_run_at_once_and_a_copy_transfers_once() {
    let data = content(10);
    let served = data.clone();
    let server = Server::new(move |call| Reply { sent: Some(0), stall: true, ..ranged(call, &served) });
    let (_root, engine, partition) = setup(&server);
    let running: Vec<_> = (0..MAX_RUNNING + 1)
        .map(|index| {
            let (worker, device) = (engine.clone(), partition.clone());
            let request = request(&server, &data, &format!("f{index}"));
            thread::spawn(move || download(&worker, &device, &request).map(|_| ()))
        })
        .collect();
    server.wait_for(MAX_RUNNING);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(server.calls().len(), MAX_RUNNING);
    assert_eq!(download(&engine, &partition, &request(&server, &data, "f0")).unwrap_err(), "busy");
    engine.close(&partition).unwrap();
    for transfer in running {
        assert_eq!(transfer.join().unwrap().unwrap_err(), "cancelled");
    }
}

#[test]
fn an_upload_resumes_at_the_server_offset() {
    let data = content(2 * 8 * MIB + 5);
    let size = data.len();
    let received = Arc::new(Mutex::new(data[..8 * MIB].to_vec()));
    let stored = received.clone();
    let mut conflict = true;
    let server = Server::new(move |call| {
        let mut stored = stored.lock().unwrap();
        if call.method == "PATCH" {
            if std::mem::take(&mut conflict) {
                return Reply { status: 409, ..Reply::default() };
            }
            assert_eq!(call.header("upload-offset"), Some(stored.len().to_string().as_str()));
            assert_eq!(call.header("content-type"), Some("application/octet-stream"));
            stored.extend_from_slice(&call.body);
        }
        let body = format!("{{\"offset\":{},\"size\":{size}}}", stored.len()).into_bytes();
        Reply { status: 200, body, ..Reply::default() }
    });
    let (_root, engine, partition) = setup(&server);
    let local = FileContent { size: data.len() as u64, sha256: sha256(&data), content_type: None };
    let upload = Upload {
        url: format!("{}/api/files/transfers/upload", server.origin),
        ticket: "ticket-1".into(),
        key: key("f1"),
    };
    let send = || block_on(engine.upload_file(&partition, &upload, &|_| {})).map_err(|error| error.code);

    engine.begin_file(&partition, &key("f1"), &local, now()).unwrap();
    assert_eq!(send().unwrap_err(), "missing-file");
    assert!(server.calls().is_empty());
    for (index, part) in data.chunks(MAX_TRANSFER as usize).enumerate() {
        engine.write_file(&partition, &key("f1"), index as u64 * MAX_TRANSFER, part, now()).unwrap();
    }
    engine.commit_file(&partition, &key("f1"), now()).unwrap();

    assert_eq!(send().unwrap().transferred, size as u64);
    assert!(*received.lock().unwrap() == data);
    let lengths: Vec<_> = server.calls().iter().filter(|call| call.method == "PATCH").map(|call| call.body.len()).collect();
    assert_eq!(lengths, [8 * MIB, 8 * MIB, 5]);
}
