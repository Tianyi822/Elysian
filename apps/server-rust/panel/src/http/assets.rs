use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    response::Response,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, OnceLock},
};

const EMBEDDED: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/assets.rs"));

#[derive(Clone)]
pub struct Assets(Arc<HashMap<&'static str, Asset>>);

struct Asset {
    bytes: &'static [u8],
    encoded: OnceLock<Encoded>,
}

struct Encoded {
    etag: String,
    gzip: Option<(Bytes, String)>,
}

impl Assets {
    pub fn embedded() -> Self {
        Self::new(EMBEDDED)
    }

    pub fn new(files: &[(&'static str, &'static [u8])]) -> Self {
        Self(Arc::new(
            files
                .iter()
                .map(|&(key, bytes)| {
                    (
                        key,
                        Asset {
                            bytes,
                            encoded: OnceLock::new(),
                        },
                    )
                })
                .collect(),
        ))
    }

    pub fn contains_index(&self) -> bool {
        self.0.contains_key("index.html")
    }

    pub(super) fn serve(&self, request: &Request) -> Response {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return super::plain_not_found();
        }
        let Ok(path) = percent_encoding::percent_decode_str(request.uri().path()).decode_utf8()
        else {
            return super::plain_not_found();
        };
        let mut parts = Vec::new();
        for component in path.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => parts.push(component),
            }
        }
        let path = parts.join("/");
        let name = match self.0.get_key_value(path.as_str()) {
            Some((name, _)) => *name,
            None => "index.html",
        };
        let Some(asset) = self.0.get(name) else {
            return super::plain_not_found();
        };
        let variant = asset.encoded.get_or_init(|| encode(asset.bytes, name));
        let headers = request.headers();
        let accept_gzip = headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(accepts_gzip);
        let (body, etag, gzip) = match &variant.gzip {
            Some((body, etag)) if accept_gzip => (body.clone(), etag, true),
            _ => (Bytes::from_static(asset.bytes), &variant.etag, false),
        };
        let cache = if name.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else if name == "index.html" {
            "no-cache"
        } else {
            "public, max-age=3600"
        };
        let mut response = Response::builder()
            .header(header::VARY, "Accept-Encoding")
            .header(header::CACHE_CONTROL, cache)
            .header(header::ETAG, etag);
        if let Some(content_type) = content_type(name) {
            response = response.header(header::CONTENT_TYPE, content_type);
        }
        if headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .map(str::trim)
                    .any(|entry| entry == "*" || entry.strip_prefix("W/").unwrap_or(entry) == etag)
            })
        {
            return response
                .status(StatusCode::NOT_MODIFIED)
                .body(Body::empty())
                .unwrap();
        }
        response = response.header(header::CONTENT_LENGTH, body.len());
        if gzip {
            response = response.header(header::CONTENT_ENCODING, "gzip");
        }
        response
            .body(if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(body)
            })
            .unwrap()
    }
}

fn content_type(name: &str) -> Option<String> {
    let extension = name.rsplit_once('.')?.1;
    match extension {
        "js" | "mjs" => Some("text/javascript; charset=utf-8".into()),
        "webmanifest" => Some("application/manifest+json".into()),
        "map" => None,
        _ => {
            let mime = mime_guess::from_ext(extension).first()?;
            let text = mime.type_().as_str() == "text";
            Some(if text {
                format!("{mime}; charset=utf-8")
            } else {
                mime.to_string()
            })
        }
    }
}

fn encode(bytes: &[u8], name: &str) -> Encoded {
    let digest = format!("{:x}", Sha256::digest(bytes));
    let sig = &digest[..16];
    let mut gzip = None;
    if bytes.len() >= 1024
        && name.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "js" | "mjs" | "css" | "html" | "svg" | "txt" | "json" | "map" | "webmanifest"
            )
        })
    {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        if encoder.write_all(bytes).is_ok() {
            gzip = encoder
                .finish()
                .ok()
                .map(|body| (Bytes::from(body), format!("\"{sig}-g\"")));
        }
    }
    Encoded {
        etag: format!("\"{sig}\""),
        gzip,
    }
}

fn accepts_gzip(header: &str) -> bool {
    header
        .split(',')
        .find_map(|part| {
            let mut fields = part.split(';').map(str::trim);
            let token = fields.next()?;
            if !token.eq_ignore_ascii_case("gzip") && token != "*" {
                return None;
            }
            let q = fields
                .filter_map(|field| field.strip_prefix("q=")?.parse::<f64>().ok())
                .next_back()
                .unwrap_or(1.0);
            Some(q > 0.0)
        })
        .unwrap_or(false)
}
