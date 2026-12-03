use serde::ser::{SerializeMap, SerializeSeq, Serializer};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

const MAX_QUEUED_JOBS: usize = 128;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Db2Param {
    Text(String),
    Int(i32),
    BigInt(i64),
    Null,
}

/// Compact row matrix: column names are stored once instead of cloned into a
/// map per row, keeping allocations and memory footprint minimal.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_affected: i32,
}

/// Zero-copy JSON serialization of a single row (`{"COL": "val", ...}`) using
/// borrowed `&str` keys and values without allocating an intermediate map.
pub struct RowRef<'a> {
    columns: &'a [String],
    values: &'a [Option<String>],
}

impl Serialize for RowRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.columns.len()))?;
        for (col, val) in self.columns.iter().zip(self.values.iter()) {
            map.serialize_entry(col.as_str(), val)?;
        }
        map.end()
    }
}

/// Zero-copy JSON serialization of all rows as `[{"COL": "val", ...}, ...]`.
impl Serialize for QueryResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
        for values in &self.rows {
            seq.serialize_element(&RowRef {
                columns: &self.columns,
                values,
            })?;
        }
        seq.end()
    }
}

impl QueryResult {
    pub fn get(&self, row_idx: usize, col_name: &str) -> Option<&Option<String>> {
        let col_idx = self.columns.iter().position(|c| c == col_name)?;
        self.rows.get(row_idx)?.get(col_idx)
    }

    pub fn row_ref(&self, row_idx: usize) -> Option<RowRef<'_>> {
        let values = self.rows.get(row_idx)?;
        Some(RowRef {
            columns: &self.columns,
            values,
        })
    }
}

struct DbJob {
    sql: String,
    params: Vec<Db2Param>,
    reply: oneshot::Sender<Result<QueryResult, String>>,
}

struct JobQueue {
    lock: Mutex<QueueInner>,
    cvar: Condvar,
}

struct QueueInner {
    jobs: VecDeque<DbJob>,
    closed: bool,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            lock: Mutex::new(QueueInner {
                jobs: VecDeque::new(),
                closed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    fn push(&self, job: DbJob) -> Result<(), String> {
        let mut state = self.lock.lock().unwrap();
        if state.closed {
            return Err("Db2Pool is shutting down".into());
        }
        if state.jobs.len() >= MAX_QUEUED_JOBS {
            return Err(format!("Db2Pool saturated ({MAX_QUEUED_JOBS} queued queries)"));
        }
        state.jobs.push_back(job);
        self.cvar.notify_one();
        Ok(())
    }

    fn pop_blocking(&self) -> Option<DbJob> {
        let mut state = self.lock.lock().unwrap();
        while state.jobs.is_empty() && !state.closed {
            state = self.cvar.wait(state).unwrap();
        }
        state.jobs.pop_front()
    }

    fn close(&self) {
        let mut state = self.lock.lock().unwrap();
        state.closed = true;
        // Drop unstarted queued jobs immediately so shutdown never blocks draining a backlog.
        state.jobs.clear();
        self.cvar.notify_all();
    }
}

pub struct Db2Pool {
    queue: Arc<JobQueue>,
    workers: Vec<JoinHandle<()>>,
    #[cfg(target_os = "aix")]
    henv: aix_cli::SqlInteger,
}

impl Db2Pool {
    pub fn new(worker_count: usize) -> Result<Self, String> {
        let count = worker_count.clamp(1, 8);
        let queue = Arc::new(JobQueue::new());

        #[cfg(target_os = "aix")]
        let henv = aix_cli::init_utf8_server_mode_henv()?;

        let mut workers = Vec::with_capacity(count);
        let mut init_err: Option<String> = None;

        for idx in 0..count {
            let q = Arc::clone(&queue);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

            let spawn_res = thread::Builder::new()
                .name(format!("db2-worker-{idx}"))
                .spawn(move || {
                    #[cfg(target_os = "aix")]
                    let hdbc = match aix_cli::connect_local_worker(henv) {
                        Ok(h) => {
                            let _ = ready_tx.send(Ok(()));
                            h
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };

                    #[cfg(not(target_os = "aix"))]
                    let _ = ready_tx.send(Ok(()));

                    while let Some(job) = q.pop_blocking() {
                        // Skip work whose caller future was cancelled/dropped.
                        if job.reply.is_closed() {
                            continue;
                        }
                        #[cfg(target_os = "aix")]
                        let res = aix_cli::execute_query(henv, hdbc, &job.sql, &job.params);

                        #[cfg(not(target_os = "aix"))]
                        let res: Result<QueryResult, String> = {
                            let _ = (&job.sql, &job.params);
                            Err("Db2 SQL CLI (libdb400.a) is only available on IBM i PASE".into())
                        };

                        let _ = job.reply.send(res);
                    }

                    #[cfg(target_os = "aix")]
                    aix_cli::disconnect_worker(hdbc);
                });

            let handle = match spawn_res {
                Ok(h) => h,
                Err(e) => {
                    init_err = Some(format!("failed to spawn db2 worker thread {idx}: {e}"));
                    break;
                }
            };

            match ready_rx.recv() {
                Ok(Ok(())) => workers.push(handle),
                Ok(Err(e)) => {
                    let _ = handle.join();
                    init_err = Some(e);
                    break;
                }
                Err(e) => {
                    let _ = handle.join();
                    init_err = Some(format!("db2 worker {idx} exited during startup: {e}"));
                    break;
                }
            }
        }

        if let Some(err) = init_err {
            queue.close();
            for w in workers {
                let _ = w.join();
            }
            #[cfg(target_os = "aix")]
            aix_cli::free_env(henv);
            return Err(err);
        }

        Ok(Self {
            queue,
            workers,
            #[cfg(target_os = "aix")]
            henv,
        })
    }

    pub async fn query(&self, sql: &str, params: Vec<Db2Param>) -> Result<QueryResult, String> {
        let (tx, rx) = oneshot::channel();
        self.queue.push(DbJob {
            sql: sql.to_string(),
            params,
            reply: tx,
        })?;
        rx.await
            .map_err(|_| "Db2 worker dropped before replying".to_string())?
    }
}

impl Drop for Db2Pool {
    fn drop(&mut self) {
        self.queue.close();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        #[cfg(target_os = "aix")]
        aix_cli::free_env(self.henv);
    }
}

#[cfg(target_os = "aix")]
mod aix_cli {
    use super::{Db2Param, QueryResult};
    use std::ffi::{c_char, c_int, c_short, c_void};
    use std::ptr;

    pub type SqlSmallInt = c_short; // i16
    pub type SqlInteger = c_int; // i32 (EVEN ON 64-BIT IBM i PASE!)

    const SQL_SUCCESS: SqlInteger = 0;
    const SQL_SUCCESS_WITH_INFO: SqlInteger = 1;
    const SQL_NO_DATA_FOUND: SqlInteger = 100;

    const SQL_NULL_HDBC: SqlInteger = 0;
    const SQL_NULL_HSTMT: SqlInteger = 0;

    const SQL_NTS: SqlInteger = -3;
    const SQL_NULL_DATA: SqlInteger = -1;
    const SQL_FALSE: SqlInteger = 0;
    const SQL_TRUE: SqlInteger = 1;

    const SQL_DROP: SqlSmallInt = 1;
    const SQL_PARAM_INPUT: SqlSmallInt = 1;

    // Verified against IBM i 7.5 /QIBM/include/sqlcli.h
    const SQL_CHAR: SqlSmallInt = 1;
    const SQL_C_CHAR: SqlSmallInt = SQL_CHAR;
    const SQL_INTEGER: SqlSmallInt = 4;
    const SQL_C_LONG: SqlSmallInt = SQL_INTEGER;
    const SQL_VARCHAR: SqlSmallInt = 12;
    const SQL_BIGINT: SqlSmallInt = 19;

    const SQL_ATTR_COMMIT: SqlInteger = 0;
    const SQL_COMMIT_NONE: SqlInteger = 1;
    const SQL_ATTR_OUTPUT_NTS: SqlInteger = 10001;
    const SQL_ATTR_AUTOCOMMIT: SqlInteger = 10003;
    const SQL_ATTR_SERVER_MODE: SqlInteger = 10004;
    const SQL_ATTR_UTF8: SqlInteger = 10032;

    const MAX_RESULT_ROWS: usize = 10_000;
    const MAX_CELL_BYTES: usize = 1024 * 1024;
    const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;
    const FETCH_CHUNK_BYTES: usize = 2048;

    extern "C" {
        fn SQLOverrideCCSID400(ccsid: c_int) -> c_int;
        fn SQLAllocEnv(phenv: *mut SqlInteger) -> SqlInteger;
        fn SQLFreeEnv(henv: SqlInteger) -> SqlInteger;
        fn SQLSetEnvAttr(
            henv: SqlInteger,
            attr: SqlInteger,
            param: *mut c_void,
            len: SqlInteger,
        ) -> SqlInteger;
        fn SQLAllocConnect(henv: SqlInteger, phdbc: *mut SqlInteger) -> SqlInteger;
        fn SQLFreeConnect(hdbc: SqlInteger) -> SqlInteger;
        fn SQLSetConnectAttr(
            hdbc: SqlInteger,
            attr: SqlInteger,
            param: *mut c_void,
            len: SqlInteger,
        ) -> SqlInteger;
        fn SQLConnect(
            hdbc: SqlInteger,
            dsn: *const c_char,
            dsn_len: SqlSmallInt,
            uid: *const c_char,
            uid_len: SqlSmallInt,
            auth: *const c_char,
            auth_len: SqlSmallInt,
        ) -> SqlInteger;
        fn SQLDisconnect(hdbc: SqlInteger) -> SqlInteger;
        fn SQLAllocStmt(hdbc: SqlInteger, phstmt: *mut SqlInteger) -> SqlInteger;
        fn SQLFreeStmt(hstmt: SqlInteger, opt: SqlSmallInt) -> SqlInteger;
        fn SQLPrepare(
            hstmt: SqlInteger,
            sql: *const c_char,
            sql_len: SqlInteger,
        ) -> SqlInteger;
        fn SQLBindParameter(
            hstmt: SqlInteger,
            ipar: SqlSmallInt,
            f_param_type: SqlSmallInt,
            f_c_type: SqlSmallInt,
            f_sql_type: SqlSmallInt,
            p_len: SqlInteger,
            p_scale: SqlSmallInt,
            p_data: *mut c_void,
            cb_value_max: SqlInteger,
            pcb_value: *mut SqlInteger,
        ) -> SqlInteger;
        fn SQLExecute(hstmt: SqlInteger) -> SqlInteger;
        fn SQLExecDirect(
            hstmt: SqlInteger,
            sql: *const c_char,
            sql_len: SqlInteger,
        ) -> SqlInteger;
        fn SQLNumResultCols(hstmt: SqlInteger, pccol: *mut SqlSmallInt) -> SqlInteger;
        fn SQLRowCount(hstmt: SqlInteger, pcrow: *mut SqlInteger) -> SqlInteger;
        fn SQLDescribeCol(
            hstmt: SqlInteger,
            icol: SqlSmallInt,
            col_name: *mut c_char,
            col_name_max: SqlSmallInt,
            col_name_len: *mut SqlSmallInt,
            sql_type: *mut SqlSmallInt,
            col_def: *mut SqlInteger,
            scale: *mut SqlSmallInt,
            nullable: *mut SqlSmallInt,
        ) -> SqlInteger;
        fn SQLFetch(hstmt: SqlInteger) -> SqlInteger;
        fn SQLGetData(
            hstmt: SqlInteger,
            col: SqlSmallInt,
            c_type: SqlSmallInt,
            val: *mut c_void,
            max: SqlInteger,
            ind: *mut SqlInteger,
        ) -> SqlInteger;
        fn SQLError(
            henv: SqlInteger,
            hdbc: SqlInteger,
            hstmt: SqlInteger,
            sqlstate: *mut c_char,
            native_error: *mut SqlInteger,
            msg: *mut c_char,
            msg_max: SqlSmallInt,
            msg_len: *mut SqlSmallInt,
        ) -> SqlInteger;
    }

    fn is_ok(rc: SqlInteger) -> bool {
        rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO
    }

    struct Diag {
        sqlstate: String,
        native_code: i32,
        message: String,
    }

    fn read_diag(henv: SqlInteger, hdbc: SqlInteger, hstmt: SqlInteger) -> Option<Diag> {
        let mut state_buf = [0u8; 8];
        let mut msg_buf = [0u8; 512];
        let mut native: SqlInteger = 0;
        let mut msg_len: SqlSmallInt = 0;
        let rc = unsafe {
            SQLError(
                henv,
                hdbc,
                hstmt,
                state_buf.as_mut_ptr().cast::<c_char>(),
                &mut native,
                msg_buf.as_mut_ptr().cast::<c_char>(),
                msg_buf.len() as SqlSmallInt,
                &mut msg_len,
            )
        };
        if !is_ok(rc) {
            return None;
        }
        let state_end = state_buf.iter().position(|&b| b == 0).unwrap_or(5).min(5);
        let sqlstate = String::from_utf8_lossy(&state_buf[..state_end]).to_string();
        let mlen = (msg_len.max(0) as usize).min(msg_buf.len());
        let message = String::from_utf8_lossy(&msg_buf[..mlen])
            .trim_end_matches('\0')
            .trim()
            .to_string();
        Some(Diag {
            sqlstate,
            native_code: native as i32,
            message,
        })
    }

    fn format_sql_err(
        op: &str,
        rc: SqlInteger,
        henv: SqlInteger,
        hdbc: SqlInteger,
        hstmt: SqlInteger,
    ) -> String {
        if let Some(d) = read_diag(henv, hdbc, hstmt) {
            format!(
                "{op} failed (rc={rc}, SQLSTATE={}, SQLCODE={}): {}",
                d.sqlstate, d.native_code, d.message
            )
        } else {
            format!("{op} failed (rc={rc})")
        }
    }

    /// Self-contained heap-stable parameter descriptor for IBM i `SQLBindParameter`.
    /// Encapsulates all IBM i CLI binding quirks (non-null dummy buffer for NULL/empty,
    /// `SQL_NTS` for empty strings, stable heap address through `SQLExecute`).
    struct BoundParam {
        data: BoundData,
        ind: Box<SqlInteger>,
        c_type: SqlSmallInt,
        sql_type: SqlSmallInt,
        col_len: SqlInteger,
        cb_max: SqlInteger,
    }

    enum BoundData {
        Bytes(Box<[u8]>),
        Int(Box<SqlInteger>),
    }

    impl BoundParam {
        fn from_param(p: &Db2Param) -> Self {
            match p {
                Db2Param::Text(s) if s.is_empty() => Self {
                    data: BoundData::Bytes(vec![0u8].into_boxed_slice()),
                    ind: Box::new(SQL_NTS),
                    c_type: SQL_C_CHAR,
                    sql_type: SQL_VARCHAR,
                    col_len: 1,
                    cb_max: 1,
                },
                Db2Param::Text(s) => {
                    let len = s.len() as SqlInteger;
                    Self {
                        data: BoundData::Bytes(s.as_bytes().to_vec().into_boxed_slice()),
                        ind: Box::new(len),
                        c_type: SQL_C_CHAR,
                        sql_type: SQL_VARCHAR,
                        col_len: len,
                        cb_max: len,
                    }
                }
                Db2Param::Int(v) => {
                    let sz = std::mem::size_of::<SqlInteger>() as SqlInteger;
                    Self {
                        data: BoundData::Int(Box::new(*v as SqlInteger)),
                        ind: Box::new(sz),
                        c_type: SQL_C_LONG,
                        sql_type: SQL_INTEGER,
                        col_len: 10,
                        cb_max: sz,
                    }
                }
                Db2Param::BigInt(v) => {
                    let bytes = v.to_string().into_bytes();
                    let len = bytes.len() as SqlInteger;
                    Self {
                        data: BoundData::Bytes(bytes.into_boxed_slice()),
                        ind: Box::new(len),
                        c_type: SQL_C_CHAR,
                        sql_type: SQL_BIGINT,
                        col_len: 19,
                        cb_max: len,
                    }
                }
                Db2Param::Null => Self {
                    data: BoundData::Bytes(vec![0u8].into_boxed_slice()),
                    ind: Box::new(SQL_NULL_DATA),
                    c_type: SQL_C_CHAR,
                    sql_type: SQL_VARCHAR,
                    col_len: 1,
                    cb_max: 1,
                },
            }
        }

        unsafe fn bind(
            &mut self,
            henv: SqlInteger,
            hdbc: SqlInteger,
            hstmt: SqlInteger,
            ipar: SqlSmallInt,
        ) -> Result<(), String> {
            let ptr = match &mut self.data {
                BoundData::Bytes(b) => b.as_mut_ptr().cast::<c_void>(),
                BoundData::Int(v) => (&mut **v as *mut SqlInteger).cast::<c_void>(),
            };
            let rc = SQLBindParameter(
                hstmt,
                ipar,
                SQL_PARAM_INPUT,
                self.c_type,
                self.sql_type,
                self.col_len,
                0,
                ptr,
                self.cb_max,
                &mut *self.ind,
            );
            if !is_ok(rc) {
                return Err(format_sql_err("SQLBindParameter", rc, henv, hdbc, hstmt));
            }
            Ok(())
        }
    }

    pub fn init_utf8_server_mode_henv() -> Result<SqlInteger, String> {
        unsafe {
            let rc_ccsid = SQLOverrideCCSID400(1208);
            if rc_ccsid != 0 {
                return Err(format!("SQLOverrideCCSID400(1208) failed: rc={rc_ccsid}"));
            }
            let mut henv: SqlInteger = 0;
            let rc = SQLAllocEnv(&mut henv);
            if !is_ok(rc) {
                return Err(format!("SQLAllocEnv failed: rc={rc}"));
            }

            let mut v_true: SqlInteger = SQL_TRUE;
            let mut v_false: SqlInteger = SQL_FALSE;
            let p_true = (&mut v_true as *mut SqlInteger).cast::<c_void>();
            let p_false = (&mut v_false as *mut SqlInteger).cast::<c_void>();

            // SQL_ATTR_OUTPUT_NTS = SQL_FALSE yields exact byte lengths without NUL insertion.
            for (name, attr, ptr) in [
                ("SQL_ATTR_SERVER_MODE", SQL_ATTR_SERVER_MODE, p_true),
                ("SQL_ATTR_UTF8", SQL_ATTR_UTF8, p_true),
                ("SQL_ATTR_OUTPUT_NTS", SQL_ATTR_OUTPUT_NTS, p_false),
            ] {
                let rc = SQLSetEnvAttr(henv, attr, ptr, 0);
                if !is_ok(rc) {
                    let msg = format_sql_err(name, rc, henv, SQL_NULL_HDBC, SQL_NULL_HSTMT);
                    let _ = SQLFreeEnv(henv);
                    return Err(msg);
                }
            }
            Ok(henv)
        }
    }

    pub fn free_env(henv: SqlInteger) {
        unsafe {
            let _ = SQLFreeEnv(henv);
        }
    }

    pub fn connect_local_worker(henv: SqlInteger) -> Result<SqlInteger, String> {
        unsafe {
            let mut hdbc: SqlInteger = 0;
            let rc = SQLAllocConnect(henv, &mut hdbc);
            if !is_ok(rc) {
                return Err(format_sql_err(
                    "SQLAllocConnect",
                    rc,
                    henv,
                    SQL_NULL_HDBC,
                    SQL_NULL_HSTMT,
                ));
            }

            let mut commit_none: SqlInteger = SQL_COMMIT_NONE;
            let mut v_true: SqlInteger = SQL_TRUE;
            for (name, attr, ptr) in [
                (
                    "SQL_ATTR_COMMIT",
                    SQL_ATTR_COMMIT,
                    (&mut commit_none as *mut SqlInteger).cast::<c_void>(),
                ),
                (
                    "SQL_ATTR_AUTOCOMMIT",
                    SQL_ATTR_AUTOCOMMIT,
                    (&mut v_true as *mut SqlInteger).cast::<c_void>(),
                ),
            ] {
                let rc = SQLSetConnectAttr(hdbc, attr, ptr, 0);
                if !is_ok(rc) {
                    let msg = format_sql_err(name, rc, henv, hdbc, SQL_NULL_HSTMT);
                    let _ = SQLFreeConnect(hdbc);
                    return Err(msg);
                }
            }

            let rc = SQLConnect(
                hdbc,
                b"*LOCAL\0".as_ptr().cast::<c_char>(),
                SQL_NTS as SqlSmallInt,
                ptr::null(),
                0,
                ptr::null(),
                0,
            );
            if !is_ok(rc) {
                let msg = format_sql_err("SQLConnect(*LOCAL)", rc, henv, hdbc, SQL_NULL_HSTMT);
                let _ = SQLFreeConnect(hdbc);
                return Err(msg);
            }
            Ok(hdbc)
        }
    }

    pub fn disconnect_worker(hdbc: SqlInteger) {
        unsafe {
            let _ = SQLDisconnect(hdbc);
            let _ = SQLFreeConnect(hdbc);
        }
    }

    struct StmtGuard(SqlInteger);
    impl Drop for StmtGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SQLFreeStmt(self.0, SQL_DROP);
            }
        }
    }

    pub fn execute_query(
        henv: SqlInteger,
        hdbc: SqlInteger,
        sql: &str,
        params: &[Db2Param],
    ) -> Result<QueryResult, String> {
        unsafe {
            let mut hstmt: SqlInteger = 0;
            let rc = SQLAllocStmt(hdbc, &mut hstmt);
            if !is_ok(rc) {
                return Err(format_sql_err(
                    "SQLAllocStmt",
                    rc,
                    henv,
                    hdbc,
                    SQL_NULL_HSTMT,
                ));
            }
            let _guard = StmtGuard(hstmt);

            let sql_bytes = sql.as_bytes();
            if params.is_empty() {
                let rc = SQLExecDirect(
                    hstmt,
                    sql_bytes.as_ptr().cast::<c_char>(),
                    sql_bytes.len() as SqlInteger,
                );
                if !is_ok(rc) && rc != SQL_NO_DATA_FOUND {
                    return Err(format_sql_err("SQLExecDirect", rc, henv, hdbc, hstmt));
                }
            } else {
                let rc = SQLPrepare(
                    hstmt,
                    sql_bytes.as_ptr().cast::<c_char>(),
                    sql_bytes.len() as SqlInteger,
                );
                if !is_ok(rc) {
                    return Err(format_sql_err("SQLPrepare", rc, henv, hdbc, hstmt));
                }

                let mut bound: Vec<BoundParam> =
                    params.iter().map(BoundParam::from_param).collect();
                for (i, b) in bound.iter_mut().enumerate() {
                    b.bind(henv, hdbc, hstmt, (i + 1) as SqlSmallInt)?;
                }

                let rc = SQLExecute(hstmt);
                drop(bound);
                if !is_ok(rc) && rc != SQL_NO_DATA_FOUND {
                    return Err(format_sql_err("SQLExecute", rc, henv, hdbc, hstmt));
                }
            }

            let mut row_count: SqlInteger = 0;
            let rc_rows = SQLRowCount(hstmt, &mut row_count);
            if !is_ok(rc_rows) {
                return Err(format_sql_err("SQLRowCount", rc_rows, henv, hdbc, hstmt));
            }

            let mut ncols: SqlSmallInt = 0;
            let rc = SQLNumResultCols(hstmt, &mut ncols);
            if !is_ok(rc) {
                return Err(format_sql_err("SQLNumResultCols", rc, henv, hdbc, hstmt));
            }
            if ncols <= 0 {
                return Ok(QueryResult {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    rows_affected: row_count as i32,
                });
            }

            let mut columns = Vec::with_capacity(ncols as usize);
            for col in 1..=ncols {
                let mut name_buf = [0u8; 129];
                let mut name_len: SqlSmallInt = 0;
                let mut sql_type: SqlSmallInt = 0;
                let mut col_def: SqlInteger = 0;
                let mut scale: SqlSmallInt = 0;
                let mut nullable: SqlSmallInt = 0;
                let rc = SQLDescribeCol(
                    hstmt,
                    col,
                    name_buf.as_mut_ptr().cast::<c_char>(),
                    name_buf.len() as SqlSmallInt,
                    &mut name_len,
                    &mut sql_type,
                    &mut col_def,
                    &mut scale,
                    &mut nullable,
                );
                if !is_ok(rc) {
                    return Err(format_sql_err("SQLDescribeCol", rc, henv, hdbc, hstmt));
                }
                let n = (name_len.max(0) as usize).min(name_buf.len());
                let raw = &name_buf[..n];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                let cname = String::from_utf8_lossy(&raw[..end]).trim().to_string();
                columns.push(if cname.is_empty() {
                    format!("COL_{col}")
                } else {
                    cname
                });
            }

            // Reuse one stack chunk buffer and one scratch Vec across all cells.
            let mut chunk = [0u8; FETCH_CHUNK_BYTES];
            let mut scratch = Vec::with_capacity(256);
            let mut rows = Vec::new();
            let mut total_bytes: usize = 0;

            loop {
                let rc = SQLFetch(hstmt);
                if rc == SQL_NO_DATA_FOUND {
                    break;
                }
                if !is_ok(rc) {
                    return Err(format_sql_err("SQLFetch", rc, henv, hdbc, hstmt));
                }
                if rows.len() >= MAX_RESULT_ROWS {
                    return Err(format!("result set exceeded {MAX_RESULT_ROWS} rows"));
                }

                let mut row = Vec::with_capacity(columns.len());
                for idx in 0..columns.len() {
                    let val = fetch_column_text(
                        henv,
                        hdbc,
                        hstmt,
                        (idx + 1) as SqlSmallInt,
                        &mut chunk,
                        &mut scratch,
                    )?;
                    if let Some(ref s) = val {
                        total_bytes = total_bytes.saturating_add(s.len());
                        if total_bytes > MAX_RESULT_BYTES {
                            return Err(format!(
                                "result set exceeded {MAX_RESULT_BYTES} byte budget"
                            ));
                        }
                    }
                    row.push(val);
                }
                rows.push(row);
            }

            Ok(QueryResult {
                columns,
                rows,
                rows_affected: row_count as i32,
            })
        }
    }

    unsafe fn fetch_column_text(
        henv: SqlInteger,
        hdbc: SqlInteger,
        hstmt: SqlInteger,
        col: SqlSmallInt,
        chunk: &mut [u8; FETCH_CHUNK_BYTES],
        scratch: &mut Vec<u8>,
    ) -> Result<Option<String>, String> {
        scratch.clear();
        let mut got_any = false;

        loop {
            let mut ind: SqlInteger = 0;
            let rc = SQLGetData(
                hstmt,
                col,
                SQL_C_CHAR,
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as SqlInteger,
                &mut ind,
            );
            if rc == SQL_NO_DATA_FOUND {
                break;
            }
            if !is_ok(rc) {
                return Err(format_sql_err("SQLGetData", rc, henv, hdbc, hstmt));
            }
            if ind == SQL_NULL_DATA {
                return Ok(None);
            }

            got_any = true;
            let cap = chunk.len();
            if rc == SQL_SUCCESS {
                let n = if ind >= 0 { (ind as usize).min(cap) } else { 0 };
                if scratch.len() + n > MAX_CELL_BYTES {
                    return Err(format!("column {col} exceeded {MAX_CELL_BYTES} bytes"));
                }
                scratch.extend_from_slice(&chunk[..n]);
                break;
            }

            let truncated = read_diag(henv, hdbc, hstmt)
                .map(|d| d.sqlstate == "01004")
                .unwrap_or(false);
            if truncated {
                if scratch.len() + cap > MAX_CELL_BYTES {
                    return Err(format!("column {col} exceeded {MAX_CELL_BYTES} bytes"));
                }
                scratch.extend_from_slice(&chunk[..cap]);
                continue;
            }

            let n = if ind >= 0 { (ind as usize).min(cap) } else { 0 };
            if scratch.len() + n > MAX_CELL_BYTES {
                return Err(format!("column {col} exceeded {MAX_CELL_BYTES} bytes"));
            }
            scratch.extend_from_slice(&chunk[..n]);
            break;
        }

        if !got_any {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(scratch).into_owned()))
    }
}
