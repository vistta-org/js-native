const COMMANDS: &[&str] = &[
    "status",
    "refresh",
    "open",
    "close",
    "wipe",
    "wipe_account",
    "query",
    "usage",
    "define_table",
    "drop_table",
    "sync_state",
    "set_table_error",
    "apply_page",
    "offline_choices",
    "set_offline_choices",
    "enqueue",
    "operations",
    "settle_operation",
    "resolve_operation",
    "begin_file_write",
    "write_file_chunk",
    "commit_file_write",
    "abort_file_write",
    "read_file",
    "list_files",
    "delete_files",
    "file_path",
    "journal",
    "download_file",
    "upload_file",
    "cancel_transfer",
];

fn main() {
    let source = sqlite3mc_src::source_dir();
    println!("cargo:rerun-if-changed=build.rs");
    cc::Build::new()
        .file(source.join(sqlite3mc_src::SOURCE_FILE))
        .include(source)
        .define("SQLITE_THREADSAFE", "1")
        .define("SQLITE_ENABLE_FTS5", None)
        .define("SQLITE_ENABLE_DBSTAT_VTAB", None)
        .define("SQLITE_DQS", "0")
        .define("SQLITE_OMIT_LOAD_EXTENSION", None)
        // Temporary tables and sort spills stay in memory; sqlite3mc does not encrypt temporary files.
        .define("SQLITE_TEMP_STORE", "3")
        .warnings(false)
        .compile("sqlite3mc");

    tauri_plugin::Builder::new(COMMANDS).android_path("android").build();
}
