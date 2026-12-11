//! Erased events and values: how an event crosses between listeners of
//! different Rust types, and out of the process.
//!
//! Every [`Event`](crate::Event) is serde, so the kernel can always turn it
//! into JSON and back. A dispatch carries its event as a [`Payload`]; a
//! listener whose type differs from the emitter's gets it through the bus's
//! [`Transcoder`]. Results travel as [`Value`]s the same way.

use crate::error::ErrorKind;
use std::any::{Any, TypeId};
use std::marker::PhantomData;
use std::mem::{align_of, size_of, ManuallyDrop, MaybeUninit};
use std::ptr;
use std::sync::{Arc, OnceLock};

use super::no_result_probe::NoResultProbe;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value as Json;

use crate::Error;

struct CodecInner {
    type_name: fn() -> &'static str,
    type_id: fn() -> std::any::TypeId,
    to_json: fn(&dyn Any) -> Result<Json, Error>,
    from_json: fn(Json) -> Result<Box<dyn Any + Send>, Error>,
    to_args: fn(&dyn Any) -> Result<Vec<Json>, Error>,
    from_args: fn(Vec<Json>) -> Result<Box<dyn Any + Send>, Error>,
    is_no_result: fn(&dyn Any) -> bool,
}

struct CodecOf<T>(PhantomData<T>);

impl<T: Serialize + DeserializeOwned + Send + 'static> CodecOf<T> {
    const INNER: CodecInner = CodecInner {
        type_name: std::any::type_name::<T>,
        type_id: std::any::TypeId::of::<T>,
        to_json: |value| {
            let value = value
                .downcast_ref::<T>()
                .ok_or_else(|| wrong_type(std::any::type_name::<T>()))?;
            serde_json::to_value(value).map_err(json_error::<T>)
        },
        from_json: |json| {
            serde_json::from_value::<T>(json)
                .map(|value| Box::new(value) as Box<dyn Any + Send>)
                .map_err(json_error::<T>)
        },
        to_args: |value| {
            let value = value
                .downcast_ref::<T>()
                .ok_or_else(|| wrong_type(std::any::type_name::<T>()))?;
            value
                .serialize(super::args::ArgsSerializer)
                .map_err(json_error::<T>)
        },
        from_args: |args| {
            let json = match args.len() {
                0 => Json::Null,
                1 => args.into_iter().next().expect("one argument"),
                _ => Json::Array(args),
            };
            serde_json::from_value::<T>(json)
                .map(|value| Box::new(value) as Box<dyn Any + Send>)
                .map_err(json_error::<T>)
        },
        is_no_result: |value| {
            value
                .downcast_ref::<T>()
                .is_some_and(|v| v.serialize(NoResultProbe).unwrap_or(false))
        },
    };
}

/// How one Rust type crosses as JSON. Built for a concrete type by
/// [`Codec::of`]; carried by every [`Payload`] and [`Value`].
#[derive(Clone, Copy)]
pub struct Codec(&'static CodecInner);

impl std::fmt::Debug for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Codec")
            .field("type", &self.type_name())
            .finish()
    }
}

fn wrong_type(expected: &'static str) -> Error {
    ErrorKind::EventValue {
        type_name: expected,
        message: "the value given to its codec has another type".into(),
    }
    .into()
}

fn json_error<T>(error: serde_json::Error) -> Error {
    ErrorKind::EventValue {
        type_name: std::any::type_name::<T>(),
        message: error.to_string(),
    }
    .into()
}

impl Codec {
    /// The codec of `T`.
    #[inline]
    pub fn of<T: Serialize + DeserializeOwned + Send + 'static>() -> Self {
        Self(&CodecOf::<T>::INNER)
    }

    #[inline]
    fn matches<T: Serialize + DeserializeOwned + Send + 'static>(&self) -> bool {
        ptr::eq(self.0, &CodecOf::<T>::INNER) || (self.0.type_id)() == TypeId::of::<T>()
    }

    /// `std::any::type_name` of the type.
    #[inline]
    pub fn type_name(&self) -> &'static str {
        (self.0.type_name)()
    }

    /// The `TypeId` of the type.
    #[inline]
    pub fn type_id(&self) -> std::any::TypeId {
        (self.0.type_id)()
    }

    /// `value` (which must be of this codec's type) as JSON.
    pub fn to_json(&self, value: &dyn Any) -> Result<Json, Error> {
        (self.0.to_json)(value)
    }

    /// A value of this codec's type from JSON.
    pub fn from_json(&self, json: Json) -> Result<Box<dyn Any + Send>, Error> {
        (self.0.from_json)(json)
    }

    /// `value` as event arguments (protocol spec §12.1): a tuple or tuple
    /// struct of two or more fields is one argument per field, a unit or
    /// unit struct none, anything else one argument.
    pub fn to_args(&self, value: &dyn Any) -> Result<Vec<Json>, Error> {
        (self.0.to_args)(value)
    }

    /// A value of this codec's type from event arguments: none decode from
    /// unit, one from itself, two or more as a tuple.
    pub fn from_args(&self, args: Vec<Json>) -> Result<Box<dyn Any + Send>, Error> {
        (self.0.from_args)(args)
    }
}

/// An event of a dispatch, owned and shared by its calls.
pub struct Payload {
    value: Arc<dyn Any + Send + Sync>,
    codec: Codec,
    cache: OnceLock<(TypeId, Arc<dyn Any + Send + Sync>)>,
}

impl Clone for Payload {
    fn clone(&self) -> Self {
        let cache = OnceLock::new();
        if let Some(entry) = self.cache.get() {
            let _ = cache.set(entry.clone());
        }
        Self {
            value: Arc::clone(&self.value),
            codec: self.codec,
            cache,
        }
    }
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Payload")
            .field("type", &self.codec.type_name())
            .finish()
    }
}

impl Payload {
    /// The payload of a typed event.
    #[inline]
    pub fn new<E: crate::Event>(event: Arc<E>) -> Self {
        Self {
            value: event,
            codec: Codec::of::<E>(),
            cache: OnceLock::new(),
        }
    }

    /// A payload whose type is known only by its codec. `value` must have
    /// the codec's type.
    pub fn from_boxed(value: Box<dyn Any + Send + Sync>, codec: Codec) -> Result<Self, Error> {
        if (*value).type_id() != codec.type_id() {
            return Err(wrong_type(codec.type_name()));
        }
        Ok(Self {
            value: Arc::from(value),
            codec,
            cache: OnceLock::new(),
        })
    }

    pub fn as_ref(&self) -> PayloadRef<'_> {
        PayloadRef {
            value: &*self.value,
            codec: self.codec,
            shared: Some(&self.value),
            cache: Some(&self.cache),
        }
    }

    pub fn downcast<E: 'static>(&self) -> Option<&E> {
        self.value.downcast_ref()
    }

    pub fn codec(&self) -> &Codec {
        &self.codec
    }

    pub fn to_json(&self) -> Result<Json, Error> {
        self.as_ref().to_json()
    }

    pub fn to_args(&self) -> Result<Vec<Json>, Error> {
        self.as_ref().to_args()
    }

    pub(crate) fn arc(&self) -> &Arc<dyn Any + Send + Sync> {
        &self.value
    }
}

/// A borrowed event: what a listener of another type, a remote listener and
/// a transcoder see.
#[derive(Clone, Copy)]
pub struct PayloadRef<'a> {
    value: &'a (dyn Any + Send + Sync),
    codec: Codec,
    /// The payload's `Arc`, when it has one: a listener of the payload's
    /// own type gets it without a copy.
    shared: Option<&'a Arc<dyn Any + Send + Sync>>,
    /// First transcoded typed representation for this dispatch payload.
    cache: Option<&'a OnceLock<(TypeId, Arc<dyn Any + Send + Sync>)>>,
}

impl<'a> PayloadRef<'a> {
    /// The event as an `Arc<E>` without a copy, when the payload is an `E`
    /// held in an `Arc`.
    pub(crate) fn shared<E: crate::Event>(&self) -> Option<Arc<E>> {
        self.shared.and_then(|arc| arc.clone().downcast::<E>().ok())
    }

    /// Return the cached transcoded `Arc<E>` if present, otherwise decode once
    /// and populate the dispatch-scoped cache.
    pub(crate) fn cached_or_decode<E: crate::Event>(
        &self,
        decode: impl FnOnce() -> Result<Box<E>, Error>,
    ) -> Result<Arc<E>, Error> {
        if let Some(slot) = self.cache {
            if let Some((tid, val)) = slot.get() {
                if *tid == TypeId::of::<E>() {
                    if let Ok(typed) = val.clone().downcast::<E>() {
                        return Ok(typed);
                    }
                }
            }
            let decoded: Arc<E> = Arc::from(decode()?);
            let _ = slot.set((TypeId::of::<E>(), decoded.clone()));
            return Ok(decoded);
        }
        decode().map(Arc::from)
    }

    pub fn downcast<E: 'static>(&self) -> Option<&'a E> {
        self.value.downcast_ref()
    }

    pub fn as_any(&self) -> &'a (dyn Any + Send + Sync) {
        self.value
    }

    pub fn codec(&self) -> &Codec {
        &self.codec
    }

    pub fn to_json(&self) -> Result<Json, Error> {
        self.codec.to_json(self.value)
    }

    pub fn to_args(&self) -> Result<Vec<Json>, Error> {
        self.codec.to_args(self.value)
    }
}

const VALUE_INLINE_BYTES: usize = 24;
const VALUE_INLINE_ALIGN: usize = 8;

const _: () = assert!(
    size_of::<Box<dyn Any + Send>>() <= VALUE_INLINE_BYTES
        && align_of::<Box<dyn Any + Send>>() <= VALUE_INLINE_ALIGN
);

struct ValueVtable {
    as_any: unsafe fn(*const u8) -> *const (dyn Any + Send),
    drop: unsafe fn(*mut u8),
}

struct ValueVtableOf<T>(PhantomData<T>);

impl<T: Send + 'static> ValueVtableOf<T> {
    const VTABLE: ValueVtable = ValueVtable {
        as_any: |ptr| ptr as *const T as *const (dyn Any + Send),
        drop: |ptr| unsafe { ptr::drop_in_place(ptr as *mut T) },
    };
}

/// A listener's result, or a waterfall's value, of any type.
/// Values up to 24 bytes (align <= 8) are stored inline without heap allocation;
/// larger values store `Box<dyn Any + Send>` in the same 24-byte slot (`vtable: None`).
/// `Option<Value>` exploits the non-null niche on `codec` and stays 40 bytes.
pub struct Value {
    data: [MaybeUninit<u64>; 3],
    vtable: Option<&'static ValueVtable>,
    codec: Codec,
    _not_sync: PhantomData<Box<dyn Any + Send>>,
}

impl Drop for Value {
    #[inline]
    fn drop(&mut self) {
        match self.vtable {
            Some(vtable) => {
                // SAFETY: `data` holds an initialized inline value matching `vtable`.
                unsafe { (vtable.drop)(self.data.as_mut_ptr() as *mut u8) };
            }
            None => {
                // SAFETY: `data` holds an initialized `Box<dyn Any + Send>`.
                unsafe { ptr::drop_in_place(self.data.as_mut_ptr() as *mut Box<dyn Any + Send>) };
            }
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Value")
            .field("type", &self.codec.type_name())
            .finish()
    }
}

impl Value {
    #[inline]
    pub fn new<T: Serialize + DeserializeOwned + Send + 'static>(value: T) -> Self {
        let mut data = [MaybeUninit::<u64>::uninit(); 3];
        let vtable =
            if size_of::<T>() <= VALUE_INLINE_BYTES && align_of::<T>() <= VALUE_INLINE_ALIGN {
                // SAFETY: `T` fits within `[MaybeUninit<u64>; 3]` (24 bytes, align 8).
                unsafe {
                    ptr::write(data.as_mut_ptr() as *mut T, value);
                }
                Some(&ValueVtableOf::<T>::VTABLE)
            } else {
                let boxed: Box<dyn Any + Send> = Box::new(value);
                // SAFETY: `Box<dyn Any + Send>` fits within `[MaybeUninit<u64>; 3]`.
                unsafe {
                    ptr::write(data.as_mut_ptr() as *mut Box<dyn Any + Send>, boxed);
                }
                None
            };
        Self {
            data,
            vtable,
            codec: Codec::of::<T>(),
            _not_sync: PhantomData,
        }
    }

    /// A value whose type is known only by its codec. `value` must have the
    /// codec's type.
    pub fn from_boxed(value: Box<dyn Any + Send>, codec: Codec) -> Result<Self, Error> {
        if (*value).type_id() != codec.type_id() {
            return Err(wrong_type(codec.type_name()));
        }
        let mut data = [MaybeUninit::<u64>::uninit(); 3];
        // SAFETY: `Box<dyn Any + Send>` fits within `[MaybeUninit<u64>; 3]`.
        unsafe {
            ptr::write(data.as_mut_ptr() as *mut Box<dyn Any + Send>, value);
        }
        Ok(Self {
            data,
            vtable: None,
            codec,
            _not_sync: PhantomData,
        })
    }

    #[inline]
    pub fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        if self.codec.type_id() != TypeId::of::<T>() {
            return None;
        }
        if self.vtable.is_some() {
            // SAFETY: `codec.type_id()` matches `T` and storage is inline.
            Some(unsafe { &*(self.data.as_ptr() as *const T) })
        } else {
            // SAFETY: `vtable` is `None`, so `data` holds `Box<dyn Any + Send>`.
            unsafe { &*(self.data.as_ptr() as *const Box<dyn Any + Send>) }.downcast_ref()
        }
    }

    #[inline]
    pub fn as_any(&self) -> &(dyn Any + Send) {
        match self.vtable {
            Some(vtable) => {
                // SAFETY: `data` holds a live inline value matching `vtable`.
                unsafe { &*(vtable.as_any)(self.data.as_ptr() as *const u8) }
            }
            None => {
                // SAFETY: `data` holds a live `Box<dyn Any + Send>`.
                unsafe { &**(self.data.as_ptr() as *const Box<dyn Any + Send>) }
            }
        }
    }

    pub fn codec(&self) -> &Codec {
        &self.codec
    }

    pub fn to_json(&self) -> Result<Json, Error> {
        self.codec.to_json(self.as_any())
    }

    /// Fast zero-transcoder extraction when the stored value is already `T`.
    #[inline]
    pub(crate) fn try_into_same<T: Serialize + DeserializeOwned + Send + 'static>(
        self,
    ) -> Result<T, Self> {
        if !self.codec.matches::<T>() {
            return Err(self);
        }
        let this = ManuallyDrop::new(self);
        if this.vtable.is_some() {
            // SAFETY: `codec` matched `T` and `this` is `ManuallyDrop` so the
            // inline bytes are moved out once and never dropped again.
            Ok(unsafe { ptr::read(this.data.as_ptr() as *const T) })
        } else {
            // SAFETY: `vtable` is `None` and `this` is `ManuallyDrop`.
            let boxed = unsafe { ptr::read(this.data.as_ptr() as *const Box<dyn Any + Send>) };
            Ok(*boxed.downcast::<T>().expect("checked type"))
        }
    }

    /// Take the value as `T`: as it is when it has that type, otherwise
    /// through `transcoder`.
    #[inline]
    pub fn into_typed<T: Serialize + DeserializeOwned + Send + 'static>(
        self,
        transcoder: &dyn Transcoder,
    ) -> Result<T, Error> {
        match self.try_into_same::<T>() {
            Ok(typed) => Ok(typed),
            Err(this) => {
                let codec = Codec::of::<T>();
                let boxed = transcoder.value(&this, &codec)?;
                boxed
                    .downcast::<T>()
                    .map(|value| *value)
                    .map_err(|_| wrong_type(codec.type_name()))
            }
        }
    }

    /// "No result" (protocol spec §1): `false`, or JSON `null` / `false`;
    /// a value of another type, but `()`, when it serializes to one of them
    /// (a session value holding `null`, say). A `None` never becomes a `Value`.
    #[inline]
    pub fn is_no_result(&self) -> bool {
        let tid = self.codec.type_id();
        if tid == TypeId::of::<bool>() {
            return !*self.downcast_ref::<bool>().expect("checked bool");
        }
        if tid == TypeId::of::<()>()
            || tid == TypeId::of::<u64>()
            || tid == TypeId::of::<i64>()
            || tid == TypeId::of::<u32>()
            || tid == TypeId::of::<i32>()
            || tid == TypeId::of::<usize>()
            || tid == TypeId::of::<isize>()
            || tid == TypeId::of::<u16>()
            || tid == TypeId::of::<i16>()
            || tid == TypeId::of::<u8>()
            || tid == TypeId::of::<i8>()
            || tid == TypeId::of::<f64>()
            || tid == TypeId::of::<f32>()
            || tid == TypeId::of::<String>()
        {
            return false;
        }
        if let Some(json) = self.downcast_ref::<Json>() {
            return matches!(json, Json::Null | Json::Bool(false));
        }
        // A value that does not serialize (a reference, say) is a result.
        (self.codec.0.is_no_result)(self.as_any())
    }
}

/// Turns an event or a value into another Rust type. The bus uses it when a
/// listener's type differs from the dispatch's, and for results of another
/// type. The default goes through JSON: events by their arguments
/// ([`Codec::to_args`] then [`Codec::from_args`]), values by
/// [`Codec::to_json`] then [`Codec::from_json`]. Install another with
/// [`EventBus::set_transcoder`](crate::internal::EventBus::set_transcoder).
pub trait Transcoder: Send + Sync + 'static {
    fn event(&self, from: PayloadRef<'_>, into: &Codec) -> Result<Box<dyn Any + Send>, Error> {
        into.from_args(from.to_args()?)
    }

    fn value(&self, from: &Value, into: &Codec) -> Result<Box<dyn Any + Send>, Error> {
        into.from_json(from.to_json()?)
    }
}

/// The default [`Transcoder`]: JSON.
pub struct JsonTranscoder;

impl Transcoder for JsonTranscoder {}

/// Decode `event` as `E`: itself when it is one, otherwise through `t`.
pub(crate) fn decode_event<E: crate::Event>(
    t: &dyn Transcoder,
    event: PayloadRef<'_>,
) -> Result<Box<E>, Error> {
    let codec = Codec::of::<E>();
    t.event(event, &codec)?
        .downcast::<E>()
        .map_err(|_| wrong_type(codec.type_name()))
}
