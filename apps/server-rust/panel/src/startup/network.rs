use crate::{atomic_file::atomic_write, http::Ports};
use serde::{
    Deserializer,
    de::{self, MapAccess, Visitor},
};
use std::{fmt, fs, io, path::Path};

pub(super) const fn default_ports() -> Ports {
    Ports {
        frontend_port: 48100,
        backend_port: 48101,
    }
}

pub(super) fn read_ports(root: &Path) -> io::Result<Ports> {
    match fs::read(root.join("config/panel-network.json")) {
        Ok(bytes) => decode(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(default_ports()),
        Err(error) => Err(error),
    }
}

pub(super) fn init_ports(root: &Path) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(&read_ports(root)?)?;
    bytes.push(b'\n');
    atomic_write(&root.join("config/panel-network.json"), &bytes)
}

fn decode(bytes: &[u8]) -> io::Result<Ports> {
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let (frontend, backend) = json
        .deserialize_any(PortFields)
        .map_err(|error| invalid(format!("面板端口配置损坏：{error}")))?;
    json.end()
        .map_err(|_| invalid("面板端口配置存在多余内容"))?;
    let port = |n| {
        u16::try_from(n)
            .ok()
            .filter(|&value| value != 0)
            .ok_or_else(|| invalid("面板端口配置无效：端口必须是 1–65535 的整数"))
    };
    let frontend_port = port(frontend)?;
    let backend_port = port(backend)?;
    if frontend_port == backend_port {
        return Err(invalid("面板端口配置无效：前端与后端端口不能相同"));
    }
    Ok(Ports {
        frontend_port,
        backend_port,
    })
}

struct PortFields;

impl<'de> Visitor<'de> for PortFields {
    type Value = (i64, i64);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("包含两个端口的对象")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok((0, 0))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
        let (mut front, mut back) = (0, 0);
        while let Some(field) = fields.next_key::<String>()? {
            let port = if field.eq_ignore_ascii_case("frontendPort") {
                &mut front
            } else if field.eq_ignore_ascii_case("backendPort") {
                &mut back
            } else {
                return Err(de::Error::unknown_field(
                    &field,
                    &["frontendPort", "backendPort"],
                ));
            };
            if let Some(value) = fields.next_value::<Option<i64>>()? {
                *port = value;
            }
        }
        Ok((front, back))
    }
}

fn invalid(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
