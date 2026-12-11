//! The zero-DOM JSON reader and writer (`wire_json`): every frame op, the
//! escape and depth rules, malformed input, and the writer's agreement with
//! the reader.

use serde_json::{json, Value as Json};

use crate::session::protocol::{Failure, Frame, WireValue};
use crate::session::rpc::{ParsedFrame, Value, MAX_DEPTH};
use crate::session::wire_json::{
    deeper_than_fast, parse_frame_fast, parse_incoming, write_invoke_json, write_return_json,
    CallMeta, IncomingFrame,
};

fn parsed(text: &str) -> ParsedFrame {
    parse_frame_fast(text.as_bytes()).expect("the frame parses")
}

fn value_json(value: &WireValue) -> Json {
    serde_json::to_value(value).expect("a value is JSON")
}

#[test]
fn every_frame_op_reads_from_its_text() {
    assert!(matches!(
        parsed(
            r#"{"op":"hello","version":5,"endpoint":"node","implementation":{"name":"n","version":"1"},"capabilities":["chunked"]}"#
        )
        .frame,
        Frame::Hello {
            version: 5,
            endpoint: Some(ref endpoint),
            implementation: Some(_),
            capabilities: Some(ref capabilities),
        } if endpoint == "node" && capabilities == &vec!["chunked".to_owned()]
    ));
    assert!(matches!(
        parsed(
            r#"{"op":"invoke","id":"rust:1","path":["a:2"],"target":"svc","method":"m","args":{"type":"undefined"},"sync":true,"awaited":false}"#
        )
        .frame,
        Frame::Invoke {
            ref id,
            ref path,
            ref target,
            ref method,
            sync: true,
            awaited: false,
            settled: false,
            ..
        } if id == "rust:1" && path == &vec!["a:2".to_owned()] && target == "svc" && method == "m"
    ));
    assert!(matches!(
        parsed(
            r#"{"op":"call","id":"rust:1","path":[],"reference":7,"method":"run","args":{"type":"undefined"}}"#
        )
        .frame,
        Frame::Call {
            reference: 7,
            method: Some(ref method),
            ..
        } if method == "run"
    ));
    assert!(matches!(
        parsed(r#"{"op":"get","id":"rust:1","path":[],"reference":7,"property":"size"}"#).frame,
        Frame::Get {
            reference: 7,
            ref property,
            ..
        } if property == "size"
    ));
    assert!(matches!(
        parsed(r#"{"op":"await","id":"rust:1","path":[],"reference":7}"#).frame,
        Frame::Await { reference: 7, .. }
    ));
    assert!(matches!(
        parsed(r#"{"op":"return","id":"rust:1","value":{"type":"undefined"}}"#).frame,
        Frame::Return { ref id, .. } if id == "rust:1"
    ));
    assert!(matches!(
        parsed(r#"{"op":"throw","id":"rust:1","error":{"name":"Busy","message":"later"}}"#).frame,
        Frame::Throw {
            error: Failure { ref name, .. },
            ..
        } if name == "Busy"
    ));
    assert!(matches!(
        parsed(r#"{"op":"release","reference":7,"count":2}"#).frame,
        Frame::Release {
            reference: 7,
            count: 2
        }
    ));
    assert!(matches!(
        parsed(r#"{"op":"cancel","id":"rust:1"}"#).frame,
        Frame::Cancel { ref id } if id == "rust:1"
    ));
    assert!(matches!(
        parsed(r#"{"op":"ack","id":"rust:1"}"#).frame,
        Frame::Ack { ref id } if id == "rust:1"
    ));
}

/// `settled` is read only from a far end that declared `settled-invoke`;
/// otherwise it is an unknown field of the call (#635).
#[test]
fn settled_is_read_only_when_the_capability_is_known() {
    let text = br#"{"op":"invoke","id":"rust:1","path":[],"target":"","method":"m","args":{"type":"undefined"},"settled":true}"#;
    let known = parse_incoming(text, true).expect("settled-invoke declared");
    let IncomingFrame::Frame(known) = known else {
        panic!("a frame");
    };
    assert!(matches!(known.frame, Frame::Invoke { settled: true, .. }));
    assert!(known.ignored.is_empty(), "{:?}", known.ignored);

    let unknown = parse_incoming(text, false).expect("settled-invoke not declared");
    let IncomingFrame::Frame(unknown) = unknown else {
        panic!("a frame");
    };
    assert!(matches!(
        unknown.frame,
        Frame::Invoke { settled: false, .. }
    ));
    assert_eq!(unknown.ignored, vec!["settled".to_owned()]);
}

/// Brackets and braces inside a string do not count as nesting: the scan
/// skips them, escaped quotes included.
#[test]
fn a_string_does_not_open_or_close_the_depth_count() {
    let text = br#"["a\"[[[[", {"a": "]]]]]"}]"#;
    assert!(!deeper_than_fast(text, 2));
    // The escaped quote ends no string: what follows stays text.
    assert!(!deeper_than_fast(br#"["a\"[[[[["]"#, 2));
    assert!(!deeper_than_fast(br#"["\u005b\u005b"]"#, 1));
}

/// A value nests at most `MAX_DEPTH` levels: the next one is reported
/// without being parsed.
#[test]
fn values_nest_up_to_the_limit_and_no_further() {
    let nested = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
    assert!(!deeper_than_fast(nested(MAX_DEPTH).as_bytes(), MAX_DEPTH));
    assert!(deeper_than_fast(
        nested(MAX_DEPTH + 1).as_bytes(),
        MAX_DEPTH
    ));
    let objects = |levels: usize| format!("{}0{}", r#"{"a":"#.repeat(levels), "}".repeat(levels));
    assert!(deeper_than_fast(
        objects(MAX_DEPTH + 1).as_bytes(),
        MAX_DEPTH
    ));
}

#[test]
fn escapes_read_back_as_the_text_they_stand_for() {
    let frame = parsed(
        r#"{"op":"return","id":"main:1","value":{"type":"data","value":"a\"b\\c\nd\u00e9\ud83d\ude00"}}"#,
    );
    let Frame::Return { value, .. } = frame.frame else {
        panic!("a return");
    };
    let WireValue::Data(Json::String(text)) = value else {
        panic!("a string");
    };
    assert_eq!(text, "a\"b\\c\nd\u{e9}\u{1f600}");
}

#[test]
fn nested_lists_records_and_references_read_back() {
    let frame = parsed(
        r#"{"op":"return","id":"main:1","value":{"type":"record","value":{"items":{"type":"list","value":[{"type":"data","value":[1,2]},{"type":"undefined"},{"type":"reference","value":{"id":3,"home":false,"kind":"object","origin":["node:1"]}}]},"none":{"type":"data","value":null}}}}"#,
    );
    let Frame::Return { value, .. } = frame.frame else {
        panic!("a return");
    };
    let WireValue::Record(fields) = value else {
        panic!("a record");
    };
    assert_eq!(
        value_json(&fields["none"]),
        json!({"type": "data", "value": null})
    );
    let WireValue::List(items) = &fields["items"] else {
        panic!("a list");
    };
    assert_eq!(
        value_json(&items[0]),
        json!({"type": "data", "value": [1, 2]})
    );
    assert!(matches!(items[1], WireValue::Undefined));
    assert!(matches!(
        items[2],
        WireValue::Reference {
            id: 3,
            home: false,
            ..
        }
    ));
}

/// An unknown field is named by the path it was read at (#635): the key at
/// the top of a frame, and `args.value[0].value.x.nope` inside a value.
#[test]
fn unknown_fields_are_named_by_their_paths() {
    let frame = parsed(
        r#"{"op":"invoke","id":"main:1","path":[],"target":"","method":"m","args":{"type":"list","value":[{"type":"record","value":{"x":{"type":"undefined","nope":1}}}]},"extra":1,"trace":"t"}"#,
    );
    assert_eq!(
        frame.ignored,
        vec![
            "args.value[0].value.x.nope".to_owned(),
            "extra".to_owned(),
            "trace".to_owned(),
        ]
    );
}

#[test]
fn malformed_frames_are_transport_errors() {
    for text in [
        "{",
        "null",
        "[]",
        r#"{"op":"nope","id":"main:1"}"#,
        r#"{"op":"invoke"}"#,
        r#"{"op":"ack","id":"main:1"} trailing"#,
        r#"{"op":"chunk","transfer":"t","seq":0,"last":true}"#,
        r#"{"op":"invoke","id":"main:1","path":[],"target":"","method":"m","args":{"type":"nope"}}"#,
    ] {
        assert!(
            parse_frame_fast(text.as_bytes()).is_err(),
            "{text} is not a frame"
        );
    }
}

/// The streaming reader takes `op` first; a frame that puts it elsewhere
/// reads through the parsed-value path, with the same frame.
#[test]
fn a_frame_whose_op_is_not_first_still_reads() {
    let frame = parsed(r#"{"id":"main:1","op":"ack"}"#);
    assert!(matches!(frame.frame, Frame::Ack { ref id } if id == "main:1"));
    assert!(frame.ignored.is_empty(), "{:?}", frame.ignored);
}

/// A `chunk` frame is taken before the frame layer: its parts, and nothing
/// else.
#[test]
fn a_chunk_frame_reads_as_a_chunk() {
    let incoming = parse_incoming(
        br#"{"op":"chunk","transfer":"main:1","seq":2,"last":true,"data":"aGk="}"#,
        false,
    )
    .expect("a chunk");
    let IncomingFrame::Chunk(chunk) = incoming else {
        panic!("a chunk");
    };
    assert_eq!(
        (chunk.transfer.as_str(), chunk.seq, chunk.last),
        ("main:1", 2, true)
    );
    assert_eq!(chunk.data, "aGk=");
    assert!(parse_incoming(
        br#"{"op":"chunk","transfer":"main:1","seq":0,"last":true,"data":"","extra":1}"#,
        false
    )
    .is_err());
}

#[test]
fn the_writer_and_the_reader_agree_on_a_call() {
    let args = Value::List(vec![
        Value::Data(json!(1)),
        Value::Bytes(b"hi".to_vec()),
        Value::Undefined,
        Value::Signal,
        Value::Record([("k".to_owned(), Value::Data(json!("v")))].into()),
    ]);
    let mut text = Vec::new();
    write_invoke_json(
        CallMeta {
            id: "rust:1",
            path: &["node:2".to_owned()],
            sync: true,
            awaited: false,
            settled: true,
        },
        "",
        "events.call_batch",
        &args,
        &[],
        &mut text,
    )
    .expect("the invoke is written");
    let frame = parse_incoming(&text, true).expect("the writer's own invoke reads back");
    let IncomingFrame::Frame(frame) = frame else {
        panic!("a frame");
    };
    assert!(frame.ignored.is_empty(), "{:?}", frame.ignored);
    let Frame::Invoke {
        id,
        path,
        target,
        method,
        args,
        sync,
        awaited,
        settled,
    } = frame.frame
    else {
        panic!("an invoke");
    };
    assert_eq!(
        (id.as_str(), target.as_str(), method.as_str()),
        ("rust:1", "", "events.call_batch")
    );
    assert_eq!(path, vec!["node:2".to_owned()]);
    assert!(sync && !awaited && settled);
    assert_eq!(
        value_json(&args),
        json!({
            "type": "list",
            "value": [
                {"type": "data", "value": 1},
                {"type": "bytes", "value": "aGk="},
                {"type": "undefined"},
                {"type": "signal"},
                {"type": "record", "value": {"k": {"type": "data", "value": "v"}}},
            ],
        })
    );
}

#[test]
fn the_writer_and_the_reader_agree_on_a_reply() {
    for (value, wire) in [
        (Value::Undefined, json!({"type": "undefined"})),
        (
            Value::Data(json!({"a": [1, "b"]})),
            json!({"type": "data", "value": {"a": [1, "b"]}}),
        ),
        (
            Value::Bytes(vec![0, 255]),
            json!({"type": "bytes", "value": "AP8="}),
        ),
        (
            Value::BigInt("12345678901234567890".parse().unwrap()),
            json!({"type": "bigint", "value": "12345678901234567890"}),
        ),
    ] {
        let mut text = Vec::new();
        write_return_json("main:1", &value, &[], &mut text).expect("the reply is written");
        let frame = parse_frame_fast(&text).expect("the writer's own reply reads back");
        let Frame::Return { id, value } = frame.frame else {
            panic!("a return");
        };
        assert_eq!(id, "main:1");
        assert_eq!(value_json(&value), wire);
    }
}
