//! The binary-v1 codec (`wire_bin`): the magic byte, every frame op and
//! value kind, chunks, and malformed input.

use serde_json::json;

use crate::session::protocol::Failure;
use crate::session::rpc::Value;
use crate::session::wire_bin::{
    chunk_slice_size, decode_incoming, encode_chunk, write_await, write_call, write_control_frame,
    write_get, write_invoke, write_return, write_throw, BinFrame, BinValue, IncomingBin,
    CAPABILITY, MAGIC,
};
use crate::session::wire_json::CallMeta;

fn decoded(bytes: &[u8]) -> BinFrame {
    match decode_incoming(bytes).expect("the frame decodes") {
        IncomingBin::Frame(frame) => frame,
        IncomingBin::Chunk(_) => panic!("a frame"),
    }
}

fn meta(settled: bool) -> CallMeta<'static> {
    CallMeta {
        id: "rust:1",
        path: &[],
        sync: true,
        awaited: false,
        settled,
    }
}

/// A binary frame says so in its first byte; a JSON frame starts with `{`,
/// so one reader takes both (`decode_incoming` rejects text).
#[test]
fn the_magic_byte_tells_a_binary_frame_from_json() {
    assert_eq!(CAPABILITY, "binary-v1");
    assert_eq!(MAGIC, 0x01);
    assert_ne!(MAGIC, b'{');
    let mut out = Vec::new();
    write_control_frame(
        &crate::session::protocol::Frame::Ack { id: "a".into() },
        &mut out,
    )
    .unwrap();
    assert_eq!(out[0], MAGIC);
    assert!(decode_incoming(b"{\"op\":\"ack\",\"id\":\"a\"}").is_err());
}

#[test]
fn every_frame_op_writes_and_reads_back() {
    let mut out = Vec::new();
    write_invoke(
        meta(true),
        "svc",
        "m",
        &Value::List(vec![Value::Data(json!(7))]),
        &[],
        &mut out,
    );
    let BinFrame::Invoke {
        id,
        path,
        target,
        method,
        args,
        sync,
        awaited,
        settled,
    } = decoded(&out)
    else {
        panic!("an invoke");
    };
    assert_eq!(
        (id.as_str(), target.as_str(), method.as_str()),
        ("rust:1", "svc", "m")
    );
    assert!(path.is_empty() && sync && !awaited && settled);
    assert!(
        matches!(args, BinValue::List(ref items) if matches!(items[0], BinValue::Data(ref n) if *n == json!(7)))
    );

    let mut out = Vec::new();
    write_call(
        meta(false),
        9,
        Some("run"),
        &Value::Undefined,
        &[],
        &mut out,
    );
    let BinFrame::Call {
        reference: 9,
        method: Some(ref name),
        settled: false,
        ..
    } = decoded(&out)
    else {
        panic!("a call");
    };
    assert_eq!(name, "run");

    let mut out = Vec::new();
    write_call(meta(false), 9, None, &Value::Undefined, &[], &mut out);
    assert!(matches!(decoded(&out), BinFrame::Call { method: None, .. }));

    let mut out = Vec::new();
    write_get("rust:2", &[], 9, "size", false, true, &mut out);
    assert!(matches!(
        decoded(&out),
        BinFrame::Get {
            reference: 9,
            ref property,
            ..
        } if property == "size"
    ));

    let mut out = Vec::new();
    write_await("rust:3", &[], 9, false, true, &mut out);
    assert!(matches!(
        decoded(&out),
        BinFrame::Await { reference: 9, .. }
    ));

    let mut out = Vec::new();
    write_return("rust:4", &Value::Data(json!("hi")), &[], &mut out);
    assert!(matches!(
        decoded(&out),
        BinFrame::Return { value: BinValue::Data(ref text), .. } if *text == json!("hi")
    ));

    let mut out = Vec::new();
    write_throw(
        "rust:5",
        &Failure {
            name: "Busy".into(),
            message: "later".into(),
            graph: Some(json!({ "code": "Busy" })),
        },
        &mut out,
    )
    .unwrap();
    let BinFrame::Throw { error, .. } = decoded(&out) else {
        panic!("a throw");
    };
    assert_eq!(
        (error.name.as_str(), error.message.as_str()),
        ("Busy", "later")
    );
    assert_eq!(error.graph, Some(json!({ "code": "Busy" })));

    for (frame, expected) in [
        (
            crate::session::protocol::Frame::Release {
                reference: 9,
                count: 2,
            },
            "release",
        ),
        (
            crate::session::protocol::Frame::Cancel {
                id: "rust:6".into(),
            },
            "cancel",
        ),
        (
            crate::session::protocol::Frame::Ack {
                id: "rust:7".into(),
            },
            "ack",
        ),
    ] {
        let mut out = Vec::new();
        write_control_frame(&frame, &mut out).unwrap();
        let read = decoded(&out);
        assert!(
            matches!(
                (read, expected),
                (
                    BinFrame::Release {
                        reference: 9,
                        count: 2
                    },
                    "release"
                ) | (BinFrame::Cancel { .. }, "cancel")
                    | (BinFrame::Ack { .. }, "ack")
            ),
            "{expected} does not read back"
        );
    }
}

#[test]
fn every_value_kind_writes_and_reads_back() {
    type Case = (Value, fn(&BinValue) -> bool);
    let cases: Vec<Case> = vec![
        (Value::Undefined, |v| matches!(v, BinValue::Undefined)),
        (Value::Signal, |v| matches!(v, BinValue::Signal)),
        (
            Value::Data(json!(null)),
            |v| matches!(v, BinValue::Data(n) if *n == json!(null)),
        ),
        (
            Value::Data(json!(true)),
            |v| matches!(v, BinValue::Data(n) if *n == json!(true)),
        ),
        (
            Value::Data(json!(-3)),
            |v| matches!(v, BinValue::Data(n) if *n == json!(-3)),
        ),
        (
            Value::Data(json!(1.5)),
            |v| matches!(v, BinValue::Data(n) if *n == json!(1.5)),
        ),
        (
            Value::Data(json!("t")),
            |v| matches!(v, BinValue::Data(n) if *n == json!("t")),
        ),
        (
            Value::Bytes(vec![0, 255]),
            |v| matches!(v, BinValue::Bytes(b) if b == &[0, 255]),
        ),
        (
            Value::Data(json!([1, "a"])),
            |v| matches!(v, BinValue::Data(n) if *n == json!([1, "a"])),
        ),
        (
            Value::Data(json!({"k": 1})),
            |v| matches!(v, BinValue::Data(n) if *n == json!({"k": 1})),
        ),
        (
            Value::List(vec![Value::Data(json!(1)), Value::Undefined]),
            |v| matches!(v, BinValue::List(items) if items.len() == 2),
        ),
        (
            Value::Record([("k".to_owned(), Value::Data(json!(1)))].into()),
            |v| matches!(v, BinValue::Record(fields) if fields.contains_key("k")),
        ),
        (
            Value::Instant("2026-12-11T00:00:00Z".parse().unwrap()),
            |v| v.tag() == Some("instant"),
        ),
        (
            Value::BigInt("12345678901234567890".parse().unwrap()),
            |v| v.tag() == Some("bigint"),
        ),
        (
            Value::Uuid("00000000-0000-0000-0000-000000000001".parse().unwrap()),
            |v| v.tag() == Some("uuid"),
        ),
        (
            Value::Map(vec![(Value::Data(json!("k")), Value::Data(json!(1)))]),
            |v| v.tag() == Some("map"),
        ),
        (Value::Set(vec![Value::Data(json!(1))]), |v| {
            v.tag() == Some("set")
        }),
    ];
    for (value, matches) in cases {
        let mut out = Vec::new();
        write_return("rust:1", &value, &[], &mut out);
        let BinFrame::Return { value: read, .. } = decoded(&out) else {
            panic!("a return");
        };
        assert!(matches(&read), "a value does not read back as itself");
    }
}

#[test]
fn a_chunk_reads_back_with_its_transfer_and_slice() {
    let bytes = encode_chunk("rust:1", 3, true, b"hi");
    let IncomingBin::Chunk(chunk) = decode_incoming(&bytes).expect("a chunk") else {
        panic!("a chunk");
    };
    assert_eq!(
        (chunk.transfer.as_str(), chunk.seq, chunk.last),
        ("rust:1", 3, true)
    );
    assert_eq!(chunk.data, b"hi");
    // A slice fits the limit whole: magic, op, transfer, seq, last, length.
    let limit = 64;
    let size = chunk_slice_size(limit, "rust:1");
    assert!(encode_chunk("rust:1", 0, false, &vec![0u8; size]).len() <= limit);
}

#[test]
fn malformed_binary_frames_are_transport_errors() {
    let mut unknown_op = vec![MAGIC, 0xEE];
    assert!(decode_incoming(&unknown_op).is_err());
    // A value tag this side does not know.
    let unknown_value = vec![MAGIC, crate::session::wire_bin::OP_RETURN, 1, b'a', 0xEE];
    assert!(decode_incoming(&unknown_value).is_err());
    // Truncated: the magic alone, and a string whose bytes are cut off.
    assert!(decode_incoming(&[MAGIC]).is_err());
    assert!(decode_incoming(&[MAGIC, crate::session::wire_bin::OP_CANCEL, 4, b'a']).is_err());
    // A varint that never ends.
    let mut endless = vec![MAGIC, crate::session::wire_bin::OP_CANCEL];
    endless.extend(std::iter::repeat_n(0x80, 16));
    assert!(decode_incoming(&endless).is_err());
    // Bytes after the frame.
    unknown_op.push(0);
    assert!(decode_incoming(&unknown_op).is_err());
    assert!(decode_incoming(b"").is_err());
}
