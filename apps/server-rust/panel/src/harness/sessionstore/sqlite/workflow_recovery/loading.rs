use super::{
    definition::{Instance, Step},
    invalid,
};
use crate::harness::{
    chat_context::{catalog::Snapshot, output_limit},
    dispatch::snapshot_digest,
    model::Profile,
};
use elysian_go_compat::{
    compact_json_for_go,
    json::{quote, raw_members},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Budget {
    estimator: &'static str,
    skill_index_tokens: i64,
    tool_definition_tokens: i64,
    skill_body_tokens: i64,
}

pub(super) fn for_step(
    instance: &Instance,
    step: &Step,
    limit: i64,
) -> io::Result<Option<Box<RawValue>>> {
    let catalog: Snapshot = serde_json::from_str(instance.snapshot.get())?;
    if catalog.tool_loading != "on-demand/v2" {
        return Ok(Some(instance.snapshot.clone()));
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Selection {
        #[serde(default)]
        reasoning_level: String,
    }
    let selection = step
        .selection
        .as_ref()
        .map(|raw| serde_json::from_str::<Selection>(raw.get()))
        .transpose()?;
    let model = instance
        .model
        .as_deref()
        .ok_or_else(|| invalid("工作流缺少固定模型"))?;
    let model: Profile = serde_json::from_str(model.get())?;
    let level = selection
        .as_ref()
        .map_or("", |s| s.reasoning_level.as_str());
    let input = model
        .context_tokens
        .saturating_sub(output_limit(&model, level, limit))
        .max(0);
    let budget = Budget {
        estimator: "local-text/v1",
        skill_index_tokens: (input / 16).min(2048),
        tool_definition_tokens: (input / 8).min(8192),
        skill_body_tokens: (input / 4).min(16384),
    };
    let Ok(eager) = catalog.workflow_eager(budget.tool_definition_tokens) else {
        return Ok(None);
    };
    let budget = serde_json::to_string(&budget)?;
    let eager = eager
        .map(|items| serde_json::to_string(&items))
        .transpose()?;
    let mut fields = Vec::new();
    let mut inserted = false;
    // Go puts these optional fields between the acceptance metadata and permission fields.
    for (name, raw) in
        raw_members(instance.snapshot.get().as_bytes()).map_err(|err| invalid(&err))?
    {
        match name.as_str() {
            "loadingBudget" | "eagerTools" => continue,
            "digest" => continue,
            "permissionMode" | "policyVersion" | "toolLoading" | "environment" if !inserted => {
                fields.push(format!("\"loadingBudget\":{budget}"));
                if let Some(eager) = &eager {
                    fields.push(format!("\"eagerTools\":{eager}"));
                }
                inserted = true;
            }
            _ => {}
        }
        fields.push(format!("{}:{}", quote(&name), raw.get()));
    }
    fields.push("\"digest\":\"\"".into());
    let raw = RawValue::from_string(format!("{{{}}}", fields.join(",")))?;
    if compact_json_for_go(raw.get()).len() > (4 << 20) {
        return Ok(None);
    }
    let digest = snapshot_digest(&raw).map_err(|err| invalid(&err))?;
    let tail = fields.last_mut().expect("digest field was appended");
    *tail = format!("\"digest\":\"{digest}\"");
    Ok(Some(RawValue::from_string(compact_json_for_go(&format!(
        "{{{}}}",
        fields.join(",")
    )))?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn step_loading_reproduces_frozen_go_digest_and_eager_scope() {
        // Go baseline 99bf036d, using configureLoadingBudget and prepareWorkflowRunLoading.
        let snapshot = r#"{"loadingBudget":{"estimator":"local-text/v1","skillIndexTokens":279,"toolDefinitionTokens":558,"skillBodyTokens":1116},"eagerTools":["task_bash_command"],"permissionMode":"ask","policyVersion":"permission-modes/v2","toolLoading":"on-demand/v2","environment":{"sessionId":"s","revision":1,"skills":null,"servers":null,"tools":null,"resources":null,"executionProfiles":null,"grants":null,"trustedReadOnly":null},"tools":[{"name":"tool_search","description":"检索 \u003cx\u003e \u0026 y","parameters":{"type":"object"},"source":"tool-discovery","ref":{"id":"","revision":0},"readOnly":true},{"name":"task_bash_command","description":"","parameters":{"type":"object"},"source":"bash","ref":{"id":"","revision":0},"readOnly":false},{"name":"mcp_example","description":"","parameters":{"type":"object"},"source":"mcp-tool","ref":{"id":"","revision":0},"readOnly":false}],"digest":"5673c2641b2d4c83952a19e493bffe61f8417fb322d451892d90d2b297af83cd"}"#;
        let mut instance: Instance = serde_json::from_str(&format!(
            r#"{{"definitionId":"d","definitionRevision":1,"inputJson":"{{}}","snapshot":{snapshot},"model":{{"provider":"deepseek","contextTokens":70000,"outputTokens":65536}}}}"#
        )).unwrap();
        let mut step: Step = serde_json::from_value(json!({
            "id":"s","kind":"approval","input":{"object":{}},"outputSchemaJson":"true"
        }))
        .unwrap();
        assert_eq!(
            for_step(&instance, &step, 0).unwrap().unwrap().get(),
            snapshot
        );
        step.selection =
            Some(RawValue::from_string(r#"{"reasoningLevel":"none"}"#.into()).unwrap());
        let output = for_step(&instance, &step, 0).unwrap().unwrap();
        let output: Value = serde_json::from_str(output.get()).unwrap();
        assert_eq!(
            output["digest"],
            "8cbd3b6b56954aca811fbb7f6c3737f0a9d7375a719a972f851b56b002c01344"
        );
        assert_eq!(output["loadingBudget"]["toolDefinitionTokens"], 7726);
        assert_eq!(output["eagerTools"], json!(["task_bash_command"]));
        instance.model = Some(
            RawValue::from_string(
                r#"{"provider":"deepseek","contextTokens":8192,"outputTokens":65536}"#.into(),
            )
            .unwrap(),
        );
        assert!(for_step(&instance, &step, 0).unwrap().is_none());
    }
}
