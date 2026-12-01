use crate::{Result, protocol_error};
use base64::{
    Engine, alphabet,
    engine::{GeneralPurpose, GeneralPurposeConfig, general_purpose::STANDARD},
};
use serde::{
    Deserializer, Serialize,
    de::{DeserializeOwned, MapAccess, Visitor},
};
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub const MAX_FRAME_BYTES: usize = 512 << 10;
pub const CHUNK_BYTES: usize = 32 << 10;

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Frame {
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    data: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub port: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub scheme: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub exit_code: i64,
}

fn is_zero(number: &i64) -> bool {
    *number == 0
}

impl Frame {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.into(),
            ..Self::default()
        }
    }

    pub fn chunk(kind: &str, id: &str, bytes: &[u8]) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
            data: STANDARD.encode(bytes),
            ..Self::default()
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        STANDARD
            .decode(&self.data)
            .expect("frame data validated during decoding")
    }

    pub fn decode(raw: &[u8]) -> Result<Self> {
        if raw.len() > MAX_FRAME_BYTES {
            return Err(protocol_error());
        }
        let repaired = elysian_go_compat::repair_json(raw);
        let mut parser = serde_json::Deserializer::from_slice(&repaired);
        let frame = parser
            .deserialize_any(FrameVisitor)
            .map_err(|_| protocol_error())?;
        parser.end().map_err(|_| protocol_error())?;
        Ok(frame)
    }

    fn assign(&mut self, name: &str, value: &Value) -> Result<()> {
        match name.to_ascii_lowercase().as_str() {
            "kind" => scalar(&mut self.kind, value)?,
            "id" => scalar(&mut self.id, value)?,
            "mode" => scalar(&mut self.mode, value)?,
            "host" => scalar(&mut self.host, value)?,
            "port" => scalar(&mut self.port, value)?,
            "scheme" => scalar(&mut self.scheme, value)?,
            "error" => scalar(&mut self.error, value)?,
            "exitcode" => scalar(&mut self.exit_code, value)?,
            "command" => {
                let values: Vec<Value> = field(value)?;
                self.command = values.iter().map(field).collect::<Result<_>>()?;
            }
            "environment" => {
                if value.is_null() {
                    self.environment.clear();
                }
                let values: BTreeMap<String, Value> = field(value)?;
                for (name, value) in values {
                    self.environment.insert(name, field(&value)?);
                }
            }
            "data" => {
                let bytes = if value.is_array() {
                    let values: Vec<Value> = field(value)?;
                    values.iter().map(field::<u8>).collect::<Result<Vec<_>>>()?
                } else {
                    let text: String = field(value)?;
                    GeneralPurpose::new(
                        &alphabet::STANDARD,
                        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
                    )
                    .decode(text.replace(['\r', '\n'], ""))
                    .map_err(|_| protocol_error())?
                };
                self.data = STANDARD.encode(bytes);
            }
            _ => return Err(protocol_error()),
        }
        Ok(())
    }

    pub fn validate_start(&self) -> Result<()> {
        if self.kind != "start"
            || !matches!(self.mode.as_str(), "script" | "stdio")
            || self.command.is_empty()
            || self.command.len() > 128
            || self.command[0].is_empty()
            || self.environment.len() > 128
            || self.command.iter().any(|arg| arg.contains('\0'))
        {
            return Err(protocol_error());
        }
        let mut bytes: usize = self.command.iter().map(String::len).sum();
        for (key, value) in &self.environment {
            let mut chars = key.bytes();
            if key.len() > 128
                || !chars
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_')
                || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
                || value.contains('\0')
            {
                return Err(protocol_error());
            }
            bytes += key.len() + value.len();
        }
        if bytes > 32 << 10 {
            return Err(protocol_error());
        }
        Ok(())
    }
}

// Preserve input order for duplicate fields, including Go's map merge and scalar null behavior.
struct FrameVisitor;
impl<'de> Visitor<'de> for FrameVisitor {
    type Value = Frame;
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("an execution protocol object")
    }
    fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Frame, E> {
        Ok(Frame::default())
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Frame, M::Error> {
        let mut frame = Frame::default();
        while let Some(name) = map.next_key::<String>()? {
            let value = map.next_value::<Value>()?;
            frame
                .assign(&name, &value)
                .map_err(serde::de::Error::custom)?;
        }
        Ok(frame)
    }
}

fn scalar<T: DeserializeOwned + Default>(target: &mut T, value: &Value) -> Result<()> {
    if !value.is_null() {
        *target = field(value)?;
    }
    Ok(())
}

fn field<T: DeserializeOwned + Default>(value: &Value) -> Result<T> {
    if value.is_null() {
        Ok(T::default())
    } else {
        serde_json::from_value(value.clone()).map_err(|_| protocol_error())
    }
}

pub async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Frame> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Err(protocol_error());
            }
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if line.len() + count > MAX_FRAME_BYTES + 1 {
            return Err(protocol_error());
        }
        line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            break;
        }
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Frame::decode(&line)
}
