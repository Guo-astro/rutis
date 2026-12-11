use super::super::*;
use crate::session::wire_bin::{self, BinFrame, BinValue};

impl Connection {
    pub(super) fn decode_bin_each(
        &self,
        values: impl IntoIterator<Item = BinValue>,
    ) -> Result<Vec<Value>, Error> {
        let mut decoded = Vec::new();
        let mut refused = None;
        for value in values {
            match self.decode_bin(value) {
                Ok(value) => decoded.push(value),
                Err(error @ Error::Value { .. }) => {
                    refused.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        match refused {
            Some(error) => Err(error),
            None => Ok(decoded),
        }
    }

    pub(super) fn decode_bin(&self, value: BinValue) -> Reply {
        let refused = value.tag().and_then(|tag| {
            let capability = format!("value-{tag}");
            (!self.declares(&capability)).then(|| {
                Error::value(format!(
                    "received a {tag} value, which this side does not take \
                     (it did not declare the capability {capability})"
                ))
            })
        });
        let value = match (refused, value) {
            (Some(error), BinValue::Map(entries)) => {
                self.decode_bin_each(entries.into_iter().flat_map(|(k, v)| [k, v]))?;
                return Err(error);
            }
            (Some(error), BinValue::Set(elements)) => {
                self.decode_bin_each(elements)?;
                return Err(error);
            }
            (Some(error), _) => return Err(error),
            (None, value) => value,
        };
        Ok(match value {
            BinValue::Undefined => Value::Undefined,
            BinValue::Signal => Value::Signal,
            BinValue::Data(json) => Value::Data(json),
            BinValue::Bytes(bytes) => Value::Bytes(bytes),
            BinValue::Instant(v) => Value::Instant(v),
            BinValue::DateTime(v) => Value::DateTime(v),
            BinValue::Date(v) => Value::Date(v),
            BinValue::Time(v) => Value::Time(v),
            BinValue::BigInt(v) => Value::BigInt(v),
            BinValue::Decimal(v) => Value::Decimal(v),
            BinValue::Uuid(v) => Value::Uuid(v),
            BinValue::List(items) => Value::List(nulls(self.decode_bin_each(items)?)),
            BinValue::Record(fields) => {
                let (keys, values): (Vec<_>, Vec<_>) = fields.into_iter().unzip();
                Value::Record(
                    keys.into_iter()
                        .zip(nulls(self.decode_bin_each(values)?))
                        .collect(),
                )
            }
            BinValue::Map(entries) => {
                let mut decoded = self
                    .decode_bin_each(entries.into_iter().flat_map(|(k, v)| [k, v]))?
                    .into_iter();
                let mut out = Vec::new();
                while let (Some(k), Some(v)) = (decoded.next(), decoded.next()) {
                    let v = match v {
                        Value::Undefined => Value::Data(Json::Null),
                        v => v,
                    };
                    out.push((k, v));
                }
                check_keys(out.iter().map(|(k, _)| k), "map key")?;
                Value::Map(out)
            }
            BinValue::Set(elements) => {
                let elements = self.decode_bin_each(elements)?;
                check_keys(&elements, "set element")?;
                Value::Set(elements)
            }
            BinValue::Reference {
                id,
                home,
                kind,
                origin,
            } => self.decode(WireValue::Reference {
                id,
                home,
                kind,
                origin,
            })?,
        })
    }

    pub(super) fn decode_bin_args(&self, id: &str, args: BinValue) -> Result<Option<Value>, Error> {
        let decoded = match args {
            BinValue::List(items) => self.decode_bin_each(items).map(Value::List),
            args => self.decode_bin(args),
        };
        match decoded {
            Ok(args) => Ok(Some(args)),
            Err(error @ Error::Value { .. }) => {
                if !id.starts_with(self.remote_prefix()) {
                    return Err(transport("invalid invocation identity/path"));
                }
                {
                    let mut calls = self.0.calls.lock().unwrap();
                    if let Some(error) = &calls.closed {
                        return Err(error.clone());
                    }
                    calls.admit(id.strip_prefix(self.remote_prefix()))?;
                }
                let _ = self.write(Frame::Throw {
                    id: id.to_owned(),
                    error: error.into(),
                });
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(in crate::session::rpc) fn receive_bin(&self, frame: BinFrame) -> Result<(), Error> {
        if let Some(error) = &self.0.calls.lock().unwrap().closed {
            return Err(error.clone());
        }
        if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err(transport("request before protocol handshake"));
        }
        let (id, path, call, sync, awaited, settled) = match frame {
            BinFrame::Return { id, value } => {
                let value = match self.decode_bin(value) {
                    Err(error @ Error::Value { .. }) => Err(error),
                    value => Ok(value?),
                };
                if let Some(waiting) = self.reply_target(&id)? {
                    finish(waiting, value);
                }
                return Ok(());
            }
            BinFrame::Throw { id, error } => {
                if let Some(waiting) = self.reply_target(&id)? {
                    finish(waiting, Err(error.into()));
                }
                return Ok(());
            }
            BinFrame::Ack { id } => {
                let mut calls = self.0.calls.lock().unwrap();
                calls.cancelled.remove(&id);
                return Ok(());
            }
            BinFrame::Cancel { id } => {
                return self.receive(Frame::Cancel { id });
            }
            BinFrame::Release { reference, count } => {
                return self.receive(Frame::Release { reference, count });
            }
            BinFrame::Invoke {
                id,
                path,
                target,
                method,
                args,
                sync,
                awaited,
                settled,
            } => {
                let Some(args) = self.decode_bin_args(&id, args)? else {
                    return Ok(());
                };
                (
                    id,
                    path,
                    Accepted::Invoke(target, method, args),
                    sync,
                    awaited,
                    settled,
                )
            }
            BinFrame::Call {
                id,
                path,
                reference,
                method: Some(method),
                args,
                sync,
                awaited,
                settled,
            } => {
                let object = self.export_object(reference)?;
                let Some(args) = self.decode_bin_args(&id, args)? else {
                    return Ok(());
                };
                (
                    id,
                    path,
                    Accepted::Method(object, method, args),
                    sync,
                    awaited,
                    settled,
                )
            }
            BinFrame::Call {
                id,
                path,
                reference,
                method: None,
                args,
                sync,
                awaited,
                settled,
            } => {
                let object = self.export(reference)?;
                let Some(args) = self.decode_bin_args(&id, args)? else {
                    return Ok(());
                };
                (
                    id,
                    path,
                    Accepted::Call(object, args),
                    sync,
                    awaited,
                    settled,
                )
            }
            BinFrame::Get {
                id,
                path,
                reference,
                property,
                sync,
                awaited,
            } => (
                id,
                path,
                Accepted::Get(self.export_object(reference)?, property),
                sync,
                awaited,
                false,
            ),
            BinFrame::Await {
                id,
                path,
                reference,
                sync,
                awaited,
            } => (
                id,
                path,
                Accepted::Await(self.export(reference)?),
                sync,
                awaited,
                false,
            ),
        };
        self.admit_incoming(id, path, call, sync, awaited, settled)
    }

    pub(in crate::session::rpc) fn accept_raw_chunk(
        &self,
        chunk: wire_bin::BinChunk,
    ) -> Result<Option<Vec<u8>>, Error> {
        if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err(transport("request before protocol handshake"));
        }
        if !self.supports(chunks::CHUNKED) {
            return Err(transport(
                "chunk frame from a far end that did not declare chunked",
            ));
        }
        self.0.reassembly.lock().unwrap().accept_raw(
            chunk.transfer,
            chunk.seq,
            chunk.last,
            chunk.data,
        )
    }
}
