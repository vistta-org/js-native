pub mod engine;
pub mod files;
pub mod journal;
pub mod keys;
pub mod queue;
mod sqlite;
pub mod sync;
pub mod transfer;

use engine::{AccountWipe, Engine, EngineError, Partition, QueryResult, Status, Usage, Wipe};
use files::{FileContent, FileFilter, FileInfo, FileKey};
use journal::JournalRequest;
use queue::{Enqueue, Entry, Outcome, Resolved, Settled};
use serde::Deserialize;
use serde_json::Value;
use sync::{Page, SyncState, TableChange, TableDefinition, TableState};
use tauri::{
    http,
    ipc::{Channel, InvokeBody, Request, Response},
    plugin::{Builder, TauriPlugin},
    AppHandle, Manager, State, Wry,
};
use transfer::{Download, Progress, Upload};

const VIEWER_SCHEME: &str = "vistta-file";

#[tauri::command(async)]
fn status(engine: State<'_, Engine>, partition: Partition) -> Result<Status, EngineError> {
    engine.status(&partition, engine::now())
}

#[tauri::command(async)]
fn refresh(engine: State<'_, Engine>, partition: Partition) -> Result<Status, EngineError> {
    engine.refresh(&partition, engine::now())
}

#[tauri::command(async)]
fn open(engine: State<'_, Engine>, partition: Partition) -> Result<Status, EngineError> {
    engine.open(&partition, engine::now())
}

#[tauri::command(async)]
fn close(engine: State<'_, Engine>, partition: Partition) -> Result<bool, EngineError> {
    engine.close(&partition)
}

#[tauri::command(async)]
fn wipe(engine: State<'_, Engine>, partition: Partition) -> Result<Wipe, EngineError> {
    engine.wipe(&partition)
}

#[tauri::command(async)]
fn wipe_account(engine: State<'_, Engine>, origin: String, account: String) -> Result<AccountWipe, EngineError> {
    engine.wipe_account(&origin, &account)
}

#[tauri::command(async)]
fn query(
    engine: State<'_, Engine>,
    partition: Partition,
    sql: String,
    params: Option<Vec<Value>>,
) -> Result<QueryResult, EngineError> {
    engine.query(&partition, &sql, &params.unwrap_or_default(), engine::now())
}

#[tauri::command(async)]
fn usage(engine: State<'_, Engine>, partition: Partition) -> Result<Usage, EngineError> {
    engine.usage(&partition, engine::now())
}

#[tauri::command(async)]
fn define_table(engine: State<'_, Engine>, partition: Partition, definition: TableDefinition) -> Result<TableChange, EngineError> {
    engine.define_table(&partition, &definition, engine::now())
}

#[tauri::command(async)]
fn drop_table(engine: State<'_, Engine>, partition: Partition, table: String) -> Result<bool, EngineError> {
    engine.drop_table(&partition, &table, engine::now())
}

#[tauri::command(async)]
fn sync_state(engine: State<'_, Engine>, partition: Partition) -> Result<SyncState, EngineError> {
    engine.sync_state(&partition, engine::now())
}

#[tauri::command(async)]
fn set_table_error(engine: State<'_, Engine>, partition: Partition, table: String, error: String) -> Result<(), EngineError> {
    engine.set_table_error(&partition, &table, &error, engine::now())
}

#[tauri::command(async)]
fn apply_page(engine: State<'_, Engine>, partition: Partition, page: Page) -> Result<TableState, EngineError> {
    engine.apply_page(&partition, &page, engine::now())
}

#[tauri::command(async)]
fn offline_choices(engine: State<'_, Engine>, partition: Partition) -> Result<Vec<String>, EngineError> {
    engine.offline_choices(&partition)
}

#[tauri::command(async)]
fn set_offline_choices(engine: State<'_, Engine>, partition: Partition, choices: Vec<String>) -> Result<Vec<String>, EngineError> {
    engine.set_offline_choices(&partition, &choices)
}

#[tauri::command(async)]
fn enqueue(engine: State<'_, Engine>, partition: Partition, request: Enqueue) -> Result<Entry, EngineError> {
    engine.enqueue(&partition, &request, engine::now())
}

#[tauri::command(async)]
fn operations(
    engine: State<'_, Engine>,
    partition: Partition,
    state: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<Entry>, EngineError> {
    engine.operations(&partition, state.as_deref(), limit, engine::now())
}

#[tauri::command(async, rename_all = "camelCase")]
fn settle_operation(
    engine: State<'_, Engine>,
    partition: Partition,
    operation_id: String,
    outcome: Outcome,
) -> Result<Settled, EngineError> {
    engine.settle_operation(&partition, &operation_id, &outcome, engine::now())
}

#[tauri::command(async, rename_all = "camelCase")]
fn resolve_operation(
    engine: State<'_, Engine>,
    partition: Partition,
    operation_id: String,
    action: String,
    revision: Option<i64>,
) -> Result<Resolved, EngineError> {
    engine.resolve_operation(&partition, &operation_id, &action, revision, engine::now())
}

#[tauri::command(async)]
fn begin_file_write(
    engine: State<'_, Engine>,
    partition: Partition,
    key: FileKey,
    content: FileContent,
) -> Result<FileInfo, EngineError> {
    engine.begin_file(&partition, &key, &content, engine::now())
}

#[tauri::command(async)]
fn journal(engine: State<'_, Engine>, partition: Partition, rule: String, request: JournalRequest) -> Result<Value, EngineError> {
    engine.journal(&partition, &rule, request, engine::now())
}

#[derive(Deserialize)]
struct ChunkArgs {
    partition: Partition,
    key: FileKey,
    offset: u64,
}

/// The content is the raw body and the arguments are a header. Android sends the body as a JSON array.
#[tauri::command(async)]
fn write_file_chunk(engine: State<'_, Engine>, request: Request<'_>) -> Result<u64, EngineError> {
    let invalid = |message: &str| EngineError::new("invalid-argument", message);
    let args: ChunkArgs = request
        .headers()
        .get("x-engine-args")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| serde_json::from_str(value).ok())
        .ok_or_else(|| invalid("The write arguments are missing"))?;
    let converted;
    let bytes = match request.body() {
        InvokeBody::Raw(bytes) => bytes,
        InvokeBody::Json(value) => {
            converted = Vec::<u8>::deserialize(value).map_err(|_| invalid("The content must be bytes"))?;
            &converted
        }
    };
    engine.write_file(&args.partition, &args.key, args.offset, bytes, engine::now())
}

#[tauri::command(async)]
fn commit_file_write(engine: State<'_, Engine>, partition: Partition, key: FileKey) -> Result<FileInfo, EngineError> {
    engine.commit_file(&partition, &key, engine::now())
}

#[tauri::command(async)]
fn abort_file_write(engine: State<'_, Engine>, partition: Partition, key: FileKey) -> Result<bool, EngineError> {
    engine.abort_file(&partition, &key, engine::now())
}

#[tauri::command(async)]
fn read_file(
    engine: State<'_, Engine>,
    partition: Partition,
    key: FileKey,
    offset: u64,
    length: u64,
) -> Result<Response, EngineError> {
    let mut bytes = engine.read_file(&partition, &key, offset, length, engine::now())?;
    Ok(Response::new(std::mem::take(&mut *bytes)))
}

#[tauri::command(async)]
fn list_files(engine: State<'_, Engine>, partition: Partition, filter: FileFilter) -> Result<Vec<FileInfo>, EngineError> {
    engine.list_files(&partition, &filter, engine::now())
}

#[tauri::command(async)]
fn delete_files(engine: State<'_, Engine>, partition: Partition, filter: FileFilter) -> Result<usize, EngineError> {
    engine.delete_files(&partition, &filter, engine::now())
}

#[tauri::command(async)]
fn file_path(engine: State<'_, Engine>, partition: Partition, key: FileKey) -> Result<Option<String>, EngineError> {
    engine.file_path(&partition, &key, engine::now())
}

/// Runs a transfer on a blocking thread, because its local steps block.
async fn run_transfer<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, EngineError> + Send + 'static,
) -> Result<T, EngineError> {
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|error| EngineError::new("unavailable", error.to_string()))?
}

#[tauri::command]
async fn download_file(
    app: AppHandle<Wry>,
    partition: Partition,
    request: Download,
    on_progress: Channel<Progress>,
) -> Result<FileInfo, EngineError> {
    run_transfer(move || {
        let progress = |value| drop(on_progress.send(value));
        tauri::async_runtime::block_on(app.state::<Engine>().download_file(&partition, &request, &progress))
    })
    .await
}

#[tauri::command]
async fn upload_file(
    app: AppHandle<Wry>,
    partition: Partition,
    request: Upload,
    on_progress: Channel<Progress>,
) -> Result<Progress, EngineError> {
    run_transfer(move || {
        let progress = |value| drop(on_progress.send(value));
        tauri::async_runtime::block_on(app.state::<Engine>().upload_file(&partition, &request, &progress))
    })
    .await
}

#[tauri::command(async)]
fn cancel_transfer(engine: State<'_, Engine>, partition: Partition, key: FileKey) -> Result<bool, EngineError> {
    engine.cancel_transfer(&partition, &key)
}

fn serve(engine: &Engine, request: &http::Request<Vec<u8>>, dev_origin: Option<&str>) -> http::Response<Vec<u8>> {
    // A header that is not text is not from the app.
    let header = |name| request.headers().get(name).map(|value| value.to_str().unwrap_or("null"));
    let range = header(http::header::RANGE);
    let origin = header(http::header::ORIGIN);
    let head = request.method() == http::Method::HEAD;
    let served = if !files::trusted_source(origin, header(http::header::REFERER), dev_origin) {
        files::Served { status: 403, headers: Vec::new(), body: Vec::new() }
    } else if head || request.method() == http::Method::GET {
        engine.serve_file(request.uri().path().trim_start_matches('/'), range, head, engine::now())
    } else {
        files::Served { status: 405, headers: Vec::new(), body: Vec::new() }
    };
    let mut response = http::Response::builder().status(served.status);
    for (name, value) in served.headers {
        response = response.header(name, value);
    }
    if let Some(origin) = origin.filter(|_| served.status != 403) {
        response = response.header("Access-Control-Allow-Origin", origin).header("Vary", "Origin");
    }
    response.body(served.body).unwrap_or_default()
}

pub fn init() -> TauriPlugin<Wry> {
    Builder::new("device-engine")
        .register_asynchronous_uri_scheme_protocol(VIEWER_SCHEME, |context, request, responder| {
            let app = context.app_handle().clone();
            let dev_origin = app.config().build.dev_url.as_ref().filter(|_| tauri::is_dev());
            let dev_origin = dev_origin.map(|url| url.origin().ascii_serialization());
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(serve(&app.state::<Engine>(), &request, dev_origin.as_deref()))
            });
        })
        .invoke_handler(tauri::generate_handler![
            status,
            refresh,
            open,
            close,
            wipe,
            wipe_account,
            query,
            usage,
            define_table,
            drop_table,
            sync_state,
            set_table_error,
            apply_page,
            offline_choices,
            set_offline_choices,
            enqueue,
            operations,
            settle_operation,
            resolve_operation,
            begin_file_write,
            write_file_chunk,
            commit_file_write,
            abort_file_write,
            read_file,
            list_files,
            delete_files,
            file_path,
            journal,
            download_file,
            upload_file,
            cancel_transfer
        ])
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            keys::set_android_handle(api.register_android_plugin("org.vistta.deviceengine", "DeviceEnginePlugin")?);
            #[cfg(not(target_os = "android"))]
            let _ = api;
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            keys::set_keystore_service(&app.config().identifier);
            // Local, not roaming, app data: the wrapped keys only open on this device.
            let root = app.path().app_local_data_dir()?.join("device-engine");
            // SQLITE_OPEN_NOFOLLOW rejects symlinked parents, such as Android's /data/user/0 -> /data/data.
            #[cfg(unix)]
            let root = {
                std::fs::create_dir_all(&root)?;
                std::fs::canonicalize(&root)?
            };
            app.manage(Engine::new(root));
            Ok(())
        })
        .build()
}
