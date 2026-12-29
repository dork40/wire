//! Length-prefixed frames, used on the directory connection and inside data channels.
use serde_json::Value;

use crate::{Error, Result};

const BINARY_FLAG: u32 = 0x8000_0000;
const MAX_FRAME: usize = 4_000_000;
const MIN_BINARY: usize = 12 + 16;

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Json(Value),
    /// `nonce || ciphertext`; only sent to peers with the `file-bin` capability.
    Binary(Vec<u8>),
}

pub fn encode_json(value: &Value) -> Result<Vec<u8>> {
    prefixed(value.to_string().as_bytes(), 0)
}

pub(crate) fn encode_binary(body: &[u8]) -> Result<Vec<u8>> {
    prefixed(body, BINARY_FLAG)
}

fn prefixed(body: &[u8], flag: u32) -> Result<Vec<u8>> {
    if body.len() > MAX_FRAME {
        return Err(Error::Invalid("packet too large"));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(flag | body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// Length of the body and whether it is binary.
pub(crate) fn parse_length(prefix: [u8; 4]) -> Result<(usize, bool)> {
    let value = u32::from_be_bytes(prefix);
    let (size, binary) = ((value & !BINARY_FLAG) as usize, value & BINARY_FLAG != 0);
    if size > MAX_FRAME || (binary && size <= MIN_BINARY) {
        return Err(Error::Invalid("invalid packet size"));
    }
    Ok((size, binary))
}

/// Turns arbitrary pieces of the byte stream back into frames.
#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    start: usize,
}

impl Decoder {
    pub fn push(&mut self, data: &[u8]) {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(data);
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.buffer.len()
    }

    /// `Ok(None)` means more data is needed. After an error the stream is unusable.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Frame>> {
        let rest = &self.buffer[self.start..];
        let Some((prefix, rest)) = rest.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let (size, binary) = parse_length(*prefix)?;
        let Some(body) = rest.get(..size) else {
            return Ok(None);
        };
        let frame = if binary { Frame::Binary(body.to_vec()) } else { Frame::Json(serde_json::from_slice(body)?) };
        self.start += 4 + size;
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn several_frames_in_one_piece_are_split() {
        let mut decoder = Decoder::default();
        let mut data = encode_json(&json!({"a": 1})).unwrap();
        data.extend(encode_json(&json!({"b": 2})).unwrap());
        data.extend([0, 0]);
        decoder.push(&data);
        assert_eq!(decoder.next().unwrap(), Some(Frame::Json(json!({"a": 1}))));
        assert_eq!(decoder.next().unwrap(), Some(Frame::Json(json!({"b": 2}))));
        assert_eq!(decoder.next().unwrap(), None);
        assert!(!decoder.is_empty());
    }

    #[test]
    fn impossible_lengths_are_refused_before_buffering() {
        for prefix in [4_000_001u32, BINARY_FLAG | 28, BINARY_FLAG | 4_000_001] {
            let mut decoder = Decoder::default();
            decoder.push(&prefix.to_be_bytes());
            assert!(decoder.next().is_err(), "{prefix:#x}");
        }
    }
}
