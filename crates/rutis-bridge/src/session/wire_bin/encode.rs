use serde_json::Value as Json;

use crate::session::protocol::{Failure, Frame, Kind};
use crate::session::rpc::Value;
use crate::session::values::beyond_safe;
use crate::session::wire_json::{CallMeta, PreparedRef};
use crate::session::Error;

use super::*;

#[inline]
fn put_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn put_zigzag(v: i64, out: &mut Vec<u8>) {
    let encoded = ((v << 1) ^ (v >> 63)) as u64;
    put_varint(encoded, out);
}

#[inline]
fn put_str(s: &str, out: &mut Vec<u8>) {
    put_varint(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

#[inline]
fn put_str_slice(items: &[String], out: &mut Vec<u8>) {
    put_varint(items.len() as u64, out);
    for s in items {
        put_str(s, out);
    }
}

fn call_flags(sync: bool, awaited: bool, settled: bool) -> u8 {
    let mut f = 0u8;
    if sync {
        f |= FLAG_SYNC;
    }
    if !awaited {
        f |= FLAG_NOT_AWAITED;
    }
    if settled {
        f |= FLAG_SETTLED;
    }
    f
}

// ── Direct zero-DOM binary encoders ──────────────────────────────────────

pub(crate) fn encode_value(
    value: &Value,
    refs: &mut std::slice::Iter<'_, PreparedRef>,
    in_container: bool,
    out: &mut Vec<u8>,
) {
    if in_container && matches!(value, Value::Undefined) {
        out.push(VAL_NULL);
        return;
    }
    match value {
        Value::Undefined => out.push(VAL_UNDEFINED),
        Value::Signal => out.push(VAL_SIGNAL),
        Value::Data(json) => encode_json(json, out),
        Value::Bytes(bytes) => {
            out.push(VAL_BYTES);
            put_varint(bytes.len() as u64, out);
            out.extend_from_slice(bytes);
        }
        Value::Instant(v) => {
            out.push(VAL_INSTANT);
            put_str(&v.to_string(), out);
        }
        Value::DateTime(v) => {
            out.push(VAL_DATETIME);
            put_str(&v.to_string(), out);
        }
        Value::Date(v) => {
            out.push(VAL_DATE);
            put_str(&v.to_string(), out);
        }
        Value::Time(v) => {
            out.push(VAL_TIME);
            put_str(&v.to_string(), out);
        }
        Value::BigInt(v) => {
            out.push(VAL_BIGINT);
            put_str(&v.to_string(), out);
        }
        Value::Decimal(v) => {
            out.push(VAL_DECIMAL);
            put_str(&v.to_string(), out);
        }
        Value::Uuid(v) => {
            out.push(VAL_UUID);
            out.extend_from_slice(v.as_bytes());
        }
        Value::List(items) => {
            out.push(VAL_LIST);
            put_varint(items.len() as u64, out);
            for item in items {
                encode_value(item, refs, true, out);
            }
        }
        Value::Record(fields) => {
            out.push(VAL_RECORD);
            put_varint(fields.len() as u64, out);
            for (k, v) in fields {
                put_str(k, out);
                encode_value(v, refs, true, out);
            }
        }
        Value::Map(entries) => {
            out.push(VAL_MAP);
            put_varint(entries.len() as u64, out);
            for (k, v) in entries {
                encode_value(k, refs, true, out);
                encode_value(v, refs, true, out);
            }
        }
        Value::Set(elements) => {
            out.push(VAL_SET);
            put_varint(elements.len() as u64, out);
            for elem in elements {
                encode_value(elem, refs, true, out);
            }
        }
        Value::Reference(_) => {
            let r = refs.next().expect("prepared reference matches value walk");
            out.push(VAL_REFERENCE);
            put_varint(r.id, out);
            out.push(u8::from(r.home));
            out.push(match r.kind {
                Kind::Function => 0,
                Kind::Future => 1,
                Kind::Object => 2,
                Kind::Plugin => 3,
            });
            put_str_slice(&r.origin, out);
        }
    }
}

fn encode_json(json: &Json, out: &mut Vec<u8>) {
    match json {
        Json::Null => out.push(VAL_NULL),
        Json::Bool(false) => out.push(VAL_FALSE),
        Json::Bool(true) => out.push(VAL_TRUE),
        Json::Number(n) => {
            if beyond_safe(n) {
                out.push(VAL_BIGINT);
                put_str(&n.to_string(), out);
            } else if let Some(i) = n.as_i64() {
                out.push(VAL_I64);
                put_zigzag(i, out);
            } else if let Some(u) = n.as_u64() {
                out.push(VAL_U64);
                put_varint(u, out);
            } else {
                out.push(VAL_F64);
                out.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_le_bytes());
            }
        }
        Json::String(s) => {
            out.push(VAL_STRING);
            put_str(s, out);
        }
        Json::Array(items) => {
            out.push(VAL_ARRAY);
            put_varint(items.len() as u64, out);
            for item in items {
                encode_json(item, out);
            }
        }
        Json::Object(fields) => {
            out.push(VAL_OBJECT);
            put_varint(fields.len() as u64, out);
            for (k, v) in fields {
                put_str(k, out);
                encode_json(v, out);
            }
        }
    }
}

fn encode_args(args: &Value, refs: &[PreparedRef], out: &mut Vec<u8>) {
    let mut iter = refs.iter();
    if let Value::List(items) = args {
        out.push(VAL_LIST);
        put_varint(items.len() as u64, out);
        for item in items {
            encode_value(item, &mut iter, false, out);
        }
    } else {
        encode_value(args, &mut iter, false, out);
    }
}

pub(crate) fn write_invoke(
    meta: CallMeta<'_>,
    target: &str,
    method: &str,
    args: &Value,
    refs: &[PreparedRef],
    out: &mut Vec<u8>,
) {
    out.push(MAGIC);
    out.push(OP_INVOKE);
    out.push(call_flags(meta.sync, meta.awaited, meta.settled));
    put_str(meta.id, out);
    put_str_slice(meta.path, out);
    put_str(target, out);
    put_str(method, out);
    encode_args(args, refs, out);
}

pub(crate) fn write_call(
    meta: CallMeta<'_>,
    reference: u64,
    method: Option<&str>,
    args: &Value,
    refs: &[PreparedRef],
    out: &mut Vec<u8>,
) {
    out.push(MAGIC);
    out.push(OP_CALL);
    out.push(call_flags(meta.sync, meta.awaited, meta.settled));
    put_str(meta.id, out);
    put_str_slice(meta.path, out);
    put_varint(reference, out);
    match method {
        Some(m) => {
            out.push(1);
            put_str(m, out);
        }
        None => out.push(0),
    }
    encode_args(args, refs, out);
}

pub(crate) fn write_get(
    id: &str,
    path: &[String],
    reference: u64,
    property: &str,
    sync: bool,
    awaited: bool,
    out: &mut Vec<u8>,
) {
    out.push(MAGIC);
    out.push(OP_GET);
    out.push(call_flags(sync, awaited, false));
    put_str(id, out);
    put_str_slice(path, out);
    put_varint(reference, out);
    put_str(property, out);
}

pub(crate) fn write_await(
    id: &str,
    path: &[String],
    reference: u64,
    sync: bool,
    awaited: bool,
    out: &mut Vec<u8>,
) {
    out.push(MAGIC);
    out.push(OP_AWAIT);
    out.push(call_flags(sync, awaited, false));
    put_str(id, out);
    put_str_slice(path, out);
    put_varint(reference, out);
}

pub(crate) fn write_return(id: &str, value: &Value, refs: &[PreparedRef], out: &mut Vec<u8>) {
    out.push(MAGIC);
    out.push(OP_RETURN);
    put_str(id, out);
    encode_value(value, &mut refs.iter(), false, out);
}

pub(crate) fn write_throw(id: &str, error: &Failure, out: &mut Vec<u8>) -> Result<(), Error> {
    out.push(MAGIC);
    out.push(OP_THROW);
    put_str(id, out);
    put_str(&error.name, out);
    put_str(&error.message, out);
    match &error.graph {
        Some(graph) => {
            out.push(1);
            let bytes = serde_json::to_vec(graph).map_err(transport)?;
            put_varint(bytes.len() as u64, out);
            out.extend_from_slice(&bytes);
        }
        None => out.push(0),
    }
    Ok(())
}

pub(crate) fn write_control_frame(frame: &Frame, out: &mut Vec<u8>) -> Result<(), Error> {
    match frame {
        Frame::Release { reference, count } => {
            out.push(MAGIC);
            out.push(OP_RELEASE);
            put_varint(*reference, out);
            put_varint(*count, out);
        }
        Frame::Cancel { id } => {
            out.push(MAGIC);
            out.push(OP_CANCEL);
            put_str(id, out);
        }
        Frame::Ack { id } => {
            out.push(MAGIC);
            out.push(OP_ACK);
            put_str(id, out);
        }
        Frame::Throw { id, error } => write_throw(id, error, out)?,
        _ => return Err(transport("unsupported binary control frame")),
    }
    Ok(())
}

/// Encode a raw binary chunk frame with ZERO Base64 overhead.
pub(crate) fn encode_chunk(transfer: &str, seq: u64, last: bool, slice: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + transfer.len() + slice.len());
    out.push(MAGIC);
    out.push(OP_CHUNK);
    put_str(transfer, &mut out);
    put_varint(seq, &mut out);
    out.push(u8::from(last));
    put_varint(slice.len() as u64, &mut out);
    out.extend_from_slice(slice);
    out
}

/// Maximum raw slice size that fits within `limit` for a binary chunk frame.
pub(crate) fn chunk_slice_size(limit: usize, transfer: &str) -> usize {
    let overhead = 2 + 10 + transfer.len() + 10 + 1 + 10;
    limit
        .saturating_sub(overhead)
        .min(crate::session::chunks::CHUNK_SIZE)
}
