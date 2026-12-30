//! NDJSON framing helpers for IPC sockets.

use std::io::{BufRead, Write};

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ProtocolError;

/// Serializes `value` as a single-line NDJSON frame ending with `\n`.
pub fn encode_ndjson<T: Serialize>(value: &T) -> Result<String, ProtocolError> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Deserializes a single NDJSON line (leading/trailing whitespace stripped).
pub fn decode_ndjson<T: DeserializeOwned>(line: &str) -> Result<T, ProtocolError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::EmptyFrame);
    }
    Ok(serde_json::from_str(trimmed)?)
}

/// Writes `value` as an NDJSON frame and flushes the writer.
pub fn write_ndjson<W: Write, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), ProtocolError> {
    let frame = encode_ndjson(value)?;
    writer.write_all(frame.as_bytes())?;
    writer.flush()?;
    Ok(())
}

/// Reads and decodes a single NDJSON frame from `reader`.
///
/// Returns `Ok(None)` on clean EOF (0 bytes read).
pub fn read_ndjson<R: BufRead, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, ProtocolError> {
    let mut buf = String::new();
    let n = reader.read_line(&mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    decode_ndjson(&buf).map(Some)
}
