pub mod engine;
pub mod keys;
mod sqlite;
pub mod sync;

use engine::{AccountWipe, Engine, EngineError, Partition, QueryResult, Status, Usage, Wipe};
use serde_json::Value;
use sync::{Page, SyncState, TableChange, TableDefinition, TableState};
use tauri::{
    plugin::{Builder, TauriPlugin},
    Manager, State, Wry,
};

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

pub fn init() -> TauriPlugin<Wry> {
    Builder::new("device-engine")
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
            set_offline_choices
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
