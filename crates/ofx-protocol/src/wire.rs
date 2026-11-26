//! Framing: `u32` header length, JSON header, `u32` blob count, then each blob as `u64` length
//! and bytes. All integers little-endian.

use std::io::{Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Largest JSON header accepted (descriptions of plug-ins with hundreds of parameters fit).
pub const MAX_HEADER_BYTES: u32 = 16 << 20;
/// Most blobs in one message (one per input clip plus the output).
pub const MAX_BLOBS: u32 = 64;
/// Largest blob: an 8K RGBA float frame with room to spare.
pub const MAX_BLOB_BYTES: u64 = 1 << 30;

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("connection closed")]
    Closed,
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("bad message: {0}")]
    Json(#[from] serde_json::Error),
    #[error("message too large: {0}")]
    TooLarge(String),
}

/// A header with its blobs.
#[derive(Clone, Debug, PartialEq)]
pub struct Message<T> {
    pub header: T,
    pub blobs: Vec<Vec<u8>>,
}

impl<T> Message<T> {
    pub fn new(header: T) -> Self {
        Message { header, blobs: Vec::new() }
    }
}

pub fn write_message<T: Serialize, W: Write>(w: &mut W, header: &T, blobs: &[&[u8]]) -> Result<(), WireError> {
    let json = serde_json::to_vec(header)?;
    let len =
        u32::try_from(json.len()).ok().filter(|n| *n <= MAX_HEADER_BYTES).ok_or_else(|| WireError::TooLarge(format!("header of {} bytes", json.len())))?;
    let count = u32::try_from(blobs.len()).ok().filter(|n| *n <= MAX_BLOBS).ok_or_else(|| WireError::TooLarge(format!("{} blobs", blobs.len())))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&json)?;
    w.write_all(&count.to_le_bytes())?;
    for blob in blobs {
        let n = u64::try_from(blob.len()).ok().filter(|n| *n <= MAX_BLOB_BYTES).ok_or_else(|| WireError::TooLarge(format!("blob of {} bytes", blob.len())))?;
        w.write_all(&n.to_le_bytes())?;
        w.write_all(blob)?;
    }
    w.flush()?;
    Ok(())
}

/// Reads one message. End of stream before the first byte is [`WireError::Closed`].
pub fn read_message<T: DeserializeOwned, R: Read>(r: &mut R) -> Result<Message<T>, WireError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(WireError::Closed),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len);
    if len > MAX_HEADER_BYTES {
        return Err(WireError::TooLarge(format!("header of {len} bytes")));
    }
    let json = read_exact_vec(r, u64::from(len))?;
    let header = serde_json::from_slice(&json)?;
    let mut count = [0u8; 4];
    r.read_exact(&mut count)?;
    let count = u32::from_le_bytes(count);
    if count > MAX_BLOBS {
        return Err(WireError::TooLarge(format!("{count} blobs")));
    }
    let mut blobs = Vec::new();
    for _ in 0..count {
        let mut n = [0u8; 8];
        r.read_exact(&mut n)?;
        let n = u64::from_le_bytes(n);
        if n > MAX_BLOB_BYTES {
            return Err(WireError::TooLarge(format!("blob of {n} bytes")));
        }
        blobs.push(read_exact_vec(r, n)?);
    }
    Ok(Message { header, blobs })
}

/// Reads `n` bytes, growing the buffer as data arrives so a lying length can't allocate a
/// gigabyte up front.
fn read_exact_vec<R: Read>(r: &mut R, n: u64) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::new();
    let read = r.take(n).read_to_end(&mut out)?;
    if u64::try_from(read).ok() != Some(n) {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    Ok(out)
}
