//! Synchronized tables in the partition database. Callers send structured input; only this module builds their SQL.

use crate::{
    engine::{sqlite_error, EngineError},
    queue,
    sqlite::Connection,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The internal tables of schema version 4.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS _sync (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS _tables (type TEXT PRIMARY KEY, version TEXT NOT NULL, definition TEXT NOT NULL,
  cursor_seq INTEGER, cursor_entity INTEGER, full INTEGER NOT NULL, error TEXT);
CREATE TABLE IF NOT EXISTS _queue (seq INTEGER PRIMARY KEY AUTOINCREMENT, operation_id TEXT NOT NULL UNIQUE,
  operation TEXT NOT NULL, effects TEXT NOT NULL, paused INTEGER NOT NULL DEFAULT 0, outcome TEXT);
CREATE TABLE IF NOT EXISTS _ids (temporary INTEGER PRIMARY KEY, type TEXT NOT NULL, id INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS _files (file TEXT NOT NULL, version TEXT NOT NULL, profile TEXT NOT NULL,
  complete INTEGER NOT NULL, name TEXT NOT NULL UNIQUE, size INTEGER NOT NULL, sha256 TEXT NOT NULL, content_type TEXT,
  PRIMARY KEY (file, version, profile, complete));
CREATE TABLE IF NOT EXISTS _journal (rule TEXT NOT NULL, kind TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
  PRIMARY KEY (rule, kind, key)) WITHOUT ROWID;";

/// Creates the internal tables and gives the tables of an older partition their local versions and new view.
/// The stored rows stay. A table with per-user values also loses its cursor, so that the next full pull fills
/// `personalRevision`; the rows stay readable until it starts.
pub fn upgrade(database: &Connection, previous: i64, version: i64) -> Result<(), EngineError> {
    transaction(database, || {
        execute(database, SCHEMA)?;
        // Version 3 tables are current, and recreating their local versions would drop queued rows.
        let tables = if previous < 3 { run(database, "SELECT type, definition FROM _tables", &[])? } else { Vec::new() };
        for row in tables {
            let kind = row[0].as_str().unwrap_or_default();
            let definition = parse_definition(&row[1])?;
            let columns = columns_of(&definition)?;
            let present = run(
                database,
                "SELECT 1 FROM pragma_table_info(?) WHERE name = 'personal_revision'",
                &[Value::from(format!("_t_{kind}"))],
            )?;
            if present.is_empty() {
                execute(database, &format!("ALTER TABLE {} ADD COLUMN personal_revision INTEGER;", data_table(kind)))?;
                let personal = |field: &FieldDefinition| field.options.get("shareCustomValues") == Some(&Value::Bool(true));
                if definition.fields.values().any(personal) {
                    run(database, "UPDATE _tables SET cursor_seq = NULL, cursor_entity = NULL WHERE type = ?", &[row[0].clone()])?;
                }
            }
            create_overlay(database, kind, &columns)?;
            create_view(database, kind, &columns)?;
        }
        execute(database, &format!("PRAGMA user_version = {version};"))
    })
}

const SYSTEM_COLUMNS: [&str; 9] =
    ["user", "created", "updated", "revision", "shared", "can_write", "can_share", "can_delete", "personal_revision"];
const RESERVED_FIELDS: [&str; 10] =
    ["id", "user", "created", "updated", "revision", "shared", "canWrite", "canShare", "canDelete", "personalRevision"];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FieldDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub server_only: bool,
    /// Other options, for example `shareCustomValues`. A change to any of them rebuilds the table.
    #[serde(flatten)]
    pub options: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TableDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: String,
    pub fields: BTreeMap<String, FieldDefinition>,
    #[serde(default)]
    pub offline: Value,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TableChange {
    Created,
    Same,
    Added,
    Rebuilt,
}

#[derive(Debug, Serialize)]
pub struct SyncState {
    pub epoch: Option<String>,
    pub tables: BTreeMap<String, TableState>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct TableState {
    pub version: String,
    pub cursor: Option<[i64; 2]>,
    pub full: bool,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Change {
    pub id: i64,
    pub seq: i64,
    #[serde(default)]
    pub record: Option<Map<String, Value>>,
    #[serde(default)]
    pub removed: bool,
}

/// One table of a pull response, with the epoch of the response and the cursor of the request.
#[derive(Debug, Deserialize)]
pub struct Page {
    #[serde(rename = "type")]
    pub kind: String,
    pub epoch: String,
    pub full: bool,
    pub from: Option<[i64; 2]>,
    pub changes: Vec<Change>,
    pub cursor: [i64; 2],
    pub more: bool,
}

pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) kind: String,
    sql: &'static str,
}

pub fn define_table(database: &Connection, definition: &TableDefinition) -> Result<TableChange, EngineError> {
    let columns = columns(definition)?;
    let text = serde_json::to_string(definition).map_err(|error| invalid(error.to_string()))?;
    let kind = Value::from(definition.kind.as_str());
    transaction(database, || {
        let stored = run(database, "SELECT version, definition FROM _tables WHERE type = ?", &[kind.clone()])?;
        let Some(row) = stored.first() else {
            create_table(database, &definition.kind, &columns)?;
            run(
                database,
                "INSERT INTO _tables (type, version, definition, full) VALUES (?, ?, ?, 1)",
                &[kind.clone(), Value::from(definition.version.as_str()), Value::from(text.as_str())],
            )?;
            return Ok(TableChange::Created);
        };
        let old = parse_definition(&row[1])?;
        let change = if old.fields == definition.fields && old.offline == definition.offline {
            TableChange::Same
        } else if old.offline == definition.offline
            && old.fields.iter().all(|(name, field)| definition.fields.get(name) == Some(field))
        {
            // Only new fields: their values arrive with the feed, so the rows stay.
            let old_columns = columns_of(&old)?;
            for column in columns.iter().filter(|column| !old_columns.iter().any(|old| old.name == column.name)) {
                execute(
                    database,
                    &format!("ALTER TABLE {} ADD COLUMN {} {};", data_table(&definition.kind), field_column(&column.name), column.sql),
                )?;
            }
            create_overlay(database, &definition.kind, &columns)?;
            create_view(database, &definition.kind, &columns)?;
            TableChange::Added
        } else {
            execute(database, &format!("DROP VIEW IF EXISTS {}; DROP TABLE {};", quote(&definition.kind), data_table(&definition.kind)))?;
            create_table(database, &definition.kind, &columns)?;
            run(database, "UPDATE _tables SET cursor_seq = NULL, cursor_entity = NULL, full = 1 WHERE type = ?", &[kind.clone()])?;
            TableChange::Rebuilt
        };
        // A bundle with another version can match the server again; the same version keeps the error.
        let version_changed = row[0].as_str() != Some(definition.version.as_str());
        run(
            database,
            "UPDATE _tables SET version = ?, definition = ?, error = CASE WHEN ? THEN NULL ELSE error END WHERE type = ?",
            &[Value::from(definition.version.as_str()), Value::from(text.as_str()), Value::Bool(version_changed), kind.clone()],
        )?;
        if matches!(change, TableChange::Added | TableChange::Rebuilt) {
            queue::restore_local_rows(database, &definition.kind)?;
        }
        Ok(change)
    })
}

pub fn drop_table(database: &Connection, kind: &str) -> Result<bool, EngineError> {
    check_name("table", kind)?;
    transaction(database, || {
        if queue::uses_table(database, kind)? {
            return Err(EngineError::new("queued-operations", format!("The table {kind} has queued operations")));
        }
        let existed = !run(database, "DELETE FROM _tables WHERE type = ? RETURNING type", &[Value::from(kind)])?.is_empty();
        execute(
            database,
            &format!(
                "DROP VIEW IF EXISTS {}; DROP TABLE IF EXISTS {}; DROP TABLE IF EXISTS {};",
                quote(kind),
                data_table(kind),
                overlay_table(kind)
            ),
        )?;
        Ok(existed)
    })
}

pub fn sync_state(database: &Connection) -> Result<SyncState, EngineError> {
    let epoch = stored_epoch(database)?;
    let tables = run(database, "SELECT type, version, cursor_seq, cursor_entity, full, error FROM _tables", &[])?
        .into_iter()
        .map(|row| (row[0].as_str().unwrap_or_default().to_string(), table_state(&row[1..])))
        .collect();
    Ok(SyncState { epoch, tables })
}

/// Stops pulls of the table until `define_table` gets another version.
pub fn set_table_error(database: &Connection, kind: &str, error: &str) -> Result<(), EngineError> {
    if error.is_empty() {
        return Err(invalid("Table error is required"));
    }
    let updated = run(database, "UPDATE _tables SET error = ? WHERE type = ? RETURNING type", &[Value::from(error), Value::from(kind)])?;
    if updated.is_empty() {
        return Err(missing_table(kind));
    }
    Ok(())
}

/// Applies one page and its cursor in one transaction (docs: Storage SDK, Change Feed, Device).
pub fn apply_page(database: &Connection, page: &Page) -> Result<TableState, EngineError> {
    check_name("table", &page.kind)?;
    if page.epoch.is_empty() {
        return Err(invalid("Page epoch is required"));
    }
    let valid_cursor = |cursor: &[i64; 2]| cursor.iter().all(|value| *value >= 0);
    if !valid_cursor(&page.cursor) || page.from.as_ref().is_some_and(|from| !valid_cursor(from) || page.cursor < *from) {
        return Err(invalid("Page cursors must be non-negative and must not move back"));
    }
    if page.from.is_none() && !page.full {
        return Err(invalid("An incremental page needs the cursor that it continues from"));
    }
    let kind = Value::from(page.kind.as_str());
    transaction(database, || {
        let row = run(database, "SELECT version, definition, cursor_seq, cursor_entity, full, error FROM _tables WHERE type = ?", &[kind.clone()])?
            .into_iter()
            .next()
            .ok_or_else(|| missing_table(&page.kind))?;
        let mut state = table_state(&[row[0].clone(), row[2].clone(), row[3].clone(), row[4].clone(), row[5].clone()]);
        if let Some(error) = &state.error {
            return Err(EngineError::new("table-paused", format!("Pulls of {} are paused: {error}", page.kind)));
        }
        let epoch = stored_epoch(database)?;
        if epoch.as_deref() != Some(page.epoch.as_str()) {
            if epoch.is_some() {
                reset_epoch(database)?;
                state.cursor = None;
                state.full = true;
            }
            run(
                database,
                "INSERT INTO _sync (key, value) VALUES ('epoch', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                &[Value::from(page.epoch.as_str())],
            )?;
        }

        let table = data_table(&page.kind);
        if page.full && page.from.is_none() {
            execute(database, &format!("UPDATE {table} SET _mark = 0;"))?;
        } else if page.from != state.cursor || page.full != state.full {
            return Err(EngineError::new("stale-cursor", "The page does not continue from the stored cursor"));
        }

        let columns = columns_of(&parse_definition(&row[1])?)?;
        let mark = format!("UPDATE {table} SET _mark = 1 WHERE id = ?");
        for change in &page.changes {
            // A row with a higher sequence stays, but the full pull has still seen it.
            if page.full {
                run(database, &mark, &[Value::from(change.id)])?;
            }
            store_change(database, &page.kind, &columns, change)?;
        }
        if page.full && !page.more {
            execute(database, &format!("DELETE FROM {table} WHERE _mark = 0;"))?;
        }
        run(
            database,
            &format!("DELETE FROM {table} WHERE _removed = 1 AND (_seq, id) <= (?, ?)"),
            &[Value::from(page.cursor[0]), Value::from(page.cursor[1])],
        )?;
        let full = page.full && page.more;
        run(
            database,
            "UPDATE _tables SET cursor_seq = ?, cursor_entity = ?, full = ? WHERE type = ?",
            &[Value::from(page.cursor[0]), Value::from(page.cursor[1]), Value::from(full as i64), kind.clone()],
        )?;
        Ok(TableState { version: state.version, cursor: Some(page.cursor), full, error: None })
    })
}

/// Writes a server change to the server copy of a row. A row with a higher sequence stays.
pub(crate) fn store_change(database: &Connection, kind: &str, columns: &[Column], change: &Change) -> Result<(), EngineError> {
    if change.seq < 0 {
        return Err(invalid(format!("Change {} has a negative sequence", change.id)));
    }
    let table = data_table(kind);
    let names = column_names(columns);
    match (&change.record, change.removed) {
        (None, true) => {
            let set = names.iter().map(|name| format!("{name} = NULL")).collect::<Vec<_>>().join(", ");
            run(
                database,
                &format!(
                    "INSERT INTO {table} (id, _seq, _removed, _mark) VALUES (?, ?, 1, 1) ON CONFLICT(id) DO UPDATE SET {set}, \
                     _seq = excluded._seq, _removed = 1, _mark = 1 WHERE excluded._seq >= {table}._seq"
                ),
                &[Value::from(change.id), Value::from(change.seq)],
            )?;
        }
        (Some(record), false) => {
            let mut params = record_params(change.id, record, columns, false)?;
            params.push(Value::from(change.seq));
            let set = names.iter().map(|name| format!("{name} = excluded.{name}")).collect::<Vec<_>>().join(", ");
            run(
                database,
                &format!(
                    "INSERT INTO {table} (id, {list}, _seq, _removed, _mark) VALUES (?{holes}, ?, 0, 1) \
                     ON CONFLICT(id) DO UPDATE SET {set}, _seq = excluded._seq, _removed = 0, _mark = 1 \
                     WHERE excluded._seq >= {table}._seq",
                    list = names.join(", "),
                    holes = ", ?".repeat(names.len()),
                ),
                &params,
            )?;
        }
        _ => return Err(invalid(format!("Change {} needs either a record or removed: true", change.id))),
    }
    Ok(())
}

/// Writes the local version of a row. `None` hides the row. `lenient` stores null for values that no longer
/// fit the definition, so that a rebuild cannot fail on a queued operation.
pub(crate) fn store_local_row(
    database: &Connection,
    kind: &str,
    columns: &[Column],
    id: i64,
    record: Option<&Map<String, Value>>,
    lenient: bool,
) -> Result<(), EngineError> {
    let table = overlay_table(kind);
    match record {
        None => run(database, &format!("INSERT OR REPLACE INTO {table} (id, _removed) VALUES (?, 1)"), &[Value::from(id)])?,
        Some(record) => {
            let names = column_names(columns);
            run(
                database,
                &format!(
                    "INSERT OR REPLACE INTO {table} (id, {}, _removed) VALUES (?{}, 0)",
                    names.join(", "),
                    ", ?".repeat(names.len())
                ),
                &record_params(id, record, columns, lenient)?,
            )?
        }
    };
    Ok(())
}

fn column_names(columns: &[Column]) -> Vec<String> {
    SYSTEM_COLUMNS
        .iter()
        .map(|name| name.to_string())
        .chain(columns.iter().map(|column| field_column(&column.name)))
        .collect()
}

/// Sequences from two epochs cannot be compared, so every table starts a full pull.
fn reset_epoch(database: &Connection) -> Result<(), EngineError> {
    for row in run(database, "SELECT type FROM _tables", &[])? {
        let table = data_table(row[0].as_str().unwrap_or_default());
        execute(database, &format!("DELETE FROM {table} WHERE _removed = 1; UPDATE {table} SET _seq = 0;"))?;
    }
    run(database, "UPDATE _tables SET cursor_seq = NULL, cursor_entity = NULL, full = 1", &[])?;
    Ok(())
}

fn create_table(database: &Connection, kind: &str, columns: &[Column]) -> Result<(), EngineError> {
    let fields: String = columns.iter().map(|column| format!(", {} {}", field_column(&column.name), column.sql)).collect();
    execute(
        database,
        &format!(
            "CREATE TABLE {} (id INTEGER PRIMARY KEY, user INTEGER, created TEXT, updated TEXT, revision INTEGER, \
             shared INTEGER, can_write INTEGER, can_share INTEGER, can_delete INTEGER, personal_revision INTEGER{fields}, \
             _seq INTEGER NOT NULL, _removed INTEGER NOT NULL DEFAULT 0, _mark INTEGER NOT NULL DEFAULT 0);",
            data_table(kind)
        ),
    )?;
    create_overlay(database, kind, columns)?;
    create_view(database, kind, columns)
}

/// The local versions of rows with queued operations. Always empty after this call.
fn create_overlay(database: &Connection, kind: &str, columns: &[Column]) -> Result<(), EngineError> {
    let fields: String = columns.iter().map(|column| format!(", {} {}", field_column(&column.name), column.sql)).collect();
    execute(
        database,
        &format!(
            "DROP TABLE IF EXISTS {table}; CREATE TABLE {table} (id INTEGER PRIMARY KEY, user INTEGER, created TEXT, \
             updated TEXT, revision INTEGER, shared INTEGER, can_write INTEGER, can_share INTEGER, can_delete INTEGER, \
             personal_revision INTEGER{fields}, _removed INTEGER NOT NULL DEFAULT 0);",
            table = overlay_table(kind)
        ),
    )
}

/// Reads use the view: logical names, the read API rights, and no tombstones. A local version replaces the
/// server copy and has `_pending` 1; no field name can start with `_`.
fn create_view(database: &Connection, kind: &str, columns: &[Column]) -> Result<(), EngineError> {
    let fields: String = columns.iter().map(|column| format!(", {} AS {}", field_column(&column.name), quote(&column.name))).collect();
    let select = format!(
        "SELECT id, user, created, updated, revision{fields}, shared, can_write AS \"canWrite\", \
         can_share AS \"canShare\", can_delete AS \"canDelete\", personal_revision AS \"personalRevision\""
    );
    execute(
        database,
        &format!(
            "DROP VIEW IF EXISTS {view}; CREATE VIEW {view} AS \
             {select}, 0 AS _pending FROM {table} WHERE _removed = 0 AND id NOT IN (SELECT id FROM {overlay}) \
             UNION ALL {select}, 1 AS _pending FROM {overlay} WHERE _removed = 0;",
            view = quote(kind),
            table = data_table(kind),
            overlay = overlay_table(kind),
        ),
    )
}

fn columns(definition: &TableDefinition) -> Result<Vec<Column>, EngineError> {
    check_name("table", &definition.kind)?;
    if definition.version.is_empty() {
        return Err(invalid("Table version is required"));
    }
    if !definition.offline.is_null() && !definition.offline.is_object() {
        return Err(invalid("offline must be an object"));
    }
    for (name, field) in &definition.fields {
        check_name("field", name)?;
        if RESERVED_FIELDS.contains(&name.as_str()) {
            return Err(invalid(format!("Reserved field name: {name}")));
        }
        column_type(&field.kind).ok_or_else(|| invalid(format!("Unknown type of field {name}: {}", field.kind)))?;
    }
    columns_of(definition)
}

/// The stored fields: `offline.fields`, or every field that is not server-only.
pub(crate) fn columns_of(definition: &TableDefinition) -> Result<Vec<Column>, EngineError> {
    let mut names: Vec<&str> = match definition.offline.get("fields") {
        None | Some(Value::Null) => definition
            .fields
            .iter()
            .filter(|(_, field)| !field.server_only)
            .map(|(name, _)| name.as_str())
            .collect(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|name| name.as_str().ok_or_else(|| invalid("offline.fields must list field names")))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("offline.fields must list field names")),
    };
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let field = definition
                .fields
                .get(name)
                .filter(|field| !field.server_only)
                .ok_or_else(|| invalid(format!("offline.fields names an unknown or server-only field: {name}")))?;
            let sql = column_type(&field.kind).ok_or_else(|| invalid(format!("Unknown type of field {name}: {}", field.kind)))?;
            Ok(Column { name: name.to_string(), kind: field.kind.clone(), sql })
        })
        .collect()
}

/// Stores values as the server does, so the same compiled queries run on both.
fn column_type(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "string" | "date" | "object" | "refs" | "list" => "TEXT",
        "number" | "boolean" | "ref" => "INTEGER",
        "real" => "REAL",
        _ => return None,
    })
}

/// The `id`, system, and field values of a record, in column order.
fn record_params(id: i64, record: &Map<String, Value>, columns: &[Column], lenient: bool) -> Result<Vec<Value>, EngineError> {
    if record.get("id").is_some_and(|value| value.as_i64() != Some(id)) {
        return Err(invalid(format!("Change {id} has a record with another id")));
    }
    let wrong = |name: &str| invalid(format!("Invalid value for {name} in record {id}"));
    let integer = |name: &str| match record.get(name) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(value) if value.is_i64() => Ok(value.clone()),
        _ => Err(wrong(name)),
    };
    let text = |name: &str| match record.get(name) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(value @ Value::String(_)) => Ok(value.clone()),
        _ => Err(wrong(name)),
    };
    let flag = |name: &str| match record.get(name) {
        None | Some(Value::Null) => Ok(Value::from(0)),
        Some(Value::Bool(flag)) => Ok(Value::from(*flag as i64)),
        _ => Err(wrong(name)),
    };
    let keep = |value: Result<Value, EngineError>| if lenient { Ok(value.unwrap_or(Value::Null)) } else { value };
    let mut params = vec![
        Value::from(id),
        keep(integer("user"))?,
        keep(text("created"))?,
        keep(text("updated"))?,
        keep(integer("revision"))?,
        keep(flag("shared"))?,
        keep(flag("canWrite"))?,
        keep(flag("canShare"))?,
        keep(flag("canDelete"))?,
        keep(integer("personalRevision"))?,
    ];
    for column in columns {
        let value = record.get(&column.name).unwrap_or(&Value::Null);
        let stored = match (column.kind.as_str(), value) {
            (_, Value::Null) => Some(Value::Null),
            ("string" | "date", Value::String(_)) | ("number" | "real", Value::Number(_)) => Some(value.clone()),
            ("ref", Value::Number(number)) if number.is_i64() => Some(value.clone()),
            ("boolean", Value::Bool(flag)) => Some(Value::from(*flag as i64)),
            ("object" | "refs" | "list", _) => Some(Value::from(value.to_string())),
            _ => None,
        };
        params.push(keep(stored.ok_or_else(|| wrong(&column.name)))?);
    }
    Ok(params)
}

pub(crate) fn table_state(row: &[Value]) -> TableState {
    TableState {
        version: row[0].as_str().unwrap_or_default().to_string(),
        cursor: row[1].as_i64().zip(row[2].as_i64()).map(|(seq, entity)| [seq, entity]),
        full: row[3].as_i64() == Some(1),
        error: row[4].as_str().map(str::to_string),
    }
}

pub(crate) fn stored_epoch(database: &Connection) -> Result<Option<String>, EngineError> {
    Ok(run(database, "SELECT value FROM _sync WHERE key = 'epoch'", &[])?
        .first()
        .and_then(|row| row[0].as_str().map(str::to_string)))
}

pub(crate) fn parse_definition(value: &Value) -> Result<TableDefinition, EngineError> {
    serde_json::from_str(value.as_str().unwrap_or_default()).map_err(|error| EngineError::new("sqlite", error.to_string()))
}

pub(crate) fn transaction<T>(database: &Connection, action: impl FnOnce() -> Result<T, EngineError>) -> Result<T, EngineError> {
    execute(database, "BEGIN IMMEDIATE;")?;
    let result = action().and_then(|value| execute(database, "COMMIT;").map(|_| value));
    if result.is_err() {
        let _ = database.execute_batch("ROLLBACK;");
    }
    result
}

pub(crate) fn run(database: &Connection, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, EngineError> {
    database.select(sql, params).map(|rows| rows.rows).map_err(sqlite_error)
}

pub(crate) fn execute(database: &Connection, sql: &str) -> Result<(), EngineError> {
    database.execute_batch(sql).map_err(sqlite_error)
}

/// Table and field names become SQL identifiers, so they are limited to ASCII letters, digits, and `_`.
fn check_name(what: &str, name: &str) -> Result<(), EngineError> {
    let mut chars = name.chars();
    let valid = name.len() <= 64
        && chars.next().is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|char| char.is_ascii_alphanumeric() || char == '_');
    if valid {
        Ok(())
    } else {
        Err(invalid(format!("Invalid {what} name: {name}")))
    }
}

fn quote(name: &str) -> String {
    format!("\"{name}\"")
}

/// Internal names start with `_`, which a checked table name cannot.
fn data_table(kind: &str) -> String {
    quote(&format!("_t_{kind}"))
}

fn overlay_table(kind: &str) -> String {
    quote(&format!("_l_{kind}"))
}

pub(crate) fn overlay_delete(database: &Connection, kind: &str, id: i64) -> Result<(), EngineError> {
    run(database, &format!("DELETE FROM {} WHERE id = ?", overlay_table(kind)), &[Value::from(id)]).map(|_| ())
}

fn field_column(field: &str) -> String {
    quote(&format!("f_{field}"))
}

pub(crate) fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::new("invalid-argument", message)
}

pub(crate) fn missing_table(kind: &str) -> EngineError {
    EngineError::new("missing-table", format!("The table {kind} is not defined"))
}
