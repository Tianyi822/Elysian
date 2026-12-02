use crate::json_number::rational;
use elysian_go_compat::json::Json;

pub(super) fn arguments(value: &Json) -> String {
    crate::tools::digest(typed(value, true).encode().as_bytes())
}

fn typed(value: &Json, root: bool) -> Json {
    let (kind, content) = match value {
        Json::Scalar(value) if !matches!(value.as_str(), "true" | "false") => (
            "number",
            Json::String(
                rational(value).map_or_else(|| value.clone(), |number| number.to_string()),
            ),
        ),
        Json::Object(fields) => (
            "object",
            Json::Object(
                fields
                    .iter()
                    .filter(|(key, _)| !root || key != "requestId")
                    .map(|(key, value)| (key.clone(), typed(value, false)))
                    .collect(),
            ),
        ),
        Json::Array(items) => (
            "array",
            Json::Array(items.iter().map(|value| typed(value, false)).collect()),
        ),
        other => ("scalar", other.clone()),
    };
    Json::Array(vec![Json::String(kind.into()), content])
}
