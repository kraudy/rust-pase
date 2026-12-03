#[cfg(target_os = "aix")]
use std::ffi::{c_char, c_int, c_short, c_void};
use std::ffi::CString;

pub const CCSID_UTF8: i32 = 1208;
const EBCDIC_SPACE: u8 = 0x40;
const MAX_CONV_CAP: usize = 16 * 1024 * 1024;

// Verified against IBM i 7.5 /QOpenSys/usr/include/as400_types.h
pub const ARG_INT32: i16 = -5;
pub const ARG_INT64: i16 = -7;
pub const ARG_MEMPTR: i16 = -11;

pub const RESULT_VOID: i16 = 0;
pub const RESULT_INT32: i16 = -5;
pub const RESULT_INT64: i16 = -7;
pub const RESULT_PACKED15: i16 = -19;
pub const RESULT_PACKED31: i16 = -20;

#[cfg(target_os = "aix")]
extern "C" {
    fn pase_shim_init();
    fn pase_job_ccsid() -> c_int;
    fn pase_pase_ccsid() -> c_int;
    fn pase_ccsid_convert(
        from_ccsid: c_int,
        to_ccsid: c_int,
        in_buf: *const c_char,
        in_len: usize,
        out_buf: *mut c_char,
        out_cap: usize,
        out_len: *mut usize,
    ) -> c_int;
    fn pase_isolate_stdio(in_fd: *mut c_int, out_fd: *mut c_int) -> c_int;
    fn pase_qcmdexc(cmd_ebcdic: *const c_void, cmd_len: c_int) -> c_int;
    fn pase_pgmcall(
        lib: *const c_char,
        pgm: *const c_char,
        params: *mut *mut c_void,
        argc: c_int,
    ) -> c_int;
    fn pase_srvpgm_call(
        lib: *const c_char,
        srvpgm: *const c_char,
        proc_name: *const c_char,
        arg_types: *const c_short,
        arg_ptrs: *mut *mut c_void,
        argc: c_int,
        result_type: c_short,
        ret_buf: *mut c_void,
        ret_cap: usize,
    ) -> c_int;
}

pub fn shim_init() {
    #[cfg(target_os = "aix")]
    unsafe {
        pase_shim_init();
    }
}

pub fn job_ccsid() -> i32 {
    #[cfg(target_os = "aix")]
    unsafe {
        pase_job_ccsid() as i32
    }
    #[cfg(not(target_os = "aix"))]
    {
        37
    }
}

pub fn pase_ccsid() -> i32 {
    #[cfg(target_os = "aix")]
    unsafe {
        pase_pase_ccsid() as i32
    }
    #[cfg(not(target_os = "aix"))]
    {
        CCSID_UTF8
    }
}

pub fn isolate_stdio() -> Result<(i32, i32), String> {
    #[cfg(target_os = "aix")]
    unsafe {
        let mut in_fd: c_int = -1;
        let mut out_fd: c_int = -1;
        if pase_isolate_stdio(&mut in_fd, &mut out_fd) != 0 {
            return Err(format!(
                "pase_isolate_stdio failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok((in_fd as i32, out_fd as i32))
    }
    #[cfg(not(target_os = "aix"))]
    {
        Ok((0, 1))
    }
}

/// Convert bytes between IBM i CCSIDs using native PASE libiconv (`E2BIG`-safe).
pub fn ccsid_convert(from_ccsid: i32, to_ccsid: i32, input: &[u8]) -> Result<Vec<u8>, String> {
    let initial_cap = input.len().saturating_mul(4).max(64);
    ccsid_convert_with_initial_cap(from_ccsid, to_ccsid, input, initial_cap)
}

/// Same as [`ccsid_convert`], allowing callers/tests to force a small initial
/// output buffer capacity to exercise `E2BIG` buffer growth directly.
pub fn ccsid_convert_with_initial_cap(
    from_ccsid: i32,
    to_ccsid: i32,
    input: &[u8],
    initial_cap: usize,
) -> Result<Vec<u8>, String> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if from_ccsid == to_ccsid {
        return Ok(input.to_vec());
    }

    #[cfg(target_os = "aix")]
    unsafe {
        let mut cap = initial_cap.clamp(1, MAX_CONV_CAP);
        let mut out = Vec::with_capacity(cap);
        loop {
            out.resize(cap, 0);
            let mut out_len: usize = 0;
            let rc = pase_ccsid_convert(
                from_ccsid as c_int,
                to_ccsid as c_int,
                input.as_ptr().cast::<c_char>(),
                input.len(),
                out.as_mut_ptr().cast::<c_char>(),
                out.len(),
                &mut out_len,
            );
            if rc == 0 {
                out.truncate(out_len);
                return Ok(out);
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(7) /* E2BIG on AIX/PASE */ && cap < MAX_CONV_CAP {
                cap = cap.saturating_mul(2).min(MAX_CONV_CAP);
                continue;
            }
            return Err(format!(
                "pase_ccsid_convert({from_ccsid} -> {to_ccsid}) failed: {err}"
            ));
        }
    }

    #[cfg(not(target_os = "aix"))]
    {
        let _ = (from_ccsid, to_ccsid, initial_cap, MAX_CONV_CAP);
        Ok(input.to_vec())
    }
}

pub fn utf8_to_job_ebcdic(text: &str, ccsid: i32) -> Result<Vec<u8>, String> {
    ccsid_convert(CCSID_UTF8, ccsid, text.as_bytes())
}

pub fn job_ebcdic_to_utf8(bytes: &[u8], ccsid: i32) -> Result<String, String> {
    let utf8 = ccsid_convert(ccsid, CCSID_UTF8, bytes)?;
    String::from_utf8(utf8).map_err(|e| format!("invalid UTF-8 after CCSID {ccsid} conversion: {e}"))
}

pub fn encode_char(text: &str, len: usize, ccsid: i32) -> Result<Vec<u8>, String> {
    let ebcdic = utf8_to_job_ebcdic(text, ccsid)?;
    if ebcdic.len() > len {
        return Err(format!(
            "CHAR({len}) overflow: converted EBCDIC length is {} bytes",
            ebcdic.len()
        ));
    }
    let mut buf = vec![EBCDIC_SPACE; len];
    buf[..ebcdic.len()].copy_from_slice(&ebcdic);
    Ok(buf)
}

pub fn decode_char(bytes: &[u8], ccsid: i32) -> Result<String, String> {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == EBCDIC_SPACE || bytes[end - 1] == 0x00) {
        end -= 1;
    }
    job_ebcdic_to_utf8(&bytes[..end], ccsid)
}

pub fn encode_varchar(
    text: &str,
    max_len: usize,
    prefix_bytes: u8,
    ccsid: i32,
) -> Result<Vec<u8>, String> {
    if prefix_bytes != 2 && prefix_bytes != 4 {
        return Err(format!(
            "VARCHAR prefix_bytes must be 2 or 4, got {prefix_bytes}"
        ));
    }
    if prefix_bytes == 2 && max_len > u16::MAX as usize {
        return Err(format!(
            "VARCHAR({max_len}) exceeds 2-byte prefix capacity (65535)"
        ));
    }
    let ebcdic = utf8_to_job_ebcdic(text, ccsid)?;
    if ebcdic.len() > max_len {
        return Err(format!(
            "VARCHAR({max_len}) overflow: converted EBCDIC length is {} bytes",
            ebcdic.len()
        ));
    }
    let pfx = prefix_bytes as usize;
    let mut buf = vec![0u8; pfx + max_len];
    if prefix_bytes == 2 {
        buf[..2].copy_from_slice(&(ebcdic.len() as u16).to_be_bytes());
    } else {
        buf[..4].copy_from_slice(&(ebcdic.len() as u32).to_be_bytes());
    }
    buf[pfx..pfx + ebcdic.len()].copy_from_slice(&ebcdic);
    Ok(buf)
}

pub fn decode_varchar(
    bytes: &[u8],
    max_len: usize,
    prefix_bytes: u8,
    ccsid: i32,
) -> Result<String, String> {
    let pfx = prefix_bytes as usize;
    if bytes.len() < pfx + max_len {
        return Err(format!(
            "VARCHAR buffer too short: {} < {}",
            bytes.len(),
            pfx + max_len
        ));
    }
    let actual_len = match prefix_bytes {
        2 => u16::from_be_bytes([bytes[0], bytes[1]]) as usize,
        4 => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize,
        _ => return Err(format!("invalid VARCHAR prefix_bytes {prefix_bytes}")),
    };
    if actual_len > max_len {
        return Err(format!(
            "VARCHAR returned length {actual_len} exceeds max_len {max_len}"
        ));
    }
    job_ebcdic_to_utf8(&bytes[pfx..pfx + actual_len], ccsid)
}

/// Encode decimal string into IBM i BCD `PACKED(digits, scale)` (`(digits / 2) + 1` bytes).
pub fn encode_packed(value: &str, digits: u8, scale: u8) -> Result<Vec<u8>, String> {
    if digits == 0 || digits > 63 || scale > digits {
        return Err(format!("invalid PACKED({digits},{scale}) specification"));
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("empty PACKED value".into());
    }
    let (negative, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r)
    } else {
        (false, trimmed)
    };

    let mut parts = rest.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return Err(format!("invalid decimal value '{value}'"));
    }
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(format!("invalid decimal value '{value}'"));
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("non-digit characters in PACKED value '{value}'"));
    }

    let max_int = (digits - scale) as usize;
    let int_trimmed = int_part.trim_start_matches('0');
    if int_trimmed.len() > max_int {
        return Err(format!(
            "PACKED({digits},{scale}) integer overflow for '{value}'"
        ));
    }
    let frac_trimmed = frac_part.trim_end_matches('0');
    if frac_trimmed.len() > scale as usize {
        return Err(format!(
            "PACKED({digits},{scale}) scale overflow for '{value}'"
        ));
    }

    // Total nibbles = 2 * byte_len; last nibble is sign, preceding (2*byte_len - 1) nibbles are digits.
    let byte_len = (digits as usize / 2) + 1;
    let total_digit_nibbles = byte_len * 2 - 1;
    let mut nibbles = vec![0u8; total_digit_nibbles + 1];

    let int_end = total_digit_nibbles - scale as usize;
    for (i, b) in int_trimmed.bytes().rev().enumerate() {
        nibbles[int_end - 1 - i] = b - b'0';
    }
    for (i, b) in frac_trimmed.bytes().enumerate() {
        nibbles[int_end + i] = b - b'0';
    }
    let is_zero = nibbles[..total_digit_nibbles].iter().all(|&d| d == 0);
    nibbles[total_digit_nibbles] = if negative && !is_zero { 0x0D } else { 0x0F };

    let mut out = vec![0u8; byte_len];
    for i in 0..byte_len {
        out[i] = (nibbles[2 * i] << 4) | nibbles[2 * i + 1];
    }
    Ok(out)
}

/// Decode IBM i BCD `PACKED(digits, scale)` into a canonical decimal string.
pub fn decode_packed(bytes: &[u8], digits: u8, scale: u8) -> Result<String, String> {
    if digits == 0 || digits > 63 || scale > digits {
        return Err(format!("invalid PACKED({digits},{scale}) specification"));
    }
    let expected_len = (digits as usize / 2) + 1;
    if bytes.len() != expected_len {
        return Err(format!(
            "PACKED({digits},{scale}) length mismatch: got {}, expected {expected_len}",
            bytes.len()
        ));
    }

    let mut nibbles = Vec::with_capacity(expected_len * 2);
    for &b in bytes {
        nibbles.push((b >> 4) & 0x0F);
        nibbles.push(b & 0x0F);
    }
    let sign = *nibbles.last().unwrap();
    let negative = match sign {
        0x0D | 0x0B => true,
        0x0F | 0x0C | 0x0A | 0x0E => false,
        _ => return Err(format!("invalid PACKED sign nibble 0x{sign:X}")),
    };

    let digit_nibbles = &nibbles[..nibbles.len() - 1];
    for &d in digit_nibbles {
        if d > 9 {
            return Err(format!("invalid BCD digit nibble 0x{d:X}"));
        }
    }

    let split = digit_nibbles.len() - scale as usize;
    let int_slice = &digit_nibbles[..split];
    let frac_slice = &digit_nibbles[split..];

    let first_nz = int_slice.iter().position(|&d| d != 0);
    let mut s = String::new();
    let all_zero = digit_nibbles.iter().all(|&d| d == 0);
    if negative && !all_zero {
        s.push('-');
    }
    match first_nz {
        Some(idx) => {
            for &d in &int_slice[idx..] {
                s.push((b'0' + d) as char);
            }
        }
        None => s.push('0'),
    }
    if scale > 0 {
        s.push('.');
        for &d in frac_slice {
            s.push((b'0' + d) as char);
        }
    }
    Ok(s)
}

pub fn qcmdexc(cmd_utf8: &str, ccsid: i32) -> Result<(), String> {
    let ebcdic = utf8_to_job_ebcdic(cmd_utf8, ccsid)?;
    if ebcdic.is_empty() || ebcdic.len() > 32702 {
        return Err(format!(
            "QCMDEXC command length {} EBCDIC bytes out of range (1..=32702)",
            ebcdic.len()
        ));
    }

    #[cfg(target_os = "aix")]
    unsafe {
        let rc = pase_qcmdexc(ebcdic.as_ptr().cast::<c_void>(), ebcdic.len() as c_int);
        if rc != 0 {
            return Err(format!(
                "QSYS/QCMDEXC failed (rc={rc}, errno={}) for command: {cmd_utf8}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    #[cfg(not(target_os = "aix"))]
    {
        let _ = (ebcdic, CString::new(""));
        Err("QCMDEXC is only available on IBM i PASE (powerpc64-ibm-aix)".into())
    }
}

pub fn pgmcall(lib: &str, pgm: &str, buffers: &mut [Vec<u8>]) -> Result<(), String> {
    if buffers.len() > 32 {
        return Err(format!("pase_pgmcall supports at most 32 params, got {}", buffers.len()));
    }
    let c_lib = CString::new(lib.trim().to_ascii_uppercase())
        .map_err(|_| "library name contains NUL byte".to_string())?;
    let c_pgm = CString::new(pgm.trim().to_ascii_uppercase())
        .map_err(|_| "program name contains NUL byte".to_string())?;

    #[cfg(target_os = "aix")]
    unsafe {
        let mut ptrs: Vec<*mut c_void> = buffers
            .iter_mut()
            .map(|b| b.as_mut_ptr().cast::<c_void>())
            .collect();
        let rc = pase_pgmcall(
            c_lib.as_ptr(),
            c_pgm.as_ptr(),
            ptrs.as_mut_ptr(),
            ptrs.len() as c_int,
        );
        if rc != 0 {
            return Err(format!(
                "_PGMCALL {}/{} failed (rc={rc}, errno={})",
                lib,
                pgm,
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    #[cfg(not(target_os = "aix"))]
    {
        let _ = (c_lib, c_pgm, buffers);
        Err("_PGMCALL is only available on IBM i PASE (powerpc64-ibm-aix)".into())
    }
}

pub fn srvpgm_call(
    lib: &str,
    srvpgm: &str,
    procedure: &str,
    arg_types: &[i16],
    buffers: &mut [Vec<u8>],
    result_type: i16,
    ret_buf: &mut [u8],
) -> Result<(), String> {
    if buffers.len() > 32 || arg_types.len() != buffers.len() {
        return Err(format!(
            "pase_srvpgm_call invalid arg count (types={}, bufs={})",
            arg_types.len(),
            buffers.len()
        ));
    }
    let c_lib = CString::new(lib.trim().to_ascii_uppercase())
        .map_err(|_| "library name contains NUL byte".to_string())?;
    let c_srv = CString::new(srvpgm.trim().to_ascii_uppercase())
        .map_err(|_| "service program name contains NUL byte".to_string())?;
    // Exported ILE symbol names are case-sensitive: preserve exact case.
    let c_proc = CString::new(procedure.trim())
        .map_err(|_| "procedure name contains NUL byte".to_string())?;

    #[cfg(target_os = "aix")]
    unsafe {
        let mut ptrs: Vec<*mut c_void> = buffers
            .iter_mut()
            .map(|b| b.as_mut_ptr().cast::<c_void>())
            .collect();
        let ret_ptr = if ret_buf.is_empty() {
            std::ptr::null_mut()
        } else {
            ret_buf.as_mut_ptr().cast::<c_void>()
        };
        let rc = pase_srvpgm_call(
            c_lib.as_ptr(),
            c_srv.as_ptr(),
            c_proc.as_ptr(),
            arg_types.as_ptr().cast::<c_short>(),
            ptrs.as_mut_ptr(),
            ptrs.len() as c_int,
            result_type as c_short,
            ret_ptr,
            ret_buf.len(),
        );
        if rc != 0 {
            return Err(format!(
                "_ILECALLX {lib}/{srvpgm}({procedure}) failed (rc={rc}, errno={})",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    #[cfg(not(target_os = "aix"))]
    {
        let _ = (c_lib, c_srv, c_proc, arg_types, buffers, result_type, ret_buf);
        Err("_ILECALLX is only available on IBM i PASE (powerpc64-ibm-aix)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_roundtrip_positive_and_negative() {
        let b = encode_packed("1234.56", 9, 2).unwrap();
        assert_eq!(b, vec![0x00, 0x01, 0x23, 0x45, 0x6F]);
        assert_eq!(decode_packed(&b, 9, 2).unwrap(), "1234.56");

        let neg = encode_packed("-0.05", 9, 2).unwrap();
        assert_eq!(neg, vec![0x00, 0x00, 0x00, 0x00, 0x5D]);
        assert_eq!(decode_packed(&neg, 9, 2).unwrap(), "-0.05");

        let zero = encode_packed("-0.00", 5, 2).unwrap();
        assert_eq!(zero, vec![0x00, 0x00, 0x0F]);
        assert_eq!(decode_packed(&zero, 5, 2).unwrap(), "0.00");
    }

    #[test]
    fn packed_overflow_rejected() {
        assert!(encode_packed("12345678.00", 9, 2).is_err());
        assert!(encode_packed("1.234", 9, 2).is_err());
    }
}
