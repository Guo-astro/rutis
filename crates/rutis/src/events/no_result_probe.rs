//! Zero-allocation `serde::Serializer` probe checking whether a value
//! serializes to JSON `null` or `false` without constructing `serde_json::Value`.

use serde::Serialize;

#[derive(Debug)]
pub(crate) struct ProbeStop;

impl std::fmt::Display for ProbeStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("has result")
    }
}

impl std::error::Error for ProbeStop {}

impl serde::ser::Error for ProbeStop {
    fn custom<T: std::fmt::Display>(_msg: T) -> Self {
        ProbeStop
    }
}

pub(crate) struct NoResultProbe;

impl serde::Serializer for NoResultProbe {
    type Ok = bool;
    type Error = ProbeStop;
    type SerializeSeq = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeTuple = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeTupleStruct = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeTupleVariant = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeMap = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeStruct = serde::ser::Impossible<bool, ProbeStop>;
    type SerializeStructVariant = serde::ser::Impossible<bool, ProbeStop>;

    fn serialize_bool(self, v: bool) -> Result<bool, ProbeStop> {
        Ok(!v)
    }
    fn serialize_i8(self, _: i8) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_i16(self, _: i16) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_i32(self, _: i32) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_i64(self, _: i64) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_u8(self, _: u8) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_u16(self, _: u16) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_u32(self, _: u32) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_u64(self, _: u64) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_f32(self, _: f32) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_f64(self, _: f64) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_char(self, _: char) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_str(self, _: &str) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_none(self) -> Result<bool, ProbeStop> {
        Ok(true)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<bool, ProbeStop> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<bool, ProbeStop> {
        Ok(true)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<bool, ProbeStop> {
        Ok(true)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<bool, ProbeStop> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<bool, ProbeStop> {
        Ok(false)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, ProbeStop> {
        Err(ProbeStop)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, ProbeStop> {
        Err(ProbeStop)
    }
}
