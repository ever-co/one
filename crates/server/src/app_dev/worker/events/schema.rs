//! Small, bounded inputs to the same draft 2020-12 validator used by App manifests.
//! Refuse anything outside this preview profile before compiling a schema.
use anyhow::{Context as _, Result, ensure};
use ever_one_resources_api::schema::Schema;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;

// serde_json::Value normally keeps the last value of a repeated key. An
// ambiguous definition or payload must never reach the validator or operator.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        input.deserialize_any(Self(Value::Null))
    }
}
impl<'de> Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON without duplicate keys")
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(Self(Value::Null))
    }
    fn visit_bool<E>(self, b: bool) -> Result<Self, E> {
        Ok(Self(b.into()))
    }
    fn visit_str<E>(self, s: &str) -> Result<Self, E> {
        Ok(Self(s.into()))
    }
    fn visit_i64<E>(self, n: i64) -> Result<Self, E> {
        Ok(Self(n.into()))
    }
    fn visit_u64<E>(self, n: u64) -> Result<Self, E> {
        Ok(Self(n.into()))
    }
    fn visit_f64<E>(self, n: f64) -> Result<Self, E> {
        Ok(Self(n.into()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        let mut items = Vec::new();
        while let Some(Self(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Self(Value::Array(items)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some((key, Self(item))) = map.next_entry::<String, Self>()? {
            if fields.insert(key, item).is_some() {
                return Err(de::Error::custom("duplicate event field"));
            }
        }
        Ok(Self(Value::Object(fields)))
    }
}

fn bounded(value: &Value, depth: u8, left: &mut usize) -> bool {
    if depth > 16 || *left == 0 {
        return false;
    }
    *left -= 1;
    match value {
        Value::Object(o) => o
            .iter()
            .all(|(k, v)| k.len() <= 128 && bounded(v, depth + 1, left)),
        Value::Array(a) => a.iter().all(|v| bounded(v, depth + 1, left)),
        _ => true,
    }
}

pub(super) fn parse(bytes: &[u8], mut limit: usize) -> Result<Value> {
    let Unique(value) = serde_json::from_slice(bytes)
        .ok()
        .context("event_json: expected unambiguous JSON")?;
    ensure!(
        bounded(&value, 0, &mut limit) && ever_app_package::write_sorted_json(&value).is_some(),
        "event_json: JSON exceeds the local preview limits"
    );
    Ok(value)
}

fn profile(schema: &Value) -> bool {
    let Some(fields) = schema.as_object() else {
        return schema.is_boolean();
    };
    fields.iter().all(|(key, v)| match key.as_str() {
        "$schema" => v == "https://json-schema.org/draft/2020-12/schema",
        "title" | "description" | "type" => v.is_string(),
        "properties" => v.as_object().is_some_and(|o| o.values().all(profile)),
        "additionalProperties" => v.is_boolean(),
        "items" => profile(v),
        "required" => v.as_array().is_some_and(|a| {
            a.len() <= 32
                && a.iter()
                    .enumerate()
                    .all(|(i, k)| k.as_str().is_some_and(|s| s.len() <= 128) && !a[..i].contains(k))
        }),
        "minimum" | "maximum" => v.is_number(),
        "minItems" | "maxItems" | "minProperties" | "maxProperties" | "minLength" | "maxLength" => {
            v.is_u64()
        }
        "enum" => v.as_array().is_some_and(|a| {
            (1..=32).contains(&a.len())
                && a.iter()
                    .enumerate()
                    .all(|(i, k)| k.as_str().is_some_and(|s| s.len() <= 128) && !a[..i].contains(k))
        }),
        "const" => v.is_boolean() || v.is_null() || v.as_str().is_some_and(|s| s.len() <= 128),
        _ => false,
    })
}

pub(super) fn compile(value: &Value) -> Result<Schema> {
    ensure!(
        value.get("type").is_some() && profile(value),
        "event_schema: unsupported or invalid event schema"
    );
    Schema::compile(value.clone())
        .ok()
        .context("event_schema: invalid event schema")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accept_only_bounded_unambiguous_json_and_check_nested_constraints() -> Result<()> {
        assert!(parse(br#"{"a":[{"b":1,"\u0062":2}]}"#, 128).is_err());
        assert!(parse(b"[0,1,2]", 3).is_err());
        assert!(parse(b"9007199254740992", 16).is_err());
        let schema = compile(
            &json!({"type":"object","properties":{"ids":{"type":"array","items":{"type":"integer","minimum":1}}},"additionalProperties":false,"required":["ids"]}),
        )?;
        assert!(schema.validate(&json!({"ids":[1,2]})).is_empty());
        for case in [
            json!({"ids":[0]}),
            json!({"ids":[1],"more":true}),
            json!({}),
        ] {
            assert!(!schema.validate(&case).is_empty());
        }
        for bad in [
            json!({"$ref":"#/x"}),
            json!({"type":"integer","maximum":"1"}),
            json!({"type":"string","pattern":"a"}),
            json!({"type":"object","required":[42]}),
            json!({"type":"object","properties":{"x":{"$ref":"https://other.invalid"}}}),
        ] {
            assert!(compile(&bad).is_err());
        }
        Ok(())
    }
}
