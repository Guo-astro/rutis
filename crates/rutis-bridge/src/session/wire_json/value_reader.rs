use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Deserialize, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value as Json;

use crate::session::protocol::{Failure, Implementation, Kind, WireValue};

use super::{PathSeg, PathStack};

pub(super) struct OptImplSeed<'a>(pub(super) &'a mut Vec<String>);
impl<'de> DeserializeSeed<'de> for OptImplSeed<'_> {
    type Value = Option<Implementation>;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_option(OptImplVisitor(self.0))
    }
}
struct OptImplVisitor<'a>(&'a mut Vec<String>);
impl<'de> Visitor<'de> for OptImplVisitor<'_> {
    type Value = Option<Implementation>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("optional implementation")
    }
    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_some<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(ImplVisitor(self.0)).map(Some)
    }
}
struct ImplVisitor<'a>(&'a mut Vec<String>);
impl<'de> Visitor<'de> for ImplVisitor<'_> {
    type Value = Implementation;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("implementation object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut name, mut version) = (None, None);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "name" => name = Some(map.next_value::<String>()?),
                "version" => version = Some(map.next_value::<String>()?),
                other => {
                    let _ = map.next_value::<IgnoredAny>()?;
                    self.0.push(format!("implementation.{other}"));
                }
            }
        }
        Ok(Implementation {
            name: name.ok_or_else(|| de::Error::missing_field("name"))?,
            version: version.ok_or_else(|| de::Error::missing_field("version"))?,
        })
    }
}

pub(super) struct FailureSeed<'a>(pub(super) &'a mut Vec<String>);
impl<'de> DeserializeSeed<'de> for FailureSeed<'_> {
    type Value = Failure;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(FailureVisitor(self.0))
    }
}
struct FailureVisitor<'a>(&'a mut Vec<String>);
impl<'de> Visitor<'de> for FailureVisitor<'_> {
    type Value = Failure;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("failure object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut name, mut message, mut graph) = (None, None, None);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "name" => name = Some(map.next_value::<String>()?),
                "message" => message = Some(map.next_value::<String>()?),
                "graph" => graph = map.next_value::<Option<Json>>()?,
                other => {
                    let _ = map.next_value::<IgnoredAny>()?;
                    self.0.push(format!("error.{other}"));
                }
            }
        }
        Ok(Failure {
            name: name.ok_or_else(|| de::Error::missing_field("name"))?,
            message: message.ok_or_else(|| de::Error::missing_field("message"))?,
            graph,
        })
    }
}

pub(super) struct WireValueSeed<'s>(pub(super) &'s mut PathStack);
impl<'de> DeserializeSeed<'de> for WireValueSeed<'_> {
    type Value = WireValue;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(WireValueVisitor(self.0))
    }
}

struct WireValueVisitor<'s>(&'s mut PathStack);
impl<'de> Visitor<'de> for WireValueVisitor<'_> {
    type Value = WireValue;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wire value object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some(first) = map.next_key::<String>()? else {
            return Err(de::Error::missing_field("type"));
        };
        if first != "type" {
            let mut obj = serde_json::Map::new();
            obj.insert(first, map.next_value::<Json>()?);
            while let Some((k, v)) = map.next_entry::<String, Json>()? {
                obj.insert(k, v);
            }
            let json = Json::Object(obj);
            let prefix = self.0.format_prefix();
            crate::session::rpc::collect_unknown_value_fields(&json, &prefix, &mut self.0.ignored);
            return WireValue::deserialize(json).map_err(de::Error::custom);
        }
        let kind: String = map.next_value()?;
        let mut parsed: Option<WireValue> = None;
        while let Some(key) = map.next_key::<String>()? {
            if key != "value" {
                let _ = map.next_value::<IgnoredAny>()?;
                self.0.push_unknown(&key);
                continue;
            }
            parsed = Some(match kind.as_str() {
                "data" => WireValue::Data(map.next_value::<Json>()?),
                "bytes" => WireValue::Bytes(map.next_value::<String>()?),
                "list" => WireValue::List(map.next_value_seed(WireListSeed(self.0))?),
                "set" => WireValue::Set(map.next_value_seed(WireListSeed(self.0))?),
                "map" => WireValue::Map(map.next_value_seed(WireMapSeed(self.0))?),
                "record" => WireValue::Record(map.next_value_seed(WireRecordSeed(self.0))?),
                "reference" => {
                    self.0.segs.push(PathSeg::Value);
                    let r = map.next_value_seed(WireRefSeed(self.0))?;
                    self.0.segs.pop();
                    r
                }
                "instant" => WireValue::Instant(map.next_value::<String>()?),
                "datetime" => WireValue::DateTime(map.next_value::<String>()?),
                "date" => WireValue::Date(map.next_value::<String>()?),
                "time" => WireValue::Time(map.next_value::<String>()?),
                "bigint" => WireValue::BigInt(map.next_value::<String>()?),
                "decimal" => WireValue::Decimal(map.next_value::<String>()?),
                "uuid" => WireValue::Uuid(map.next_value::<String>()?),
                "undefined" | "signal" => {
                    return Err(de::Error::custom("unexpected value field on unit variant"));
                }
                other => {
                    return Err(de::Error::unknown_variant(
                        other,
                        &[
                            "undefined",
                            "data",
                            "list",
                            "record",
                            "signal",
                            "reference",
                            "instant",
                            "datetime",
                            "date",
                            "time",
                            "bytes",
                            "map",
                            "set",
                            "bigint",
                            "decimal",
                            "uuid",
                        ],
                    ));
                }
            });
        }
        match (kind.as_str(), parsed) {
            ("undefined", None) => Ok(WireValue::Undefined),
            ("signal", None) => Ok(WireValue::Signal),
            (_, Some(v)) => Ok(v),
            (_, None) => Err(de::Error::missing_field("value")),
        }
    }
}

struct WireListSeed<'s>(&'s mut PathStack);
impl<'de> DeserializeSeed<'de> for WireListSeed<'_> {
    type Value = Vec<WireValue>;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(WireListVisitor(self.0))
    }
}
struct WireListVisitor<'s>(&'s mut PathStack);
impl<'de> Visitor<'de> for WireListVisitor<'_> {
    type Value = Vec<WireValue>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wire value list")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        let mut index = 0usize;
        loop {
            self.0.segs.push(PathSeg::Index(index));
            let next = seq.next_element_seed(WireValueSeed(self.0));
            self.0.segs.pop();
            match next? {
                Some(item) => {
                    out.push(item);
                    index += 1;
                }
                None => break,
            }
        }
        Ok(out)
    }
}

struct WireMapSeed<'s>(&'s mut PathStack);
impl<'de> DeserializeSeed<'de> for WireMapSeed<'_> {
    type Value = Vec<(WireValue, WireValue)>;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(WireMapVisitor(self.0))
    }
}
struct WireMapVisitor<'s>(&'s mut PathStack);
impl<'de> Visitor<'de> for WireMapVisitor<'_> {
    type Value = Vec<(WireValue, WireValue)>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wire map entries")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        let mut index = 0usize;
        while let Some(pair) = seq.next_element_seed(WirePairSeed(self.0, index))? {
            out.push(pair);
            index += 1;
        }
        Ok(out)
    }
}
struct WirePairSeed<'s>(&'s mut PathStack, usize);
impl<'de> DeserializeSeed<'de> for WirePairSeed<'_> {
    type Value = (WireValue, WireValue);
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(WirePairVisitor(self.0, self.1))
    }
}
struct WirePairVisitor<'s>(&'s mut PathStack, usize);
impl<'de> Visitor<'de> for WirePairVisitor<'_> {
    type Value = (WireValue, WireValue);
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("2-element wire pair")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.0.segs.push(PathSeg::Pair(self.1, 0));
        let k = seq.next_element_seed(WireValueSeed(self.0));
        self.0.segs.pop();
        let k = k?.ok_or_else(|| de::Error::invalid_length(0, &self))?;
        self.0.segs.push(PathSeg::Pair(self.1, 1));
        let v = seq.next_element_seed(WireValueSeed(self.0));
        self.0.segs.pop();
        let v = v?.ok_or_else(|| de::Error::invalid_length(1, &self))?;
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(3, &self));
        }
        Ok((k, v))
    }
}

struct WireRecordSeed<'s>(&'s mut PathStack);
impl<'de> DeserializeSeed<'de> for WireRecordSeed<'_> {
    type Value = BTreeMap<String, WireValue>;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(WireRecordVisitor(self.0))
    }
}
struct WireRecordVisitor<'s>(&'s mut PathStack);
impl<'de> Visitor<'de> for WireRecordVisitor<'_> {
    type Value = BTreeMap<String, WireValue>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wire record object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = BTreeMap::new();
        while let Some(name) = map.next_key::<String>()? {
            self.0.segs.push(PathSeg::Field(name));
            let value = map.next_value_seed(WireValueSeed(self.0));
            let Some(PathSeg::Field(name)) = self.0.segs.pop() else {
                unreachable!()
            };
            out.insert(name, value?);
        }
        Ok(out)
    }
}

struct WireRefSeed<'s>(&'s mut PathStack);
impl<'de> DeserializeSeed<'de> for WireRefSeed<'_> {
    type Value = WireValue;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(WireRefVisitor(self.0))
    }
}
struct WireRefVisitor<'s>(&'s mut PathStack);
impl<'de> Visitor<'de> for WireRefVisitor<'_> {
    type Value = WireValue;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("wire reference object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut id, mut home, mut kind, mut origin) = (None, None, None, None);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "id" => id = Some(map.next_value::<u64>()?),
                "home" => home = Some(map.next_value::<bool>()?),
                "kind" => kind = Some(map.next_value::<Kind>()?),
                "origin" => origin = Some(map.next_value::<Vec<String>>()?),
                other => {
                    let _ = map.next_value::<IgnoredAny>()?;
                    self.0.push_unknown(other);
                }
            }
        }
        Ok(WireValue::Reference {
            id: id.ok_or_else(|| de::Error::missing_field("id"))?,
            home: home.ok_or_else(|| de::Error::missing_field("home"))?,
            kind: kind.ok_or_else(|| de::Error::missing_field("kind"))?,
            origin: origin.ok_or_else(|| de::Error::missing_field("origin"))?,
        })
    }
}
