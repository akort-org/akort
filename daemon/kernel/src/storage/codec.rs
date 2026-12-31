//! How a stored `body` is encoded: the `codec` column beside it.

use std::borrow::Cow;
use std::fmt::Display;
use std::io::Read;

use rusqlite::types::ValueRef;
use zstd::bulk::Compressor;
use zstd::stream::read::Decoder;

use crate::error::DaemonError;

const RAW: i64 = 0;
const ZSTD: i64 = 1;

const LEVEL: i32 = 3;

/// The decoder's window limit: no frame `encode` writes needs a window above its own body.
const WINDOW_LOG_MAX: u32 = MAX_RAW_BYTES.ilog2();

/// `min` for `transcript_items` and `event_log`.
pub const MIN_ROW_BYTES: usize = 256;

/// `min` for `state_snapshots`: a commit rewrites only the rows it changed, and few of them are this long.
pub const MIN_SNAPSHOT_BYTES: usize = 16 * 1024;

/// The most one zstd frame may inflate to; a longer body is stored raw.
pub const MAX_RAW_BYTES: usize = 4 << 20;

/// The two columns of a stored body.
#[derive(Debug)]
pub struct Encoded<'a> {
    pub codec: i64,
    pub body: Cow<'a, [u8]>,
}

/// `min` is the smallest raw length worth compressing.
pub fn encode(raw: &[u8], min: usize) -> Result<Encoded<'_>, DaemonError> {
    if (min..=MAX_RAW_BYTES).contains(&raw.len()) {
        let mut compressor = Compressor::new(LEVEL)?;
        compressor.include_checksum(true)?;
        let frame = compressor.compress(raw)?;
        if frame.len() < raw.len() {
            return Ok(Encoded {
                codec: ZSTD,
                body: Cow::Owned(frame),
            });
        }
    }
    Ok(Encoded {
        codec: RAW,
        body: Cow::Borrowed(raw),
    })
}

/// `row` names the row in the error and the diagnostic, e.g. "transcript abc".
pub fn decode<'a>(
    row: &dyn Display,
    codec: i64,
    stored: &'a [u8],
) -> Result<Cow<'a, [u8]>, DaemonError> {
    let decoded = match codec {
        RAW => Ok(Cow::Borrowed(stored)),
        ZSTD => {
            let mut raw = Vec::new();
            inflate(stored, &mut raw).map(|()| Cow::Owned(raw))
        }
        _ => Err("unknown codec".to_owned()),
    };
    decoded.map_err(|reason| refused(row, codec, stored.len(), &reason))
}

/// [`decode`] for a column that holds raw text as TEXT and a frame as a BLOB; any other pairing is refused.
pub fn decode_text<'a>(
    row: &dyn Display,
    codec: i64,
    stored: ValueRef<'a>,
) -> Result<Cow<'a, [u8]>, DaemonError> {
    match (codec, stored) {
        (RAW, ValueRef::Text(body)) | (ZSTD, ValueRef::Blob(body)) => decode(row, codec, body),
        _ => {
            let reason = match codec {
                RAW | ZSTD => format!("stored as {}", stored.data_type()),
                _ => "unknown codec".to_owned(),
            };
            let stored_bytes = stored.as_bytes().map_or(0, <[u8]>::len);
            Err(refused(row, codec, stored_bytes, &reason))
        }
    }
}

fn refused(row: &dyn Display, codec: i64, stored_bytes: usize, reason: &str) -> DaemonError {
    tracing::warn!(%row, codec, stored_bytes, %reason, "a stored body is refused");
    DaemonError::Corrupt(format!("{row}: codec {codec}: {reason}"))
}

/// Appends to an empty `raw`, which grows with real output only: the size a frame declares is untrusted.
fn inflate(stored: &[u8], raw: &mut Vec<u8>) -> Result<(), String> {
    if stored.len() > MAX_RAW_BYTES {
        return Err(format!("stored in more than {MAX_RAW_BYTES} bytes"));
    }
    let mut frame = Decoder::with_buffer(stored)
        .map_err(|error| error.to_string())?
        .single_frame();
    frame
        .window_log_max(WINDOW_LOG_MAX)
        .map_err(|error| error.to_string())?;
    frame
        .by_ref()
        .take(MAX_RAW_BYTES as u64 + 1)
        .read_to_end(raw)
        .map_err(|error| error.to_string())?;
    if raw.len() > MAX_RAW_BYTES {
        return Err(format!("inflates past {MAX_RAW_BYTES} bytes"));
    }
    let left = frame.finish().len();
    if left > 0 {
        return Err(format!("{left} bytes after the frame"));
    }
    // A skippable frame decodes to nothing without an error, and `encode` never writes an empty frame.
    if raw.is_empty() {
        return Err("an empty frame".to_owned());
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
