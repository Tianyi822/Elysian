//! Agent JSON 保留数字原文，拒绝重复键，并按 Go 的对象顺序编码参数。
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{collections::HashSet, fmt};

pub const INVALID: &str = "JSON 格式无效、嵌套过深或包含重复字段";

#[derive(Clone, Debug)]
pub enum Json {
    Null,
    Scalar(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

pub fn parse(data: &[u8]) -> Result<Json, String> {
    std::str::from_utf8(data).map_err(|_| INVALID)?;
    let repaired = crate::repair_json(data);
    let mut parser = serde_json::Deserializer::from_slice(&repaired);
    parser.disable_recursion_limit();
    let raw = Box::<RawValue>::deserialize(&mut parser).map_err(|_| INVALID)?;
    parser.end().map_err(|_| INVALID)?;
    decode(&raw, 0)
}

fn decode(raw: &RawValue, depth: usize) -> Result<Json, String> {
    if depth > 128 {
        return Err(INVALID.into());
    }
    let source = raw.get();
    let mut parser = serde_json::Deserializer::from_str(source);
    parser.disable_recursion_limit();
    match source.as_bytes()[0] {
        b'n' => Ok(Json::Null),
        b'"' => String::deserialize(&mut parser)
            .map(Json::String)
            .map_err(|_| INVALID.into()),
        b'[' => {
            let values = Vec::<Box<RawValue>>::deserialize(&mut parser).map_err(|_| INVALID)?;
            values
                .iter()
                .map(|value| decode(value, depth + 1))
                .collect::<Result<_, _>>()
                .map(Json::Array)
        }
        b'{' => {
            let pairs = parser.deserialize_map(Pairs).map_err(|_| INVALID)?;
            let mut seen = HashSet::new();
            let mut entries = Vec::with_capacity(pairs.len());
            for (key, value) in pairs {
                if !seen.insert(key.clone()) {
                    return Err(INVALID.into());
                }
                entries.push((key, decode(&value, depth + 1)?));
            }
            Ok(Json::Object(entries))
        }
        _ => Ok(Json::Scalar(source.into())),
    }
}

pub fn raw_field(
    data: &[u8],
    matches: impl Fn(&str) -> bool,
) -> Result<Option<Box<RawValue>>, String> {
    Ok(raw_members(data)?
        .into_iter()
        .rev()
        .find_map(|(name, value)| matches(&name).then_some(value)))
}

pub fn raw_members(data: &[u8]) -> Result<Vec<(String, Box<RawValue>)>, String> {
    let mut parser = serde_json::Deserializer::from_slice(data);
    parser.disable_recursion_limit();
    let members = parser.deserialize_map(Pairs).map_err(|_| INVALID)?;
    parser.end().map_err(|_| INVALID)?;
    Ok(members)
}

struct Pairs;
impl<'de> Visitor<'de> for Pairs {
    type Value = Vec<(String, Box<RawValue>)>;
    fn expecting(&self, out: &mut fmt::Formatter) -> fmt::Result {
        out.write_str("JSON 对象")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = map.next_entry()? {
            entries.push(entry);
        }
        Ok(entries)
    }
}

pub fn quote(text: &str) -> String {
    crate::escape_json_for_go(&serde_json::to_string(text).unwrap())
}

impl Json {
    pub fn encode(&self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Scalar(text) => text.clone(),
            Self::String(text) => quote(text),
            Self::Array(values) => format!(
                "[{}]",
                values
                    .iter()
                    .map(Self::encode)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Self::Object(entries) => {
                let mut entries: Vec<_> = entries.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                format!(
                    "{{{}}}",
                    entries
                        .iter()
                        .map(|(key, value)| format!("{}:{}", quote(key), value.encode()))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}
