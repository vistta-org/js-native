import { invoke, isTauri } from "@tauri-apps/api/core";

const COMMAND = "plugin:device-engine|";

/** A partition locks when its last successful refresh is older than this (7 days). */
export const LOCK_AFTER = 7 * 24 * 60 * 60 * 1000;

/**
 * @typedef {{ origin: string, account: string, device: string }} Partition
 * @typedef {{ exists: boolean, locked: boolean, open: boolean, refreshed: number | null, locksAt: number | null }} PartitionStatus
 * @typedef {{ columns: string[], rows: unknown[][] }} QueryResult
 * @typedef {{ database: number, files: number, tables: Record<string, number> | null }} PartitionUsage
 * @typedef {{ type: string, serverOnly?: boolean, [option: string]: unknown }} FieldDefinition
 * @typedef {{ type: string, version: string, fields: Record<string, FieldDefinition>, offline?: { fields?: string[] } | null }} TableDefinition
 * @typedef {{ version: string, cursor: [number, number] | null, full: boolean, error: string | null }} TableState
 * @typedef {{ epoch: string | null, tables: Record<string, TableState> }} SyncState
 * @typedef {{ id: number, seq: number, record?: Record<string, unknown>, removed?: boolean }} Change
 * @typedef {{ type: string, epoch: string, full: boolean, from: [number, number] | null, changes: Change[],
 *   cursor: [number, number], more: boolean }} Page
 */

/** True where the native device engine exists: the desktop and Android native runtimes. */
export function isSupported() {
  if (!isTauri() || typeof window === "undefined") return false;
  return window.platform !== "mobile" || /Android/i.test(navigator.userAgent);
}

/**
 * Error codes: `invalid-argument`, `missing`, `locked`, `keystore-unavailable`, `keystore-failed`,
 * `unreadable`, `query-denied`, `query-failed`, `missing-table`, `stale-cursor`, `table-paused`, `sqlite`,
 * `io`, `unavailable`, `unsupported`.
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
 * and `canDelete`.
 * @param {Partition} partition
 * @param {TableDefinition} definition
 * @returns {Promise<"created" | "same" | "added" | "rebuilt">}
 */
export function defineTable(partition, definition) {
  return command("define_table", { partition, definition });
}

/**
 * Deletes a synchronized table and its rows.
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

async function command(name, args) {
  if (!isSupported())
    throw Object.assign(new Error("The device engine requires the desktop or Android native runtime"), { code: "unsupported" });
  try {
    return await invoke(`${COMMAND}${name}`, args);
  } catch (error) {
    const { code, message } = /** @type {any} */ (error) ?? {};
    if (typeof code === "string") throw Object.assign(new Error(message || code), { code });
    throw error;
  }
}
