use std::fmt;

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};

use crate::session::chunks::Chunk;
use crate::session::protocol::Frame;
use crate::session::rpc::ParsedFrame;

use super::value_reader::{FailureSeed, OptImplSeed, WireValueSeed};
use super::{IncomingFrame, PathSeg, PathStack};

pub(super) struct IncomingSeed {
    pub(super) allow_settled: bool,
}

impl<'de> DeserializeSeed<'de> for IncomingSeed {
    type Value = IncomingFrame;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(IncomingVisitor {
            allow_settled: self.allow_settled,
        })
    }
}

struct IncomingVisitor {
    pub(super) allow_settled: bool,
}

impl<'de> Visitor<'de> for IncomingVisitor {
    type Value = IncomingFrame;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a protocol frame object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some(first_key) = map.next_key::<String>()? else {
            return Err(de::Error::missing_field("op"));
        };
        if first_key != "op" {
            return Err(de::Error::custom("expected op as first field"));
        }
        let op: String = map.next_value()?;
        let mut stack = PathStack::new();
        match op.as_str() {
            "chunk" => {
                let (mut transfer, mut seq, mut last, mut data) = (None, None, None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "transfer" => transfer = Some(map.next_value::<String>()?),
                        "seq" => seq = Some(map.next_value::<u64>()?),
                        "last" => last = Some(map.next_value::<bool>()?),
                        "data" => data = Some(map.next_value::<String>()?),
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["op", "transfer", "seq", "last", "data"],
                            ));
                        }
                    }
                }
                Ok(IncomingFrame::Chunk(Chunk {
                    op,
                    transfer: transfer.ok_or_else(|| de::Error::missing_field("transfer"))?,
                    seq: seq.ok_or_else(|| de::Error::missing_field("seq"))?,
                    last: last.ok_or_else(|| de::Error::missing_field("last"))?,
                    data: data.ok_or_else(|| de::Error::missing_field("data"))?,
                }))
            }
            "return" => {
                let (mut id, mut value) = (None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "value" => {
                            stack.segs.push(PathSeg::Root("value"));
                            value = Some(map.next_value_seed(WireValueSeed(&mut stack))?);
                            stack.segs.pop();
                        }
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Return {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        value: value.ok_or_else(|| de::Error::missing_field("value"))?,
                    },
                    ignored: stack.finish(),
                }))
            }
            "invoke" => {
                let (mut id, mut path, mut target, mut method, mut args) =
                    (None, None, None, None, None);
                let (mut sync, mut awaited, mut settled) = (false, true, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "path" => path = Some(map.next_value::<Vec<String>>()?),
                        "target" => target = Some(map.next_value::<String>()?),
                        "method" => method = Some(map.next_value::<String>()?),
                        "args" => {
                            stack.segs.push(PathSeg::Root("args"));
                            args = Some(map.next_value_seed(WireValueSeed(&mut stack))?);
                            stack.segs.pop();
                        }
                        "sync" => sync = map.next_value::<bool>()?,
                        "awaited" => awaited = map.next_value::<bool>()?,
                        "settled" if self.allow_settled => settled = map.next_value::<bool>()?,
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Invoke {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                        target: target.ok_or_else(|| de::Error::missing_field("target"))?,
                        method: method.ok_or_else(|| de::Error::missing_field("method"))?,
                        args: args.ok_or_else(|| de::Error::missing_field("args"))?,
                        sync,
                        awaited,
                        settled,
                    },
                    ignored: stack.finish(),
                }))
            }
            "call" => {
                let (mut id, mut path, mut reference, mut method, mut args) =
                    (None, None, None, None, None);
                let (mut sync, mut awaited, mut settled) = (false, true, false);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "path" => path = Some(map.next_value::<Vec<String>>()?),
                        "reference" => reference = Some(map.next_value::<u64>()?),
                        "method" => method = map.next_value::<Option<String>>()?,
                        "args" => {
                            stack.segs.push(PathSeg::Root("args"));
                            args = Some(map.next_value_seed(WireValueSeed(&mut stack))?);
                            stack.segs.pop();
                        }
                        "sync" => sync = map.next_value::<bool>()?,
                        "awaited" => awaited = map.next_value::<bool>()?,
                        "settled" if self.allow_settled => settled = map.next_value::<bool>()?,
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Call {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                        reference: reference
                            .ok_or_else(|| de::Error::missing_field("reference"))?,
                        method,
                        args: args.ok_or_else(|| de::Error::missing_field("args"))?,
                        sync,
                        awaited,
                        settled,
                    },
                    ignored: stack.finish(),
                }))
            }
            "get" => {
                let (mut id, mut path, mut reference, mut property) = (None, None, None, None);
                let (mut sync, mut awaited) = (false, true);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "path" => path = Some(map.next_value::<Vec<String>>()?),
                        "reference" => reference = Some(map.next_value::<u64>()?),
                        "property" => property = Some(map.next_value::<String>()?),
                        "sync" => sync = map.next_value::<bool>()?,
                        "awaited" => awaited = map.next_value::<bool>()?,
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Get {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                        reference: reference
                            .ok_or_else(|| de::Error::missing_field("reference"))?,
                        property: property.ok_or_else(|| de::Error::missing_field("property"))?,
                        sync,
                        awaited,
                    },
                    ignored: stack.finish(),
                }))
            }
            "await" => {
                let (mut id, mut path, mut reference) = (None, None, None);
                let (mut sync, mut awaited) = (false, true);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "path" => path = Some(map.next_value::<Vec<String>>()?),
                        "reference" => reference = Some(map.next_value::<u64>()?),
                        "sync" => sync = map.next_value::<bool>()?,
                        "awaited" => awaited = map.next_value::<bool>()?,
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Await {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        path: path.ok_or_else(|| de::Error::missing_field("path"))?,
                        reference: reference
                            .ok_or_else(|| de::Error::missing_field("reference"))?,
                        sync,
                        awaited,
                    },
                    ignored: stack.finish(),
                }))
            }
            "throw" => {
                let (mut id, mut error) = (None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        "error" => {
                            error = Some(map.next_value_seed(FailureSeed(&mut stack.ignored))?)
                        }
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Throw {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                        error: error.ok_or_else(|| de::Error::missing_field("error"))?,
                    },
                    ignored: stack.finish(),
                }))
            }
            "release" => {
                let (mut reference, mut count) = (None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "reference" => reference = Some(map.next_value::<u64>()?),
                        "count" => count = Some(map.next_value::<u64>()?),
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Release {
                        reference: reference
                            .ok_or_else(|| de::Error::missing_field("reference"))?,
                        count: count.ok_or_else(|| de::Error::missing_field("count"))?,
                    },
                    ignored: stack.finish(),
                }))
            }
            "cancel" => {
                let mut id = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Cancel {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    },
                    ignored: stack.finish(),
                }))
            }
            "ack" => {
                let mut id = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = Some(map.next_value::<String>()?),
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Ack {
                        id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                    },
                    ignored: stack.finish(),
                }))
            }
            "hello" => {
                let (mut version, mut endpoint, mut implementation, mut capabilities) =
                    (None, None, None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => version = Some(map.next_value::<u32>()?),
                        "endpoint" => endpoint = map.next_value::<Option<String>>()?,
                        "implementation" => {
                            implementation =
                                map.next_value_seed(OptImplSeed(&mut stack.ignored))?;
                        }
                        "capabilities" => capabilities = map.next_value::<Option<Vec<String>>>()?,
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            stack.ignored.push(other.to_owned());
                        }
                    }
                }
                Ok(IncomingFrame::Frame(ParsedFrame {
                    frame: Frame::Hello {
                        version: version.ok_or_else(|| de::Error::missing_field("version"))?,
                        endpoint,
                        implementation,
                        capabilities,
                    },
                    ignored: stack.finish(),
                }))
            }
            other => Err(de::Error::unknown_variant(
                other,
                &[
                    "hello", "invoke", "call", "get", "await", "return", "throw", "release",
                    "cancel", "ack",
                ],
            )),
        }
    }
}
