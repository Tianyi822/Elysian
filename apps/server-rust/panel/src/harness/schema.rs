use elysian_go_compat::json;
use jsonschema::{Retrieve, Uri, Validator, error::ValidationErrorKind, paths::LocationSegment};
use serde_json::{Value, value::RawValue};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

const SCHEMA_BYTES: usize = 128 * 1024;
const SCHEMAS: usize = 128;
const META: &str = "https://json-schema.org/draft/2020-12/schema";
const VOCABULARY: &str = "https://json-schema.org/draft/2020-12/vocab/";
const FALLBACK: &str = "参数不符合已加载工具定义的字段约束";

struct NoExternalReferences;
impl Retrieve for NoExternalReferences {
    fn retrieve(&self, _: &Uri<String>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("禁止加载外部 JSON Schema 引用".into())
    }
}

struct Compiled {
    validator: Validator,
    fields: HashSet<String>,
}

#[derive(Default)]
struct Cache {
    compiled: HashMap<String, Arc<Compiled>>,
    insertion_order: VecDeque<String>,
}

pub(crate) fn check(schema: &RawValue, input: &RawValue) -> Result<(), String> {
    let compiled = compile(schema).ok_or_else(|| FALLBACK.to_owned())?;
    let input = json::parse(input.get().as_bytes()).map_err(|_| FALLBACK.to_owned())?;
    let instance: Value = serde_json::from_str(&input.encode()).map_err(|_| FALLBACK.to_owned())?;
    if let Err(invalid) = compiled.validator.validate(&instance) {
        if let ValidationErrorKind::Required { property } = invalid.kind()
            && let Some(name) = property
                .as_str()
                .filter(|name| compiled.fields.contains(*name))
        {
            return Err(format!("缺少必填字段：{name}"));
        }
        let mut path = String::from("参数");
        for component in invalid.instance_path().iter() {
            match component {
                LocationSegment::Property(name) if compiled.fields.contains(name.as_ref()) => {
                    path.push('.');
                    path.push_str(&name);
                }
                LocationSegment::Index(index) => path.push_str(&format!("[{index}]")),
                _ => {
                    path.push_str(".未声明字段");
                    break;
                }
            }
        }
        let kind = invalid.kind().keyword();
        let constraint = if matches!(
            kind,
            "type"
                | "enum"
                | "const"
                | "required"
                | "additionalProperties"
                | "minimum"
                | "maximum"
                | "minLength"
                | "maxLength"
                | "pattern"
                | "minItems"
                | "maxItems"
                | "oneOf"
                | "anyOf"
                | "format"
        ) {
            kind
        } else {
            "字段"
        };
        return Err(format!("{path} 不符合 {constraint} 约束"));
    }
    Ok(())
}

pub(crate) fn supported(raw: &RawValue) -> bool {
    compile(raw).is_some()
}

fn compile(raw: &RawValue) -> Option<Arc<Compiled>> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    if raw.get().len() > SCHEMA_BYTES {
        return None;
    }
    let canonical = json::parse(raw.get().as_bytes()).ok()?.encode();
    let key = crate::tools::digest(canonical.as_bytes());
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(existing) = cache.lock().ok()?.compiled.get(&key) {
        return Some(existing.clone());
    }
    let schema: Value = serde_json::from_str(&canonical).ok()?;
    let mut fields = HashSet::new();
    if !checked(&schema, 0, &mut fields) {
        return None;
    }
    let validator = jsonschema::draft202012::options()
        .with_retriever(NoExternalReferences)
        .should_validate_formats(true)
        .build(&schema)
        .ok()?;
    let mut cache = cache.lock().ok()?;
    if let Some(existing) = cache.compiled.get(&key) {
        return Some(existing.clone());
    }
    if cache.compiled.len() >= SCHEMAS {
        let oldest = cache.insertion_order.pop_front()?;
        cache.compiled.remove(&oldest);
    }
    let compiled = Arc::new(Compiled { validator, fields });
    cache.compiled.insert(key.clone(), compiled.clone());
    cache.insertion_order.push_back(key);
    Some(compiled)
}

fn checked(schema: &Value, depth: usize, fields: &mut HashSet<String>) -> bool {
    if depth > 64 {
        return false;
    }
    if schema.is_boolean() {
        return true;
    }
    let Some(schema) = schema.as_object() else {
        return false;
    };
    schema.iter().all(|(name, value)| match name.as_str() {
        "$id" | "$anchor" | "$dynamicAnchor" | "$comment" | "title" | "description" | "default"
        | "examples" | "deprecated" | "readOnly" | "writeOnly" | "type" | "enum" | "const"
        | "multipleOf" | "maximum" | "exclusiveMaximum" | "minimum" | "exclusiveMinimum"
        | "maxLength" | "minLength" | "pattern" | "maxItems" | "minItems" | "uniqueItems"
        | "maxContains" | "minContains" | "maxProperties" | "minProperties" | "required"
        | "dependentRequired" => true,
        "not"
        | "if"
        | "then"
        | "else"
        | "items"
        | "contains"
        | "additionalProperties"
        | "propertyNames"
        | "unevaluatedItems"
        | "unevaluatedProperties" => checked(value, depth + 1, fields),
        "$defs" | "properties" | "patternProperties" | "dependentSchemas" => {
            value.as_object().is_some_and(|conditions| {
                if name == "properties" {
                    fields.extend(
                        conditions
                            .keys()
                            .filter(|key| key.len() <= 64 && !key.chars().any(char::is_control))
                            .cloned(),
                    );
                }
                conditions
                    .values()
                    .all(|child| checked(child, depth + 1, fields))
            })
        }
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => value
            .as_array()
            .is_some_and(|rules| rules.iter().all(|child| checked(child, depth + 1, fields))),
        "$schema" => value
            .as_str()
            .is_some_and(|value| value == META || value.strip_suffix('#') == Some(META)),
        "$ref" | "$dynamicRef" => value.as_str().is_some_and(|value| value.starts_with('#')),
        "$vocabulary" => value.as_object().is_some_and(|map| {
            map.iter().all(|(key, value)| {
                value.is_boolean()
                    && matches!(
                        key.strip_prefix(VOCABULARY),
                        Some(
                            "core"
                                | "applicator"
                                | "unevaluated"
                                | "validation"
                                | "meta-data"
                                | "format-annotation"
                                | "format-assertion"
                                | "content"
                        )
                    )
            })
        }),
        "format" => matches!(
            value.as_str(),
            Some(
                "date-time"
                    | "date"
                    | "time"
                    | "duration"
                    | "email"
                    | "idn-email"
                    | "hostname"
                    | "idn-hostname"
                    | "ipv4"
                    | "ipv6"
                    | "uri"
                    | "uri-reference"
                    | "iri"
                    | "iri-reference"
                    | "uuid"
                    | "uri-template"
                    | "json-pointer"
                    | "relative-json-pointer"
                    | "regex"
            )
        ),
        // This validator treats content vocabularies as annotations. Decline schemas
        // that require Go's content assertions until those assertions are available.
        _ => false,
    })
}
