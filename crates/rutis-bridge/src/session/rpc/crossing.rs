//! What a call cannot send (#675): a value the far end cannot take, or a
//! message over the channel's limit, fails only that call, on the side that
//! would send it, and the error says which call, which argument (or the
//! result) and why. The session goes on.

use super::*;

/// What a call is, for messages: `service.method` for an invocation (its
/// target without a `host:` prefix or a scope label), the method alone for
/// a control call (no target).
pub(super) fn invocation(target: &str, method: &str) -> String {
    let service = target.strip_prefix("host:").unwrap_or(target);
    match service.split('\0').next().unwrap_or_default() {
        "" => method.to_owned(),
        service => format!("{service}.{method}"),
    }
}

impl Operation {
    /// The call, for messages.
    pub(super) fn describe(&self) -> String {
        match self {
            Operation::Invoke(target, method, _) => invocation(target, method),
            Operation::Call(_, None, _) => "a function".into(),
            Operation::Call(_, Some(method), _) => format!("the method {method}"),
            Operation::Get(_, property) => format!("the property {property}"),
            Operation::Await(..) => "an awaited result".into(),
        }
    }
}

/// `error` as one of argument `index` (from 0) of `call`: a value error
/// says which; any other error is as it was.
pub(super) fn of_argument(error: Error, index: usize, call: &dyn Fn() -> String) -> Error {
    match error {
        Error::Value { message, reason } => Error::Value {
            message: format!(
                "{}: argument {} cannot be sent: {message}",
                call(),
                index + 1
            ),
            reason,
        },
        error => error,
    }
}

/// `error` as one of the result of `call` (when known).
pub(super) fn of_result(error: Error, call: Option<&str>) -> Error {
    match error {
        Error::Value { message, reason } => Error::Value {
            message: match call {
                Some(call) => format!("{call}: the result cannot be sent: {message}"),
                None => format!("the result cannot be sent: {message}"),
            },
            reason,
        },
        error => error,
    }
}

/// The `data` of a value error (code `bad-value`, the diagnostics design
/// §4.3): `{part: "argument", argument: N}` or `{part: "result"}` (or
/// `"arguments"`, `"error"`), and `limit` (bytes) for a message over the
/// limit. Read from the text [`of_argument`], [`of_result`] and
/// [`over_limit`] write, the one place that writes it.
pub(crate) fn value_data(message: &str) -> serde_json::Value {
    let mut data = serde_json::Map::new();
    let parts = [
        ("argument", ": argument "),
        ("payload", "the payload of "),
        ("result", "the result cannot be sent: "),
        ("arguments", "the arguments cannot be sent: "),
        ("error", "the error "),
    ];
    for (part, marker) in parts {
        let Some(at) = message.find(marker) else {
            continue;
        };
        if part == "argument" {
            let rest = &message[at + marker.len()..];
            let Some(number) = rest.split(' ').next().and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            if !rest[number.to_string().len()..].starts_with(" cannot be sent: ") {
                continue;
            }
            data.insert("argument".into(), number.into());
        }
        data.insert("part".into(), part.into());
        break;
    }
    if let Some(limit) = message
        .split(", over the limit of ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|limit| limit.parse::<u64>().ok())
    {
        data.insert("limit".into(), limit.into());
    }
    serde_json::Value::Object(data)
}

/// Why a message of `size` bytes is not sent over a channel taking at most
/// `limit`.
pub(super) fn over_limit(size: usize, limit: usize) -> String {
    const MIB: usize = 1 << 20;
    let mib = match limit % MIB {
        0 => format!(" ({} MiB)", limit / MIB),
        _ => String::new(),
    };
    format!("the message would be {size} bytes, over the limit of {limit} bytes{mib}")
}

/// How many bytes a value takes as JSON, without keeping them.
pub(super) fn json_size(value: &impl serde::Serialize) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

impl Connection {
    /// The far end, for messages: the endpoint it greeted as, the one this
    /// side expects, else `the far end`.
    pub(super) fn far_name(&self) -> String {
        if let Some(greeting) = self.greeting() {
            return greeting.endpoint.to_string();
        }
        if let Some(peer) = &self.0.endpoint.expected {
            return peer.to_string();
        }
        "the far end".into()
    }

    /// Say how the far end is about to go, before this side ends the
    /// session (`stopped because it was idle`): calls on its objects that
    /// fail from then on say it (`runtime go-netkit stopped because it was
    /// idle`), instead of what the transport saw. The first word stays.
    /// For the host's own runtimes (the loader's idle stop).
    #[doc(hidden)]
    pub fn ending(&self, how: &str) {
        let _ = self.0.end.set(how.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A value error carries `{part, argument?, limit?}` (§4.3), as the
    /// other languages send it.
    #[test]
    fn a_value_error_carries_its_part() {
        let call = || "svc.m".to_owned();
        let data = |error: Error| error.data().unwrap();
        assert_eq!(
            data(of_argument(
                Error::value("NaN cannot cross processes"),
                1,
                &call
            )),
            json!({ "part": "argument", "argument": 2 })
        );
        assert_eq!(
            data(of_result(
                Error::value(over_limit(2048, 1024)),
                Some("svc.m")
            )),
            json!({ "part": "result", "limit": 1024 })
        );
        assert_eq!(
            data(of_result(Error::value("x"), None)),
            json!({ "part": "result" })
        );
        assert_eq!(Error::value("x").code(), Some("bad-value"));
    }
}
