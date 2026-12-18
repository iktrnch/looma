//! serde_json::Value normally takes the last occurrence of a field. Reject
//! ambiguous input before handing either provider's output to the gate.
use serde::{
    Deserialize, Deserializer,
    de::{Error, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::fmt;

struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Fields).map(Self)
    }
}
struct Fields;
impl<'de> Visitor<'de> for Fields {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique fields")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut input: S) -> Result<Value, S::Error> {
        let mut items = vec![];
        while let Some(Unique(v)) = input.next_element()? {
            items.push(v)
        }
        Ok(Value::Array(items))
    }
    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut map = serde_json::Map::new();
        while let Some((key, Unique(value))) = input.next_entry::<String, Unique>()? {
            if map.insert(key, value).is_some() {
                return Err(M::Error::custom("duplicate field"));
            }
        }
        Ok(Value::Object(map))
    }
}
pub(super) fn parse(input: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice::<Unique>(input).map(|v| v.0)
}
