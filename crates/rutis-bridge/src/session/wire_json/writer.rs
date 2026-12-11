use std::fmt;
use std::io::Write;

use serde_json::Value as Json;

use crate::session::protocol::Kind;
use crate::session::rpc::Value;
use crate::session::values::{base64_encode_into, beyond_safe, holds_beyond_safe};
use crate::session::Error;

use super::transport;

pub(crate) struct PreparedRef {
    pub id: u64,
    pub home: bool,
    pub kind: Kind,
    pub origin: Vec<String>,
}

pub(crate) fn write_value_json(
    value: &Value,
    refs: &mut std::slice::Iter<'_, PreparedRef>,
    in_container: bool,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if in_container && matches!(value, Value::Undefined) {
        out.extend_from_slice(br#"{"type":"data","value":null}"#);
        return Ok(());
    }
    match value {
        Value::Undefined => out.extend_from_slice(br#"{"type":"undefined"}"#),
        Value::Signal => out.extend_from_slice(br#"{"type":"signal"}"#),
        Value::Data(json) => write_data_json(json, out)?,
        Value::Bytes(bytes) => {
            out.extend_from_slice(br#"{"type":"bytes","value":""#);
            base64_encode_into(bytes, out);
            out.extend_from_slice(br#""}"#);
        }
        Value::Instant(v) => write_tagged_display("instant", v, out),
        Value::DateTime(v) => write_tagged_display("datetime", v, out),
        Value::Date(v) => write_tagged_display("date", v, out),
        Value::Time(v) => write_tagged_display("time", v, out),
        Value::BigInt(v) => write_tagged_display("bigint", v, out),
        Value::Decimal(v) => write_tagged_display("decimal", v, out),
        Value::Uuid(v) => write_tagged_display("uuid", v, out),
        Value::List(items) => {
            out.extend_from_slice(br#"{"type":"list","value":["#);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_value_json(item, refs, true, out)?;
            }
            out.extend_from_slice(br"]}");
        }
        Value::Record(fields) => {
            out.extend_from_slice(br#"{"type":"record","value":{"#);
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k).map_err(transport)?;
                out.push(b':');
                write_value_json(v, refs, true, out)?;
            }
            out.extend_from_slice(br"}}");
        }
        Value::Map(entries) => {
            out.extend_from_slice(br#"{"type":"map","value":["#);
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.push(b'[');
                write_value_json(k, refs, true, out)?;
                out.push(b',');
                write_value_json(v, refs, true, out)?;
                out.push(b']');
            }
            out.extend_from_slice(br"]}");
        }
        Value::Set(elements) => {
            out.extend_from_slice(br#"{"type":"set","value":["#);
            for (i, elem) in elements.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_value_json(elem, refs, true, out)?;
            }
            out.extend_from_slice(br"]}");
        }
        Value::Reference(_) => {
            let r = refs.next().expect("prepared reference matches value walk");
            out.extend_from_slice(br#"{"type":"reference","value":{"id":"#);
            let _ = write!(out, "{},\"home\":{},\"kind\":", r.id, r.home);
            serde_json::to_writer(&mut *out, &r.kind).map_err(transport)?;
            out.extend_from_slice(br#","origin":"#);
            serde_json::to_writer(&mut *out, &r.origin).map_err(transport)?;
            out.extend_from_slice(br"}}");
        }
    }
    Ok(())
}

pub(crate) fn write_args_json(
    args: &Value,
    refs: &mut std::slice::Iter<'_, PreparedRef>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if let Value::List(items) = args {
        out.extend_from_slice(br#"{"type":"list","value":["#);
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            write_value_json(item, refs, false, out)?;
        }
        out.extend_from_slice(br"]}");
        Ok(())
    } else {
        write_value_json(args, refs, false, out)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CallMeta<'a> {
    pub id: &'a str,
    pub path: &'a [String],
    pub sync: bool,
    pub awaited: bool,
    pub settled: bool,
}

pub(crate) fn write_invoke_json(
    meta: CallMeta<'_>,
    target: &str,
    method: &str,
    args: &Value,
    refs: &[PreparedRef],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    out.extend_from_slice(br#"{"op":"invoke","id":"#);
    serde_json::to_writer(&mut *out, meta.id).map_err(transport)?;
    out.extend_from_slice(br#","path":"#);
    serde_json::to_writer(&mut *out, meta.path).map_err(transport)?;
    out.extend_from_slice(br#","target":"#);
    serde_json::to_writer(&mut *out, target).map_err(transport)?;
    out.extend_from_slice(br#","method":"#);
    serde_json::to_writer(&mut *out, method).map_err(transport)?;
    out.extend_from_slice(br#","args":"#);
    write_args_json(args, &mut refs.iter(), out)?;
    if meta.sync {
        out.extend_from_slice(br#","sync":true"#);
    }
    if !meta.awaited {
        out.extend_from_slice(br#","awaited":false"#);
    }
    if meta.settled {
        out.extend_from_slice(br#","settled":true"#);
    }
    out.push(b'}');
    Ok(())
}

pub(crate) fn write_call_json(
    meta: CallMeta<'_>,
    reference: u64,
    method: Option<&str>,
    args: &Value,
    refs: &[PreparedRef],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    out.extend_from_slice(br#"{"op":"call","id":"#);
    serde_json::to_writer(&mut *out, meta.id).map_err(transport)?;
    out.extend_from_slice(br#","path":"#);
    serde_json::to_writer(&mut *out, meta.path).map_err(transport)?;
    let _ = write!(out, ",\"reference\":{reference}");
    if let Some(method) = method {
        out.extend_from_slice(br#","method":"#);
        serde_json::to_writer(&mut *out, method).map_err(transport)?;
    }
    out.extend_from_slice(br#","args":"#);
    write_args_json(args, &mut refs.iter(), out)?;
    if meta.sync {
        out.extend_from_slice(br#","sync":true"#);
    }
    if !meta.awaited {
        out.extend_from_slice(br#","awaited":false"#);
    }
    if meta.settled {
        out.extend_from_slice(br#","settled":true"#);
    }
    out.push(b'}');
    Ok(())
}

pub(crate) fn write_return_json(
    id: &str,
    value: &Value,
    refs: &[PreparedRef],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    out.extend_from_slice(br#"{"op":"return","id":"#);
    serde_json::to_writer(&mut *out, id).map_err(transport)?;
    out.extend_from_slice(br#","value":"#);
    write_value_json(value, &mut refs.iter(), false, out)?;
    out.push(b'}');
    Ok(())
}

fn write_tagged_display(tag: &str, value: &impl fmt::Display, out: &mut Vec<u8>) {
    out.extend_from_slice(br#"{"type":""#);
    out.extend_from_slice(tag.as_bytes());
    out.extend_from_slice(br#"","value":""#);
    let _ = write!(out, "{value}");
    out.extend_from_slice(br#""}"#);
}

fn write_data_json(json: &Json, out: &mut Vec<u8>) -> Result<(), Error> {
    if !holds_beyond_safe(json) {
        out.extend_from_slice(br#"{"type":"data","value":"#);
        serde_json::to_writer(&mut *out, json).map_err(transport)?;
        out.push(b'}');
        return Ok(());
    }
    match json {
        Json::Array(items) => {
            out.extend_from_slice(br#"{"type":"list","value":["#);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_data_json(item, out)?;
            }
            out.extend_from_slice(br"]}");
        }
        Json::Object(fields) => {
            out.extend_from_slice(br#"{"type":"record","value":{"#);
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k).map_err(transport)?;
                out.push(b':');
                write_data_json(v, out)?;
            }
            out.extend_from_slice(br"}}");
        }
        Json::Number(number) if beyond_safe(number) => {
            write_tagged_display("bigint", number, out);
        }
        other => {
            out.extend_from_slice(br#"{"type":"data","value":"#);
            serde_json::to_writer(&mut *out, other).map_err(transport)?;
            out.push(b'}');
        }
    }
    Ok(())
}
