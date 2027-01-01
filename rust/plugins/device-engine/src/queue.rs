//! The offline operation queue (docs: Storage SDK, Writes). The local version of a row is the last effect that a
//! queued operation has on it; the server copy stays in the data table.

use crate::{
    engine::EngineError,
    keys,
    sqlite::Connection,
    sync::{self, invalid, run, transaction, Change, TableDefinition},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashSet};

const OUTCOMES: [&str; 6] = ["applied", "conflict", "forbidden", "not-found", "invalid", "schema"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub operation_id: String,
    pub table: String,
    pub action: String,
    pub id: i64,
    #[serde(default)]
    pub revision: Option<i64>,
    /// The definition version of the table when the operation was made.
    pub version: String,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub workspace: Value,
}

/// What an operation does to one row on the device: a whole record, or a removal.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Effect {
    pub table: String,
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

#[derive(Debug, Deserialize)]
pub struct Enqueue {
    pub operation: Operation,
    #[serde(default)]
    pub effects: Vec<Effect>,
}

/// The server's answer to one operation.
#[derive(Debug, Deserialize, Serialize)]
pub struct Outcome {
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub operation_id: String,
    /// `queued`, `waiting`, or `paused`.
    pub state: &'static str,
    pub operation: Operation,
    pub effects: Vec<Effect>,
    pub outcome: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct Replaced {
    pub table: String,
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Serialize)]
pub struct Settled {
    /// The paused entry; null after `applied`.
    pub entry: Option<Entry>,
    pub replaced: Option<Replaced>,
}

#[derive(Debug, Serialize)]
pub struct Resolved {
    pub entry: Option<Entry>,
    pub discarded: Vec<String>,
    pub paused: Vec<String>,
}

type Rows = BTreeSet<(String, i64)>;

pub fn enqueue(database: &Connection, request: &Enqueue) -> Result<Entry, EngineError> {
    let mut operation = request.operation.clone();
    let mut effects = request.effects.clone();
    let id = operation.operation_id.clone();
    if id.is_empty() || id.len() > 128 {
        return Err(invalid("operationId must have 1 to 128 characters"));
    }
    if operation.action.is_empty() || operation.version.is_empty() {
        return Err(invalid("An operation needs an action and a version"));
    }
    transaction(database, || {
        if let Some(entry) = find(database, &id)? {
            return Ok(entry);
        }
        definition(database, &operation.table)?;
        for effect in &effects {
            definition(database, &effect.table)?;
            if effect.record.is_some() == effect.removed {
                return Err(invalid(format!("Effect on {} needs either a record or removed: true", effect.id)));
            }
        }
        if operation.action == "insert" {
            let used = run(database, "SELECT 1 FROM _ids WHERE temporary = ?", &[Value::from(operation.id)])?;
            let queued = run(
                database,
                "SELECT 1 FROM _queue WHERE operation ->> 'action' = 'insert' AND operation ->> 'id' = ?",
                &[Value::from(operation.id)],
            )?;
            if operation.id >= 0 {
                return Err(invalid("An insert needs a negative temporary id"));
            }
            if !used.is_empty() || !queued.is_empty() {
                return Err(EngineError::new("temporary-id-in-use", format!("Temporary id {} was used before", operation.id)));
            }
        }
        // The insert of a temporary ID can have settled after the caller read it.
        for temporary in temporaries(database, &operation, &effects)? {
            let known = run(database, "SELECT type, id FROM _ids WHERE temporary = ?", &[Value::from(temporary)])?;
            if let Some(row) = known.first() {
                let replaced = Replaced {
                    table: row[0].as_str().unwrap_or_default().to_string(),
                    from: temporary,
                    to: row[1].as_i64().unwrap_or_default(),
                };
                replace(database, &mut operation, &mut effects, &replaced)?;
            }
        }
        run(
            database,
            "INSERT INTO _queue (operation_id, operation, effects) VALUES (?, ?, ?)",
            &[Value::from(id.as_str()), text(&operation)?, text(&effects)?],
        )?;
        for effect in &effects {
            restore_row(database, &effect.table, effect.id, false)?;
        }
        required(database, &id)
    })
}

/// Entries in replay order.
pub fn operations(database: &Connection, state: Option<&str>, limit: Option<usize>) -> Result<Vec<Entry>, EngineError> {
    if state.is_some_and(|state| !["queued", "waiting", "paused"].contains(&state)) {
        return Err(invalid("state must be queued, waiting, or paused"));
    }
    let mut entries = load(database)?;
    entries.retain(|entry| state.map_or(true, |state| entry.state == state));
    entries.truncate(limit.unwrap_or(usize::MAX));
    Ok(entries)
}

pub fn settle(database: &Connection, operation_id: &str, outcome: &Outcome) -> Result<Settled, EngineError> {
    if !OUTCOMES.contains(&outcome.outcome.as_str()) {
        return Err(invalid(format!("Unknown outcome: {}", outcome.outcome)));
    }
    if outcome.other.get("operationId").is_some_and(|id| id.as_str() != Some(operation_id)) {
        return Err(invalid("The outcome belongs to another operation"));
    }
    transaction(database, || {
        let entry = required(database, operation_id)?;
        if outcome.outcome != "applied" {
            run(
                database,
                "UPDATE _queue SET paused = 1, outcome = ? WHERE operation_id = ?",
                &[text(outcome)?, Value::from(operation_id)],
            )?;
            return Ok(Settled { entry: Some(required(database, operation_id)?), replaced: None });
        }

        let operation = &entry.operation;
        let record_number = |name: &str| outcome.record.as_ref().and_then(|record| record.get(name)).and_then(Value::as_i64);
        let mut row = operation.id;
        let mut replaced = None;
        if operation.action == "insert" {
            let new = record_number("id")
                .or_else(|| outcome.other.get("id").and_then(Value::as_i64))
                .filter(|id| *id >= 0)
                .ok_or_else(|| invalid("An applied insert needs the id of its record"))?;
            replaced = Some(Replaced { table: operation.table.clone(), from: operation.id, to: new });
            row = new;
        }
        store_applied(database, &operation.table, row, operation.action == "delete", outcome)?;
        run(database, "DELETE FROM _queue WHERE operation_id = ?", &[Value::from(operation_id)])?;
        let mut rows: Rows = entry.effects.iter().map(|effect| (effect.table.clone(), effect.id)).collect();

        if let Some(replaced) = &replaced {
            run(
                database,
                "INSERT OR REPLACE INTO _ids (temporary, type, id) VALUES (?, ?, ?)",
                &[Value::from(replaced.from), Value::from(replaced.table.as_str()), Value::from(replaced.to)],
            )?;
            for mut other in load(database)? {
                if replace(database, &mut other.operation, &mut other.effects, replaced)? {
                    save(database, &other.operation_id, &other.operation, &other.effects)?;
                    rows.extend(other.effects.iter().map(|effect| (effect.table.clone(), effect.id)));
                }
            }
            rows.insert((replaced.table.clone(), replaced.to));
        }

        // Later operations on the row were made on the same server revision, which this operation has now moved.
        let personal = operation.action == "personal";
        if let Some(revision) = record_number(if personal { "personalRevision" } else { "revision" }) {
            let base = (operation.action != "insert").then_some(operation.revision);
            rows.extend(rebase(database, &operation.table, row, personal, base, revision)?);
        }
        for (table, id) in &rows {
            restore_row(database, table, *id, true)?;
        }
        Ok(Settled { entry: None, replaced })
    })
}

/// `discard` drops the operation. `retry` queues a paused operation again under a new operation ID, because the
/// server keeps the outcome of the old one.
pub fn resolve(
    database: &Connection,
    operation_id: &str,
    action: &str,
    revision: Option<i64>,
) -> Result<Resolved, EngineError> {
    transaction(database, || {
        let entry = required(database, operation_id)?;
        let operation = &entry.operation;
        match action {
            "discard" => discard(database, &entry),
            "retry" => {
                if entry.state != "paused" {
                    return Err(EngineError::new("not-paused", "Only a paused operation can be retried"));
                }
                let new = new_operation_id()?;
                let mut operation = operation.clone();
                let mut effects = entry.effects.clone();
                operation.operation_id = new.clone();
                let mut rows = Rows::new();
                if let Some(revision) = revision {
                    let personal = operation.action == "personal";
                    let base = Some(operation.revision);
                    operation.revision = Some(revision);
                    for effect in effects.iter_mut().filter(|effect| effect.table == operation.table && effect.id == operation.id) {
                        if let Some(record) = &mut effect.record {
                            record.insert(revision_field(personal).into(), Value::from(revision));
                        }
                    }
                    rows.extend(effects.iter().map(|effect| (effect.table.clone(), effect.id)));
                    run(
                        database,
                        "UPDATE _queue SET operation_id = ?, paused = 0, outcome = NULL WHERE operation_id = ?",
                        &[Value::from(new.as_str()), Value::from(operation_id)],
                    )?;
                    save(database, &new, &operation, &effects)?;
                    rows.extend(rebase(database, &operation.table, operation.id, personal, base, revision)?);
                } else {
                    run(
                        database,
                        "UPDATE _queue SET operation_id = ?, operation = ?, paused = 0, outcome = NULL WHERE operation_id = ?",
                        &[Value::from(new.as_str()), text(&operation)?, Value::from(operation_id)],
                    )?;
                }
                for (table, id) in &rows {
                    restore_row(database, table, *id, true)?;
                }
                Ok(Resolved { entry: Some(required(database, &new)?), discarded: Vec::new(), paused: Vec::new() })
            }
            _ => Err(invalid("The resolution must be discard or retry")),
        }
    })
}

/// Discarding an insert also discards the other operations on its row, and pauses those that reference it.
fn discard(database: &Connection, entry: &Entry) -> Result<Resolved, EngineError> {
    let mut result = Resolved { entry: None, discarded: Vec::new(), paused: Vec::new() };
    let insert = (entry.operation.action == "insert").then_some((&entry.operation.table, entry.operation.id));
    let mut rows = Rows::new();
    for other in load(database)? {
        let same_row = insert.is_some_and(|(table, id)| *table == other.operation.table && id == other.operation.id);
        if other.operation_id == entry.operation_id || same_row {
            run(database, "DELETE FROM _queue WHERE operation_id = ?", &[Value::from(other.operation_id.as_str())])?;
            rows.extend(other.effects.iter().map(|effect| (effect.table.clone(), effect.id)));
            result.discarded.push(other.operation_id);
        } else if let Some((_, id)) = insert {
            if temporaries(database, &other.operation, &other.effects)?.contains(&id) {
                run(
                    database,
                    "UPDATE _queue SET paused = 1, outcome = ? WHERE operation_id = ?",
                    &[Value::from(r#"{"outcome":"not-found"}"#), Value::from(other.operation_id.as_str())],
                )?;
                result.paused.push(other.operation_id);
            }
        }
    }
    for (table, id) in &rows {
        restore_row(database, table, *id, true)?;
    }
    Ok(result)
}

/// Stores the server's answer in the server copy, by the sequence rule of a page.
fn store_applied(database: &Connection, table: &str, id: i64, delete: bool, outcome: &Outcome) -> Result<(), EngineError> {
    let removed = outcome.removed || delete;
    if !removed && outcome.record.is_none() {
        return Ok(());
    }
    let seq = outcome.seq.ok_or_else(|| invalid("An applied outcome needs the entry sequence"))?;
    // Sequences of another epoch cannot be compared; the full pull of that epoch brings the row.
    if outcome.epoch.is_some() && sync::stored_epoch(database)?.is_some_and(|epoch| Some(epoch) != outcome.epoch) {
        return Ok(());
    }
    let row = run(
        database,
        "SELECT version, cursor_seq, cursor_entity, full, error, definition FROM _tables WHERE type = ?",
        &[Value::from(table)],
    )?
    .into_iter()
    .next()
    .ok_or_else(|| sync::missing_table(table))?;
    let state = sync::table_state(&row[..5]);
    // A cursor past this entry already delivered it or a newer state, possibly a removal that left no row.
    if !state.full && state.cursor.is_some_and(|cursor| [seq, id] <= cursor) {
        return Ok(());
    }
    let columns = sync::columns_of(&sync::parse_definition(&row[5])?)?;
    let record = if removed { None } else { outcome.record.clone() };
    sync::store_change(database, table, &columns, &Change { id, seq, record, removed })
}

fn revision_field(personal: bool) -> &'static str {
    if personal {
        "personalRevision"
    } else {
        "revision"
    }
}

/// Moves the revision of queued operations on a row, and in every local version of the row that has the old one.
/// `base` limits it to operations made on that revision.
fn rebase(
    database: &Connection,
    table: &str,
    id: i64,
    personal: bool,
    base: Option<Option<i64>>,
    revision: i64,
) -> Result<Rows, EngineError> {
    let mut rows = Rows::new();
    for mut entry in load(database)? {
        let operation = &mut entry.operation;
        let own = operation.table == table
            && operation.id == id
            && (operation.action == "personal") == personal
            && base.map_or(true, |base| operation.revision == base);
        if own {
            operation.revision = Some(revision);
        }
        let mut changed = own;
        for effect in entry.effects.iter_mut().filter(|effect| effect.table == table && effect.id == id) {
            let Some(record) = &mut effect.record else { continue };
            let field = revision_field(personal);
            if own || base.map_or(true, |base| record.get(field).and_then(Value::as_i64) == base) {
                record.insert(field.into(), Value::from(revision));
                rows.insert((table.to_string(), id));
                changed = true;
            }
        }
        if changed {
            save(database, &entry.operation_id, &entry.operation, &entry.effects)?;
        }
    }
    Ok(rows)
}

/// Rebuilds the local version of one row from the queue. `lenient` is for effects that were stored earlier.
fn restore_row(database: &Connection, table: &str, id: i64, lenient: bool) -> Result<(), EngineError> {
    let columns = sync::columns_of(&definition(database, table)?)?;
    sync::overlay_delete(database, table, id)?;
    let last = run(
        database,
        "SELECT e.value FROM _queue q, json_each(q.effects) e WHERE e.value ->> 'table' = ? AND e.value ->> 'id' = ? \
         ORDER BY q.seq DESC, e.key DESC LIMIT 1",
        &[Value::from(table), Value::from(id)],
    )?;
    let Some(row) = last.first() else { return Ok(()) };
    let effect: Effect = parse(&row[0])?;
    sync::store_local_row(database, table, &columns, id, effect.record.as_ref(), lenient)
}

/// Restores every local version of a table after its local table was created again.
pub(crate) fn restore_local_rows(database: &Connection, table: &str) -> Result<(), EngineError> {
    let ids = run(
        database,
        "SELECT DISTINCT e.value ->> 'id' FROM _queue q, json_each(q.effects) e WHERE e.value ->> 'table' = ?",
        &[Value::from(table)],
    )?;
    for row in ids {
        restore_row(database, table, row[0].as_i64().unwrap_or_default(), true)?;
    }
    Ok(())
}

pub(crate) fn uses_table(database: &Connection, table: &str) -> Result<bool, EngineError> {
    Ok(!run(
        database,
        "SELECT 1 FROM _queue q WHERE q.operation ->> 'table' = ?1 \
         OR EXISTS (SELECT 1 FROM json_each(q.effects) e WHERE e.value ->> 'table' = ?1) LIMIT 1",
        &[Value::from(table)],
    )?
    .is_empty())
}

/// The values of the `ref` and `refs` fields of a record or payload of the table.
fn references<'a>(definition: &TableDefinition, values: &'a mut Map<String, Value>) -> Vec<&'a mut Value> {
    values
        .iter_mut()
        .filter_map(|(name, value)| match definition.fields.get(name)?.kind.as_str() {
            "ref" => Some(vec![value]),
            "refs" => value.as_array_mut().map(|list| list.iter_mut().collect()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// The temporary IDs that an operation uses, without the one that it creates.
fn temporaries(database: &Connection, operation: &Operation, effects: &[Effect]) -> Result<HashSet<i64>, EngineError> {
    let mut ids = HashSet::from([operation.id]);
    if let Value::Object(mut data) = operation.data.clone() {
        let definition = definition(database, &operation.table)?;
        ids.extend(references(&definition, &mut data).into_iter().filter_map(|value| value.as_i64()));
    }
    for effect in effects {
        ids.insert(effect.id);
        if let Some(mut record) = effect.record.clone() {
            let definition = definition(database, &effect.table)?;
            ids.extend(references(&definition, &mut record).into_iter().filter_map(|value| value.as_i64()));
        }
    }
    ids.retain(|id| *id < 0 && (operation.action != "insert" || *id != operation.id));
    Ok(ids)
}

/// Replaces a temporary ID. Temporary IDs are unique across tables, so every reference to it means this row.
fn replace(
    database: &Connection,
    operation: &mut Operation,
    effects: &mut [Effect],
    replaced: &Replaced,
) -> Result<bool, EngineError> {
    let Replaced { table, from, to } = replaced;
    let mut changed = false;
    let mut swap = |values: Vec<&mut Value>| {
        for value in values {
            if value.as_i64() == Some(*from) {
                *value = Value::from(*to);
                changed = true;
            }
        }
    };
    if let Value::Object(data) = &mut operation.data {
        let definition = definition(database, &operation.table)?;
        swap(references(&definition, data));
    }
    let mut moved = false;
    if operation.table == *table && operation.id == *from {
        operation.id = *to;
        moved = true;
    }
    for effect in effects.iter_mut() {
        let own = effect.table == *table && effect.id == *from;
        if own {
            effect.id = *to;
            moved = true;
        }
        if let Some(record) = &mut effect.record {
            if own && record.contains_key("id") {
                record.insert("id".into(), Value::from(*to));
            }
            let definition = definition(database, &effect.table)?;
            swap(references(&definition, record));
        }
    }
    Ok(changed || moved)
}

fn load(database: &Connection) -> Result<Vec<Entry>, EngineError> {
    let rows = run(database, "SELECT operation_id, operation, effects, paused, outcome FROM _queue ORDER BY seq", &[])?;
    let mut blocked = HashSet::new();
    rows.into_iter()
        .map(|row| {
            let operation: Operation = parse(&row[1])?;
            let effects: Vec<Effect> = parse(&row[2])?;
            let item = (operation.table.clone(), operation.id);
            let state = if row[3].as_i64() == Some(1) {
                blocked.insert(item);
                "paused"
            } else if blocked.contains(&item) || !temporaries(database, &operation, &effects)?.is_empty() {
                "waiting"
            } else {
                "queued"
            };
            Ok(Entry {
                operation_id: row[0].as_str().unwrap_or_default().to_string(),
                state,
                operation,
                effects,
                outcome: row[4].as_str().and_then(|text| serde_json::from_str(text).ok()),
            })
        })
        .collect()
}

fn find(database: &Connection, operation_id: &str) -> Result<Option<Entry>, EngineError> {
    Ok(load(database)?.into_iter().find(|entry| entry.operation_id == operation_id))
}

fn required(database: &Connection, operation_id: &str) -> Result<Entry, EngineError> {
    find(database, operation_id)?
        .ok_or_else(|| EngineError::new("missing-operation", format!("No queued operation {operation_id}")))
}

fn save(database: &Connection, operation_id: &str, operation: &Operation, effects: &[Effect]) -> Result<(), EngineError> {
    run(
        database,
        "UPDATE _queue SET operation = ?, effects = ? WHERE operation_id = ?",
        &[text(operation)?, text(&effects)?, Value::from(operation_id)],
    )
    .map(|_| ())
}

fn definition(database: &Connection, table: &str) -> Result<TableDefinition, EngineError> {
    let rows = run(database, "SELECT definition FROM _tables WHERE type = ?", &[Value::from(table)])?;
    sync::parse_definition(&rows.first().ok_or_else(|| sync::missing_table(table))?[0])
}

fn text(value: &impl Serialize) -> Result<Value, EngineError> {
    serde_json::to_string(value).map(Value::from).map_err(|error| invalid(error.to_string()))
}

fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, EngineError> {
    serde_json::from_str(value.as_str().unwrap_or_default()).map_err(|error| EngineError::new("sqlite", error.to_string()))
}

/// A random version 4 UUID.
fn new_operation_id() -> Result<String, EngineError> {
    let mut bytes = keys::random_key().map_err(|message| EngineError::new("io", message))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = keys::hex(&bytes[..16]);
    Ok(format!("{}-{}-{}-{}-{}", &text[..8], &text[8..12], &text[12..16], &text[16..20], &text[20..]))
}
