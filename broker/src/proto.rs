//! Wire framing: every message is
//!   [u32 BE json_len][JSON bytes][u32 BE bin_len][binary bytes]
//! Requests carry bin_len = 0 in v1. Responses may carry one binary payload
//! (a JPEG frame for `screenshot`).

use std::io::{Read, Write};

pub const MAX_JSON: usize = 1 << 20;
pub const MAX_BIN: usize = 64 << 20;

pub struct Frame {
    pub json: serde_json::Value,
    pub bin: Vec<u8>,
}

fn read_exact_n<R: Read>(r: &mut R, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn read_frame<R: Read>(r: &mut R) -> std::io::Result<Option<Frame>> {
    let mut lenb = [0u8; 4];
    match r.read_exact(&mut lenb) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let jlen = u32::from_be_bytes(lenb) as usize;
    if jlen > MAX_JSON {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "json too large"));
    }
    let jbytes = read_exact_n(r, jlen)?;
    let json: serde_json::Value = serde_json::from_slice(&jbytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut lenb2 = [0u8; 4];
    r.read_exact(&mut lenb2)?;
    let blen = u32::from_be_bytes(lenb2) as usize;
    if blen > MAX_BIN {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "bin too large"));
    }
    let bin = read_exact_n(r, blen)?;
    Ok(Some(Frame { json, bin }))
}

pub fn write_frame<W: Write>(w: &mut W, json: &serde_json::Value, bin: &[u8]) -> std::io::Result<()> {
    let jbytes = serde_json::to_vec(json)?;
    w.write_all(&(jbytes.len() as u32).to_be_bytes())?;
    w.write_all(&jbytes)?;
    w.write_all(&(bin.len() as u32).to_be_bytes())?;
    w.write_all(bin)?;
    w.flush()
}
