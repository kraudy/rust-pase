use crate::pase;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, Semaphore};

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_PGM_PARAMS: usize = 32;
const MAX_PGM_TOTAL_BYTES: usize = 1024 * 1024;
const SCRATCH_SHRINK_THRESHOLD: usize = 16 * 1024;
const MAX_PENDING_CALLS: usize = 64;
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

fn default_varchar_prefix() -> u8 {
    2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamDirection {
    In,
    Out,
    InOut,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PassBy {
    #[default]
    Ref,
    Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParamSpec {
    Char {
        len: usize,
        #[serde(default)]
        value: Option<String>,
    },
    Varchar {
        max_len: usize,
        #[serde(default = "default_varchar_prefix")]
        prefix_bytes: u8,
        #[serde(default)]
        value: Option<String>,
    },
    Int32 {
        #[serde(default)]
        value: Option<i32>,
    },
    Int64 {
        #[serde(default)]
        value: Option<i64>,
    },
    Packed {
        digits: u8,
        scale: u8,
        #[serde(default)]
        value: Option<String>,
    },
    RawHex {
        len: usize,
        #[serde(default)]
        hex: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PgmParam {
    pub direction: ParamDirection,
    #[serde(default)]
    pub pass_by: PassBy,
    #[serde(flatten)]
    pub spec: ParamSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SrvReturnSpec {
    Void,
    Int32,
    Int64,
    Packed {
        digits: u8,
        scale: u8,
    },
    Char {
        len: usize,
    },
    Varchar {
        max_len: usize,
        #[serde(default = "default_varchar_prefix")]
        prefix_bytes: u8,
    },
}

impl SrvReturnSpec {
    fn ile_result_type_and_len(&self) -> Result<(i16, usize), String> {
        match self {
            SrvReturnSpec::Void => Ok((pase::RESULT_VOID, 0)),
            SrvReturnSpec::Int32 => Ok((pase::RESULT_INT32, 4)),
            SrvReturnSpec::Int64 => Ok((pase::RESULT_INT64, 8)),
            SrvReturnSpec::Packed { digits, scale } => {
                if *digits == 0 || *digits > 31 || *scale > *digits {
                    return Err(format!("invalid return PACKED({digits},{scale})"));
                }
                if *digits <= 15 {
                    Ok((pase::RESULT_PACKED15, 8))
                } else {
                    Ok((pase::RESULT_PACKED31, 16))
                }
            }
            SrvReturnSpec::Char { len } => {
                if *len == 0 || *len > i16::MAX as usize {
                    return Err(format!("invalid return CHAR({len})"));
                }
                Ok((*len as i16, *len))
            }
            SrvReturnSpec::Varchar {
                max_len,
                prefix_bytes,
            } => {
                if *prefix_bytes != 2 && *prefix_bytes != 4 {
                    return Err(format!("invalid return VARCHAR prefix_bytes {prefix_bytes}"));
                }
                let pfx = *prefix_bytes as usize;
                let max_allowed = i16::MAX as usize - pfx;
                if *max_len == 0 || *max_len > max_allowed {
                    return Err(format!("invalid return VARCHAR({max_len})"));
                }
                let total = pfx + *max_len;
                Ok((total as i16, total))
            }
        }
    }

    fn decode(&self, buf: &[u8], job_ccsid: i32) -> Result<Option<PgmParamOut>, String> {
        match self {
            SrvReturnSpec::Void => Ok(None),
            SrvReturnSpec::Int32 => {
                let arr: [u8; 4] = buf
                    .try_into()
                    .map_err(|_| "return INT32 size mismatch".to_string())?;
                Ok(Some(PgmParamOut::Int32 {
                    value: i32::from_be_bytes(arr),
                }))
            }
            SrvReturnSpec::Int64 => {
                let arr: [u8; 8] = buf
                    .try_into()
                    .map_err(|_| "return INT64 size mismatch".to_string())?;
                Ok(Some(PgmParamOut::Int64 {
                    value: i64::from_be_bytes(arr),
                }))
            }
            SrvReturnSpec::Packed { digits, scale } => {
                // RESULT_PACKED15 is 8 bytes (15 digits), RESULT_PACKED31 is 16 bytes (31 digits)
                let canon_digits = if *digits <= 15 { 15 } else { 31 };
                Ok(Some(PgmParamOut::Packed {
                    value: pase::decode_packed(buf, canon_digits, *scale)?,
                }))
            }
            SrvReturnSpec::Char { .. } => Ok(Some(PgmParamOut::Char {
                value: pase::decode_char(buf, job_ccsid)?,
            })),
            SrvReturnSpec::Varchar {
                max_len,
                prefix_bytes,
            } => Ok(Some(PgmParamOut::Varchar {
                value: pase::decode_varchar(buf, *max_len, *prefix_bytes, job_ccsid)?,
            })),
        }
    }
}

impl PgmParam {
    pub fn by_ref(direction: ParamDirection, spec: ParamSpec) -> Self {
        Self {
            direction,
            pass_by: PassBy::Ref,
            spec,
        }
    }

    pub fn by_val(spec: ParamSpec) -> Self {
        Self {
            direction: ParamDirection::In,
            pass_by: PassBy::Value,
            spec,
        }
    }

    /// Validate parameter geometry and return exact encoded buffer byte length
    /// BEFORE any allocation happens.
    fn encoded_len(&self) -> Result<usize, String> {
        match &self.spec {
            ParamSpec::Char { len, .. } => {
                if *len == 0 || *len > 65535 {
                    return Err(format!("invalid CHAR length {len}"));
                }
                Ok(*len)
            }
            ParamSpec::Varchar {
                max_len,
                prefix_bytes,
                ..
            } => {
                if *prefix_bytes != 2 && *prefix_bytes != 4 {
                    return Err(format!("VARCHAR prefix_bytes must be 2 or 4, got {prefix_bytes}"));
                }
                if *max_len == 0 || *max_len > 65535 {
                    return Err(format!("invalid VARCHAR max_len {max_len}"));
                }
                Ok(*prefix_bytes as usize + *max_len)
            }
            ParamSpec::Int32 { .. } => Ok(4),
            ParamSpec::Int64 { .. } => Ok(8),
            ParamSpec::Packed { digits, scale, .. } => {
                if *digits == 0 || *digits > 63 || *scale > *digits {
                    return Err(format!("invalid PACKED({digits},{scale}) specification"));
                }
                Ok((*digits as usize / 2) + 1)
            }
            ParamSpec::RawHex { len, .. } => {
                if *len == 0 || *len > 65535 {
                    return Err(format!("invalid RawHex length {len}"));
                }
                Ok(*len)
            }
        }
    }

    fn ile_arg_type(&self) -> Result<i16, String> {
        match self.pass_by {
            PassBy::Ref => Ok(pase::ARG_MEMPTR),
            PassBy::Value => {
                if self.direction != ParamDirection::In {
                    return Err("by-value *SRVPGM parameters must have direction='in'".into());
                }
                match &self.spec {
                    ParamSpec::Int32 { .. } => Ok(pase::ARG_INT32),
                    ParamSpec::Int64 { .. } => Ok(pase::ARG_INT64),
                    _ => Err("only Int32/Int64 support pass_by='value'".into()),
                }
            }
        }
    }

    fn encode(&self, job_ccsid: i32) -> Result<Vec<u8>, String> {
        let is_out_only = self.direction == ParamDirection::Out;
        match &self.spec {
            ParamSpec::Char { len, value } => {
                if *len == 0 || *len > 65535 {
                    return Err(format!("invalid CHAR length {len}"));
                }
                let text = if is_out_only { "" } else { value.as_deref().unwrap_or("") };
                pase::encode_char(text, *len, job_ccsid)
            }
            ParamSpec::Varchar {
                max_len,
                prefix_bytes,
                value,
            } => {
                if *max_len == 0 || *max_len > 65535 {
                    return Err(format!("invalid VARCHAR max_len {max_len}"));
                }
                let text = if is_out_only { "" } else { value.as_deref().unwrap_or("") };
                pase::encode_varchar(text, *max_len, *prefix_bytes, job_ccsid)
            }
            ParamSpec::Int32 { value } => {
                let v = if is_out_only { 0 } else { value.unwrap_or(0) };
                Ok(v.to_be_bytes().to_vec())
            }
            ParamSpec::Int64 { value } => {
                let v = if is_out_only { 0 } else { value.unwrap_or(0) };
                Ok(v.to_be_bytes().to_vec())
            }
            ParamSpec::Packed {
                digits,
                scale,
                value,
            } => {
                let v = if is_out_only { "0" } else { value.as_deref().unwrap_or("0") };
                pase::encode_packed(v, *digits, *scale)
            }
            ParamSpec::RawHex { len, hex } => {
                if *len == 0 || *len > 65535 {
                    return Err(format!("invalid RawHex length {len}"));
                }
                let mut buf = vec![0u8; *len];
                if !is_out_only {
                    if let Some(h) = hex {
                        let decoded = decode_hex(h)?;
                        if decoded.len() > *len {
                            return Err(format!("RawHex input {} > len {}", decoded.len(), len));
                        }
                        buf[..decoded.len()].copy_from_slice(&decoded);
                    }
                }
                Ok(buf)
            }
        }
    }

    fn decode(&self, buf: &[u8], job_ccsid: i32) -> Result<PgmParamOut, String> {
        match &self.spec {
            ParamSpec::Char { .. } => Ok(PgmParamOut::Char {
                value: pase::decode_char(buf, job_ccsid)?,
            }),
            ParamSpec::Varchar {
                max_len,
                prefix_bytes,
                ..
            } => Ok(PgmParamOut::Varchar {
                value: pase::decode_varchar(buf, *max_len, *prefix_bytes, job_ccsid)?,
            }),
            ParamSpec::Int32 { .. } => {
                let arr: [u8; 4] = buf
                    .try_into()
                    .map_err(|_| "INT32 buffer size mismatch".to_string())?;
                Ok(PgmParamOut::Int32 {
                    value: i32::from_be_bytes(arr),
                })
            }
            ParamSpec::Int64 { .. } => {
                let arr: [u8; 8] = buf
                    .try_into()
                    .map_err(|_| "INT64 buffer size mismatch".to_string())?;
                Ok(PgmParamOut::Int64 {
                    value: i64::from_be_bytes(arr),
                })
            }
            ParamSpec::Packed { digits, scale, .. } => Ok(PgmParamOut::Packed {
                value: pase::decode_packed(buf, *digits, *scale)?,
            }),
            ParamSpec::RawHex { .. } => Ok(PgmParamOut::RawHex {
                hex: encode_hex(buf),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PgmParamOut {
    Char { value: String },
    Varchar { value: String },
    Int32 { value: i32 },
    Int64 { value: i64 },
    Packed { value: String },
    RawHex { hex: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerRequest {
    Info,
    Qcmdexc {
        cmd: String,
    },
    Chglibl {
        libs: Vec<String>,
    },
    PgmCall {
        lib: String,
        pgm: String,
        params: Vec<PgmParam>,
    },
    SrvPgmCall {
        lib: String,
        srvpgm: String,
        procedure: String,
        params: Vec<PgmParam>,
        return_spec: SrvReturnSpec,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerResponse {
    Info {
        pid: u32,
        job_ccsid: i32,
        pase_ccsid: i32,
    },
    Ok,
    PgmCallResult {
        params: Vec<PgmParamOut>,
    },
    SrvPgmCallResult {
        return_value: Option<PgmParamOut>,
        params: Vec<PgmParamOut>,
    },
    Error {
        message: String,
    },
}

// --- Single-threaded child worker entrypoint ---

pub fn run_single_threaded_loop() -> ! {
    let (in_fd, out_fd) = match pase::isolate_stdio() {
        Ok(fds) => fds,
        Err(e) => {
            eprintln!("pgm-worker: {e}");
            std::process::exit(2);
        }
    };

    let job_ccsid = pase::job_ccsid();
    let pase_ccsid = pase::pase_ccsid();

    #[cfg(target_os = "aix")]
    if let Err(e) = pase::qcmdexc("CHGJOB INQMSGRPY(*DFT)", job_ccsid) {
        eprintln!("pgm-worker warning: CHGJOB INQMSGRPY(*DFT) failed: {e}");
    }

    let mut reader = unsafe { std::fs::File::from_raw_fd(in_fd) };
    let mut writer = unsafe { std::fs::File::from_raw_fd(out_fd) };
    // Reusable IPC scratch buffers (shrunk back after any oversized frame).
    let mut req_buf = Vec::with_capacity(1024);
    let mut resp_buf = Vec::with_capacity(1024);

    loop {
        match read_frame_into(&mut reader, &mut req_buf) {
            Ok(true) => {}
            Ok(false) => std::process::exit(0),
            Err(e) => {
                eprintln!("pgm-worker read error: {e}");
                std::process::exit(1);
            }
        }

        let resp = match serde_json::from_slice::<WorkerRequest>(&req_buf) {
            Ok(req) => handle_request(req, job_ccsid, pase_ccsid),
            Err(e) => WorkerResponse::Error {
                message: format!("invalid worker request JSON: {e}"),
            },
        };

        resp_buf.clear();
        if let Err(e) = serde_json::to_writer(&mut resp_buf, &resp) {
            eprintln!("pgm-worker serialize error: {e}");
            std::process::exit(1);
        }

        if let Err(e) = write_frame_sync(&mut writer, &resp_buf) {
            eprintln!("pgm-worker write error: {e}");
            std::process::exit(1);
        }

        maybe_shrink(&mut req_buf);
        maybe_shrink(&mut resp_buf);
    }
}

fn maybe_shrink(buf: &mut Vec<u8>) {
    if buf.capacity() > SCRATCH_SHRINK_THRESHOLD {
        buf.clear();
        buf.shrink_to(4096);
    }
}

fn handle_request(req: WorkerRequest, job_ccsid: i32, pase_ccsid: i32) -> WorkerResponse {
    match req {
        WorkerRequest::Info => WorkerResponse::Info {
            pid: std::process::id(),
            job_ccsid,
            pase_ccsid,
        },
        WorkerRequest::Qcmdexc { cmd } => match pase::qcmdexc(&cmd, job_ccsid) {
            Ok(()) => WorkerResponse::Ok,
            Err(message) => WorkerResponse::Error { message },
        },
        WorkerRequest::Chglibl { libs } => {
            if libs.is_empty() {
                return WorkerResponse::Error {
                    message: "CHGLIBL requires at least one library name".into(),
                };
            }
            for lib in &libs {
                if !is_valid_ibmi_name(lib) {
                    return WorkerResponse::Error {
                        message: format!("invalid IBM i library name: '{lib}'"),
                    };
                }
            }
            let list = libs
                .iter()
                .map(|s| s.trim().to_ascii_uppercase())
                .collect::<Vec<_>>()
                .join(" ");
            match pase::qcmdexc(&format!("CHGLIBL LIBL({list})"), job_ccsid) {
                Ok(()) => WorkerResponse::Ok,
                Err(message) => WorkerResponse::Error { message },
            }
        }
        WorkerRequest::PgmCall { lib, pgm, params } => {
            if !is_valid_ibmi_name(&lib) || !is_valid_ibmi_name(&pgm) {
                return WorkerResponse::Error {
                    message: format!("invalid program target '{lib}/{pgm}'"),
                };
            }
            match execute_pgmcall(&lib, &pgm, &params, job_ccsid) {
                Ok(out) => WorkerResponse::PgmCallResult { params: out },
                Err(message) => WorkerResponse::Error { message },
            }
        }
        WorkerRequest::SrvPgmCall {
            lib,
            srvpgm,
            procedure,
            params,
            return_spec,
        } => {
            if !is_valid_ibmi_name(&lib) || !is_valid_ibmi_name(&srvpgm) {
                return WorkerResponse::Error {
                    message: format!("invalid *SRVPGM target '{lib}/{srvpgm}'"),
                };
            }
            if !is_valid_ile_symbol(&procedure) {
                return WorkerResponse::Error {
                    message: format!("invalid *SRVPGM procedure name '{procedure}'"),
                };
            }
            match execute_srvpgm_call(&lib, &srvpgm, &procedure, &params, &return_spec, job_ccsid) {
                Ok((return_value, out)) => WorkerResponse::SrvPgmCallResult {
                    return_value,
                    params: out,
                },
                Err(message) => WorkerResponse::Error { message },
            }
        }
    }
}

fn is_valid_ibmi_name(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 10
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'#' | b'$' | b'*'))
}

fn is_valid_ile_symbol(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.len() <= 256 && t.bytes().all(|b| b >= 0x21 && b <= 0x7E)
}

fn validate_param_budget(params: &[PgmParam], extra_bytes: usize) -> Result<(), String> {
    if params.len() > MAX_PGM_PARAMS {
        return Err(format!(
            "too many parameters ({} > {MAX_PGM_PARAMS})",
            params.len()
        ));
    }
    let mut total_bytes: usize = extra_bytes;
    for p in params {
        total_bytes = total_bytes.saturating_add(p.encoded_len()?);
        if total_bytes > MAX_PGM_TOTAL_BYTES {
            return Err(format!(
                "parameter buffers exceed {MAX_PGM_TOTAL_BYTES} byte budget"
            ));
        }
    }
    Ok(())
}

fn execute_pgmcall(
    lib: &str,
    pgm: &str,
    params: &[PgmParam],
    job_ccsid: i32,
) -> Result<Vec<PgmParamOut>, String> {
    validate_param_budget(params, 0)?;

    let mut buffers = Vec::with_capacity(params.len());
    for p in params {
        buffers.push(p.encode(job_ccsid)?);
    }

    pase::pgmcall(lib, pgm, &mut buffers)?;

    let mut outputs = Vec::with_capacity(params.len());
    for (p, buf) in params.iter().zip(buffers.iter()) {
        outputs.push(p.decode(buf, job_ccsid)?);
    }
    Ok(outputs)
}

fn execute_srvpgm_call(
    lib: &str,
    srvpgm: &str,
    procedure: &str,
    params: &[PgmParam],
    return_spec: &SrvReturnSpec,
    job_ccsid: i32,
) -> Result<(Option<PgmParamOut>, Vec<PgmParamOut>), String> {
    let (result_type, ret_len) = return_spec.ile_result_type_and_len()?;
    validate_param_budget(params, ret_len)?;

    let mut arg_types = Vec::with_capacity(params.len());
    for p in params {
        arg_types.push(p.ile_arg_type()?);
    }

    let mut buffers = Vec::with_capacity(params.len());
    for p in params {
        buffers.push(p.encode(job_ccsid)?);
    }

    let mut ret_buf = vec![0u8; ret_len];
    pase::srvpgm_call(
        lib,
        srvpgm,
        procedure,
        &arg_types,
        &mut buffers,
        result_type,
        &mut ret_buf,
    )?;

    let ret_val = return_spec.decode(&ret_buf, job_ccsid)?;
    let mut outputs = Vec::with_capacity(params.len());
    for (p, buf) in params.iter().zip(buffers.iter()) {
        outputs.push(p.decode(buf, job_ccsid)?);
    }
    Ok((ret_val, outputs))
}

fn read_frame_into<R: Read>(r: &mut R, dst: &mut Vec<u8>) -> io::Result<bool> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} out of bounds (1..={MAX_FRAME_BYTES})"),
        ));
    }
    dst.resize(len, 0);
    r.read_exact(dst)?;
    Ok(true)
}

fn write_frame_sync<W: Write>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeds MAX_FRAME_BYTES",
        ));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let clean: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.len() % 2 != 0 {
        return Err("hex string must have even length".into());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_bytes().chunks_exact(2) {
        out.push((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex digit '{}'", b as char)),
    }
}

// --- Async parent pool (single-mutex state + reusable per-worker IPC buffers) ---

struct WorkerHandle {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    io_buf: Vec<u8>,
}

impl WorkerHandle {
    async fn spawn(init_libl: Option<&[String]>) -> Result<Self, String> {
        let exe = std::env::current_exe()
            .map_err(|e| format!("failed to locate current_exe: {e}"))?;
        let mut child = Command::new(exe)
            .arg("--pgm-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to spawn --pgm-worker: {e}"))?;

        let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("worker stdout unavailable")?;

        let mut handle = Self {
            child,
            stdin,
            stdout,
            io_buf: Vec::with_capacity(1024),
        };

        if let Some(libs) = init_libl {
            if !libs.is_empty() {
                match handle
                    .exchange(
                        &WorkerRequest::Chglibl { libs: libs.to_vec() },
                        DEFAULT_CALL_TIMEOUT,
                    )
                    .await?
                {
                    WorkerResponse::Ok => {}
                    WorkerResponse::Error { message } => {
                        handle.terminate().await;
                        return Err(format!("worker init CHGLIBL failed: {message}"));
                    }
                    other => {
                        handle.terminate().await;
                        return Err(format!("unexpected worker init response: {other:?}"));
                    }
                }
            }
        }
        Ok(handle)
    }

    async fn exchange(
        &mut self,
        req: &WorkerRequest,
        timeout: Duration,
    ) -> Result<WorkerResponse, String> {
        self.io_buf.clear();
        serde_json::to_writer(&mut self.io_buf, req)
            .map_err(|e| format!("serialize worker request: {e}"))?;
        if self.io_buf.len() > MAX_FRAME_BYTES {
            maybe_shrink(&mut self.io_buf);
            return Err("worker request exceeds MAX_FRAME_BYTES".into());
        }

        let fut = async {
            let len = (self.io_buf.len() as u32).to_be_bytes();
            self.stdin
                .write_all(&len)
                .await
                .map_err(|e| format!("write frame len: {e}"))?;
            self.stdin
                .write_all(&self.io_buf)
                .await
                .map_err(|e| format!("write frame payload: {e}"))?;
            self.stdin
                .flush()
                .await
                .map_err(|e| format!("flush frame: {e}"))?;

            let mut resp_len_buf = [0u8; 4];
            self.stdout
                .read_exact(&mut resp_len_buf)
                .await
                .map_err(|e| format!("read response len: {e}"))?;
            let resp_len = u32::from_be_bytes(resp_len_buf) as usize;
            if resp_len == 0 || resp_len > MAX_FRAME_BYTES {
                return Err(format!("invalid response frame length {resp_len}"));
            }
            self.io_buf.resize(resp_len, 0);
            self.stdout
                .read_exact(&mut self.io_buf)
                .await
                .map_err(|e| format!("read response payload: {e}"))?;

            let resp = serde_json::from_slice::<WorkerResponse>(&self.io_buf)
                .map_err(|e| format!("decode worker response JSON: {e}"));
            maybe_shrink(&mut self.io_buf);
            resp
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("pgm-worker timed out after {}s", timeout.as_secs()))?
    }

    async fn terminate(mut self) {
        drop(self.stdin);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

struct PoolState {
    idle: Vec<WorkerHandle>,
    closed: bool,
    pending: usize,
    in_flight: usize,
}

impl PoolState {
    fn try_enter_pending(&mut self) -> Result<(), String> {
        if self.closed {
            return Err("PgmWorkerPool is shutting down".into());
        }
        if self.pending >= MAX_PENDING_CALLS {
            return Err(format!(
                "PgmWorkerPool saturated ({MAX_PENDING_CALLS} pending calls)"
            ));
        }
        self.pending += 1;
        Ok(())
    }

    fn checkout(&mut self) -> Result<Option<WorkerHandle>, String> {
        if self.closed {
            return Err("PgmWorkerPool is shutting down".into());
        }
        self.in_flight += 1;
        Ok(self.idle.pop())
    }

    /// Returns `Some(worker)` if the pool is closed and the caller must terminate it.
    fn checkin(&mut self, worker: WorkerHandle) -> Option<WorkerHandle> {
        if self.closed {
            Some(worker)
        } else {
            self.idle.push(worker);
            None
        }
    }
}

pub struct PgmWorkerPool {
    state: StdMutex<PoolState>,
    permits: Arc<Semaphore>,
    drained: Notify,
    init_libl: Option<Vec<String>>,
    timeout: Duration,
}

/// Cancel-safe RAII guard ensuring `pending` never leaks if a future is dropped.
struct PendingGuard<'a> {
    state: &'a StdMutex<PoolState>,
    active: bool,
}

impl<'a> PendingGuard<'a> {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.state.lock().unwrap().pending -= 1;
        }
    }
}

/// Cancel-safe RAII guard ensuring `in_flight` decrements and wakes `shutdown()` even on drop.
struct InFlightGuard<'a> {
    state: &'a StdMutex<PoolState>,
    drained: &'a Notify,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.in_flight -= 1;
        if st.in_flight == 0 {
            self.drained.notify_waiters();
        }
    }
}

impl PgmWorkerPool {
    pub async fn new(pool_size: usize, init_libl: Option<Vec<String>>) -> Result<Self, String> {
        let size = pool_size.clamp(1, 8);
        let mut idle = Vec::with_capacity(size);
        for _ in 0..size {
            idle.push(WorkerHandle::spawn(init_libl.as_deref()).await?);
        }
        Ok(Self {
            state: StdMutex::new(PoolState {
                idle,
                closed: false,
                pending: 0,
                in_flight: 0,
            }),
            permits: Arc::new(Semaphore::new(size)),
            drained: Notify::new(),
            init_libl,
            timeout: DEFAULT_CALL_TIMEOUT,
        })
    }

    pub async fn call(&self, req: WorkerRequest) -> Result<WorkerResponse, String> {
        self.state.lock().unwrap().try_enter_pending()?;
        let mut pending_guard = PendingGuard {
            state: &self.state,
            active: true,
        };
        let deadline = Instant::now() + self.timeout;

        let _permit = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.permits.acquire(),
        )
        .await
        .map_err(|_| format!("pgm-worker queue wait timed out after {}s", self.timeout.as_secs()))?
        .map_err(|_| "PgmWorkerPool closed".to_string())?;

        let popped = {
            let mut st = self.state.lock().unwrap();
            st.pending -= 1;
            pending_guard.disarm();
            st.checkout()?
        };
        let _in_flight_guard = InFlightGuard {
            state: &self.state,
            drained: &self.drained,
        };

        let mut worker = match popped {
            Some(w) => w,
            None => WorkerHandle::spawn(self.init_libl.as_deref()).await?,
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        let outcome = if remaining.is_zero() {
            Err(format!("pgm-worker timed out after {}s", self.timeout.as_secs()))
        } else {
            worker.exchange(&req, remaining).await
        };

        match outcome {
            Ok(resp) => {
                let to_kill = self.state.lock().unwrap().checkin(worker);
                if let Some(w) = to_kill {
                    w.terminate().await;
                }
                Ok(resp)
            }
            Err(err) => {
                worker.terminate().await;
                let closed = self.state.lock().unwrap().closed;
                if !closed {
                    if let Ok(fresh) = WorkerHandle::spawn(self.init_libl.as_deref()).await {
                        let to_kill = self.state.lock().unwrap().checkin(fresh);
                        if let Some(w) = to_kill {
                            w.terminate().await;
                        }
                    }
                }
                Err(err)
            }
        }
    }

    pub async fn shutdown(&self) {
        let idle_workers = {
            let mut st = self.state.lock().unwrap();
            st.closed = true;
            self.permits.close();
            std::mem::take(&mut st.idle)
        };
        for w in idle_workers {
            w.terminate().await;
        }

        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let notified = self.drained.notified();
            if self.state.lock().unwrap().in_flight == 0 {
                break;
            }
            if tokio::time::timeout_at(wait_deadline, notified).await.is_err() {
                break;
            }
        }

        let leftovers = std::mem::take(&mut self.state.lock().unwrap().idle);
        for w in leftovers {
            w.terminate().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let mut wire = Vec::new();
        let payload = br#"{"op":"info"}"#;
        write_frame_sync(&mut wire, payload).unwrap();
        let mut cursor = io::Cursor::new(wire);
        let mut buf = Vec::new();
        assert!(read_frame_into(&mut cursor, &mut buf).unwrap());
        assert_eq!(buf, payload);
        assert!(!read_frame_into(&mut cursor, &mut buf).unwrap());
    }
}
