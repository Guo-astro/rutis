//! What a session negotiates: `binary-v1` (binary frames instead of JSON
//! text), `settled-invoke` (a future settled in the reply, not awaited in a
//! second round-trip), and the frames a far end without either gets.

use serde_json::json;

use super::*;
use crate::session::wire_bin::{decode_incoming, write_return, BinFrame, IncomingBin};

/// The far end's greeting, declaring `capabilities` (§2.1).
fn greeting(capabilities: &[&str]) -> Frame {
    Frame::Hello {
        version: ENDPOINT_PROTOCOL,
        endpoint: Some("node".into()),
        implementation: None,
        capabilities: Some(capabilities.iter().map(|value| value.to_string()).collect()),
    }
}

/// The raw bytes of the next message the far end receives.
fn bytes(far: &mut Far) -> Vec<u8> {
    far.receiver.lock().unwrap().recv().unwrap().unwrap()
}

/// A session at `ready`, with `far` greeted by `capabilities`.
async fn negotiated(capabilities: &[&str]) -> (Connection, Far) {
    let (local, mut far) = far_pair();
    let peer = Connection::open(local, Arc::new(EchoCall), rust()).unwrap();
    // The far end reads the session's greeting, then greets.
    assert!(matches!(
        serde_json::from_slice::<Frame>(&bytes(&mut far)).unwrap(),
        Frame::Hello {
            version: ENDPOINT_PROTOCOL,
            ..
        }
    ));
    send(&mut far, greeting(capabilities));
    peer.ready().await.unwrap();
    (peer, far)
}

#[tokio::test]
async fn a_far_end_declaring_binary_v1_gets_binary_frames() {
    let (peer, mut far) = negotiated(&["binary-v1"]).await;
    let reply = peer
        .invoke_settled("", "m", Value::List(vec![Value::Data(json!(1))]))
        .expect("the call is written");
    let frame = bytes(&mut far);
    assert_eq!(frame[0], crate::session::wire_bin::MAGIC, "binary frame");
    let IncomingBin::Frame(BinFrame::Invoke {
        id, target, method, ..
    }) = decode_incoming(&frame).expect("the far end reads it")
    else {
        panic!("an invoke");
    };
    assert_eq!((target.as_str(), method.as_str()), ("", "m"));
    // The answer crosses in binary too.
    let mut answer = Vec::new();
    write_return(&id, &Value::Data(json!("ok")), &[], &mut answer);
    far.sender.lock().unwrap().send(&answer).unwrap();
    let value = reply.await.unwrap();
    assert_eq!(value, Value::Data(json!("ok")));
}

#[tokio::test]
async fn a_far_end_without_binary_v1_gets_json_text() {
    let (peer, mut far) = negotiated(&["chunked"]).await;
    let reply = peer
        .invoke_settled("", "m", Value::List(vec![Value::Data(json!(1))]))
        .expect("the call is written");
    let frame = bytes(&mut far);
    assert_eq!(frame[0], b'{', "JSON text frame");
    assert!(matches!(
        serde_json::from_slice::<Frame>(&frame).unwrap(),
        Frame::Invoke { ref method, .. } if method == "m"
    ));
    let id = match serde_json::from_slice::<Frame>(&frame).unwrap() {
        Frame::Invoke { id, .. } => id,
        _ => unreachable!(),
    };
    send(
        &mut far,
        Frame::Return {
            id,
            value: WireValue::Data(json!("ok")),
        },
    );
    let value = reply.await.unwrap();
    assert_eq!(value, Value::Data(json!("ok")));
}

/// The settled call is answered on its own id: the caller sends no `await`
/// after the reply, so the next frame the far end sees is the next call.
#[tokio::test]
async fn a_far_end_declaring_settled_invoke_is_answered_in_one_round_trip() {
    let (peer, mut far) = negotiated(&["settled-invoke"]).await;
    let reply = peer
        .invoke_settled("", "m", Value::List(vec![]))
        .expect("the call is written");
    let frame = bytes(&mut far);
    let text = std::str::from_utf8(&frame).unwrap();
    assert!(text.contains("\"settled\":true"), "{text}");
    let Frame::Invoke { id, settled, .. } = serde_json::from_slice(&frame).unwrap() else {
        panic!("an invoke");
    };
    assert!(settled);
    send(
        &mut far,
        Frame::Return {
            id: id.clone(),
            value: WireValue::Data(json!("ok")),
        },
    );
    assert_eq!(reply.await.unwrap(), Value::Data(json!("ok")));
    // No `await` went out for it: the next frame is the next call.
    let next = peer
        .invoke_settled("", "m", Value::List(vec![]))
        .expect("the next call is written");
    assert!(matches!(
        serde_json::from_slice::<Frame>(&bytes(&mut far)).unwrap(),
        Frame::Invoke { method, .. } if method == "m"
    ));
    drop(next);
}

/// Without `settled-invoke` the field is never written: an older far end
/// fails a call carrying a field it does not know (#635, `SESS-66`).
#[tokio::test]
async fn a_far_end_without_settled_invoke_never_gets_the_field() {
    let (peer, mut far) = negotiated(&[]).await;
    let reply = peer
        .invoke_settled("", "m", Value::List(vec![]))
        .expect("the call is written");
    let frame = bytes(&mut far);
    let text = std::str::from_utf8(&frame).unwrap();
    assert!(!text.contains("settled"), "{text}");
    let Frame::Invoke { id, settled, .. } = serde_json::from_slice(&frame).unwrap() else {
        panic!("an invoke");
    };
    assert!(!settled);
    send(
        &mut far,
        Frame::Return {
            id,
            value: WireValue::Data(json!("ok")),
        },
    );
    assert_eq!(reply.await.unwrap(), Value::Data(json!("ok")));
}
