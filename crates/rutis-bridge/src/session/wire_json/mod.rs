//! Single-pass streaming JSON frame parser and zero-DOM JSON frame writer.
//!
//! Replaces the 2-pass `parse_json` + `frame_from` reader and the intermediate
//! `WireValue` DOM builder while preserving exact `#635` unknown-field paths,
//! `#279` depth limits, and `#1361` chunk validation.

use std::fmt;

use serde::de::DeserializeSeed;

use crate::session::chunks::Chunk;
use crate::session::rpc::ParsedFrame;
use crate::session::Error;

mod frame_reader;
mod value_reader;
mod writer;

#[cfg(test)]
mod tests;

use frame_reader::IncomingSeed;
pub(crate) use writer::{
    write_call_json, write_invoke_json, write_return_json, CallMeta, PreparedRef,
};

pub(crate) enum IncomingFrame {
    Chunk(Chunk),
    Frame(ParsedFrame),
}

/// Fast depth check using 8-byte SWAR scanning inside string literals.
pub(crate) fn deeper_than_fast(text: &[u8], limit: usize) -> bool {
    let mut depth = 0usize;
    let mut i = 0usize;
    let len = text.len();
    while i < len {
        match text[i] {
            b'"' => {
                i += 1;
                while i + 8 <= len {
                    let word = u64::from_ne_bytes(text[i..i + 8].try_into().unwrap());
                    let q = word ^ 0x2222_2222_2222_2222;
                    let b = word ^ 0x5C5C_5C5C_5C5C_5C5C;
                    let has_q = q.wrapping_sub(0x0101_0101_0101_0101) & !q & 0x8080_8080_8080_8080;
                    let has_b = b.wrapping_sub(0x0101_0101_0101_0101) & !b & 0x8080_8080_8080_8080;
                    if (has_q | has_b) != 0 {
                        break;
                    }
                    i += 8;
                }
                while i < len {
                    let byte = text[i];
                    i += 1;
                    if byte == b'\\' {
                        i = (i + 1).min(len);
                    } else if byte == b'"' {
                        break;
                    }
                }
            }
            b'[' | b'{' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
                i += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

fn starts_with_op_key(text: &[u8]) -> bool {
    let mut i = 0usize;
    while i < text.len() && text[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= text.len() || text[i] != b'{' {
        return false;
    }
    i += 1;
    while i < text.len() && text[i].is_ascii_whitespace() {
        i += 1;
    }
    text[i..].starts_with(b"\"op\"")
}

/// Single-pass streaming parse of an incoming JSON frame (including `chunk`).
/// Falls back to `parse_json` + `frame_from` only if `"op"` is not the first key.
pub(crate) fn parse_incoming(text: &[u8], allow_settled: bool) -> Result<IncomingFrame, Error> {
    if !starts_with_op_key(text) {
        return parse_incoming_fallback(text, allow_settled);
    }
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    deserializer.disable_recursion_limit();
    let incoming = IncomingSeed { allow_settled }
        .deserialize(&mut deserializer)
        .map_err(transport)?;
    deserializer.end().map_err(transport)?;
    Ok(incoming)
}

#[cfg(any(test, fuzzing))]
pub(crate) fn parse_frame_fast(text: &[u8]) -> Result<ParsedFrame, Error> {
    if !starts_with_op_key(text) {
        let value = crate::session::rpc::parse_json(text)?;
        return crate::session::rpc::frame_from(text, &value, false);
    }
    match parse_incoming(text, false)? {
        IncomingFrame::Frame(parsed) => Ok(parsed),
        IncomingFrame::Chunk(_) => Err(transport("unexpected chunk frame")),
    }
}

fn parse_incoming_fallback(text: &[u8], allow_settled: bool) -> Result<IncomingFrame, Error> {
    let value = crate::session::rpc::parse_json(text)?;
    if let Some(chunk) = Chunk::of(&value)? {
        return Ok(IncomingFrame::Chunk(chunk));
    }
    Ok(IncomingFrame::Frame(crate::session::rpc::frame_from(
        text,
        &value,
        allow_settled,
    )?))
}

pub(super) fn transport(error: impl fmt::Display) -> Error {
    Error::Transport(error.to_string())
}

// ── Zero-alloc path stack for unknown-field diagnostics ──────────────────

pub(super) enum PathSeg {
    Root(&'static str),
    Index(usize),
    Pair(usize, usize),
    Field(String),
    Value,
}

pub(super) struct PathStack {
    pub(super) segs: Vec<PathSeg>,
    pub(super) ignored: Vec<String>,
}

impl PathStack {
    pub(super) fn new() -> Self {
        Self {
            segs: Vec::with_capacity(8),
            ignored: Vec::new(),
        }
    }

    pub(super) fn push_unknown(&mut self, key: &str) {
        let mut s = String::new();
        for seg in &self.segs {
            match seg {
                PathSeg::Root(name) => s.push_str(name),
                PathSeg::Index(i) => {
                    let _ = fmt::Write::write_fmt(&mut s, format_args!(".value[{i}]"));
                }
                PathSeg::Pair(i, p) => {
                    let _ = fmt::Write::write_fmt(&mut s, format_args!(".value[{i}][{p}]"));
                }
                PathSeg::Field(name) => {
                    s.push_str(".value.");
                    s.push_str(name);
                }
                PathSeg::Value => s.push_str(".value"),
            }
        }
        if !s.is_empty() {
            s.push('.');
        }
        s.push_str(key);
        self.ignored.push(s);
    }

    fn format_prefix(&self) -> String {
        let mut s = String::new();
        for seg in &self.segs {
            match seg {
                PathSeg::Root(name) => s.push_str(name),
                PathSeg::Index(i) => {
                    let _ = fmt::Write::write_fmt(&mut s, format_args!(".value[{i}]"));
                }
                PathSeg::Pair(i, p) => {
                    let _ = fmt::Write::write_fmt(&mut s, format_args!(".value[{i}][{p}]"));
                }
                PathSeg::Field(name) => {
                    s.push_str(".value.");
                    s.push_str(name);
                }
                PathSeg::Value => s.push_str(".value"),
            }
        }
        s
    }

    pub(super) fn finish(mut self) -> Vec<String> {
        if self.ignored.len() > 1 {
            self.ignored.sort();
        }
        self.ignored
    }
}
