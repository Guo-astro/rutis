use super::super::*;
use super::{estimate_value_size, largest_value_arg};
use crate::session::protocol::Failure;
use crate::session::wire_bin;
use crate::session::wire_json::{self, CallMeta, PreparedRef};

impl Connection {
    /// Validate `value` (depth, capabilities, map/set keys) and grant any
    /// exported references into `refs` in exact pre-order without allocating a
    /// `WireValue` DOM tree.
    pub(super) fn prepare_value(
        &self,
        value: &Value,
        levels: usize,
        grants: &mut Vec<u64>,
        refs: &mut Vec<PreparedRef>,
    ) -> Result<(), Error> {
        if matches!(
            value,
            Value::List(_) | Value::Record(_) | Value::Map(_) | Value::Set(_)
        ) && levels == 0
        {
            return Err(too_deep());
        }
        if let Some(tag) = value.tag() {
            self.sendable(tag, || crate::session::values::describe(value).to_owned())?;
        }
        match value {
            Value::Instant(_)
            | Value::DateTime(_)
            | Value::Date(_)
            | Value::Time(_)
            | Value::Bytes(_)
            | Value::BigInt(_)
            | Value::Decimal(_)
            | Value::Uuid(_)
            | Value::Undefined
            | Value::Signal => Ok(()),
            Value::Data(json) => {
                if !fits(json, levels) {
                    return Err(too_deep());
                }
                if holds_beyond_safe(json) {
                    self.check_data_bigints(json)?;
                }
                Ok(())
            }
            Value::List(values) => {
                for item in values {
                    if !matches!(item, Value::Undefined) {
                        self.prepare_value(item, levels - 1, grants, refs)?;
                    }
                }
                Ok(())
            }
            Value::Record(fields) => {
                for item in fields.values() {
                    if !matches!(item, Value::Undefined) {
                        self.prepare_value(item, levels - 1, grants, refs)?;
                    }
                }
                Ok(())
            }
            Value::Map(entries) => {
                check_keys(entries.iter().map(|(key, _)| key), "map key")?;
                for (key, item) in entries {
                    self.prepare_value(key, levels - 1, grants, refs)?;
                    if !matches!(item, Value::Undefined) {
                        self.prepare_value(item, levels - 1, grants, refs)?;
                    }
                }
                Ok(())
            }
            Value::Set(elements) => {
                check_keys(elements, "set element")?;
                for elem in elements {
                    self.prepare_value(elem, levels - 1, grants, refs)?;
                }
                Ok(())
            }
            Value::Reference(Reference(ReferenceInner::Remote(import))) => {
                refs.push(self.prepare_import(import, grants)?);
                Ok(())
            }
            Value::Reference(Reference(ReferenceInner::Home(import))) => {
                if !Weak::ptr_eq(&import.peer, &Arc::downgrade(&self.0)) {
                    return Err(not_home());
                }
                refs.push(self.prepare_import(import, grants)?);
                Ok(())
            }
            Value::Reference(Reference(ReferenceInner::Local(object))) => match &object.body {
                Body::Relay(import) => {
                    refs.push(self.prepare_import(import, grants)?);
                    Ok(())
                }
                _ => {
                    refs.push(self.prepare_local(object, grants)?);
                    Ok(())
                }
            },
        }
    }

    fn check_data_bigints(&self, value: &Json) -> Result<(), Error> {
        match value {
            Json::Array(items) => {
                for item in items {
                    self.check_data_bigints(item)?;
                }
                Ok(())
            }
            Json::Object(fields) => {
                for item in fields.values() {
                    self.check_data_bigints(item)?;
                }
                Ok(())
            }
            Json::Number(number) if crate::session::values::beyond_safe(number) => self
                .sendable("bigint", || {
                    format!("the integer {number}, beyond ±(2^53-1) and so a bigint")
                }),
            _ => Ok(()),
        }
    }

    fn prepare_import(
        &self,
        import: &Arc<Import>,
        grants: &mut Vec<u64>,
    ) -> Result<PreparedRef, Error> {
        match self.encode_import(import, grants)? {
            WireValue::Reference {
                id,
                home,
                kind,
                origin,
            } => Ok(PreparedRef {
                id,
                home,
                kind,
                origin,
            }),
            _ => unreachable!("encode_import returns a reference"),
        }
    }

    fn prepare_local(
        &self,
        object: &Arc<Object>,
        grants: &mut Vec<u64>,
    ) -> Result<PreparedRef, Error> {
        match self.encode_local(object, grants)? {
            WireValue::Reference {
                id,
                home,
                kind,
                origin,
            } => Ok(PreparedRef {
                id,
                home,
                kind,
                origin,
            }),
            _ => unreachable!("encode_local returns a reference"),
        }
    }

    pub(super) fn prepare_args(
        &self,
        args: &Value,
        call: &dyn Fn() -> String,
    ) -> Result<(Vec<PreparedRef>, Vec<u64>), Error> {
        let mut grants = Vec::new();
        let mut refs = Vec::new();
        let res = match args {
            Value::List(items) => {
                let mut result = Ok(());
                for (index, item) in items.iter().enumerate() {
                    if let Err(error) = self.prepare_value(item, MAX_DEPTH, &mut grants, &mut refs)
                    {
                        result = Err(crossing::of_argument(error, index, call));
                        break;
                    }
                }
                result
            }
            Value::Data(Json::Array(items)) => self
                .prepare_value(args, MAX_DEPTH + 1, &mut grants, &mut refs)
                .map_err(|error| {
                    let index = items.iter().position(|item| {
                        let mut g = Vec::new();
                        let mut r = Vec::new();
                        self.prepare_value(&Value::Data(item.clone()), MAX_DEPTH, &mut g, &mut r)
                            .is_err()
                    });
                    match index {
                        Some(index) => crossing::of_argument(error, index, call),
                        None => error,
                    }
                }),
            other => self
                .prepare_value(other, MAX_DEPTH + 1, &mut grants, &mut refs)
                .map_err(|error| match error {
                    Error::Value { message, reason } => Error::Value {
                        message: format!("{}: the arguments cannot be sent: {message}", call()),
                        reason,
                    },
                    error => error,
                }),
        };
        match res {
            Ok(()) => Ok((refs, grants)),
            Err(error) => {
                self.ungrant(grants);
                Err(error)
            }
        }
    }

    /// Encode an outgoing call (`Operation`) directly into JSON or binary-v1
    /// bytes without allocating an intermediate `WireValue` or `Frame`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::session::rpc) fn encode_operation_bytes(
        &self,
        call: &Operation,
        id: &str,
        path: &[String],
        sync: bool,
        awaited: bool,
        settled: bool,
        described: &dyn Fn() -> String,
    ) -> Result<(Vec<u8>, Vec<u64>), Error> {
        let binary = self.is_binary();
        let meta = CallMeta {
            id,
            path,
            sync,
            awaited,
            settled,
        };
        let (bytes, grants, args_opt) = match call {
            Operation::Invoke(target, method, args) => {
                let (refs, grants) = self.prepare_args(args, described)?;
                let mut bytes = Vec::with_capacity(estimate_value_size(args, binary) + 128);
                if binary {
                    wire_bin::write_invoke(meta, target, method, args, &refs, &mut bytes);
                } else if let Err(error) =
                    wire_json::write_invoke_json(meta, target, method, args, &refs, &mut bytes)
                {
                    self.ungrant(grants);
                    return Err(error);
                }
                (bytes, grants, Some(args))
            }
            Operation::Call(reference, method, args) => {
                let (refs, grants) = self.prepare_args(args, described)?;
                let mut bytes = Vec::with_capacity(estimate_value_size(args, binary) + 128);
                if binary {
                    wire_bin::write_call(
                        meta,
                        *reference,
                        method.as_deref(),
                        args,
                        &refs,
                        &mut bytes,
                    );
                } else if let Err(error) = wire_json::write_call_json(
                    meta,
                    *reference,
                    method.as_deref(),
                    args,
                    &refs,
                    &mut bytes,
                ) {
                    self.ungrant(grants);
                    return Err(error);
                }
                (bytes, grants, Some(args))
            }
            Operation::Get(reference, property) => {
                let mut bytes = Vec::with_capacity(128);
                if binary {
                    wire_bin::write_get(id, path, *reference, property, sync, awaited, &mut bytes);
                } else {
                    let frame = Frame::Get {
                        id: id.to_owned(),
                        path: path.to_vec(),
                        reference: *reference,
                        property: property.clone(),
                        sync,
                        awaited,
                    };
                    bytes = serde_json::to_vec(&frame).map_err(transport)?;
                }
                (bytes, Vec::new(), None)
            }
            Operation::Await(reference, _) => {
                let mut bytes = Vec::with_capacity(96);
                if binary {
                    wire_bin::write_await(id, path, *reference, sync, awaited, &mut bytes);
                } else {
                    let frame = Frame::Await {
                        id: id.to_owned(),
                        path: path.to_vec(),
                        reference: *reference,
                        sync,
                        awaited,
                    };
                    bytes = serde_json::to_vec(&frame).map_err(transport)?;
                }
                (bytes, Vec::new(), None)
            }
        };
        if let Some(limit) = self.send_limit().filter(|limit| bytes.len() > *limit) {
            self.ungrant(grants);
            let reason = crossing::over_limit(bytes.len(), limit);
            return match args_opt {
                Some(args) => match largest_value_arg(args, binary) {
                    Some(index) => Err(crossing::of_argument(
                        Error::why("limit", reason.as_str()),
                        index,
                        described,
                    )),
                    None => Err(Error::why(
                        "limit",
                        format!("{}: the arguments cannot be sent: {reason}", described()),
                    )),
                },
                None => Err(Error::why("limit", format!("{}: {reason}", described()))),
            };
        }
        Ok((bytes, grants))
    }

    /// Encode a `Return` or `Throw` response directly without intermediate DOM.
    pub(in crate::session::rpc) fn encode_reply_bytes(
        &self,
        id: &str,
        result: &Reply,
        call: Option<&str>,
    ) -> Result<(Vec<u8>, Vec<u64>), Error> {
        let binary = self.is_binary();
        let (bytes, mut grants, is_return) = match result {
            Ok(value) => {
                let mut grants = Vec::new();
                let mut refs = Vec::new();
                match self.prepare_value(value, MAX_DEPTH, &mut grants, &mut refs) {
                    Ok(()) => {
                        let mut bytes = Vec::with_capacity(estimate_value_size(value, binary) + 64);
                        if binary {
                            wire_bin::write_return(id, value, &refs, &mut bytes);
                        } else if let Err(error) =
                            wire_json::write_return_json(id, value, &refs, &mut bytes)
                        {
                            self.ungrant(grants);
                            return Err(error);
                        }
                        (bytes, grants, true)
                    }
                    Err(error) => {
                        self.ungrant(grants);
                        let failure: Failure = crossing::of_result(error, call).into();
                        let bytes = self.encode_throw_bytes(id, &failure)?;
                        (bytes, Vec::new(), false)
                    }
                }
            }
            Err(error) => {
                let failure: Failure = error.clone().into();
                let bytes = self.encode_throw_bytes(id, &failure)?;
                (bytes, Vec::new(), false)
            }
        };
        if let Some(limit) = self.send_limit().filter(|limit| bytes.len() > *limit) {
            self.ungrant(std::mem::take(&mut grants));
            let what = match (is_return, result) {
                (true, _) => "the result".to_owned(),
                (false, Err(Error::Remote { name, .. })) => format!("the error {name}"),
                _ => "the error".to_owned(),
            };
            let prefix = match call {
                Some(call) => format!("{call}: {what} cannot be sent"),
                None => format!("{what} cannot be sent"),
            };
            let err = Error::why(
                "limit",
                format!("{prefix}: {}", crossing::over_limit(bytes.len(), limit)),
            );
            let failure: Failure = err.into();
            let throw_bytes = self.encode_throw_bytes(id, &failure)?;
            return Ok((throw_bytes, Vec::new()));
        }
        Ok((bytes, grants))
    }

    pub(super) fn encode_throw_bytes(&self, id: &str, failure: &Failure) -> Result<Vec<u8>, Error> {
        if self.is_binary() {
            let mut bytes = Vec::with_capacity(64 + failure.name.len() + failure.message.len());
            wire_bin::write_throw(id, failure, &mut bytes)?;
            Ok(bytes)
        } else {
            serde_json::to_vec(&Frame::Throw {
                id: id.to_owned(),
                error: failure.clone(),
            })
            .map_err(transport)
        }
    }

    pub(in crate::session::rpc) fn encode_control_frame(
        &self,
        frame: &Frame,
    ) -> Result<Vec<u8>, Error> {
        if self.is_binary() {
            let mut bytes = Vec::with_capacity(48);
            wire_bin::write_control_frame(frame, &mut bytes)?;
            Ok(bytes)
        } else {
            serde_json::to_vec(frame).map_err(transport)
        }
    }
}
