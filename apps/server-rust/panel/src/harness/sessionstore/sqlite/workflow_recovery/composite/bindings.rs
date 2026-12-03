use super::super::{
    definition::{Graph, Instance, Step},
    evaluation::{self, Data},
};
use crate::harness::schema;
use elysian_go_compat::{
    compact_json_for_go,
    json::{Json, parse, quote},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use std::collections::HashSet;

#[derive(PartialEq, Eq)]
pub(super) struct Child {
    pub(super) key: String,
    pub(super) input: String,
    pub(super) body: String,
    pub(super) entry: String,
    pub(super) steps: Vec<(String, String)>,
}

#[derive(PartialEq, Eq)]
pub(super) struct Failure {
    pub(super) code: &'static str,
    pub(super) message: &'static str,
    pub(super) consume_attempt: bool,
}

impl Failure {
    pub(super) fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            consume_attempt: true,
        }
    }

    pub(super) fn without_attempt(mut self) -> Self {
        self.consume_attempt = false;
        self
    }

    pub(super) fn binding() -> Self {
        Self::new("workflow-binding-invalid", "无法求值工作流固定绑定")
    }

    pub(super) fn incomplete() -> Self {
        Self::new("workflow-join-incomplete", "分支记录与固定模板不符").without_attempt()
    }

    pub(super) fn workspace_conflict() -> Self {
        let error = crate::harness::workspace::Error::conflict();
        Self::new(error.code, error.message)
    }

    fn definition() -> Self {
        Self::new("workflow-definition-invalid", "复合节点的固定定义无效")
    }
}

#[derive(Deserialize)]
struct Parallel {
    join: String,
    branches: Vec<Branch>,
}

#[derive(Deserialize)]
struct Branch {
    id: String,
    input: Box<RawValue>,
    body: Box<RawValue>,
}

#[derive(Deserialize)]
struct Foreach {
    items: Box<RawValue>,
    body: Box<RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reference {
    definition_id: String,
    definition_revision: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Definition {
    id: String,
    revision: i64,
    input_schema_json: String,
    entry: String,
    steps: Vec<Box<RawValue>>,
    output_schema_json: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    entry: String,
    steps: Vec<Box<RawValue>>,
    output_schema_json: String,
}

fn required<T: DeserializeOwned>(raw: Option<&RawValue>) -> Result<T, Failure> {
    serde_json::from_str(raw.ok_or_else(Failure::definition)?.get())
        .map_err(|_| Failure::definition())
}

pub(super) fn children(
    instance: &Instance,
    step: &Step,
    input: &str,
    expand: bool,
) -> Result<Vec<Child>, Failure> {
    match step.kind.as_str() {
        "parallel" => {
            let parallel: Parallel = required(step.parallel.as_deref())?;
            if parallel.join != "all" || !(1..=8).contains(&parallel.branches.len()) {
                return Err(Failure::definition());
            }
            let data = Data::new(input, Default::default()).map_err(|_| Failure::binding())?;
            let mut names = HashSet::new();
            let mut result = Vec::with_capacity(parallel.branches.len());
            for branch in parallel.branches {
                if !valid_step_id(&branch.id) || !names.insert(branch.id.clone()) {
                    return Err(Failure::definition());
                }
                let input = if expand {
                    data.binding(branch.input.get())
                        .map_err(|_| Failure::binding())?
                } else {
                    String::new()
                };
                result.push(Child::new(branch.id, input, branch.body.get())?);
            }
            Ok(result)
        }
        "foreach" => {
            let each: Foreach = required(step.foreach.as_deref())?;
            let raw = Data::new(input, Default::default())
                .and_then(|data| data.binding(each.items.get()))
                .map_err(|_| Failure::binding())?;
            let Ok(Json::Array(items)) = parse(raw.as_bytes()) else {
                return Err(foreach_limit());
            };
            if items.len() > 32 {
                return Err(foreach_limit());
            }
            items
                .into_iter()
                .enumerate()
                .map(|(i, item)| Child::new(i.to_string(), item.encode(), each.body.get()))
                .collect()
        }
        "subworkflow" => {
            let reference: Reference = required(step.subworkflow.as_deref())?;
            let mut definition = None;
            for item in &instance.definitions {
                // Deserialize the raw body directly to retain each step's number spelling.
                let entry: Definition = required(Some(item))?;
                if entry.id == reference.definition_id
                    && entry.revision == reference.definition_revision
                    && definition.replace(entry).is_some()
                {
                    return Err(Failure::definition());
                }
            }
            let definition = definition.ok_or_else(|| {
                Failure::new("workflow-closure-missing", "固定模板闭包中缺少子流程修订")
            })?;
            if expand {
                validate_json(&definition.input_schema_json, input)?;
            }
            let body = serde_json::to_string(&Body {
                entry: definition.entry,
                steps: definition.steps,
                output_schema_json: definition.output_schema_json,
            })
            .map_err(|_| Failure::definition())?;
            Ok(vec![Child::new("subworkflow".into(), input.into(), &body)?])
        }
        _ => Err(Failure::new("workflow-kind", "不是复合工作流步骤")),
    }
}

impl Child {
    fn new(key: String, input: String, body: &str) -> Result<Self, Failure> {
        let graph: Graph = serde_json::from_str(body).map_err(|_| Failure::definition())?;
        if !(1..=32).contains(&graph.steps.len()) {
            return Err(Failure::definition());
        }
        let mut ids = HashSet::new();
        let mut steps = Vec::with_capacity(graph.steps.len());
        for raw in graph.steps {
            let step: Step = required(Some(&raw))?;
            if !valid_step_id(&step.id) || !ids.insert(step.id.clone()) {
                return Err(Failure::definition());
            }
            steps.push((step.id, step.kind));
        }
        if !ids.contains(&graph.entry) {
            return Err(Failure::definition());
        }
        Ok(Self {
            key,
            input,
            body: compact_json_for_go(body),
            entry: graph.entry,
            steps,
        })
    }
}

fn valid_step_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn foreach_limit() -> Failure {
    Failure::new(
        "workflow-foreach-limit",
        "foreach items 必须为不超过 32 项的数组",
    )
}

pub(super) fn validate_json(schema_json: &str, value: &str) -> Result<(), Failure> {
    let schema = RawValue::from_string(schema_json.into())
        .ok()
        .filter(|raw| schema::supported(raw))
        .ok_or_else(|| {
            Failure::new(
                "workflow-schema-invalid",
                "工作流 JSON Schema 无效或包含不支持的约束",
            )
        })?;
    if value.len() > evaluation::MAX_JSON {
        return Err(Failure::new(
            "workflow-json-limit",
            "工作流 JSON 值超过 256 KiB 上限",
        ));
    }
    let raw = RawValue::from_string(value.into())
        .map_err(|_| Failure::new("workflow-json-invalid", "工作流 JSON 值无效或包含重复字段"))?;
    parse(value.as_bytes())
        .map_err(|_| Failure::new("workflow-json-invalid", "工作流 JSON 值无效或包含重复字段"))?;
    schema::check(&schema, &raw).map_err(|_| {
        Failure::new(
            "workflow-schema-mismatch",
            "工作流输入或输出不符合固定的 JSON Schema",
        )
    })
}

pub(super) fn joined_output(
    kind: &str,
    mut outputs: Vec<(&str, String)>,
) -> Result<String, Failure> {
    for (_, raw) in &mut outputs {
        RawValue::from_string(std::mem::take(raw))
            .map(|value| *raw = compact_json_for_go(value.get()))
            .map_err(|_| Failure::new("workflow-json-invalid", "分支输出不是有效的 JSON"))?;
    }
    Ok(match kind {
        "parallel" => {
            outputs.sort_unstable_by_key(|(key, _)| *key);
            let fields: Vec<_> = outputs
                .into_iter()
                .map(|(key, raw)| format!("{}:{raw}", quote(key)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        "foreach" => {
            let values: Vec<_> = outputs.into_iter().map(|(_, raw)| raw).collect();
            format!("[{}]", values.join(","))
        }
        "subworkflow" if outputs.len() == 1 => outputs.swap_remove(0).1,
        _ => return Err(Failure::incomplete()),
    })
}
