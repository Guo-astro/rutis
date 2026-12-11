//! Direct zero-DOM encoding (JSON and binary-v1) and binary-v1 decoding for
//! [`Connection`].

use super::*;

mod decode;
mod encode;

impl Connection {
    #[inline]
    pub(super) fn is_binary(&self) -> bool {
        self.0.binary_mode.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn settled_invoke(&self) -> bool {
        self.0.settled_invoke.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn supports_events_batch(&self) -> bool {
        self.0.events_batch.load(Ordering::Acquire)
    }
}

pub(super) fn estimate_value_size(value: &Value, binary: bool) -> usize {
    match value {
        Value::Bytes(b) => {
            if binary {
                b.len() + 16
            } else {
                b.len().div_ceil(3) * 4 + 32
            }
        }
        Value::List(items) => {
            items
                .iter()
                .map(|v| estimate_value_size(v, binary))
                .sum::<usize>()
                + 32
        }
        Value::Record(fields) => {
            fields
                .iter()
                .map(|(k, v)| k.len() + estimate_value_size(v, binary) + 8)
                .sum::<usize>()
                + 32
        }
        _ => 64,
    }
}

pub(super) fn largest_value_arg(args: &Value, binary: bool) -> Option<usize> {
    match args {
        Value::List(items) => {
            (0..items.len()).max_by_key(|&i| estimate_exact_arg_size(&items[i], binary))
        }
        Value::Data(Json::Array(items)) => {
            (0..items.len()).max_by_key(|&i| crossing::json_size(&items[i]))
        }
        _ => None,
    }
}

pub(super) fn estimate_exact_arg_size(value: &Value, binary: bool) -> usize {
    match value {
        Value::Bytes(b) => {
            if binary {
                b.len()
            } else {
                b.len().div_ceil(3) * 4
            }
        }
        Value::Data(json) => crossing::json_size(json),
        Value::List(items) => items
            .iter()
            .map(|v| estimate_exact_arg_size(v, binary) + 4)
            .sum(),
        Value::Record(fields) => fields
            .iter()
            .map(|(k, v)| k.len() + estimate_exact_arg_size(v, binary) + 8)
            .sum(),
        _ => 32,
    }
}
