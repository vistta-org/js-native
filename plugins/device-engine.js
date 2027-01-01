import { Channel, convertFileSrc, invoke, isTauri } from "@tauri-apps/api/core";

const COMMAND = "plugin:device-engine|";
const VIEWER_SCHEME = "vistta-file";

/** Plaintext size of a stored file chunk. Every `writeFileChunk` but the last has a multiple of it. */
export const FILE_CHUNK = 1024 * 1024;
/** The largest `writeFileChunk` or `readFile`. */
export const MAX_TRANSFER = 4 * FILE_CHUNK;

/** A partition locks when its last successful refresh is older than this (7 days). */
export const LOCK_AFTER = 7 * 24 * 60 * 60 * 1000;

/**
 * @typedef {{ origin: string, account: string, device: string }} Partition
 * @typedef {{ exists: boolean, locked: boolean, open: boolean, refreshed: number | null, locksAt: number | null }} PartitionStatus
 * @typedef {{ columns: string[], rows: unknown[][] }} QueryResult
 * @typedef {{ database: number, files: number, original: number, reduced: number,
 *   tables: Record<string, number> | null }} PartitionUsage
 * @typedef {{ type: string, serverOnly?: boolean, [option: string]: unknown }} FieldDefinition
 * @typedef {{ type: string, version: string, fields: Record<string, FieldDefinition>, offline?: { fields?: string[] } | null }} TableDefinition
 * @typedef {{ version: string, cursor: [number, number] | null, full: boolean, error: string | null }} TableState
 * @typedef {{ epoch: string | null, tables: Record<string, TableState> }} SyncState
 * @typedef {{ id: number, seq: number, record?: Record<string, unknown>, removed?: boolean }} Change
 * @typedef {{ type: string, epoch: string, full: boolean, from: [number, number] | null, changes: Change[],
 *   cursor: [number, number], more: boolean }} Page
 * @typedef {{ operationId: string, table: string, action: string, id: number, revision?: number | null,
 *   version: string, data?: unknown, workspace?: unknown }} Operation
 * @typedef {{ table: string, id: number, record?: Record<string, unknown>, removed?: boolean }} Effect
 *   What an operation does to one row: the whole record, or `removed: true`.
 * @typedef {{ operationId: string, state: "queued" | "waiting" | "paused", operation: Operation,
 *   effects: Effect[], outcome: Outcome | null }} QueueEntry
 * @typedef {{ operationId?: string, outcome: "applied" | "conflict" | "forbidden" | "not-found" | "invalid" | "schema",
 *   id?: number, record?: Record<string, unknown>, seq?: number, message?: string, removed?: boolean, epoch?: string,
 *   [detail: string]: unknown }} Outcome
 * @typedef {{ fileId: string, versionId: string, profile: string }} FileKey `profile` is `original` or the
 *   name of a reduced profile.
 * @typedef {FileKey & { size: number, sha256: string, contentType: string | null, complete: boolean,
 *   written: number }} FileInfo `complete` means published; `written` is where a staged write continues.
 * @typedef {{ transferred: number, size: number }} TransferProgress Stored bytes of a download, or bytes that
 *   the server has of an upload.
 */

/** True where the native device engine exists: the desktop and Android native runtimes. */
export function isSupported() {
  if (!isTauri() || typeof window === "undefined") return false;
  return window.platform !== "mobile" || /Android/i.test(navigator.userAgent);
}

/**
 * Error codes: `invalid-argument`, `missing`, `locked`, `keystore-unavailable`, `keystore-failed`,
 * `unreadable`, `query-denied`, `query-failed`, `missing-table`, `stale-cursor`, `table-paused`, `sqlite`,
 * `io`, `unavailable`, `unsupported`, `missing-operation`, `temporary-id-in-use`, `queued-operations`,
 * `not-paused`, `missing-file`, `incomplete`, `hash-mismatch`, `invalid-offset`, `invalid-range`,
 * `journal-conflict`, `enrollment-required`, `disk-full`. Transfers add `foreign-origin`, `redirect`,
 * `ticket-expired`, `access-lost`, `upload-expired`, `changed-version`, `server-error`, `offline`, `integrity`,
 * `cancelled`, `busy`, and on Android `cleartext-denied`.
 * @param {unknown} error
 */
export function isLocked(error) {
  return /** @type {any} */ (error)?.code === "locked";
}

/**
 * @param {Partition} partition
 * @returns {Promise<PartitionStatus>}
 */
export function status(partition) {
  return command("status", { partition });
}

/**
 * Records a successful authenticated refresh, which unlocks the partition for 7 days. Creates the
 * partition and its keystore-wrapped key when it does not exist.
 * @param {Partition} partition
 * @returns {Promise<PartitionStatus>}
 */
export function refresh(partition) {
  return command("refresh", { partition });
}

/**
 * Opens an existing, unlocked partition. Never creates one.
 * @param {Partition} partition
 * @returns {Promise<PartitionStatus>}
 */
export function open(partition) {
  return command("open", { partition });
}

/**
 * @param {Partition} partition
 * @returns {Promise<boolean>}
 */
export function close(partition) {
  return command("close", { partition });
}

/**
 * Deletes the wrapped key first, then the data. `complete: false` means files remain; they cannot
 * be decrypted, and the next `refresh` removes them.
 * @param {Partition} partition
 * @returns {Promise<{ existed: boolean, complete: boolean }>}
 */
export function wipe(partition) {
  return command("wipe", { partition });
}

/**
 * Wipes every partition of the account on the origin, each like `wipe`. It needs no device ID.
 * @param {string} origin
 * @param {string} account
 * @returns {Promise<{ wiped: number, complete: boolean }>}
 */
export function wipeAccount(origin, account) {
  return command("wipe_account", { origin, account });
}

/**
 * Runs one read-only SQL statement on the partition database.
 * @param {Partition} partition
 * @param {string} sql
 * @param {Array<null | boolean | number | string>} [params]
 * @returns {Promise<QueryResult>}
 */
export function query(partition, sql, params = []) {
  return command("query", { partition, sql, params });
}

/**
 * Sizes in bytes. `tables` is null while the partition is locked or missing.
 * @param {Partition} partition
 * @returns {Promise<PartitionUsage>}
 */
export function usage(partition) {
  return command("usage", { partition });
}

/**
 * Creates a synchronized table, or compares the definition with the stored one: `same`, `added` (new fields
 * get columns in place and the rows stay), or `rebuilt` (any other change; the table is empty and needs a full
 * pull). The stored fields are `offline.fields`, or every field without `serverOnly`. Reads use a view named
 * `type`, with the fields, `id`, `user`, `created`, `updated`, `revision`, `shared`, `canWrite`, `canShare`,
 * `canDelete`, `personalRevision` (null without per-user values), and `_pending` (1 when the row shows the local version of queued operations, else 0).
 * @param {Partition} partition
 * @param {TableDefinition} definition
 * @returns {Promise<"created" | "same" | "added" | "rebuilt">}
 */
export function defineTable(partition, definition) {
  return command("define_table", { partition, definition });
}

/**
 * Deletes a synchronized table and its rows. Fails with `queued-operations` while the queue uses the table.
 * @param {Partition} partition
 * @param {string} table
 * @returns {Promise<boolean>} whether the table existed
 */
export function dropTable(partition, table) {
  return command("drop_table", { partition, table });
}

/**
 * @param {Partition} partition
 * @returns {Promise<SyncState>}
 */
export function syncState(partition) {
  return command("sync_state", { partition });
}

/**
 * Stops the pulls of a table, for example on a version error, until `defineTable` gets another version.
 * @param {Partition} partition
 * @param {string} table
 * @param {string} error
 * @returns {Promise<null>}
 */
export function setTableError(partition, table, error) {
  return command("set_table_error", { partition, table, error });
}

/**
 * Applies one page of changes and its cursor in one transaction. `from` is the cursor of the request: null
 * starts a full pull; otherwise it must equal the stored cursor (code `stale-cursor`). A row with a higher
 * sequence stays. A new epoch restarts every table with a full pull. The last page of a full pull deletes the
 * rows that the pull did not send.
 * @param {Partition} partition
 * @param {Page} page
 * @returns {Promise<TableState>}
 */
export function applyPage(partition, page) {
  return command("apply_page", { partition, page });
}

/**
 * Plain-text names that need no key, so they can be read while the partition is locked. Empty when the
 * partition does not exist.
 * @param {Partition} partition
 * @returns {Promise<string[]>}
 */
export function offlineChoices(partition) {
  return command("offline_choices", { partition });
}

/**
 * Replaces the offline choices of an existing partition. Returns them sorted and without duplicates.
 * @param {Partition} partition
 * @param {string[]} choices
 * @returns {Promise<string[]>}
 */
export function setOfflineChoices(partition, choices) {
  return command("set_offline_choices", { partition, choices });
}

/**
 * Stores an operation and applies its effects to the local version of the rows, in one transaction. The same
 * `operationId` again changes nothing and returns the stored entry. An insert has a negative temporary `id`,
 * unique across tables.
 * @param {Partition} partition
 * @param {{ operation: Operation, effects?: Effect[] }} request
 * @returns {Promise<QueueEntry>}
 */
export function enqueue(partition, { operation, effects = [] }) {
  return command("enqueue", { partition, request: { operation, effects } });
}

/**
 * Queued operations in replay order. `waiting` entries use an unresolved temporary ID, or follow a paused
 * operation on the same row.
 * @param {Partition} partition
 * @param {{ state?: QueueEntry["state"], limit?: number }} [options]
 * @returns {Promise<QueueEntry[]>}
 */
export function operations(partition, { state, limit } = {}) {
  return command("operations", { partition, state, limit });
}

/**
 * Records the server's answer. `applied` stores `record` (or the removal) by the sequence rule of `applyPage`,
 * drops the entry, and after an insert replaces the temporary ID; it needs `seq` when it has a record or removes
 * the row. An insert takes the new ID from `record.id` or `id`. Any other outcome pauses the entry. An
 * `operationId` in the outcome must match.
 * @param {Partition} partition
 * @param {string} operationId
 * @param {Outcome} outcome
 * @returns {Promise<{ entry: QueueEntry | null, replaced: { table: string, from: number, to: number } | null }>}
 */
export function settleOperation(partition, operationId, outcome) {
  return command("settle_operation", { partition, operationId, outcome });
}

/**
 * `discard` drops an operation; discarding an insert also drops the other operations on its row and pauses
 * those that reference it. `retry` queues a paused operation again under a new operation ID, on `revision`
 * when given.
 * @param {Partition} partition
 * @param {string} operationId
 * @param {"discard" | "retry"} action
 * @param {{ revision?: number }} [options]
 * @returns {Promise<{ entry: QueueEntry | null, discarded: string[], paused: string[] }>}
 */
export function resolveOperation(partition, operationId, action, { revision } = {}) {
  return command("resolve_operation", { partition, operationId, action, revision });
}

/**
 * Starts or resumes the staged write of an encrypted copy. Continue at `written`. `complete: true` means a copy
 * with this size and hash is already published.
 * @param {Partition} partition
 * @param {FileKey} key
 * @param {{ size: number, sha256: string, contentType?: string }} content Size and hex SHA-256 of the plaintext.
 * @returns {Promise<FileInfo>}
 */
export function beginFileWrite(partition, key, content) {
  return command("begin_file_write", { partition, key, content });
}

/**
 * Appends at most `MAX_TRANSFER` bytes at `offset`, which must be the stored length (`invalid-offset`). Every
 * write but the last has a multiple of `FILE_CHUNK` bytes.
 * @param {Partition} partition
 * @param {FileKey} key
 * @param {number} offset
 * @param {Uint8Array | ArrayBuffer} bytes
 * @returns {Promise<number>} the stored length
 */
export function writeFileChunk(partition, key, offset, bytes) {
  // The body is raw bytes, so the arguments travel in a header, which allows only ASCII.
  const args = JSON.stringify({ partition, key, offset }).replace(
    /[\u007f-\uffff]/g,
    (char) => `\\u${char.charCodeAt(0).toString(16).padStart(4, "0")}`
  );
  const body = bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes;
  return command("write_file_chunk", body, { headers: { "x-engine-args": args } });
}

/**
 * Verifies the plaintext SHA-256 and publishes the copy, replacing an older one of the same key. A
 * `hash-mismatch` deletes the staged copy.
 * @param {Partition} partition
 * @param {FileKey} key
 * @returns {Promise<FileInfo>}
 */
export function commitFileWrite(partition, key) {
  return command("commit_file_write", { partition, key });
}

/**
 * Deletes a staged write. A published copy stays.
 * @param {Partition} partition
 * @param {FileKey} key
 * @returns {Promise<boolean>}
 */
export function abortFileWrite(partition, key) {
  return command("abort_file_write", { partition, key });
}

/**
 * Reads a published copy: up to `length` (at most `MAX_TRANSFER`) bytes, fewer at the end.
 * @param {Partition} partition
 * @param {FileKey} key
 * @param {{ offset?: number, length?: number }} [range]
 * @returns {Promise<ArrayBuffer>}
 */
export async function readFile(partition, key, { offset = 0, length = MAX_TRANSFER } = {}) {
  const bytes = await command("read_file", { partition, key, offset, length });
  return bytes instanceof ArrayBuffer ? bytes : new Uint8Array(bytes).buffer;
}

/**
 * Published and staged copies; the filter fields that are given must match.
 * @param {Partition} partition
 * @param {Partial<FileKey>} [filter]
 * @returns {Promise<FileInfo[]>}
 */
export function listFiles(partition, filter = {}) {
  return command("list_files", { partition, filter });
}

/**
 * Deletes every copy of a file, or only those of the given version or profile.
 * @param {Partition} partition
 * @param {Partial<FileKey> & { fileId: string }} filter
 * @returns {Promise<number>} the number of deleted copies
 */
export function deleteFiles(partition, filter) {
  return command("delete_files", { partition, filter });
}

/**
 * A URL of the published copy for `<img>`, `<video>`, and other viewers, with byte ranges; null when there is
 * none. It stops working when the partition locks or the copy is deleted. Requests from another origin are
 * refused, but a request without `Origin` and `Referer` only needs the URL, so do not store or share it.
 * @param {Partition} partition
 * @param {FileKey} key
 * @returns {Promise<string | null>}
 */
export async function fileUrl(partition, key) {
  const path = await command("file_path", { partition, key });
  return path === null ? null : convertFileSrc(path, VIEWER_SCHEME);
}

/**
 * Runs one typed file-sync journal request for a rule of the partition, in one transaction. Rules are isolated.
 * Requests are `{ type, ...fields }`:
 *
 * - `rule` → the enrollment record or null; `requireEnrollment { ruleRevision, recoveryEpoch }` → the record, or
 *   fails with `enrollment-required` (a stale record is stored as such).
 * - `beginScan { generation, root }`, `appendScanPage { generation, entries, count, complete }` → scan header,
 *   `scan` → header or null, `readScanPage { after, limit }` → entries of a complete scan, `discardScan`.
 * - `stageBaselines { token, first, baselines }`, then `enroll { token, count, ruleRevision, recoveryEpoch,
 *   generation, root }`, which replaces the enrollment, baselines, pending work, and scan with the staged
 *   baselines in one transaction.
 * - `pending { operationId }`, `baseline { path }`, `recordIntent { operationId, path, sourceFingerprint }`,
 *   `commitVerifiedOutcome { operationId, baseline }`.
 * - `recordLocalEdit { path, sourceFingerprint }`, `readLocalEdits { after, limit }`.
 *
 * Arrays and `limit` hold at most 256 items; `after` is the last path read, or empty. A baseline has a `path`;
 * a reduced copy also has `profile` and `sourceVersionId`. Fails with `journal-conflict` when the request does
 * not match the journal state. A locked or missing partition fails; it never reads as an empty journal.
 * @param {Partition} partition
 * @param {string} rule
 * @param {{ type: string, [field: string]: unknown }} request
 * @returns {Promise<any>}
 */
export function journal(partition, rule, request) {
  return command("journal", { partition, rule, request });
}

/**
 * Downloads a copy from the server of the partition into the encrypted store, without the content reaching
 * JavaScript. `url` is on `partition.origin`; `ticket` comes from the server for this file version and profile,
 * with its `size` and `sha256`. A later call continues a stopped download, with a new ticket when needed. The
 * copy is published only after its size and hash are verified. Nothing is retried.
 * @param {Partition} partition
 * @param {{ url: string, ticket: string, key: FileKey, size: number, sha256: string, contentType?: string }} request
 * @param {{ onProgress?: (progress: TransferProgress) => void }} [options]
 * @returns {Promise<FileInfo>}
 */
export function downloadFile(partition, request, options) {
  return transfer("download_file", partition, request, options);
}

/**
 * Sends a published copy to an upload session, from the offset of the server. `ticket` is an upload ticket of
 * that session. It does not complete the session.
 * @param {Partition} partition
 * @param {{ url: string, ticket: string, key: FileKey }} request
 * @param {{ onProgress?: (progress: TransferProgress) => void }} [options]
 * @returns {Promise<TransferProgress>}
 */
export function uploadFile(partition, request, options) {
  return transfer("upload_file", partition, request, options);
}

/**
 * Stops the queued or running transfer of a copy, which then fails with `cancelled`.
 * @param {Partition} partition
 * @param {FileKey} key
 * @returns {Promise<boolean>} whether there was one
 */
export function cancelTransfer(partition, key) {
  return command("cancel_transfer", { partition, key });
}

function transfer(name, partition, request, { onProgress } = {}) {
  // A channel needs the native runtime; `command` reports its absence.
  if (!isSupported()) return command(name, {});
  const channel = new Channel();
  if (onProgress) channel.onmessage = onProgress;
  return command(name, { partition, request, onProgress: channel });
}

async function command(name, args, options) {
  if (!isSupported())
    throw Object.assign(new Error("The device engine requires the desktop or Android native runtime"), { code: "unsupported" });
  try {
    return await invoke(`${COMMAND}${name}`, args, options);
  } catch (error) {
    const { code, message } = /** @type {any} */ (error) ?? {};
    if (typeof code === "string") throw Object.assign(new Error(message || code), { code });
    throw error;
  }
}
