use super::sessionstore::{ReadView, SessionStore};
use super::state::{
    batch::reject,
    chat::{RevisionRef, encode},
    tool_execution::Claim,
    valid_request_id,
};
use elysian_go_compat::json::{self, Json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::{BTreeMap, HashSet},
    io,
};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Input {
    name: String,
    enabled: bool,
    complete: bool,
    selector: Selector,
    mappings: Vec<Mapping>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Selector {
    source: String,
    #[serde(rename = "ref")]
    reference: RevisionRef,
    #[serde(skip_serializing_if = "String::is_empty")]
    original_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    catalog_digest: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Mapping {
    kind: String,
    authority: String,
    access: String,
    #[serde(skip_serializing_if = "is_false")]
    subtree: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    literal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pointer: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rule {
    #[serde(flatten)]
    input: Input,
    id: String,
    revision: i64,
    digest: String,
    created_at: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn invalid(message: &'static str) -> io::Error {
    reject(400, "invalid-resource-rule", message)
}

pub(crate) fn missing() -> io::Error {
    reject(400, "resource-rule-not-found", "资源规则不存在")
}

fn text(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.trim() == value
        && !value.contains(['\0', '\r', '\n', '\t'])
}

fn valid_pointer(pointer: &str) -> bool {
    if pointer.len() > 4096 || (!pointer.is_empty() && !pointer.starts_with('/')) {
        return false;
    }
    let mut bytes = pointer.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

fn pointer<'a>(mut value: &'a Json, pointer: &str) -> Option<&'a Json> {
    if !pointer.is_empty() {
        for segment in pointer.strip_prefix('/')?.split('/') {
            let key = segment.replace("~1", "/").replace("~0", "~");
            value = match value {
                Json::Object(fields) => fields
                    .iter()
                    .find(|(name, _)| name == &key)
                    .map(|(_, v)| v)?,
                Json::Array(items) => {
                    let index = key.parse::<usize>().ok()?;
                    if key != index.to_string() {
                        return None;
                    }
                    items.get(index)?
                }
                _ => return None,
            };
        }
    }
    Some(value)
}

fn valid_claim(claim: &Claim) -> bool {
    text(&claim.kind, 64)
        && text(&claim.authority, 256)
        && text(&claim.key, 4096)
        && matches!(claim.access.as_str(), "read" | "write")
        && (!(claim.kind == "filesystem" || claim.subtree)
            || (claim.key.starts_with('/')
                && (claim.key == "/"
                    || claim.key[1..]
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | "..")))))
}

impl Mapping {
    fn claim(&self, key: String) -> Claim {
        Claim {
            kind: self.kind.clone(),
            authority: self.authority.clone(),
            key,
            access: self.access.clone(),
            subtree: self.subtree,
        }
    }
}

impl Input {
    pub(crate) fn validate(&self) -> io::Result<()> {
        let s = &self.selector;
        if !text(&self.name, 160)
            || !matches!(
                s.source.as_str(),
                "mcp-tool" | "mcp-resource" | "mcp-prompt" | "script"
            )
            || !valid_request_id(&s.reference.id)
            || s.reference.revision < 1
            || !(1..=32).contains(&self.mappings.len())
        {
            return Err(invalid(
                "资源规则必须固定能力来源、修订及 1 至 32 条资源映射",
            ));
        }
        if s.source != "script" && (!text(&s.original_name, 4096) || s.catalog_digest.len() != 64) {
            return Err(invalid("MCP 资源规则必须固定原始能力名及目录摘要"));
        }
        for m in &self.mappings {
            if m.literal.is_some() == m.pointer.is_some()
                || !text(&m.kind, 64)
                || !text(&m.authority, 256)
                || m.kind == "global"
                || !matches!(m.access.as_str(), "read" | "write")
            {
                return Err(invalid(
                    "资源映射必须指定资源类型、真实来源、读写模式及唯一值来源",
                ));
            }
            if m.pointer.as_deref().is_some_and(|p| !valid_pointer(p)) {
                return Err(invalid("资源映射 JSON Pointer 无效"));
            }
            if m.literal
                .as_ref()
                .is_some_and(|key| !valid_claim(&m.claim(key.clone())))
            {
                return Err(invalid("资源映射的固定资源身份无效"));
            }
        }
        Ok(())
    }
}

impl Rule {
    pub(crate) fn new(input: Input, id: String, revision: i64, at: String) -> io::Result<Self> {
        let mut rule = Self {
            input,
            id,
            revision,
            digest: String::new(),
            created_at: at,
        };
        rule.digest = crate::tools::digest(encode(&rule)?.as_bytes());
        Ok(rule)
    }

    pub(crate) fn document(&self) -> io::Result<Box<RawValue>> {
        Ok(RawValue::from_string(encode(self)?)?)
    }

    pub(crate) fn reference(&self) -> RevisionRef {
        RevisionRef {
            id: self.id.clone(),
            revision: self.revision,
            digest: self.digest.clone(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.input.enabled
    }

    pub(crate) fn verify(&mut self) -> io::Result<()> {
        self.input.validate()?;
        let actual = std::mem::take(&mut self.digest);
        let expected = encode(self).map(|raw| crate::tools::digest(raw.as_bytes()));
        self.digest = actual;
        if expected? != self.digest || !valid_request_id(&self.id) || self.revision < 1 {
            return Err(io::Error::other("资源规则摘要或索引无效"));
        }
        Ok(())
    }
}

pub(crate) fn global() -> Claim {
    Claim {
        kind: "global".into(),
        authority: "*".into(),
        key: "*".into(),
        access: "write".into(),
        subtree: false,
    }
}

pub(crate) fn resolve(
    store: Option<&dyn SessionStore>,
    selection: &mut Option<Vec<RevisionRef>>,
) -> io::Result<Vec<Rule>> {
    let refs = selection.as_deref_mut().unwrap_or_default();
    if refs.is_empty() {
        *selection = None;
        return Ok(Vec::new());
    }
    let store =
        store.ok_or_else(|| reject(503, "resource-rules-unavailable", "资源规则服务不可用"))?;
    let rules = current(store, refs)?;
    for (reference, rule) in refs.iter_mut().zip(&rules) {
        reference.digest.clone_from(&rule.digest);
    }
    Ok(rules)
}

pub(crate) fn current(store: &dyn ReadView, refs: &[RevisionRef]) -> io::Result<Vec<Rule>> {
    if refs.len() > 128 {
        return Err(reject(400, "environment-limit", "资源规则不能超过 128 条"));
    }
    let mut ids = HashSet::new();
    refs.iter()
        .map(|reference| {
            if !valid_request_id(&reference.id)
                || reference.revision < 1
                || !ids.insert(&reference.id)
            {
                return Err(invalid("资源规则必须唯一且固定具体修订"));
            }
            let rule = read_rule(store, &reference.id, reference.revision)?;
            let latest = read_rule(store, &reference.id, 0)?;
            if !rule.enabled()
                || !latest.enabled()
                || (!reference.digest.is_empty() && reference.digest != rule.digest)
            {
                return Err(reject(
                    400,
                    "resource-rule-disabled",
                    "资源规则已停用或摘要不符",
                ));
            }
            Ok(rule)
        })
        .collect()
}

fn read_rule(store: &dyn ReadView, id: &str, revision: i64) -> io::Result<Rule> {
    let raw = store.resource_rule(id, revision)?;
    let mut rule: Rule = serde_json::from_str(raw.get())?;
    rule.verify()?;
    if rule.id != id || (revision != 0 && rule.revision != revision) {
        return Err(io::Error::other("资源规则的索引与文档不符"));
    }
    Ok(rule)
}

pub(crate) fn frozen(raw: &RawValue) -> io::Result<Vec<Rule>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Snapshot {
        environment: Environment,
        resource_rules: Option<Vec<Rule>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Environment {
        resource_rules: Option<Vec<RevisionRef>>,
    }
    let snapshot: Snapshot = serde_json::from_str(raw.get())?;
    let mut rules = snapshot.resource_rules.unwrap_or_default();
    let refs = snapshot.environment.resource_rules.unwrap_or_default();
    if refs.len() != rules.len() || refs.len() > 128 {
        return Err(io::Error::other("固定资源规则与环境引用数量不符"));
    }
    let mut ids = HashSet::new();
    for (reference, rule) in refs.into_iter().zip(&mut rules) {
        rule.verify()?;
        if !rule.enabled() || rule.reference() != reference || !ids.insert(reference.id) {
            return Err(io::Error::other("固定资源规则与环境引用不符"));
        }
    }
    Ok(rules)
}

pub(crate) fn claims(
    rules: &[Rule],
    capability: &RawValue,
    arguments: &str,
    mut base: Vec<Claim>,
    complete: bool,
) -> io::Result<(Vec<Claim>, Vec<RevisionRef>)> {
    if rules.is_empty() {
        return Ok((base, Vec::new()));
    }
    let capability: Selector = serde_json::from_value({
        let value: Value = serde_json::from_str(capability.get())?;
        let mut selector = serde_json::Map::new();
        for key in ["source", "ref", "originalName", "catalogDigest"] {
            if let Some(field) = value.get(key) {
                selector.insert(key.into(), field.clone());
            }
        }
        Value::Object(selector)
    })?;
    let Ok(args) = json::parse(arguments.as_bytes()) else {
        return Ok((vec![global()], Vec::new()));
    };
    let mut complete_rules = false;
    let mut refs = Vec::new();
    for rule in rules {
        let s = &rule.input.selector;
        if !rule.enabled()
            || s.source != capability.source
            || s.reference.id != capability.reference.id
            || s.reference.revision != capability.reference.revision
            || (!s.reference.digest.is_empty() && s.reference.digest != capability.reference.digest)
            || s.original_name != capability.original_name
            || s.catalog_digest != capability.catalog_digest
        {
            continue;
        }
        refs.push(rule.reference());
        complete_rules |= rule.input.complete;
        for mapping in &rule.input.mappings {
            let key = if let Some(literal) = &mapping.literal {
                Some(literal.clone())
            } else {
                match mapping
                    .pointer
                    .as_ref()
                    .and_then(|path| pointer(&args, path))
                {
                    Some(Json::String(value)) => Some(value.clone()),
                    Some(Json::Scalar(value)) => (value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'-')
                        && value != "-0")
                        .then(|| value.clone()),
                    _ => None,
                }
            };
            let Some(claim) = key.map(|key| mapping.claim(key)).filter(valid_claim) else {
                return Ok((vec![global()], refs));
            };
            base.push(claim);
        }
    }
    if (!complete && !complete_rules)
        || base
            .iter()
            .any(|claim| claim.kind == "global" || !valid_claim(claim))
    {
        return Ok((vec![global()], refs));
    }
    let mut distinct = BTreeMap::<_, Claim>::new();
    for claim in base {
        let key = (
            claim.kind.clone(),
            claim.authority.clone(),
            claim.key.clone(),
        );
        distinct
            .entry(key)
            .and_modify(|saved| {
                saved.subtree |= claim.subtree;
                if claim.access == "write" {
                    saved.access.clone_from(&claim.access);
                }
            })
            .or_insert(claim);
    }
    Ok((distinct.into_values().collect(), refs))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENTS: &str = include_str!("../../../compat/resource-rules.jsonl");

    #[test]
    fn round_trips_frozen_go_rule_documents() {
        for document in DOCUMENTS.lines() {
            let mut expected: Rule = serde_json::from_str(document).unwrap();
            expected.verify().unwrap();
            let actual = Rule::new(
                expected.input,
                expected.id,
                expected.revision,
                expected.created_at,
            )
            .unwrap();
            assert_eq!(actual.document().unwrap().get(), document);
        }
    }

    #[test]
    fn maps_escaped_pointers_and_falls_back_for_ambiguous_resource_keys() {
        let rule: Rule = serde_json::from_str(DOCUMENTS.lines().next().unwrap()).unwrap();
        let selector = RawValue::from_string(encode(&rule.input.selector).unwrap()).unwrap();
        let reference = rule.reference();
        let rules = [rule];
        let (resolved, refs) = claims(
            &rules,
            &selector,
            r#"{"a/b":{"~":[9007199254740993]}}"#,
            Vec::new(),
            false,
        )
        .unwrap();
        assert_eq!(refs.as_slice(), std::slice::from_ref(&reference));
        assert_eq!(resolved[0].key, "/fixture");
        assert!(resolved[0].subtree);
        assert_eq!(resolved[1].key, "9007199254740993");
        for arguments in [
            r#"{"a/b":{"~":[-0]}}"#,
            r#"{"a/b":{"~":[1.0]}}"#,
            r#"{"a/b":{"~":[1e0]}}"#,
            r#"{"a/b":{"~":[true]}}"#,
            r#"{"a/b":{"~":[]}}"#,
            r#"{"a/b":{"~":[" name "]}}"#,
        ] {
            let (resolved, refs) = claims(&rules, &selector, arguments, Vec::new(), false).unwrap();
            assert_eq!(
                refs.as_slice(),
                std::slice::from_ref(&reference),
                "{arguments}"
            );
            assert_eq!(resolved, [global()], "{arguments}");
        }
        let (resolved, refs) =
            claims(&rules, &selector, r#"{"id":1,"id":2}"#, Vec::new(), false).unwrap();
        assert_eq!(resolved, [global()]);
        assert!(refs.is_empty());
    }
}
