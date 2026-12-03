mod db;
mod pase;
mod pgm_worker;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use db::{Db2Param, Db2Pool, QueryResult};
use pgm_worker::{
    ParamDirection, ParamSpec, PgmParam, PgmParamOut, PgmWorkerPool, SrvReturnSpec, WorkerRequest,
    WorkerResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Pre-built SQL statements for `<lib>.RSTITEM` so handlers do zero SQL string
/// formatting per request and library names are validated once at startup.
struct ItemTable {
    lib: String,
    list_sql: String,
    get_sql: String,
    insert_sql: String,
    update_sql: String,
    delete_sql: String,
}

impl ItemTable {
    fn new(lib: &str) -> Result<Self, String> {
        let clean = lib.trim().to_ascii_uppercase();
        if clean.is_empty()
            || clean.len() > 10
            || !clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'#' | b'$'))
        {
            return Err(format!("invalid IBM i library name: '{lib}'"));
        }
        let tbl = format!("{clean}.RSTITEM");
        Ok(Self {
            lib: clean,
            list_sql: format!(
                "SELECT ID, CODE, NAME, STOCK, PRICE, UPDATED_AT FROM {tbl} ORDER BY ID FETCH FIRST 200 ROWS ONLY"
            ),
            get_sql: format!(
                "SELECT ID, CODE, NAME, STOCK, PRICE, UPDATED_AT FROM {tbl} WHERE ID = ?"
            ),
            insert_sql: format!(
                "SELECT ID, CODE, NAME, STOCK, PRICE, UPDATED_AT FROM FINAL TABLE (INSERT INTO {tbl} (CODE, NAME, STOCK, PRICE) VALUES (?, ?, ?, CAST(? AS DECIMAL(9, 2))))"
            ),
            update_sql: format!(
                "UPDATE {tbl} SET NAME = ?, STOCK = ?, PRICE = CAST(? AS DECIMAL(9, 2)), UPDATED_AT = CURRENT_TIMESTAMP WHERE ID = ?"
            ),
            delete_sql: format!("DELETE FROM {tbl} WHERE ID = ?"),
        })
    }
}

#[derive(Clone)]
struct AppState {
    db: Arc<Db2Pool>,
    pgm: Arc<PgmWorkerPool>,
    items: Arc<ItemTable>,
}

#[derive(Serialize)]
struct RowsResp {
    rows: QueryResult,
}

#[derive(Deserialize)]
struct EchoInput {
    text: String,
    note: String,
    number: i32,
    amount: String,
}

impl EchoInput {
    fn into_pgm_params(self) -> Vec<PgmParam> {
        vec![
            PgmParam::by_ref(
                ParamDirection::InOut,
                ParamSpec::Char {
                    len: 20,
                    value: Some(self.text),
                },
            ),
            PgmParam::by_ref(
                ParamDirection::InOut,
                ParamSpec::Varchar {
                    max_len: 80,
                    prefix_bytes: 2,
                    value: Some(self.note),
                },
            ),
            PgmParam::by_ref(
                ParamDirection::InOut,
                ParamSpec::Int32 {
                    value: Some(self.number),
                },
            ),
            PgmParam::by_ref(
                ParamDirection::InOut,
                ParamSpec::Packed {
                    digits: 9,
                    scale: 2,
                    value: Some(self.amount),
                },
            ),
        ]
    }
}

#[derive(Deserialize)]
struct CreateItemInput {
    code: String,
    name: String,
    stock: i32,
    price: String,
}

#[derive(Deserialize)]
struct UpdateItemInput {
    name: String,
    stock: i32,
    price: String,
}

#[derive(Deserialize)]
struct QuoteInput {
    qty: i32,
}

#[derive(Serialize)]
struct HealthResp {
    status: &'static str,
    pid: u32,
    job_ccsid: i32,
    pase_ccsid: i32,
}

#[derive(Serialize)]
struct QuoteResp {
    id: i32,
    code: String,
    qty: i32,
    unit_price: String,
    total: String,
    status: String,
}

#[derive(Serialize)]
struct SrvQuoteResp {
    id: i32,
    code: String,
    qty: i32,
    unit_price: String,
    rc: i32,
    total: String,
    status: String,
    net_cents: i32,
}

fn main() {
    // MUST execute before Tokio or any threads start!
    if std::env::args().any(|a| a == "--pgm-worker") {
        pgm_worker::run_single_threaded_loop();
    }

    // Eagerly resolve libc symbols in libpaseat.a before spawning threads.
    pase::shim_init();

    let self_test = std::env::args().any(|a| a == "--self-test");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("failed to build Tokio runtime");

    if self_test {
        let ok = rt.block_on(run_self_test());
        std::process::exit(if ok { 0 } else { 1 });
    }

    rt.block_on(run_server());
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/db/ping", get(db_ping_handler))
        .route("/db/sysinfo", get(db_sysinfo_handler))
        .route("/items", get(list_items_handler).post(create_item_handler))
        .route(
            "/items/{id}",
            get(get_item_handler)
                .put(update_item_handler)
                .delete(delete_item_handler),
        )
        .route("/items/{id}/quote", post(quote_item_handler))
        .route("/items/{id}/srvquote", post(srvquote_item_handler))
        .route("/pgm/info", get(pgm_info_handler))
        .route("/pgm/echo", post(pgm_echo_handler))
        .with_state(state)
}

async fn health_handler() -> Json<HealthResp> {
    Json(HealthResp {
        status: "ok",
        pid: std::process::id(),
        job_ccsid: pase::job_ccsid(),
        pase_ccsid: pase::pase_ccsid(),
    })
}

async fn db_ping_handler(
    State(state): State<AppState>,
) -> Result<Json<RowsResp>, (StatusCode, String)> {
    let rows = state
        .db
        .query(
            "SELECT CURRENT SERVER AS SERVER, CURRENT USER AS USER_NAME, CURRENT TIMESTAMP AS TS FROM SYSIBM.SYSDUMMY1",
            vec![],
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(RowsResp { rows }))
}

async fn db_sysinfo_handler(
    State(state): State<AppState>,
) -> Result<Json<RowsResp>, (StatusCode, String)> {
    let rows = state
        .db
        .query(
            "SELECT OS_NAME, OS_VERSION, OS_RELEASE, HOST_NAME FROM SYSIBMADM.ENV_SYS_INFO",
            vec![],
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(RowsResp { rows }))
}

// --- CRUD endpoints on <APP_LIB>.RSTITEM ---

async fn list_items_handler(
    State(state): State<AppState>,
) -> Result<Json<RowsResp>, (StatusCode, String)> {
    let rows = state
        .db
        .query(&state.items.list_sql, vec![])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(RowsResp { rows }))
}

async fn create_item_handler(
    State(state): State<AppState>,
    Json(body): Json<CreateItemInput>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, String)> {
    let res = state
        .db
        .query(
            &state.items.insert_sql,
            vec![
                Db2Param::Text(body.code),
                Db2Param::Text(body.name),
                Db2Param::Int(body.stock),
                Db2Param::Text(body.price),
            ],
        )
        .await
        .map_err(|e| map_db_err(e))?;
    let row = res
        .row_ref(0)
        .ok_or((StatusCode::INTERNAL_SERVER_ERROR, "INSERT returned 0 rows".into()))?;
    let val = serde_json::to_value(&row).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok((StatusCode::CREATED, Json(val)))
}

async fn get_item_handler(
    State(state): State<AppState>,
    Path(id): Path<i32>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let res = state
        .db
        .query(&state.items.get_sql, vec![Db2Param::Int(id)])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let row = res
        .row_ref(0)
        .ok_or((StatusCode::NOT_FOUND, format!("item {id} not found")))?;
    let val = serde_json::to_value(&row).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(val))
}

async fn update_item_handler(
    State(state): State<AppState>,
    Path(id): Path<i32>,
    Json(body): Json<UpdateItemInput>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let upd = state
        .db
        .query(
            &state.items.update_sql,
            vec![
                Db2Param::Text(body.name),
                Db2Param::Int(body.stock),
                Db2Param::Text(body.price),
                Db2Param::Int(id),
            ],
        )
        .await
        .map_err(map_db_err)?;
    if upd.rows_affected == 0 {
        return Err((StatusCode::NOT_FOUND, format!("item {id} not found")));
    }
    let res = state
        .db
        .query(&state.items.get_sql, vec![Db2Param::Int(id)])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let row = res
        .row_ref(0)
        .ok_or((StatusCode::NOT_FOUND, format!("item {id} not found")))?;
    let val = serde_json::to_value(&row).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(val))
}

async fn delete_item_handler(
    State(state): State<AppState>,
    Path(id): Path<i32>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let res = state
        .db
        .query(&state.items.delete_sql, vec![Db2Param::Int(id)])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if res.rows_affected == 0 {
        return Err((StatusCode::NOT_FOUND, format!("item {id} not found")));
    }
    Ok(Json(json!({ "deleted": true, "id": id })))
}

/// Live Db2 + Direct ILE `_PGMCALL` combo endpoint: reads item price from Db2,
/// then invokes `<APP_LIB>/RSTPRICE` directly via `--pgm-worker`.
async fn quote_item_handler(
    State(state): State<AppState>,
    Path(id): Path<i32>,
    Json(body): Json<QuoteInput>,
) -> Result<Json<QuoteResp>, (StatusCode, String)> {
    let res = state
        .db
        .query(&state.items.get_sql, vec![Db2Param::Int(id)])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if res.rows.is_empty() {
        return Err((StatusCode::NOT_FOUND, format!("item {id} not found")));
    }
    let code = res
        .get(0, "CODE")
        .and_then(|v| v.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    let unit_price = res
        .get(0, "PRICE")
        .and_then(|v| v.as_deref())
        .unwrap_or("0.00")
        .trim()
        .to_string();

    let req = WorkerRequest::PgmCall {
        lib: state.items.lib.clone(),
        pgm: "RSTPRICE".to_string(),
        params: vec![
            PgmParam::by_ref(
                ParamDirection::In,
                ParamSpec::Char {
                    len: 20,
                    value: Some(code.clone()),
                },
            ),
            PgmParam::by_ref(ParamDirection::In, ParamSpec::Int32 { value: Some(body.qty) }),
            PgmParam::by_ref(
                ParamDirection::In,
                ParamSpec::Packed {
                    digits: 9,
                    scale: 2,
                    value: Some(unit_price.clone()),
                },
            ),
            PgmParam::by_ref(
                ParamDirection::Out,
                ParamSpec::Packed {
                    digits: 11,
                    scale: 2,
                    value: None,
                },
            ),
            PgmParam::by_ref(
                ParamDirection::Out,
                ParamSpec::Varchar {
                    max_len: 40,
                    prefix_bytes: 2,
                    value: None,
                },
            ),
        ],
    };

    match state.pgm.call(req).await {
        Ok(WorkerResponse::PgmCallResult { params }) => match params.as_slice() {
            [_, _, _, PgmParamOut::Packed { value: total }, PgmParamOut::Varchar { value: status }] => {
                Ok(Json(QuoteResp {
                    id,
                    code,
                    qty: body.qty,
                    unit_price,
                    total: total.clone(),
                    status: status.clone(),
                }))
            }
            _ => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "unexpected RSTPRICE output layout".into(),
            )),
        },
        Ok(WorkerResponse::Error { message }) => Err((StatusCode::BAD_GATEWAY, message)),
        Ok(other) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response: {other:?}"),
        )),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// Live Db2 + Direct ILE `*SRVPGM` (`_ILELOADX`/`_ILESYMX`/`_ILECALLX`) combo endpoint:
/// reads item from Db2, invokes `RSTCALC(QUOTE_ITEM)` (by-ref + int32 return) and
/// `RSTCALC(CALC_NET_CENTS)` (by-value int32 + int32 return).
async fn srvquote_item_handler(
    State(state): State<AppState>,
    Path(id): Path<i32>,
    Json(body): Json<QuoteInput>,
) -> Result<Json<SrvQuoteResp>, (StatusCode, String)> {
    let res = state
        .db
        .query(&state.items.get_sql, vec![Db2Param::Int(id)])
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if res.rows.is_empty() {
        return Err((StatusCode::NOT_FOUND, format!("item {id} not found")));
    }
    let code = res
        .get(0, "CODE")
        .and_then(|v| v.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    let unit_price = res
        .get(0, "PRICE")
        .and_then(|v| v.as_deref())
        .unwrap_or("0.00")
        .trim()
        .to_string();
    let unit_cents = parse_cents(&unit_price)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let quote_req = WorkerRequest::SrvPgmCall {
        lib: state.items.lib.clone(),
        srvpgm: "RSTCALC".to_string(),
        procedure: "QUOTE_ITEM".to_string(),
        params: vec![
            PgmParam::by_ref(
                ParamDirection::In,
                ParamSpec::Char {
                    len: 20,
                    value: Some(code.clone()),
                },
            ),
            PgmParam::by_ref(ParamDirection::In, ParamSpec::Int32 { value: Some(body.qty) }),
            PgmParam::by_ref(
                ParamDirection::In,
                ParamSpec::Packed {
                    digits: 9,
                    scale: 2,
                    value: Some(unit_price.clone()),
                },
            ),
            PgmParam::by_ref(
                ParamDirection::Out,
                ParamSpec::Packed {
                    digits: 11,
                    scale: 2,
                    value: None,
                },
            ),
            PgmParam::by_ref(
                ParamDirection::Out,
                ParamSpec::Varchar {
                    max_len: 40,
                    prefix_bytes: 2,
                    value: None,
                },
            ),
        ],
        return_spec: SrvReturnSpec::Int32,
    };

    let (rc, total, status) = match state.pgm.call(quote_req).await {
        Ok(WorkerResponse::SrvPgmCallResult {
            return_value: Some(PgmParamOut::Int32 { value: rc }),
            params,
        }) => match params.as_slice() {
            [_, _, _, PgmParamOut::Packed { value: total }, PgmParamOut::Varchar { value: status }] => {
                (rc, total.clone(), status.clone())
            }
            _ => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unexpected RSTCALC(QUOTE_ITEM) output layout".into(),
                ))
            }
        },
        Ok(WorkerResponse::Error { message }) => return Err((StatusCode::BAD_GATEWAY, message)),
        Ok(other) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("unexpected response: {other:?}"),
            ))
        }
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    };

    let cents_req = WorkerRequest::SrvPgmCall {
        lib: state.items.lib.clone(),
        srvpgm: "RSTCALC".to_string(),
        procedure: "CALC_NET_CENTS".to_string(),
        params: vec![
            PgmParam::by_val(ParamSpec::Int32 { value: Some(body.qty) }),
            PgmParam::by_val(ParamSpec::Int32 {
                value: Some(unit_cents),
            }),
        ],
        return_spec: SrvReturnSpec::Int32,
    };

    let net_cents = match state.pgm.call(cents_req).await {
        Ok(WorkerResponse::SrvPgmCallResult {
            return_value: Some(PgmParamOut::Int32 { value }),
            ..
        }) => value,
        Ok(WorkerResponse::Error { message }) => return Err((StatusCode::BAD_GATEWAY, message)),
        Ok(other) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("unexpected response: {other:?}"),
            ))
        }
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    };

    Ok(Json(SrvQuoteResp {
        id,
        code,
        qty: body.qty,
        unit_price,
        rc,
        total,
        status,
        net_cents,
    }))
}

fn parse_cents(decimal: &str) -> Result<i32, String> {
    let mut parts = decimal.trim().split('.');
    let whole: i32 = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| format!("invalid price '{decimal}'"))?;
    let frac_str = parts.next().unwrap_or("00");
    let padded = format!("{frac_str:0<2}");
    let frac: i32 = padded[..2]
        .parse()
        .map_err(|_| format!("invalid price fraction '{decimal}'"))?;
    Ok(whole * 100 + if whole < 0 { -frac } else { frac })
}

fn map_db_err(e: String) -> (StatusCode, String) {
    if e.contains("SQLSTATE=23505") {
        (StatusCode::CONFLICT, e)
    } else if e.contains("SQLSTATE=22") {
        (StatusCode::BAD_REQUEST, e)
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, e)
    }
}

async fn pgm_info_handler(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    match state.pgm.call(WorkerRequest::Info).await {
        Ok(resp) => Ok(Json(serde_json::to_value(resp).unwrap())),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

async fn pgm_echo_handler(
    State(state): State<AppState>,
    Json(body): Json<EchoInput>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let req = WorkerRequest::PgmCall {
        lib: state.items.lib.clone(),
        pgm: "RSTECHO".to_string(),
        params: body.into_pgm_params(),
    };
    match state.pgm.call(req).await {
        Ok(WorkerResponse::PgmCallResult { params }) => Ok(Json(json!({ "params": params }))),
        Ok(WorkerResponse::Error { message }) => Err((StatusCode::BAD_GATEWAY, message)),
        Ok(other) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("unexpected response: {other:?}"),
        )),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

async fn run_server() {
    let bind_addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| {
        let port = std::env::var("PORT").unwrap_or_else(|_| "10022".to_string());
        format!("127.0.0.1:{port}")
    });
    let app_lib = std::env::var("APP_LIB")
        .or_else(|_| std::env::var("ECHO_LIB"))
        .unwrap_or_else(|_| "ROBKRAUDY1".to_string());
    let items = Arc::new(ItemTable::new(&app_lib).expect("invalid APP_LIB"));
    let init_libl = std::env::var("PGM_LIBL").ok().map(|s| {
        s.split_whitespace()
            .map(|w| w.to_string())
            .collect::<Vec<_>>()
    });

    let db = Arc::new(Db2Pool::new(2).expect("failed to initialize Db2Pool"));
    let pgm = Arc::new(
        PgmWorkerPool::new(2, init_libl)
            .await
            .expect("failed to initialize PgmWorkerPool"),
    );

    let state = AppState {
        db,
        pgm: Arc::clone(&pgm),
        items,
    };
    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {bind_addr}: {e}"));
    println!(
        "ibmi-axum-app listening on {} (pid={}, job_ccsid={}, pase_ccsid={}, lib={})",
        listener.local_addr().unwrap(),
        std::process::id(),
        pase::job_ccsid(),
        pase::pase_ccsid(),
        app_lib
    );

    let shutdown_pgm = Arc::clone(&pgm);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            println!("Shutting down gracefully...");
            shutdown_pgm.shutdown().await;
        })
        .await
        .expect("axum serve error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

// --- End-to-End Self-Test Suite ---

async fn run_self_test() -> bool {
    let mut failures = Vec::new();
    let app_lib = std::env::var("APP_LIB")
        .or_else(|_| std::env::var("ECHO_LIB"))
        .unwrap_or_else(|_| "ROBKRAUDY1".to_string());
    let items = match ItemTable::new(&app_lib) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            println!("[FAIL] item_table: {e}");
            return false;
        }
    };

    println!(
        "=== rust-pase self-test (pid={}, job_ccsid={}, pase_ccsid={}) ===",
        std::process::id(),
        pase::job_ccsid(),
        pase::pase_ccsid()
    );

    match test_posix_shims() {
        Ok(msg) => println!("[PASS] posix_shims: {msg}"),
        Err(e) => {
            println!("[FAIL] posix_shims: {e}");
            failures.push("posix_shims");
        }
    }

    match test_ccsid_iconv() {
        Ok(msg) => println!("[PASS] iconv_ccsid: {msg}"),
        Err(e) => {
            println!("[FAIL] iconv_ccsid: {e}");
            failures.push("iconv_ccsid");
        }
    }

    let db = match Db2Pool::new(2) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            println!("[FAIL] db2_init: {e}");
            return false;
        }
    };
    match test_db2(&db).await {
        Ok(msg) => println!("[PASS] db2_sql_cli: {msg}"),
        Err(e) => {
            println!("[FAIL] db2_sql_cli: {e}");
            failures.push("db2_sql_cli");
        }
    }

    let pgm = match PgmWorkerPool::new(2, None).await {
        Ok(p) => Arc::new(p),
        Err(e) => {
            println!("[FAIL] pgm_pool_init: {e}");
            return false;
        }
    };
    match test_pgm_worker(&pgm, &items.lib).await {
        Ok(msg) => println!("[PASS] pgm_worker_ile: {msg}"),
        Err(e) => {
            println!("[FAIL] pgm_worker_ile: {e}");
            failures.push("pgm_worker_ile");
        }
    }

    match test_axum_http(Arc::clone(&db), Arc::clone(&pgm), items).await {
        Ok(msg) => println!("[PASS] axum_http_mio: {msg}"),
        Err(e) => {
            println!("[FAIL] axum_http_mio: {e}");
            failures.push("axum_http_mio");
        }
    }

    pgm.shutdown().await;
    drop(db);

    if failures.is_empty() {
        println!("=== ALL SELF-TESTS PASSED ===");
        true
    } else {
        println!("=== SELF-TESTS FAILED: {:?} ===", failures);
        false
    }
}

fn test_posix_shims() -> Result<String, String> {
    let base = std::env::temp_dir().join(format!("rust_pase_test_{}", std::process::id()));
    let nested = base.join("a").join("b");
    std::fs::create_dir_all(&nested).map_err(|e| format!("create_dir_all: {e}"))?;
    let file_path = nested.join("hello.txt");
    std::fs::write(&file_path, b"pase-ok").map_err(|e| format!("write: {e}"))?;

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&nested).map_err(|e| format!("read_dir: {e}"))? {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        let meta = entry.metadata().map_err(|e| format!("entry.metadata: {e}"))?;
        entries.push((entry.file_name().to_string_lossy().to_string(), meta.len()));
    }
    if entries != vec![("hello.txt".to_string(), 7)] {
        return Err(format!("unexpected read_dir entries: {entries:?}"));
    }

    let mut dir_file = std::fs::File::open(&nested).map_err(|e| format!("open dir: {e}"))?;
    let mut buf = [0u8; 8];
    match std::io::Read::read(&mut dir_file, &mut buf) {
        Ok(_) => return Err("read() on directory unexpectedly succeeded".into()),
        Err(e) => {
            #[cfg(target_os = "aix")]
            if e.raw_os_error() != Some(21) /* EISDIR on AIX */ {
                return Err(format!(
                    "read(dir) expected EISDIR(21), got {e} ({:?})",
                    e.raw_os_error()
                ));
            }
            let _ = e;
        }
    }

    let out = std::process::Command::new("/QOpenSys/usr/bin/uname")
        .arg("-s")
        .output()
        .or_else(|_| std::process::Command::new("uname").arg("-s").output())
        .map_err(|e| format!("Command::spawn(uname): {e}"))?;
    if !out.status.success() {
        return Err(format!("uname exited with {}", out.status));
    }
    let uname = String::from_utf8_lossy(&out.stdout).trim().to_string();

    std::fs::remove_dir_all(&base).map_err(|e| format!("remove_dir_all: {e}"))?;
    if base.exists() {
        return Err("remove_dir_all left directory behind".into());
    }

    Ok(format!(
        "read_dir + fstatat64 + EISDIR + spawn({uname}) + remove_dir_all OK"
    ))
}

fn test_ccsid_iconv() -> Result<String, String> {
    let job = pase::job_ccsid();
    let sample = "Rust[PASE]{OK} #$@ äöüÄÖÜß";
    let ebcdic = pase::utf8_to_job_ebcdic(sample, job)?;
    let back = pase::job_ebcdic_to_utf8(&ebcdic, job)?;
    if back != sample {
        return Err(format!("roundtrip mismatch: got '{back}', expected '{sample}'"));
    }

    // Force E2BIG buffer growth (initial_cap = 4 bytes) in both directions
    let big = "äöüß[]{}".repeat(120);
    let big_e = pase::ccsid_convert_with_initial_cap(pase::CCSID_UTF8, job, big.as_bytes(), 4)?;
    let big_back_bytes = pase::ccsid_convert_with_initial_cap(job, pase::CCSID_UTF8, &big_e, 4)?;
    let big_back = String::from_utf8(big_back_bytes).map_err(|e| format!("utf8: {e}"))?;
    if big_back != big {
        return Err("large iconv E2BIG roundtrip mismatch".into());
    }

    #[cfg(target_os = "aix")]
    {
        if pase::utf8_to_job_ebcdic("🦀", job).is_ok() {
            return Err("expected unrepresentable emoji to fail conversion to EBCDIC".into());
        }
    }

    Ok(format!(
        "CCSID {job} roundtrip + forced-E2BIG({}) + EILSEQ guard OK",
        big.len()
    ))
}

async fn test_db2(db: &Db2Pool) -> Result<String, String> {
    let sys = db
        .query(
            "SELECT CURRENT SERVER AS SRV, CURRENT USER AS USR, OS_VERSION, OS_RELEASE FROM SYSIBMADM.ENV_SYS_INFO",
            vec![],
        )
        .await?;
    let srv = sys
        .get(0, "SRV")
        .and_then(|v| v.as_deref())
        .ok_or_else(|| format!("missing SRV in ENV_SYS_INFO: {:?}", sys.columns))?;
    let usr = sys
        .get(0, "USR")
        .and_then(|v| v.as_deref())
        .ok_or_else(|| format!("missing USR in ENV_SYS_INFO: {:?}", sys.columns))?;
    let ver = sys
        .get(0, "OS_VERSION")
        .and_then(|v| v.as_deref())
        .ok_or_else(|| format!("missing OS_VERSION in ENV_SYS_INFO: {:?}", sys.columns))?;
    let rel = sys
        .get(0, "OS_RELEASE")
        .and_then(|v| v.as_deref())
        .ok_or_else(|| format!("missing OS_RELEASE in ENV_SYS_INFO: {:?}", sys.columns))?;

    let long_val = "A".repeat(2500);
    let param_res = db
        .query(
            "SELECT CAST(? AS VARCHAR(3000)) AS P_LONG, LENGTH(CAST(? AS VARCHAR(3000))) AS P_LEN, CAST(? AS INTEGER) AS P_INT, CAST(? AS BIGINT) AS P_BIG, CAST(? AS VARCHAR(20)) AS P_NULL, CAST(? AS VARCHAR(20)) AS P_EMPTY, '' AS LIT_EMPTY FROM SYSIBM.SYSDUMMY1",
            vec![
                Db2Param::Text(long_val.clone()),
                Db2Param::Text(long_val.clone()),
                Db2Param::Int(42),
                Db2Param::BigInt(9_000_000_000_007),
                Db2Param::Null,
                Db2Param::Text(String::new()),
            ],
        )
        .await?;
    if param_res.get(0, "P_LEN").and_then(|v| v.as_deref()).map(|s| s.trim()) != Some("2500") {
        return Err(format!("P_LEN mismatch: {:?}", param_res.get(0, "P_LEN")));
    }
    if param_res.get(0, "P_LONG").and_then(|v| v.as_deref()) != Some(long_val.as_str()) {
        return Err(format!(
            "P_LONG mismatch: len={:?}",
            param_res.get(0, "P_LONG").and_then(|v| v.as_deref()).map(|s| s.len())
        ));
    }
    if param_res.get(0, "P_INT").and_then(|v| v.as_deref()).map(|s| s.trim()) != Some("42") {
        return Err(format!("P_INT mismatch: {:?}", param_res.get(0, "P_INT")));
    }
    if param_res.get(0, "P_BIG").and_then(|v| v.as_deref()).map(|s| s.trim()) != Some("9000000000007")
    {
        return Err(format!("P_BIG mismatch: {:?}", param_res.get(0, "P_BIG")));
    }
    if param_res.get(0, "P_NULL") != Some(&None) {
        return Err(format!("P_NULL expected null, got {:?}", param_res.get(0, "P_NULL")));
    }
    if param_res.get(0, "P_EMPTY").and_then(|v| v.as_deref()) != Some("") {
        return Err(format!(
            "P_EMPTY expected '', got {:?} (LIT_EMPTY={:?})",
            param_res.get(0, "P_EMPTY"),
            param_res.get(0, "LIT_EMPTY")
        ));
    }
    if param_res.get(0, "LIT_EMPTY").and_then(|v| v.as_deref()) != Some("") {
        return Err(format!(
            "LIT_EMPTY expected '', got {:?}",
            param_res.get(0, "LIT_EMPTY")
        ));
    }

    Ok(format!(
        "server={srv} user={usr} IBMi={ver}.{rel}, params+NULL+empty+2500B truncation OK"
    ))
}

async fn test_pgm_worker(pgm: &PgmWorkerPool, lib: &str) -> Result<String, String> {
    let info = pgm.call(WorkerRequest::Info).await?;
    let worker_pid = match info {
        WorkerResponse::Info { pid, job_ccsid, .. } => {
            if pid == std::process::id() {
                return Err("worker PID equals parent PID".into());
            }
            (pid, job_ccsid)
        }
        other => return Err(format!("unexpected Info response: {other:?}")),
    };

    match pgm
        .call(WorkerRequest::Chglibl {
            libs: vec![lib.to_string(), "QGPL".to_string()],
        })
        .await?
    {
        WorkerResponse::Ok => {}
        other => return Err(format!("CHGLIBL failed: {other:?}")),
    }

    let resp = pgm
        .call(WorkerRequest::PgmCall {
            lib: lib.to_string(),
            pgm: "RSTECHO".to_string(),
            params: vec![
                PgmParam::by_ref(
                    ParamDirection::InOut,
                    ParamSpec::Char {
                        len: 20,
                        value: Some("RUST".to_string()),
                    },
                ),
                PgmParam::by_ref(
                    ParamDirection::InOut,
                    ParamSpec::Varchar {
                        max_len: 80,
                        prefix_bytes: 2,
                        value: Some("Hello PASE".to_string()),
                    },
                ),
                PgmParam::by_ref(ParamDirection::InOut, ParamSpec::Int32 { value: Some(21) }),
                PgmParam::by_ref(
                    ParamDirection::InOut,
                    ParamSpec::Packed {
                        digits: 9,
                        scale: 2,
                        value: Some("10.50".to_string()),
                    },
                ),
            ],
        })
        .await?;

    let pgm_summary = match resp {
        WorkerResponse::PgmCallResult { params } => {
            let summary = serde_json::to_string(&params).unwrap();
            let ok = matches!(
                params.as_slice(),
                [
                    PgmParamOut::Char { value: c },
                    PgmParamOut::Varchar { value: v },
                    PgmParamOut::Int32 { value: 43 },
                    PgmParamOut::Packed { value: p },
                ] if c == "ILE:RUST" && v == "Hello PASE [OK]" && p == "11.75"
            );
            if !ok {
                return Err(format!("RSTECHO returned unexpected values: {summary}"));
            }
            summary
        }
        other => return Err(format!("RSTECHO call failed: {other:?}")),
    };

    // Direct ILE *SRVPGM by-value call: RSTCALC(CALC_NET_CENTS(12, 2000)) -> 24840
    let srv_val = pgm
        .call(WorkerRequest::SrvPgmCall {
            lib: lib.to_string(),
            srvpgm: "RSTCALC".to_string(),
            procedure: "CALC_NET_CENTS".to_string(),
            params: vec![
                PgmParam::by_val(ParamSpec::Int32 { value: Some(12) }),
                PgmParam::by_val(ParamSpec::Int32 { value: Some(2000) }),
            ],
            return_spec: SrvReturnSpec::Int32,
        })
        .await?;
    match srv_val {
        WorkerResponse::SrvPgmCallResult {
            return_value: Some(PgmParamOut::Int32 { value: 24840 }),
            ..
        } => {}
        other => {
            return Err(format!(
                "RSTCALC(CALC_NET_CENTS) expected 24840, got {other:?}"
            ))
        }
    }

    // Direct ILE *SRVPGM by-reference call: RSTCALC(QUOTE_ITEM) -> rc=0, 248.40, SRVPGM:...
    let srv_ref = pgm
        .call(WorkerRequest::SrvPgmCall {
            lib: lib.to_string(),
            srvpgm: "RSTCALC".to_string(),
            procedure: "QUOTE_ITEM".to_string(),
            params: vec![
                PgmParam::by_ref(
                    ParamDirection::In,
                    ParamSpec::Char {
                        len: 20,
                        value: Some("ITEM1".to_string()),
                    },
                ),
                PgmParam::by_ref(ParamDirection::In, ParamSpec::Int32 { value: Some(12) }),
                PgmParam::by_ref(
                    ParamDirection::In,
                    ParamSpec::Packed {
                        digits: 9,
                        scale: 2,
                        value: Some("20.00".to_string()),
                    },
                ),
                PgmParam::by_ref(
                    ParamDirection::Out,
                    ParamSpec::Packed {
                        digits: 11,
                        scale: 2,
                        value: None,
                    },
                ),
                PgmParam::by_ref(
                    ParamDirection::Out,
                    ParamSpec::Varchar {
                        max_len: 40,
                        prefix_bytes: 2,
                        value: None,
                    },
                ),
            ],
            return_spec: SrvReturnSpec::Int32,
        })
        .await?;
    match srv_ref {
        WorkerResponse::SrvPgmCallResult {
            return_value: Some(PgmParamOut::Int32 { value: 0 }),
            params,
        } => {
            let ok = matches!(
                params.as_slice(),
                [_, _, _, PgmParamOut::Packed { value: total }, PgmParamOut::Varchar { value: status }]
                    if total == "248.40" && status == "SRVPGM:ITEM1 BULK10+IVA15"
            );
            if !ok {
                return Err(format!("RSTCALC(QUOTE_ITEM) unexpected params: {params:?}"));
            }
        }
        other => return Err(format!("RSTCALC(QUOTE_ITEM) failed: {other:?}")),
    }

    Ok(format!(
        "worker_pid={} ccsid={} CHGLIBL + _PGMCALL({lib}/RSTECHO) + _ILECALLX({lib}/RSTCALC:CALC_NET_CENTS,QUOTE_ITEM) => {pgm_summary}",
        worker_pid.0, worker_pid.1
    ))
}

async fn test_axum_http(
    db: Arc<Db2Pool>,
    pgm: Arc<PgmWorkerPool>,
    items: Arc<ItemTable>,
) -> Result<String, String> {
    let app = build_router(AppState { db, pgm, items });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind 127.0.0.1:0: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    for i in 0..10 {
        let body = http_get(addr, "/health").await?;
        if !body.contains("\"status\":\"ok\"") {
            return Err(format!("seq /health #{i} bad body: {body}"));
        }
    }

    let mut handles = Vec::new();
    for i in 0..8 {
        let path = match i % 3 {
            0 => "/health",
            1 => "/db/ping",
            _ => "/pgm/info",
        };
        handles.push(tokio::spawn(async move { http_get(addr, path).await }));
    }
    for (i, h) in handles.into_iter().enumerate() {
        let body = h
            .await
            .map_err(|e| format!("join task {i}: {e}"))?
            .map_err(|e| format!("concurrent req {i}: {e}"))?;
        if body.is_empty() {
            return Err(format!("concurrent req {i} empty body"));
        }
    }

    let post_body = r#"{"text":"HTTP","note":"Via Axum","number":5,"amount":"2.50"}"#;
    let echo_resp = http_post_json(addr, "/pgm/echo", post_body).await?;
    if !echo_resp.contains("ILE:HTTP")
        || !echo_resp.contains("Via Axum [OK]")
        || !echo_resp.contains("3.75")
    {
        return Err(format!("POST /pgm/echo unexpected body: {echo_resp}"));
    }

    let _ = tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;

    Ok("10 sequential + 8 concurrent GET + POST /pgm/echo OK".into())
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> Result<String, String> {
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    http_exchange(addr, req.as_bytes()).await
}

async fn http_post_json(
    addr: std::net::SocketAddr,
    path: &str,
    json_body: &str,
) -> Result<String, String> {
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
        json_body.len()
    );
    http_exchange(addr, req.as_bytes()).await
}

async fn http_exchange(addr: std::net::SocketAddr, req: &[u8]) -> Result<String, String> {
    let fut = async {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| format!("connect {addr}: {e}"))?;
        stream
            .write_all(req)
            .await
            .map_err(|e| format!("write req: {e}"))?;
        let mut resp = Vec::new();
        stream
            .read_to_end(&mut resp)
            .await
            .map_err(|e| format!("read resp: {e}"))?;
        let text = String::from_utf8_lossy(&resp).to_string();
        if !text.starts_with("HTTP/1.1 200") {
            return Err(format!("non-200 HTTP response: {text}"));
        }
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        Ok(body)
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), fut)
        .await
        .map_err(|_| "HTTP request timed out (possible mio poll stall)".to_string())?
}
