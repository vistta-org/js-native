use serde_json::{Number, Value};
use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_void, CStr},
    path::Path,
    ptr::{null, null_mut},
};
use zeroize::Zeroizing;

#[repr(C)]
struct RawDatabase {
    _private: [u8; 0],
}

#[repr(C)]
struct RawStatement {
    _private: [u8; 0],
}

type Authorizer = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
) -> c_int;

extern "C" {
    fn sqlite3_open_v2(filename: *const c_char, database: *mut *mut RawDatabase, flags: c_int, vfs: *const c_char) -> c_int;
    fn sqlite3_close_v2(database: *mut RawDatabase) -> c_int;
    fn sqlite3_errmsg(database: *mut RawDatabase) -> *const c_char;
    fn sqlite3_errstr(code: c_int) -> *const c_char;
    fn sqlite3_exec(
        database: *mut RawDatabase,
        sql: *const c_char,
        callback: *const c_void,
        argument: *mut c_void,
        message: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(pointer: *mut c_void);
    fn sqlite3_busy_timeout(database: *mut RawDatabase, milliseconds: c_int) -> c_int;
    fn sqlite3_set_authorizer(database: *mut RawDatabase, callback: Option<Authorizer>, argument: *mut c_void) -> c_int;
    fn sqlite3_prepare_v2(
        database: *mut RawDatabase,
        sql: *const c_char,
        bytes: c_int,
        statement: *mut *mut RawStatement,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut RawStatement) -> c_int;
    fn sqlite3_finalize(statement: *mut RawStatement) -> c_int;
    fn sqlite3_stmt_readonly(statement: *mut RawStatement) -> c_int;
    fn sqlite3_bind_parameter_count(statement: *mut RawStatement) -> c_int;
    fn sqlite3_bind_null(statement: *mut RawStatement, index: c_int) -> c_int;
    fn sqlite3_bind_int64(statement: *mut RawStatement, index: c_int, value: i64) -> c_int;
    fn sqlite3_bind_double(statement: *mut RawStatement, index: c_int, value: f64) -> c_int;
    fn sqlite3_bind_text(statement: *mut RawStatement, index: c_int, value: *const c_char, bytes: c_int, destructor: isize) -> c_int;
    fn sqlite3_column_count(statement: *mut RawStatement) -> c_int;
    fn sqlite3_column_name(statement: *mut RawStatement, index: c_int) -> *const c_char;
    fn sqlite3_column_type(statement: *mut RawStatement, index: c_int) -> c_int;
    fn sqlite3_column_int64(statement: *mut RawStatement, index: c_int) -> i64;
    fn sqlite3_column_double(statement: *mut RawStatement, index: c_int) -> f64;
    fn sqlite3_column_text(statement: *mut RawStatement, index: c_int) -> *const u8;
    fn sqlite3_column_blob(statement: *mut RawStatement, index: c_int) -> *const c_void;
    fn sqlite3_column_bytes(statement: *mut RawStatement, index: c_int) -> c_int;
}

const SQLITE_OK: c_int = 0;
const SQLITE_DENY: c_int = 1;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_TEXT: c_int = 3;
const SQLITE_BLOB: c_int = 4;
const SQLITE_READ: c_int = 20;
const SQLITE_PRAGMA: c_int = 19;
const SQLITE_SELECT: c_int = 21;
const SQLITE_FUNCTION: c_int = 31;
const SQLITE_RECURSIVE: c_int = 33;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;
const SQLITE_OPEN_NOFOLLOW: c_int = 0x0100_0000;
const SQLITE_OPEN_EXRESCODE: c_int = 0x0200_0000;
const SQLITE_TRANSIENT: isize = -1;
pub const SQLITE_AUTH: c_int = 23;
pub const SQLITE_NOTADB: c_int = 26;

pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug)]
pub struct SqliteError {
    pub code: c_int,
    pub message: String,
}

impl SqliteError {
    fn new(code: c_int, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

pub struct Connection {
    database: *mut RawDatabase,
}

// SQLITE_THREADSAFE=1 and SQLITE_OPEN_FULLMUTEX serialize every call on the connection.
unsafe impl Send for Connection {}

impl Connection {
    pub fn open(path: &Path) -> Result<Self, SqliteError> {
        let path = path.to_str().ok_or_else(|| SqliteError::new(-1, "Database path is not UTF-8"))?;
        let path = c_text(path)?;
        let mut database = null_mut();
        let flags = SQLITE_OPEN_READWRITE
            | SQLITE_OPEN_CREATE
            | SQLITE_OPEN_FULLMUTEX
            | SQLITE_OPEN_NOFOLLOW
            | SQLITE_OPEN_EXRESCODE;
        let code = unsafe { sqlite3_open_v2(path.as_ptr() as *const c_char, &mut database, flags, null()) };
        let connection = Self { database };
        if code != SQLITE_OK {
            return Err(connection.error(code));
        }
        unsafe { sqlite3_busy_timeout(database, 5_000) };
        Ok(connection)
    }

    /// Runs one or more statements without results. The C copy of `sql` is zeroed after use.
    pub fn execute_batch(&self, sql: &str) -> Result<(), SqliteError> {
        let sql = c_text(sql)?;
        let mut message = null_mut();
        let code = unsafe { sqlite3_exec(self.database, sql.as_ptr() as *const c_char, null(), null_mut(), &mut message) };
        if code == SQLITE_OK {
            return Ok(());
        }
        let text = if message.is_null() {
            error_text(code)
        } else {
            let text = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
            unsafe { sqlite3_free(message as *mut c_void) };
            text
        };
        Err(SqliteError::new(code, text))
    }

    /// Runs one statement and returns its rows. Internal use only: no authorizer applies.
    pub fn select(&self, sql: &str, params: &[Value]) -> Result<Rows, SqliteError> {
        let statement = self.prepare_single(sql)?;
        statement.bind(params)?;
        statement.rows()
    }

    /// Runs one caller-supplied statement that may only read. An authorizer denies every action
    /// except reads, because `sqlite3_stmt_readonly` alone also accepts statements such as `ATTACH`.
    pub fn select_read_only(&self, sql: &str, params: &[Value]) -> Result<Rows, SqliteError> {
        let denied = Cell::new(false);
        let argument = &denied as *const Cell<bool> as *mut c_void;
        unsafe { sqlite3_set_authorizer(self.database, Some(read_only_authorizer), argument) };
        let result = (|| {
            let statement = self.prepare_single(sql)?;
            if unsafe { sqlite3_stmt_readonly(statement.statement) } == 0 {
                return Err(SqliteError::new(SQLITE_AUTH, "Statement is not read-only"));
            }
            statement.bind(params)?;
            statement.rows()
        })();
        unsafe { sqlite3_set_authorizer(self.database, None, null_mut()) };
        // A denied function fails with SQLITE_ERROR, so the flag marks every denial.
        result.map_err(|error| if denied.get() { SqliteError::new(SQLITE_AUTH, error.message) } else { error })
    }

    fn prepare_single(&self, sql: &str) -> Result<Statement<'_>, SqliteError> {
        let text = c_text(sql)?;
        let (statement, tail) = self.prepare(&text, 0)?;
        let statement = statement.ok_or_else(|| SqliteError::new(-1, "Statement is empty"))?;
        if self.prepare(&text, tail)?.0.is_some() {
            return Err(SqliteError::new(-1, "Only one statement is allowed"));
        }
        Ok(statement)
    }

    fn prepare(&self, text: &[u8], offset: usize) -> Result<(Option<Statement<'_>>, usize), SqliteError> {
        let start = unsafe { text.as_ptr().add(offset) } as *const c_char;
        let mut statement = null_mut();
        let mut tail = null();
        let length = (text.len() - 1 - offset) as c_int;
        let code = unsafe { sqlite3_prepare_v2(self.database, start, length, &mut statement, &mut tail) };
        let prepared = (!statement.is_null()).then_some(Statement { statement, connection: self });
        if code != SQLITE_OK {
            return Err(self.error(code));
        }
        let next = if tail.is_null() { text.len() - 1 } else { tail as usize - text.as_ptr() as usize };
        Ok((prepared, next))
    }

    fn error(&self, code: c_int) -> SqliteError {
        let message = if self.database.is_null() {
            error_text(code)
        } else {
            unsafe { CStr::from_ptr(sqlite3_errmsg(self.database)) }.to_string_lossy().into_owned()
        };
        SqliteError::new(code, message)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !self.database.is_null() {
            unsafe { sqlite3_close_v2(self.database) };
        }
    }
}

struct Statement<'connection> {
    statement: *mut RawStatement,
    connection: &'connection Connection,
}

impl Statement<'_> {
    fn bind(&self, params: &[Value]) -> Result<(), SqliteError> {
        let count = unsafe { sqlite3_bind_parameter_count(self.statement) } as usize;
        if count != params.len() {
            return Err(SqliteError::new(-1, format!("Statement expects {count} parameters, got {}", params.len())));
        }
        for (position, value) in params.iter().enumerate() {
            let index = position as c_int + 1;
            let code = unsafe {
                match value {
                    Value::Null => sqlite3_bind_null(self.statement, index),
                    Value::Bool(flag) => sqlite3_bind_int64(self.statement, index, *flag as i64),
                    Value::Number(number) => match number.as_i64() {
                        Some(integer) => sqlite3_bind_int64(self.statement, index, integer),
                        None => sqlite3_bind_double(self.statement, index, number.as_f64().unwrap_or(f64::NAN)),
                    },
                    Value::String(text) => sqlite3_bind_text(
                        self.statement,
                        index,
                        text.as_ptr() as *const c_char,
                        text.len() as c_int,
                        SQLITE_TRANSIENT,
                    ),
                    _ => return Err(SqliteError::new(-1, format!("Parameter {index} must be null, a boolean, a number, or a string"))),
                }
            };
            if code != SQLITE_OK {
                return Err(SqliteError::new(code, error_text(code)));
            }
        }
        Ok(())
    }

    fn rows(&self) -> Result<Rows, SqliteError> {
        let count = unsafe { sqlite3_column_count(self.statement) };
        let columns = (0..count)
            .map(|index| unsafe { CStr::from_ptr(sqlite3_column_name(self.statement, index)) }.to_string_lossy().into_owned())
            .collect();
        let mut rows = Vec::new();
        loop {
            match unsafe { sqlite3_step(self.statement) } {
                SQLITE_ROW => rows.push((0..count).map(|index| self.column(index)).collect()),
                SQLITE_DONE => return Ok(Rows { columns, rows }),
                code => return Err(self.connection.error(code)),
            }
        }
    }

    fn column(&self, index: c_int) -> Value {
        unsafe {
            match sqlite3_column_type(self.statement, index) {
                SQLITE_INTEGER => Value::from(sqlite3_column_int64(self.statement, index)),
                SQLITE_FLOAT => Number::from_f64(sqlite3_column_double(self.statement, index)).map_or(Value::Null, Value::Number),
                SQLITE_TEXT => {
                    let text = sqlite3_column_text(self.statement, index);
                    let length = sqlite3_column_bytes(self.statement, index) as usize;
                    Value::String(String::from_utf8_lossy(std::slice::from_raw_parts(text, length)).into_owned())
                }
                SQLITE_BLOB => {
                    let blob = sqlite3_column_blob(self.statement, index) as *const u8;
                    let length = sqlite3_column_bytes(self.statement, index) as usize;
                    if blob.is_null() {
                        Value::Array(Vec::new())
                    } else {
                        Value::Array(std::slice::from_raw_parts(blob, length).iter().map(|byte| Value::from(*byte)).collect())
                    }
                }
                _ => Value::Null,
            }
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.statement) };
    }
}

unsafe extern "C" fn read_only_authorizer(
    argument: *mut c_void,
    action: c_int,
    first: *const c_char,
    second: *const c_char,
    _database: *const c_char,
    _trigger: *const c_char,
) -> c_int {
    let name = |text: *const c_char| (!text.is_null()).then(|| CStr::from_ptr(text).to_bytes().to_ascii_lowercase());
    let allowed = match action {
        SQLITE_SELECT | SQLITE_READ | SQLITE_RECURSIVE => true,
        SQLITE_FUNCTION => name(second).is_some_and(|function| !function.starts_with(b"sqlite3mc_")),
        // FTS5 reads this pragma inside MATCH queries.
        SQLITE_PRAGMA => second.is_null() && name(first).as_deref() == Some(b"data_version"),
        _ => false,
    };
    if allowed {
        SQLITE_OK
    } else {
        (*(argument as *const Cell<bool>)).set(true);
        SQLITE_DENY
    }
}

fn c_text(text: &str) -> Result<Zeroizing<Vec<u8>>, SqliteError> {
    if text.as_bytes().contains(&0) {
        return Err(SqliteError::new(-1, "Text contains a NUL character"));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(text.len() + 1));
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    Ok(bytes)
}

fn error_text(code: c_int) -> String {
    unsafe { CStr::from_ptr(sqlite3_errstr(code)) }.to_string_lossy().into_owned()
}
