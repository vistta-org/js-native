//! The file-sync journal in the partition database. Callers send typed requests for one rule; each runs in one
//! transaction and only this module builds its SQL. Every rule holds rows of the `_journal` table by `kind`:
//! `rule`, `pending` (by operation ID), `baseline`, `scan` (the header), `entry`, `staged` (baselines of an
//! enrollment in progress), `token`, `progress`, `conflict`, and `edit` (all others by path).

use crate::{
    engine::{Engine, EngineError, Partition},
    sqlite::Connection,
    sync::{invalid, run, transaction},
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

/// The largest number of entries in one request or response.
pub const PAGE: usize = 256;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum JournalRequest {
    Rule {},
    RequireEnrollment { rule_revision: i64, recovery_epoch: i64 },
    BeginScan { generation: String, root: String },
    AppendScanPage { generation: String, entries: Vec<Map<String, Value>>, count: i64, complete: bool },
    Scan {},
    ReadScanPage { after: String, limit: usize },
    DiscardScan {},
    /// `first` starts the staged baselines of `token` over.
    StageBaselines { token: String, first: bool, baselines: Vec<Map<String, Value>> },
    /// Replaces the enrollment, baselines, pending work, and scan with the `count` staged baselines of `token`.
    Enroll { token: String, count: i64, rule_revision: i64, recovery_epoch: i64, generation: String, root: String },
    Pending { operation_id: String },
    Baseline { path: String },
    RecordIntent { operation_id: String, path: String, source_fingerprint: String },
    CommitVerifiedOutcome { operation_id: String, baseline: Map<String, Value> },
    /// The latest edit of an app-storage copy, which no scan would find.
    RecordLocalEdit { path: String, source_fingerprint: String },
    ReadLocalEdits { after: String, limit: usize },
    ReadBaselines { after: String, limit: usize },
    /// Applies outcomes that needed no side effect. Refused while an intent is pending.
    SetBaselines { remove: Vec<String>, baselines: Vec<Map<String, Value>> },
    /// `RecordIntent` that also keeps what recovery needs; `operation` holds the `sourceFingerprint`.
    RecordOperation { operation_id: String, path: String, operation: Map<String, Value> },
    /// Commits a verified upload, download, deletion, rename, or move in one transaction.
    CommitOutcome { operation_id: String, remove: Vec<String>, baselines: Vec<Map<String, Value>> },
    /// Drops an intent whose outcome is verified not to have happened, or that is planned again.
    DiscardOperation { operation_id: String },
    Progress {},
    PutProgress { progress: Map<String, Value> },
    ReadConflicts { after: String, limit: usize },
    /// `first` removes the stored conflicts.
    PutConflicts { first: bool, conflicts: Vec<Map<String, Value>> },
}

impl Engine {
    /// A locked, missing, or wiped partition fails here, so it never reads as an empty journal.
    pub fn journal(&self, partition: &Partition, rule: &str, request: JournalRequest, now: i64) -> Result<Value, EngineError> {
        required(&[("rule", rule)])?;
        let mut partitions = self.lock()?;
        self.with_open(&mut partitions, partition, now, |open| {
            let journal = Journal { database: &open.database, rule };
            match transaction(&open.database, || journal.apply(request))? {
                Reply::Value(value) => Ok(value),
                // Returned after the commit, so the stale state stays stored.
                Reply::Stale => Err(unenrolled("Sync journal enrollment is stale")),
            }
        })
    }
}

enum Reply {
    Value(Value),
    Stale,
}

struct Journal<'a> {
    database: &'a Connection,
    rule: &'a str,
}

impl Journal<'_> {
    fn apply(&self, request: JournalRequest) -> Result<Reply, EngineError> {
        use JournalRequest as Request;
        let value = match request {
            Request::Rule {} => self.get("rule", "")?,
            Request::RequireEnrollment { rule_revision, recovery_epoch } => {
                versions(rule_revision, recovery_epoch)?;
                let mut rule = self.get("rule", "")?;
                if rule.is_null() {
                    return Err(unenrolled("Sync journal enrollment is missing"));
                }
                if rule["state"] != "enrolled"
                    || rule["ruleRevision"] != rule_revision
                    || rule["recoveryEpoch"] != recovery_epoch
                {
                    rule["state"] = "enrollment-required".into();
                    self.put("rule", "", &rule)?;
                    return Ok(Reply::Stale);
                }
                rule
            }
            Request::BeginScan { generation, root } => {
                required(&[("generation", &generation), ("root", &root)])?;
                self.clear(&["scan", "entry"])?;
                self.put("scan", "", &json!({ "generation": generation, "root": root, "count": 0, "complete": false }))?;
                Value::Null
            }
            Request::AppendScanPage { generation, entries, count, complete } => {
                bounded(entries.len())?;
                if entries.is_empty() && !complete {
                    return Err(invalid("An incomplete scan page cannot be empty"));
                }
                let mut scan = self.get("scan", "")?;
                if scan["generation"].as_str() != Some(generation.as_str()) {
                    return Err(conflict("Sync scan generation does not match"));
                }
                if scan["complete"] == true {
                    return Err(conflict("Sync scan is already complete"));
                }
                if scan["count"].as_i64().map(|stored| stored + entries.len() as i64) != Some(count) {
                    return Err(conflict("Sync scan count is not contiguous"));
                }
                for entry in entries {
                    self.add("entry", entry)?;
                }
                scan["count"] = count.into();
                scan["complete"] = complete.into();
                self.put("scan", "", &scan)?;
                scan
            }
            Request::Scan {} => self.get("scan", "")?,
            Request::ReadScanPage { after, limit } => {
                if self.get("scan", "")?["complete"] != true {
                    return Err(conflict("Sync scan is incomplete"));
                }
                self.page("entry", &after, limit)?
            }
            Request::DiscardScan {} => {
                self.clear(&["scan", "entry"])?;
                Value::Null
            }
            Request::StageBaselines { token, first, baselines } => {
                required(&[("token", &token)])?;
                bounded(baselines.len())?;
                if first {
                    self.clear(&["staged", "token"])?;
                    self.put("token", "", &Value::from(token.as_str()))?;
                } else {
                    self.check_token(&token)?;
                }
                for baseline in baselines {
                    self.add("staged", baseline)?;
                }
                Value::Null
            }
            Request::Enroll { token, count, rule_revision, recovery_epoch, generation, root } => {
                versions(rule_revision, recovery_epoch)?;
                required(&[("generation", &generation), ("root", &root)])?;
                self.check_token(&token)?;
                let staged = run(
                    self.database,
                    "SELECT count(*) FROM _journal WHERE rule = ? AND kind = 'staged'",
                    &[self.rule.into()],
                )?;
                if staged[0][0].as_i64() != Some(count) {
                    return Err(conflict("Staged baselines are incomplete"));
                }
                // Local edits stay: they are the only record of changes that are not uploaded.
                self.clear(&["baseline", "pending", "scan", "entry", "token", "conflict", "progress"])?;
                run(
                    self.database,
                    "UPDATE _journal SET kind = 'baseline' WHERE rule = ? AND kind = 'staged'",
                    &[self.rule.into()],
                )?;
                self.put(
                    "rule",
                    "",
                    &json!({
                        "state": "enrolled", "ruleRevision": rule_revision, "recoveryEpoch": recovery_epoch,
                        "generation": generation, "root": root, "pendingOperationId": null
                    }),
                )?;
                Value::Null
            }
            Request::Pending { operation_id } => self.get("pending", &operation_id)?,
            Request::Baseline { path } => self.get("baseline", &path)?,
            Request::RecordIntent { operation_id, path, source_fingerprint } => {
                required(&[("operationId", &operation_id), ("path", &path), ("sourceFingerprint", &source_fingerprint)])?;
                let intent = json!({ "operationId": operation_id, "path": path, "sourceFingerprint": source_fingerprint });
                self.record(&operation_id, intent)?
            }
            Request::RecordOperation { operation_id, path, mut operation } => {
                let fingerprint = operation.get("sourceFingerprint").and_then(Value::as_str).unwrap_or_default();
                required(&[("operationId", &operation_id), ("path", &path), ("sourceFingerprint", fingerprint)])?;
                operation.insert("operationId".into(), operation_id.as_str().into());
                operation.insert("path".into(), path.into());
                self.record(&operation_id, Value::Object(operation))?
            }
            Request::CommitVerifiedOutcome { operation_id, baseline } => {
                let mut rule = self.get("rule", "")?;
                if rule["pendingOperationId"].as_str() != Some(operation_id.as_str()) {
                    return Err(conflict("Sync intent is not active"));
                }
                let path = path_of(&baseline)?.to_string();
                let intent = self.get("pending", &operation_id)?;
                if intent["path"].as_str() != Some(path.as_str()) {
                    return Err(conflict("Verified outcome does not match a pending intent"));
                }
                let baseline = checked_baseline(baseline)?;
                self.put("baseline", &path, &baseline)?;
                self.remove("pending", &operation_id)?;
                // A newer edit of the same path keeps its record.
                if self.get("edit", &path)?["sourceFingerprint"] == intent["sourceFingerprint"] {
                    self.remove("edit", &path)?;
                }
                rule["pendingOperationId"] = Value::Null;
                self.put("rule", "", &rule)?;
                baseline
            }
            Request::RecordLocalEdit { path, source_fingerprint } => {
                required(&[("path", &path), ("sourceFingerprint", &source_fingerprint)])?;
                let edit = json!({ "path": path, "sourceFingerprint": source_fingerprint });
                self.put("edit", &path, &edit)?;
                edit
            }
            Request::ReadLocalEdits { after, limit } => self.page("edit", &after, limit)?,
            Request::ReadBaselines { after, limit } => self.page("baseline", &after, limit)?,
            Request::SetBaselines { remove, baselines } => {
                bounded(remove.len())?;
                bounded(baselines.len())?;
                let rule = self.get("rule", "")?;
                if rule["state"] != "enrolled" {
                    return Err(unenrolled("Sync rule is not enrolled"));
                }
                if !rule["pendingOperationId"].is_null() {
                    return Err(conflict("Sync rule has pending work"));
                }
                self.replace(&remove, baselines)?;
                Value::Null
            }
            Request::CommitOutcome { operation_id, remove, baselines } => {
                bounded(remove.len())?;
                bounded(baselines.len())?;
                let mut rule = self.get("rule", "")?;
                if rule["pendingOperationId"].as_str() != Some(operation_id.as_str()) {
                    return Err(conflict("Sync intent is not active"));
                }
                let intent = self.get("pending", &operation_id)?;
                let mut paths = remove.clone();
                for baseline in &baselines {
                    paths.push(path_of(baseline)?.to_string());
                }
                if !paths.iter().any(|path| intent["path"].as_str() == Some(path.as_str())) {
                    return Err(conflict("Verified outcome does not match a pending intent"));
                }
                self.replace(&remove, baselines)?;
                for path in &paths {
                    if self.get("edit", path)?["sourceFingerprint"] == intent["sourceFingerprint"] {
                        self.remove("edit", path)?;
                    }
                }
                self.remove("pending", &operation_id)?;
                rule["pendingOperationId"] = Value::Null;
                self.put("rule", "", &rule)?;
                Value::Null
            }
            Request::DiscardOperation { operation_id } => {
                let mut rule = self.get("rule", "")?;
                if rule["pendingOperationId"].as_str() != Some(operation_id.as_str()) {
                    return Err(conflict("Sync intent is not active"));
                }
                self.remove("pending", &operation_id)?;
                rule["pendingOperationId"] = Value::Null;
                self.put("rule", "", &rule)?;
                Value::Null
            }
            Request::Progress {} => self.get("progress", "")?,
            Request::PutProgress { progress } => {
                self.put("progress", "", &Value::Object(progress))?;
                Value::Null
            }
            Request::ReadConflicts { after, limit } => self.page("conflict", &after, limit)?,
            Request::PutConflicts { first, conflicts } => {
                bounded(conflicts.len())?;
                if first {
                    self.clear(&["conflict"])?;
                }
                for entry in conflicts {
                    let path = path_of(&entry)?.to_string();
                    self.put("conflict", &path, &Value::Object(entry))?;
                }
                Value::Null
            }
        };
        Ok(Reply::Value(value))
    }

    /// Makes `intent` the one pending operation of an enrolled rule.
    fn record(&self, operation_id: &str, intent: Value) -> Result<Value, EngineError> {
        let mut rule = self.get("rule", "")?;
        if rule["state"] != "enrolled" {
            return Err(unenrolled("Sync rule is not enrolled"));
        }
        let active = rule["pendingOperationId"].as_str();
        if active.is_some_and(|active| active != operation_id) {
            return Err(conflict("Sync rule already has pending work"));
        }
        let existing = self.get("pending", operation_id)?;
        if !existing.is_null() {
            if active.is_none() || existing != intent {
                return Err(conflict("Operation ID belongs to another intent"));
            }
        } else if active.is_some() {
            return Err(conflict("Sync journal pending intent is missing"));
        } else {
            self.put("pending", operation_id, &intent)?;
            rule["pendingOperationId"] = operation_id.into();
            self.put("rule", "", &rule)?;
        }
        Ok(intent)
    }

    fn replace(&self, remove: &[String], baselines: Vec<Map<String, Value>>) -> Result<(), EngineError> {
        for path in remove {
            self.remove("baseline", path)?;
        }
        for baseline in baselines {
            let path = path_of(&baseline)?.to_string();
            self.put("baseline", &path, &checked_baseline(baseline)?)?;
        }
        Ok(())
    }

    /// The stored value, or null.
    fn get(&self, kind: &str, key: &str) -> Result<Value, EngineError> {
        let rows = run(
            self.database,
            "SELECT value FROM _journal WHERE rule = ? AND kind = ? AND key = ?",
            &[self.rule.into(), kind.into(), key.into()],
        )?;
        rows.first().map_or(Ok(Value::Null), |row| parse(&row[0]))
    }

    /// Values in key order after the key `after`.
    fn page(&self, kind: &str, after: &str, limit: usize) -> Result<Value, EngineError> {
        if !(1..=PAGE).contains(&limit) {
            return Err(invalid(format!("The page limit must be between 1 and {PAGE}")));
        }
        let rows = run(
            self.database,
            "SELECT value FROM _journal WHERE rule = ? AND kind = ? AND key > ? ORDER BY key LIMIT ?",
            &[self.rule.into(), kind.into(), after.into(), (limit as u64).into()],
        )?;
        rows.iter().map(|row| parse(&row[0])).collect::<Result<Vec<_>, _>>().map(Value::from)
    }

    fn put(&self, kind: &str, key: &str, value: &Value) -> Result<(), EngineError> {
        run(
            self.database,
            "INSERT OR REPLACE INTO _journal (rule, kind, key, value) VALUES (?, ?, ?, ?)",
            &[self.rule.into(), kind.into(), key.into(), value.to_string().into()],
        )
        .map(|_| ())
    }

    /// Stores an entry or baseline under its path, which must be new.
    fn add(&self, kind: &str, value: Map<String, Value>) -> Result<(), EngineError> {
        let path = path_of(&value)?.to_string();
        let value = if kind == "staged" { checked_baseline(value)? } else { Value::Object(value) };
        if !self.get(kind, &path)?.is_null() {
            return Err(invalid("Entries require distinct paths"));
        }
        self.put(kind, &path, &value)
    }

    fn remove(&self, kind: &str, key: &str) -> Result<(), EngineError> {
        run(
            self.database,
            "DELETE FROM _journal WHERE rule = ? AND kind = ? AND key = ?",
            &[self.rule.into(), kind.into(), key.into()],
        )
        .map(|_| ())
    }

    fn clear(&self, kinds: &[&str]) -> Result<(), EngineError> {
        for kind in kinds {
            run(self.database, "DELETE FROM _journal WHERE rule = ? AND kind = ?", &[self.rule.into(), (*kind).into()])?;
        }
        Ok(())
    }

    fn check_token(&self, token: &str) -> Result<(), EngineError> {
        if self.get("token", "")?.as_str() != Some(token) {
            return Err(conflict("Another enrollment replaced the staged baselines"));
        }
        Ok(())
    }
}

fn parse(value: &Value) -> Result<Value, EngineError> {
    serde_json::from_str(value.as_str().unwrap_or_default()).map_err(|error| EngineError::new("sqlite", error.to_string()))
}

fn path_of(value: &Map<String, Value>) -> Result<&str, EngineError> {
    value
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| invalid("A path is required"))
}

/// A reduced app-storage copy records its profile and source version ID together.
fn checked_baseline(baseline: Map<String, Value>) -> Result<Value, EngineError> {
    let fields = [baseline.get("profile"), baseline.get("sourceVersionId")];
    let text = |value: &Option<&Value>| value.and_then(Value::as_str).is_some_and(|text| !text.is_empty());
    if fields.iter().any(Option::is_some) && !fields.iter().all(text) {
        return Err(invalid("A reduced copy requires a profile and a source version ID"));
    }
    Ok(Value::Object(baseline))
}

fn required(fields: &[(&str, &str)]) -> Result<(), EngineError> {
    match fields.iter().find(|(_, value)| value.is_empty()) {
        Some((name, _)) => Err(invalid(format!("The journal {name} is required"))),
        None => Ok(()),
    }
}

fn versions(rule_revision: i64, recovery_epoch: i64) -> Result<(), EngineError> {
    if rule_revision < 1 || recovery_epoch < 1 {
        return Err(invalid("Rule revision and recovery epoch are required"));
    }
    Ok(())
}

fn bounded(length: usize) -> Result<(), EngineError> {
    if length > PAGE {
        return Err(invalid(format!("A batch holds at most {PAGE} entries")));
    }
    Ok(())
}

fn conflict(message: &str) -> EngineError {
    EngineError::new("journal-conflict", message)
}

fn unenrolled(message: &str) -> EngineError {
    EngineError::new("enrollment-required", message)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::{engine::LOCK_AFTER_MS, sync::execute};

    const T0: i64 = 1_800_000_000_000;

    fn partition(device: &str) -> Partition {
        Partition { origin: "https://server.example".into(), account: "account-1".into(), device: device.into() }
    }

    fn setup() -> (tempfile::TempDir, Engine, Partition) {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path().into());
        engine.refresh(&partition("a"), T0).unwrap();
        (root, engine, partition("a"))
    }

    fn at(engine: &Engine, device: &Partition, rule: &str, request: Value, now: i64) -> Result<Value, &'static str> {
        let request = serde_json::from_value(request).unwrap();
        engine.journal(device, rule, request, now).map_err(|error| error.code)
    }

    fn call(engine: &Engine, request: Value) -> Result<Value, &'static str> {
        at(engine, &partition("a"), "7", request, T0)
    }

    fn enroll(engine: &Engine, device: &Partition, rule: &str, paths: &[&str]) {
        let baselines: Vec<_> = paths.iter().map(|path| json!({ "path": path })).collect();
        at(engine, device, rule, json!({ "type": "stageBaselines", "token": "t", "first": true, "baselines": baselines }), T0).unwrap();
        at(engine, device, rule, commit_enrollment("t", paths.len()), T0).unwrap();
    }

    fn commit_enrollment(token: &str, count: usize) -> Value {
        json!({ "type": "enroll", "token": token, "count": count, "ruleRevision": 2, "recoveryEpoch": 3,
            "generation": "snapshot", "root": "C:\\sync" })
    }

    fn intent(operation: &str, path: &str) -> Value {
        json!({ "type": "recordIntent", "operationId": operation, "path": path, "sourceFingerprint": "sha-1" })
    }

    fn outcome(operation: &str, path: &str) -> Value {
        json!({ "type": "commitVerifiedOutcome", "operationId": operation, "baseline": { "path": path, "version": 2 } })
    }

    fn baseline(path: &str) -> Value {
        json!({ "type": "baseline", "path": path })
    }

    fn page(generation: &str, paths: &[&str], count: usize, complete: bool) -> Value {
        let entries: Vec<_> = paths.iter().map(|path| json!({ "path": path, "type": "file", "size": 1 })).collect();
        json!({ "type": "appendScanPage", "generation": generation, "entries": entries, "count": count, "complete": complete })
    }

    #[test]
    fn intents_and_outcomes_commit_together() {
        let (_root, engine, _) = setup();
        assert_eq!(call(&engine, json!({ "type": "rule" })), Ok(Value::Null));
        assert_eq!(call(&engine, intent("a", "one")), Err("enrollment-required"));
        enroll(&engine, &partition("a"), "7", &["one"]);
        call(&engine, intent("a", "one")).unwrap();
        assert!(call(&engine, intent("a", "one")).is_ok());
        assert_eq!(call(&engine, intent("a", "two")), Err("journal-conflict"));
        assert_eq!(call(&engine, intent("b", "two")), Err("journal-conflict"));
        assert_eq!(call(&engine, outcome("a", "two")), Err("journal-conflict"));

        // A failure after the first write of the outcome leaves the intent and the old baseline.
        let mut partitions = engine.lock().unwrap();
        engine
            .with_open(&mut partitions, &partition("a"), T0, |open| {
                execute(&open.database, "CREATE TRIGGER fail BEFORE DELETE ON _journal BEGIN SELECT RAISE(ABORT, 'no'); END;")
            })
            .unwrap();
        drop(partitions);
        assert_eq!(call(&engine, outcome("a", "one")), Err("sqlite"));
        assert_eq!(call(&engine, baseline("one")).unwrap(), json!({ "path": "one" }));
        assert_eq!(call(&engine, json!({ "type": "rule" })).unwrap()["pendingOperationId"], "a");
        let mut partitions = engine.lock().unwrap();
        engine
            .with_open(&mut partitions, &partition("a"), T0, |open| execute(&open.database, "DROP TRIGGER fail;"))
            .unwrap();
        drop(partitions);

        engine.close(&partition("a")).unwrap();
        assert_eq!(call(&engine, json!({ "type": "pending", "operationId": "a" })).unwrap()["path"], "one");
        call(&engine, outcome("a", "one")).unwrap();
        assert_eq!(call(&engine, baseline("one")).unwrap()["version"], 2);
        assert_eq!(call(&engine, json!({ "type": "pending", "operationId": "a" })), Ok(Value::Null));
        assert_eq!(call(&engine, json!({ "type": "rule" })).unwrap()["pendingOperationId"], Value::Null);
    }

    #[test]
    fn scans_are_contiguous_bounded_and_read_only_when_complete() {
        let (_root, engine, _) = setup();
        call(&engine, json!({ "type": "beginScan", "generation": "g", "root": "r" })).unwrap();
        call(&engine, page("g", &["b"], 1, false)).unwrap();
        let read = json!({ "type": "readScanPage", "after": "", "limit": 1 });
        assert_eq!(call(&engine, read.clone()), Err("journal-conflict"));
        assert_eq!(call(&engine, page("other", &["a"], 2, false)), Err("journal-conflict"));
        assert_eq!(call(&engine, page("g", &["a"], 3, false)), Err("journal-conflict"));
        // A duplicate path rejects the whole page.
        assert_eq!(call(&engine, page("g", &["a", "b"], 3, false)), Err("invalid-argument"));
        assert_eq!(call(&engine, json!({ "type": "scan" })).unwrap()["count"], 1);
        let large: Vec<String> = (0..=PAGE).map(|index| index.to_string()).collect();
        let large: Vec<&str> = large.iter().map(String::as_str).collect();
        assert_eq!(call(&engine, page("g", &large, PAGE + 2, false)), Err("invalid-argument"));
        call(&engine, page("g", &["a"], 2, true)).unwrap();
        assert_eq!(call(&engine, page("g", &[], 2, true)), Err("journal-conflict"));
        assert_eq!(call(&engine, read).unwrap()[0]["path"], "a");
        assert_eq!(call(&engine, json!({ "type": "readScanPage", "after": "a", "limit": 9 })).unwrap()[0]["path"], "b");

        call(&engine, json!({ "type": "beginScan", "generation": "h", "root": "r" })).unwrap();
        call(&engine, page("h", &[], 0, true)).unwrap();
        assert_eq!(call(&engine, json!({ "type": "readScanPage", "after": "", "limit": 9 })), Ok(json!([])));
        call(&engine, json!({ "type": "discardScan" })).unwrap();
        assert_eq!(call(&engine, json!({ "type": "scan" })), Ok(Value::Null));
    }

    #[test]
    fn enrollment_replaces_the_rule_at_once_and_stale_values_persist() {
        let (_root, engine, _) = setup();
        enroll(&engine, &partition("a"), "7", &["old"]);
        call(&engine, intent("a", "old")).unwrap();
        call(&engine, json!({ "type": "beginScan", "generation": "g", "root": "r" })).unwrap();

        let stage = |token: &str, first: bool, path: &str| {
            json!({ "type": "stageBaselines", "token": token, "first": first, "baselines": [{ "path": path }] })
        };
        call(&engine, stage("t1", true, "new")).unwrap();
        assert_eq!(call(&engine, commit_enrollment("t1", 2)), Err("journal-conflict"));
        assert_eq!(call(&engine, stage("t1", false, "new")), Err("invalid-argument"));
        assert_eq!(call(&engine, baseline("new")), Ok(Value::Null));
        assert!(!call(&engine, baseline("old")).unwrap().is_null());
        call(&engine, stage("t2", true, "newer")).unwrap();
        assert_eq!(call(&engine, stage("t1", false, "x")), Err("journal-conflict"));
        assert_eq!(call(&engine, commit_enrollment("t1", 1)), Err("journal-conflict"));
        call(&engine, commit_enrollment("t2", 1)).unwrap();
        assert_eq!(call(&engine, baseline("old")), Ok(Value::Null));
        assert!(!call(&engine, baseline("newer")).unwrap().is_null());
        assert_eq!(call(&engine, json!({ "type": "pending", "operationId": "a" })), Ok(Value::Null));
        assert_eq!(call(&engine, json!({ "type": "scan" })), Ok(Value::Null));

        let require = |revision: i64| json!({ "type": "requireEnrollment", "ruleRevision": revision, "recoveryEpoch": 3 });
        assert_eq!(call(&engine, require(2)).unwrap()["root"], "C:\\sync");
        assert_eq!(call(&engine, require(4)), Err("enrollment-required"));
        assert_eq!(call(&engine, json!({ "type": "rule" })).unwrap()["state"], "enrollment-required");
        assert_eq!(call(&engine, require(2)), Err("enrollment-required"));
        assert_eq!(call(&engine, intent("b", "newer")), Err("enrollment-required"));
    }

    #[test]
    fn local_edits_and_reduced_copy_fields() {
        let (_root, engine, _) = setup();
        let edit = |fingerprint: &str| json!({ "type": "recordLocalEdit", "path": "one", "sourceFingerprint": fingerprint });
        let edits = json!({ "type": "readLocalEdits", "after": "", "limit": 9 });
        call(&engine, edit("sha-1")).unwrap();
        enroll(&engine, &partition("a"), "7", &["one"]);
        assert_eq!(call(&engine, edits.clone()).unwrap()[0]["sourceFingerprint"], "sha-1");

        // An edit made during the upload keeps its record; the uploaded one is cleared.
        call(&engine, intent("a", "one")).unwrap();
        call(&engine, edit("sha-2")).unwrap();
        call(&engine, outcome("a", "one")).unwrap();
        assert_eq!(call(&engine, edits.clone()).unwrap()[0]["sourceFingerprint"], "sha-2");
        call(&engine, edit("sha-1")).unwrap();
        call(&engine, intent("b", "one")).unwrap();
        call(&engine, outcome("b", "one")).unwrap();
        assert_eq!(call(&engine, edits), Ok(json!([])));

        let stage = |baseline: Value| json!({ "type": "stageBaselines", "token": "r", "first": true, "baselines": [baseline] });
        assert_eq!(call(&engine, stage(json!({ "path": "p", "profile": "small" }))), Err("invalid-argument"));
        call(&engine, stage(json!({ "path": "p", "profile": "small", "sourceVersionId": "v9" }))).unwrap();
        call(&engine, commit_enrollment("r", 1)).unwrap();
        assert_eq!(call(&engine, baseline("p")).unwrap()["sourceVersionId"], "v9");
    }

    #[test]
    fn verified_deletions_and_renames_replace_baselines_atomically() {
        let (_root, engine, _) = setup();
        let paths = json!({ "type": "readBaselines", "after": "", "limit": 9 });
        let operation = |id: &str, path: &str| {
            json!({ "type": "recordOperation", "operationId": id, "path": path,
                "operation": { "kind": "delete-remote", "sourceFingerprint": "sha-1" } })
        };
        let commit = |id: &str, remove: &[&str], baselines: Value| {
            json!({ "type": "commitOutcome", "operationId": id, "remove": remove, "baselines": baselines })
        };
        assert_eq!(call(&engine, operation("a", "one")), Err("enrollment-required"));
        enroll(&engine, &partition("a"), "7", &["one", "two"]);
        assert_eq!(call(&engine, operation("a", "one")).unwrap()["kind"], "delete-remote");
        assert_eq!(call(&engine, commit("a", &["two"], json!([]))), Err("journal-conflict"));
        let set = json!({ "type": "setBaselines", "remove": ["two"], "baselines": [] });
        assert_eq!(call(&engine, set.clone()), Err("journal-conflict"));
        call(&engine, commit("a", &["one"], json!([]))).unwrap();
        assert_eq!(call(&engine, paths.clone()).unwrap(), json!([{ "path": "two" }]));

        call(&engine, operation("b", "moved")).unwrap();
        // An invalid baseline rolls the removal back.
        let invalid = json!([{ "path": "moved", "profile": "small" }]);
        assert_eq!(call(&engine, commit("b", &["two"], invalid)), Err("invalid-argument"));
        assert_eq!(call(&engine, paths.clone()).unwrap(), json!([{ "path": "two" }]));
        call(&engine, commit("b", &["two"], json!([{ "path": "moved" }]))).unwrap();
        assert_eq!(call(&engine, paths.clone()).unwrap(), json!([{ "path": "moved" }]));

        call(&engine, operation("c", "moved")).unwrap();
        call(&engine, json!({ "type": "discardOperation", "operationId": "c" })).unwrap();
        assert_eq!(call(&engine, json!({ "type": "pending", "operationId": "c" })), Ok(Value::Null));
        assert_eq!(call(&engine, commit("c", &["moved"], json!([]))), Err("journal-conflict"));
        call(&engine, set).unwrap();
        assert_eq!(call(&engine, paths.clone()).unwrap(), json!([{ "path": "moved" }]));
    }

    #[test]
    fn progress_and_conflicts_are_kept_per_rule_until_enrollment() {
        let (_root, engine, _) = setup();
        let put = |first: bool, path: &str| json!({ "type": "putConflicts", "first": first, "conflicts": [{ "path": path }] });
        let read = json!({ "type": "readConflicts", "after": "", "limit": 9 });
        call(&engine, put(true, "a")).unwrap();
        call(&engine, put(false, "b")).unwrap();
        assert_eq!(call(&engine, read.clone()).unwrap(), json!([{ "path": "a" }, { "path": "b" }]));
        call(&engine, put(true, "c")).unwrap();
        assert_eq!(call(&engine, read.clone()).unwrap(), json!([{ "path": "c" }]));
        call(&engine, json!({ "type": "putProgress", "progress": { "completed": 1 } })).unwrap();
        assert_eq!(call(&engine, json!({ "type": "progress" })).unwrap()["completed"], 1);
        assert_eq!(at(&engine, &partition("a"), "8", read.clone(), T0), Ok(json!([])));
        enroll(&engine, &partition("a"), "7", &[]);
        assert_eq!(call(&engine, read), Ok(json!([])));
        assert_eq!(call(&engine, json!({ "type": "progress" })), Ok(Value::Null));
    }

    #[test]
    fn partitions_and_rules_are_isolated() {
        let (_root, engine, first) = setup();
        let second = partition("b");
        let other_account = Partition { account: "account-2".into(), ..partition("a") };
        let other_origin = Partition { origin: "https://other.example".into(), ..partition("a") };
        enroll(&engine, &first, "7", &["one"]);
        for device in [&second, &other_account, &other_origin] {
            engine.refresh(device, T0).unwrap();
            assert_eq!(at(&engine, device, "7", baseline("one"), T0), Ok(Value::Null));
            enroll(&engine, device, "7", &["two"]);
        }
        assert_eq!(at(&engine, &first, "8", baseline("one"), T0), Ok(Value::Null));
        enroll(&engine, &first, "8", &["three"]);
        assert!(!call(&engine, baseline("one")).unwrap().is_null());
        assert_eq!(call(&engine, baseline("two")), Ok(Value::Null));
        assert_eq!(call(&engine, baseline("three")), Ok(Value::Null));
    }

    #[test]
    fn locked_and_wiped_journals_fail_instead_of_reading_empty() {
        let (_root, engine, device) = setup();
        let rule = json!({ "type": "rule" });
        assert_eq!(at(&engine, &partition("none"), "7", rule.clone(), T0), Err("missing"));
        enroll(&engine, &device, "7", &["one"]);

        let late = T0 + LOCK_AFTER_MS + 1;
        for request in [rule.clone(), baseline("one"), intent("a", "one")] {
            assert_eq!(at(&engine, &device, "7", request, late), Err("locked"));
        }
        engine.refresh(&device, late).unwrap();
        assert!(!at(&engine, &device, "7", baseline("one"), late).unwrap().is_null());

        engine.wipe(&device).unwrap();
        assert_eq!(call(&engine, rule.clone()), Err("missing"));
        engine.refresh(&device, T0).unwrap();
        assert_eq!(call(&engine, rule), Ok(Value::Null));
        let require = json!({ "type": "requireEnrollment", "ruleRevision": 2, "recoveryEpoch": 3 });
        assert_eq!(call(&engine, require), Err("enrollment-required"));

        engine.wipe_account(&device.origin, &device.account).unwrap();
        assert_eq!(call(&engine, baseline("one")), Err("missing"));
    }
}
