use serde_json::Value as Json;

use crate::session::protocol::{Failure, Kind};
use crate::session::Error;

use super::*;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn byte(&mut self) -> Result<u8, Error> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| transport("truncated binary frame"))?;
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.buf.len())
            .ok_or_else(|| transport("truncated binary frame"))?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    fn varint(&mut self) -> Result<u64, Error> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.byte()?;
            if shift >= 64 {
                return Err(transport("varint overflow"));
            }
            value |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    #[inline]
    fn zigzag(&mut self) -> Result<i64, Error> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ (-((v & 1) as i64)))
    }

    #[inline]
    fn string(&mut self) -> Result<String, Error> {
        let len = self.varint()? as usize;
        let slice = self.bytes(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| transport("invalid UTF-8 in binary frame"))
    }

    fn str_vec(&mut self) -> Result<Vec<String>, Error> {
        let len = self.varint()? as usize;
        let mut out = Vec::with_capacity(len.min(64));
        for _ in 0..len {
            out.push(self.string()?);
        }
        Ok(out)
    }

    fn value(&mut self, depth: usize) -> Result<BinValue, Error> {
        if depth > MAX_DEPTH + 2 {
            return Err(Error::Value {
                message: format!("frame nested deeper than {} levels", MAX_DEPTH),
                reason: Some("too-deep"),
            });
        }
        let tag = self.byte()?;
        Ok(match tag {
            VAL_UNDEFINED => BinValue::Undefined,
            VAL_SIGNAL => BinValue::Signal,
            VAL_NULL => BinValue::Data(Json::Null),
            VAL_FALSE => BinValue::Data(Json::Bool(false)),
            VAL_TRUE => BinValue::Data(Json::Bool(true)),
            VAL_I64 => BinValue::Data(Json::Number(Number::from(self.zigzag()?))),
            VAL_U64 => BinValue::Data(Json::Number(Number::from(self.varint()?))),
            VAL_F64 => {
                let b: [u8; 8] = self.bytes(8)?.try_into().unwrap();
                let f = f64::from_le_bytes(b);
                let n = Number::from_f64(f)
                    .ok_or_else(|| transport("non-finite f64 in binary frame"))?;
                BinValue::Data(Json::Number(n))
            }
            VAL_STRING => BinValue::Data(Json::String(self.string()?)),
            VAL_BYTES => {
                let len = self.varint()? as usize;
                BinValue::Bytes(self.bytes(len)?.to_vec())
            }
            VAL_ARRAY => {
                let len = self.varint()? as usize;
                let mut items = Vec::with_capacity(len.min(1024));
                let mut pure_json = true;
                for _ in 0..len {
                    let v = self.value(depth + 1)?;
                    if !matches!(v, BinValue::Data(_)) {
                        pure_json = false;
                    }
                    items.push(v);
                }
                if pure_json {
                    BinValue::Data(Json::Array(
                        items
                            .into_iter()
                            .map(|v| match v {
                                BinValue::Data(j) => j,
                                _ => unreachable!(),
                            })
                            .collect(),
                    ))
                } else {
                    BinValue::List(items)
                }
            }
            VAL_OBJECT => {
                let len = self.varint()? as usize;
                let mut entries = Vec::with_capacity(len.min(1024));
                let mut pure_json = true;
                for _ in 0..len {
                    let k = self.string()?;
                    let v = self.value(depth + 1)?;
                    if !matches!(v, BinValue::Data(_)) {
                        pure_json = false;
                    }
                    entries.push((k, v));
                }
                if pure_json {
                    let mut map = Map::with_capacity(entries.len());
                    for (k, v) in entries {
                        let BinValue::Data(j) = v else { unreachable!() };
                        map.insert(k, j);
                    }
                    BinValue::Data(Json::Object(map))
                } else {
                    let mut rec = BTreeMap::new();
                    for (k, v) in entries {
                        rec.insert(k, v);
                    }
                    BinValue::Record(rec)
                }
            }
            VAL_LIST => {
                let len = self.varint()? as usize;
                let mut items = Vec::with_capacity(len.min(1024));
                for _ in 0..len {
                    items.push(self.value(depth + 1)?);
                }
                BinValue::List(items)
            }
            VAL_RECORD => {
                let len = self.varint()? as usize;
                let mut rec = BTreeMap::new();
                for _ in 0..len {
                    let k = self.string()?;
                    let v = self.value(depth + 1)?;
                    rec.insert(k, v);
                }
                BinValue::Record(rec)
            }
            VAL_REFERENCE => {
                let id = self.varint()?;
                let home = self.byte()? != 0;
                let kind = match self.byte()? {
                    0 => Kind::Function,
                    1 => Kind::Future,
                    2 => Kind::Object,
                    3 => Kind::Plugin,
                    _ => return Err(transport("invalid reference kind in binary frame")),
                };
                let origin = self.str_vec()?;
                BinValue::Reference {
                    id,
                    home,
                    kind,
                    origin,
                }
            }
            VAL_INSTANT => BinValue::Instant(self.string()?.parse()?),
            VAL_DATETIME => BinValue::DateTime(self.string()?.parse()?),
            VAL_DATE => BinValue::Date(self.string()?.parse()?),
            VAL_TIME => BinValue::Time(self.string()?.parse()?),
            VAL_MAP => {
                let len = self.varint()? as usize;
                let mut entries = Vec::with_capacity(len.min(1024));
                for _ in 0..len {
                    let k = self.value(depth + 1)?;
                    let v = self.value(depth + 1)?;
                    entries.push((k, v));
                }
                BinValue::Map(entries)
            }
            VAL_SET => {
                let len = self.varint()? as usize;
                let mut elems = Vec::with_capacity(len.min(1024));
                for _ in 0..len {
                    elems.push(self.value(depth + 1)?);
                }
                BinValue::Set(elems)
            }
            VAL_BIGINT => BinValue::BigInt(self.string()?.parse()?),
            VAL_DECIMAL => BinValue::Decimal(self.string()?.parse()?),
            VAL_UUID => {
                let b: [u8; 16] = self.bytes(16)?.try_into().unwrap();
                BinValue::Uuid(Uuid::from_bytes(b))
            }
            other => return Err(transport(format!("unknown binary value tag {other}"))),
        })
    }
}

pub(crate) fn decode_incoming(buf: &[u8]) -> Result<IncomingBin, Error> {
    let mut r = Reader::new(buf);
    if r.byte()? != MAGIC {
        return Err(transport("invalid binary frame magic"));
    }
    let op = r.byte()?;
    let out = match op {
        OP_CHUNK => {
            let transfer = r.string()?;
            let seq = r.varint()?;
            let last = r.byte()? != 0;
            let len = r.varint()? as usize;
            let data = r.bytes(len)?.to_vec();
            IncomingBin::Chunk(BinChunk {
                transfer,
                seq,
                last,
                data,
            })
        }
        OP_INVOKE => {
            let flags = r.byte()?;
            let id = r.string()?;
            let path = r.str_vec()?;
            let target = r.string()?;
            let method = r.string()?;
            let args = r.value(0)?;
            IncomingBin::Frame(BinFrame::Invoke {
                id,
                path,
                target,
                method,
                args,
                sync: (flags & FLAG_SYNC) != 0,
                awaited: (flags & FLAG_NOT_AWAITED) == 0,
                settled: (flags & FLAG_SETTLED) != 0,
            })
        }
        OP_CALL => {
            let flags = r.byte()?;
            let id = r.string()?;
            let path = r.str_vec()?;
            let reference = r.varint()?;
            let method = if r.byte()? != 0 {
                Some(r.string()?)
            } else {
                None
            };
            let args = r.value(0)?;
            IncomingBin::Frame(BinFrame::Call {
                id,
                path,
                reference,
                method,
                args,
                sync: (flags & FLAG_SYNC) != 0,
                awaited: (flags & FLAG_NOT_AWAITED) == 0,
                settled: (flags & FLAG_SETTLED) != 0,
            })
        }
        OP_GET => {
            let flags = r.byte()?;
            let id = r.string()?;
            let path = r.str_vec()?;
            let reference = r.varint()?;
            let property = r.string()?;
            IncomingBin::Frame(BinFrame::Get {
                id,
                path,
                reference,
                property,
                sync: (flags & FLAG_SYNC) != 0,
                awaited: (flags & FLAG_NOT_AWAITED) == 0,
            })
        }
        OP_AWAIT => {
            let flags = r.byte()?;
            let id = r.string()?;
            let path = r.str_vec()?;
            let reference = r.varint()?;
            IncomingBin::Frame(BinFrame::Await {
                id,
                path,
                reference,
                sync: (flags & FLAG_SYNC) != 0,
                awaited: (flags & FLAG_NOT_AWAITED) == 0,
            })
        }
        OP_RETURN => {
            let id = r.string()?;
            let value = r.value(0)?;
            IncomingBin::Frame(BinFrame::Return { id, value })
        }
        OP_THROW => {
            let id = r.string()?;
            let name = r.string()?;
            let message = r.string()?;
            let graph = if r.byte()? != 0 {
                let len = r.varint()? as usize;
                let slice = r.bytes(len)?;
                Some(serde_json::from_slice(slice).map_err(transport)?)
            } else {
                None
            };
            IncomingBin::Frame(BinFrame::Throw {
                id,
                error: Failure {
                    name,
                    message,
                    graph,
                },
            })
        }
        OP_RELEASE => {
            let reference = r.varint()?;
            let count = r.varint()?;
            IncomingBin::Frame(BinFrame::Release { reference, count })
        }
        OP_CANCEL => {
            let id = r.string()?;
            IncomingBin::Frame(BinFrame::Cancel { id })
        }
        OP_ACK => {
            let id = r.string()?;
            IncomingBin::Frame(BinFrame::Ack { id })
        }
        other => return Err(transport(format!("unknown binary frame op {other}"))),
    };
    if r.pos != buf.len() {
        return Err(transport("trailing bytes in binary frame"));
    }
    Ok(out)
}
