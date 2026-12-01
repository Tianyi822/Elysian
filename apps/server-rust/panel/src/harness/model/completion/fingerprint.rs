use elysian_go_compat::json::Json;
use num_bigint::BigInt;
use num_rational::Ratio;

pub(super) fn arguments(value: &Json) -> String {
    crate::tools::digest(typed(value, true).encode().as_bytes())
}

fn typed(value: &Json, root: bool) -> Json {
    let (kind, content) = match value {
        Json::Scalar(value) if !matches!(value.as_str(), "true" | "false") => (
            "number",
            Json::String(rational(value).unwrap_or_else(|| value.clone())),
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

fn rational(value: &str) -> Option<String> {
    if value.len() > 1024 {
        return None;
    }
    let (mantissa, exponent) = if let Some((mantissa, exponent)) = value.split_once(['e', 'E']) {
        (
            mantissa,
            exponent
                .parse::<i32>()
                .ok()
                .filter(|e| (-1024..=1024).contains(e))?,
        )
    } else {
        (value, 0)
    };
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let numerator = format!("{integer}{fraction}").parse::<BigInt>().ok()?;
    let scale = exponent - fraction.len() as i32;
    let power = BigInt::from(10).pow(scale.unsigned_abs());
    if scale >= 0 {
        Some((numerator * power).to_string())
    } else {
        Some(Ratio::new(numerator, power).to_string())
    }
}
