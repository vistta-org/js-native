//! Synchronized tables in the partition database. Callers send structured input; only this module builds their SQL.

use crate::{
    engine::{sqlite_error, EngineError},
    sqlite::Connection,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The tables of schema version 2.
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS _sync (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS _tables (type TEXT PRIMARY KEY, version TEXT NOT NULL, definition TEXT NOT NULL,
  cursor_seq INTEGER, cursor_entity INTEGER, full INTEGER NOT NULL, error TEXT);";

const SYSTEM_COLUMNS: [&str; 8] = ["user", "created", "updated", "revision", "shared", "can_write", "can_share", "can_delete"];
const RESERVED_FIELDS: [&str; 9] = ["id", "user", "created", "updated", "revision", "shared", "canWrite", "canShare", "canDelete"];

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

struct Column {
    name: String,
    kind: String,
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
        Ok(change)
    })
}

pub fn drop_table(database: &Connection, kind: &str) -> Result<bool, EngineError> {
    check_name("table", kind)?;
    transaction(database, || {
        let existed = !run(database, "DELETE FROM _tables WHERE type = ? RETURNING type", &[Value::from(kind)])?.is_empty();
        execute(database, &format!("DROP VIEW IF EXISTS {}; DROP TABLE IF EXISTS {};", quote(kind), data_table(kind)))?;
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

        let definition = parse_definition(&row[1])?;
        let columns = columns_of(&definition)?;
        let names: Vec<String> = SYSTEM_COLUMNS
            .iter()
            .map(|name| name.to_string())
            .chain(columns.iter().map(|column| field_column(&column.name)))
            .collect();
        let upsert = format!(
            "INSERT INTO {table} (id, {list}, _seq, _removed, _mark) VALUES (?{holes}, ?, 0, 1) ON CONFLICT(id) DO UPDATE SET {set}, \
             _seq = excluded._seq, _removed = 0, _mark = 1 WHERE excluded._seq >= {table}._seq",
            list = names.join(", "),
            holes = ", ?".repeat(names.len()),
            set = names.iter().map(|name| format!("{name} = excluded.{name}")).collect::<Vec<_>>().join(", "),
        );
        let remove = format!(
            "INSERT INTO {table} (id, _seq, _removed, _mark) VALUES (?, ?, 1, 1) ON CONFLICT(id) DO UPDATE SET {set}, \
             _seq = excluded._seq, _removed = 1, _mark = 1 WHERE excluded._seq >= {table}._seq",
            set = names.iter().map(|name| format!("{name} = NULL")).collect::<Vec<_>>().join(", "),
        );
        let mark = format!("UPDATE {table} SET _mark = 1 WHERE id = ?");
        for change in &page.changes {
            if change.seq < 0 {
                return Err(invalid(format!("Change {} has a negative sequence", change.id)));
            }
            // A row with a higher sequence stays, but the full pull has still seen it.
            if page.full {
                run(database, &mark, &[Value::from(change.id)])?;
            }
            match (&change.record, change.removed) {
                (None, true) => run(database, &remove, &[Value::from(change.id), Value::from(change.seq)])?,
                (Some(record), false) => run(database, &upsert, &record_params(change, record, &columns)?)?,
                _ => return Err(invalid(format!("Change {} needs either a record or removed: true", change.id))),
            };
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
             shared INTEGER, can_write INTEGER, can_share INTEGER, can_delete INTEGER{fields}, \
             _seq INTEGER NOT NULL, _removed INTEGER NOT NULL DEFAULT 0, _mark INTEGER NOT NULL DEFAULT 0);",
            data_table(kind)
        ),
    )?;
    create_view(database, kind, columns)
}

/// Reads use the view: logical names, the read API rights, and no tombstones.
fn create_view(database: &Connection, kind: &str, columns: &[Column]) -> Result<(), EngineError> {
    let fields: String = columns.iter().map(|column| format!(", {} AS {}", field_column(&column.name), quote(&column.name))).collect();
    execute(
        database,
        &format!(
            "DROP VIEW IF EXISTS {view}; CREATE VIEW {view} AS SELECT id, user, created, updated, revision{fields}, shared, \
             can_write AS \"canWrite\", can_share AS \"canShare\", can_delete AS \"canDelete\" FROM {table} WHERE _removed = 0;",
            view = quote(kind),
            table = data_table(kind),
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
fn columns_of(definition: &TableDefinition) -> Result<Vec<Column>, EngineError> {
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
        "string" | "date" | "object" | "refs" => "TEXT",
        "number" | "boolean" | "ref" => "INTEGER",
        "real" => "REAL",
        _ => return None,
    })
}

fn record_params(change: &Change, record: &Map<String, Value>, columns: &[Column]) -> Result<Vec<Value>, EngineError> {
    if record.get("id").is_some_and(|id| id.as_i64() != Some(change.id)) {
        return Err(invalid(format!("Change {} has a record with another id", change.id)));
    }
    let wrong = |name: &str| invalid(format!("Invalid value for {name} in record {}", change.id));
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
    let mut params = vec![
        Value::from(change.id),
        integer("user")?,
        text("created")?,
        text("updated")?,
        integer("revision")?,
        flag("shared")?,
        flag("canWrite")?,
        flag("canShare")?,
        flag("canDelete")?,
    ];
    for column in columns {
        let value = record.get(&column.name).unwrap_or(&Value::Null);
        let stored = match (column.kind.as_str(), value) {
            (_, Value::Null) => Some(Value::Null),
            ("string" | "date", Value::String(_)) | ("number" | "real", Value::Number(_)) => Some(value.clone()),
            ("ref", Value::Number(number)) if number.is_i64() => Some(value.clone()),
            ("boolean", Value::Bool(flag)) => Some(Value::from(*flag as i64)),
            ("object" | "refs", _) => Some(Value::from(value.to_string())),
            _ => None,
        };
        params.push(stored.ok_or_else(|| wrong(&column.name))?);
    }
    params.push(Value::from(change.seq));
    Ok(params)
}

fn table_state(row: &[Value]) -> TableState {
    TableState {
        version: row[0].as_str().unwrap_or_default().to_string(),
        cursor: row[1].as_i64().zip(row[2].as_i64()).map(|(seq, entity)| [seq, entity]),
        full: row[3].as_i64() == Some(1),
        error: row[4].as_str().map(str::to_string),
    }
}

fn stored_epoch(database: &Connection) -> Result<Option<String>, EngineError> {
    Ok(run(database, "SELECT value FROM _sync WHERE key = 'epoch'", &[])?
        .first()
        .and_then(|row| row[0].as_str().map(str::to_string)))
}

fn parse_definition(value: &Value) -> Result<TableDefinition, EngineError> {
    serde_json::from_str(value.as_str().unwrap_or_default()).map_err(|error| EngineError::new("sqlite", error.to_string()))
}

fn transaction<T>(database: &Connection, action: impl FnOnce() -> Result<T, EngineError>) -> Result<T, EngineError> {
    execute(database, "BEGIN IMMEDIATE;")?;
    let result = action().and_then(|value| execute(database, "COMMIT;").map(|_| value));
    if result.is_err() {
        let _ = database.execute_batch("ROLLBACK;");
    }
    result
}

fn run(database: &Connection, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, EngineError> {
    database.select(sql, params).map(|rows| rows.rows).map_err(sqlite_error)
}

fn execute(database: &Connection, sql: &str) -> Result<(), EngineError> {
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

fn field_column(field: &str) -> String {
    quote(&format!("f_{field}"))
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::new("invalid-argument", message)
}

fn missing_table(kind: &str) -> EngineError {
    EngineError::new("missing-table", format!("The table {kind} is not defined"))
}
