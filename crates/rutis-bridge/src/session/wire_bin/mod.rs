//! Compact binary wire codec (`binary-v1`) for `rutis-bridge` sessions.
//!
//! Negotiated transparently via the `binary-v1` capability in `Hello`.
//! Eliminates JSON text escaping, intermediate `WireValue` DOM trees, Base64
//! encoding of `Bytes`, and double-Base64 chunking.

use std::collections::BTreeMap;

use serde_json::{Map, Number, Value as Json};

use crate::session::protocol::{Failure, Kind};
use crate::session::rpc::MAX_DEPTH;
use crate::session::values::{BigInt, Date, DateTime, Decimal, Instant, TimeOfDay, Uuid};
use crate::session::Error;

/// Capability name negotiated in `Hello`.
pub(crate) const CAPABILITY: &str = "binary-v1";

/// Leading magic byte of every binary-v1 frame (`0x01`; JSON frames start with `{` = `0x7B`).
pub(crate) const MAGIC: u8 = 0x01;

// Frame op tags
pub(super) const OP_INVOKE: u8 = 1;
pub(super) const OP_CALL: u8 = 2;
pub(super) const OP_GET: u8 = 3;
pub(super) const OP_AWAIT: u8 = 4;
pub(super) const OP_RETURN: u8 = 5;
pub(super) const OP_THROW: u8 = 6;
pub(super) const OP_RELEASE: u8 = 7;
pub(super) const OP_CANCEL: u8 = 8;
pub(super) const OP_ACK: u8 = 9;
pub(super) const OP_CHUNK: u8 = 10;

// Call flags
pub(super) const FLAG_SYNC: u8 = 1 << 0;
pub(super) const FLAG_NOT_AWAITED: u8 = 1 << 1;
pub(super) const FLAG_SETTLED: u8 = 1 << 2;

// Value type tags
pub(super) const VAL_UNDEFINED: u8 = 0;
pub(super) const VAL_NULL: u8 = 1;
pub(super) const VAL_FALSE: u8 = 2;
pub(super) const VAL_TRUE: u8 = 3;
pub(super) const VAL_I64: u8 = 4;
pub(super) const VAL_U64: u8 = 5;
pub(super) const VAL_F64: u8 = 6;
pub(super) const VAL_STRING: u8 = 7;
pub(super) const VAL_BYTES: u8 = 8;
pub(super) const VAL_ARRAY: u8 = 9;
pub(super) const VAL_OBJECT: u8 = 10;
pub(super) const VAL_LIST: u8 = 11;
pub(super) const VAL_RECORD: u8 = 12;
pub(super) const VAL_REFERENCE: u8 = 13;
pub(super) const VAL_SIGNAL: u8 = 14;
pub(super) const VAL_INSTANT: u8 = 15;
pub(super) const VAL_DATETIME: u8 = 16;
pub(super) const VAL_DATE: u8 = 17;
pub(super) const VAL_TIME: u8 = 18;
pub(super) const VAL_MAP: u8 = 19;
pub(super) const VAL_SET: u8 = 20;
pub(super) const VAL_BIGINT: u8 = 21;
pub(super) const VAL_DECIMAL: u8 = 22;
pub(super) const VAL_UUID: u8 = 23;

/// Decoded binary-v1 value that avoids Base64 strings for `Bytes` and avoids
/// JSON parsing for primitives/strings/lists/records.
pub(crate) enum BinValue {
    Undefined,
    Signal,
    Data(Json),
    Bytes(Vec<u8>),
    List(Vec<BinValue>),
    Record(BTreeMap<String, BinValue>),
    Reference {
        id: u64,
        home: bool,
        kind: Kind,
        origin: Vec<String>,
    },
    Instant(Instant),
    DateTime(DateTime),
    Date(Date),
    Time(TimeOfDay),
    Map(Vec<(BinValue, BinValue)>),
    Set(Vec<BinValue>),
    BigInt(BigInt),
    Decimal(Decimal),
    Uuid(Uuid),
}

impl BinValue {
    pub(crate) fn tag(&self) -> Option<&'static str> {
        Some(match self {
            Self::Instant(_) => "instant",
            Self::DateTime(_) => "datetime",
            Self::Date(_) => "date",
            Self::Time(_) => "time",
            Self::Bytes(_) => "bytes",
            Self::Map(_) => "map",
            Self::Set(_) => "set",
            Self::BigInt(_) => "bigint",
            Self::Decimal(_) => "decimal",
            Self::Uuid(_) => "uuid",
            _ => return None,
        })
    }
}

pub(crate) enum BinFrame {
    Invoke {
        id: String,
        path: Vec<String>,
        target: String,
        method: String,
        args: BinValue,
        sync: bool,
        awaited: bool,
        settled: bool,
    },
    Call {
        id: String,
        path: Vec<String>,
        reference: u64,
        method: Option<String>,
        args: BinValue,
        sync: bool,
        awaited: bool,
        settled: bool,
    },
    Get {
        id: String,
        path: Vec<String>,
        reference: u64,
        property: String,
        sync: bool,
        awaited: bool,
    },
    Await {
        id: String,
        path: Vec<String>,
        reference: u64,
        sync: bool,
        awaited: bool,
    },
    Return {
        id: String,
        value: BinValue,
    },
    Throw {
        id: String,
        error: Failure,
    },
    Release {
        reference: u64,
        count: u64,
    },
    Cancel {
        id: String,
    },
    Ack {
        id: String,
    },
}

pub(crate) struct BinChunk {
    pub transfer: String,
    pub seq: u64,
    pub last: bool,
    pub data: Vec<u8>,
}

pub(crate) enum IncomingBin {
    Chunk(BinChunk),
    Frame(BinFrame),
}

mod decode;
mod encode;

#[cfg(test)]
mod tests;

pub(crate) use decode::decode_incoming;
pub(crate) use encode::{
    chunk_slice_size, encode_chunk, write_await, write_call, write_control_frame, write_get,
    write_invoke, write_return, write_throw,
};

pub(super) fn transport(error: impl std::fmt::Display) -> Error {
    Error::Transport(error.to_string())
}
