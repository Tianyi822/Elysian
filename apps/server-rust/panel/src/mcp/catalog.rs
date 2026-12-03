use super::{Error, Result, VERSION, clean, protocol};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

pub(super) const MAX_BYTES: usize = 4 << 20;
pub(super) const MAX_ENTRIES: usize = 512;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) struct Capabilities {
    pub(super) tools: bool,
    pub(super) resources: bool,
    pub(super) prompts: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Catalog {
    pub(super) protocol_version: String,
    pub(super) capabilities: Capabilities,
    tools: Option<Vec<Tool>>,
    resources: Option<Vec<Resource>>,
    prompts: Option<Vec<Prompt>>,
    pub(super) digest: String,
    pub(super) fetched_at: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Tool {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) description: String,
    pub(crate) input_schema: Box<RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) output_schema: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    annotations: Option<Box<RawValue>>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Resource {
    uri: String,
    name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mime_type: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Prompt {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    arguments: Vec<PromptArgument>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PromptArgument {
    name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(default, skip_serializing_if = "absent")]
    required: bool,
}

fn absent(value: &bool) -> bool {
    !value
}

impl Catalog {
    pub(crate) fn has_resource(&self, uri: &str) -> bool {
        self.resources
            .iter()
            .flatten()
            .any(|resource| resource.uri == uri)
    }

    pub(crate) fn prompts(&self) -> &[Prompt] {
        self.prompts.as_deref().unwrap_or_default()
    }

    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn tools(&self) -> &[Tool] {
        self.tools.as_deref().unwrap_or_default()
    }

    pub(super) fn new(capabilities: Capabilities) -> Result<Self> {
        Ok(Self {
            protocol_version: VERSION.into(),
            capabilities,
            tools: Some(vec![]),
            resources: Some(vec![]),
            prompts: Some(vec![]),
            digest: String::new(),
            fetched_at: crate::harness::state::stamp().map_err(|_| protocol())?,
        })
    }

    pub(super) fn append(&mut self, field: &str, rows: Value) -> Result<()> {
        let entries = rows.as_array().ok_or_else(protocol)?.len();
        if self.len() + entries > MAX_ENTRIES {
            return Err(protocol());
        }
        fn append<T: serde::de::DeserializeOwned>(
            all: &mut Option<Vec<T>>,
            rows: Value,
        ) -> Result<()> {
            let mut decoded: Vec<T> = serde_json::from_value(rows).map_err(|_| protocol())?;
            all.get_or_insert_with(Vec::new).append(&mut decoded);
            Ok(())
        }
        match field {
            "tools" => append(&mut self.tools, rows),
            "resources" => append(&mut self.resources, rows),
            "prompts" => append(&mut self.prompts, rows),
            _ => unreachable!("catalog field"),
        }
    }

    fn len(&self) -> usize {
        self.tools.as_ref().map_or(0, Vec::len)
            + self.resources.as_ref().map_or(0, Vec::len)
            + self.prompts.as_ref().map_or(0, Vec::len)
    }

    pub(super) fn normalized(mut self) -> Result<Self> {
        if self.protocol_version != VERSION || self.len() > MAX_ENTRIES {
            return Err(protocol());
        }
        if let Some(tools) = &mut self.tools {
            validate_rows(
                tools,
                self.capabilities.tools,
                |row| &row.name,
                256,
                |row| &row.description,
            )?;
            for tool in tools {
                schema(&mut tool.input_schema)?;
                if let Some(raw) = &mut tool.output_schema {
                    schema(raw)?;
                }
                if let Some(raw) = &mut tool.annotations {
                    canonical_object(raw)?;
                }
            }
        }
        if let Some(resources) = &mut self.resources {
            validate_rows(
                resources,
                self.capabilities.resources,
                |row| &row.uri,
                4096,
                |row| &row.description,
            )?;
            if resources.iter().any(|row| !clean(&row.name, 256)) {
                return Err(protocol());
            }
        }
        if let Some(prompts) = &mut self.prompts {
            validate_rows(
                prompts,
                self.capabilities.prompts,
                |row| &row.name,
                256,
                |row| &row.description,
            )?;
            for prompt in prompts {
                let mut seen = HashSet::new();
                if prompt.arguments.len() > 128
                    || prompt.arguments.iter().any(|row| {
                        !clean(&row.name, 256)
                            || row.description.len() > 32768
                            || !seen.insert(&row.name)
                    })
                {
                    return Err(protocol());
                }
            }
        }
        let mut digest_input = self.clone();
        digest_input.digest.clear();
        digest_input.fetched_at = "0001-01-01T00:00:00Z".into();
        let bytes = serde_json::to_vec(&digest_input).map_err(|_| protocol())?;
        if bytes.len() > MAX_BYTES {
            return Err(protocol());
        }
        let digest_input = elysian_go_compat::json::parse(&bytes)
            .map_err(|_| protocol())?
            .encode();
        self.digest = format!("{:x}", Sha256::digest(digest_input.as_bytes()));
        Ok(self)
    }

    pub(crate) fn public(&self, id: &str) -> impl Serialize + '_ {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Public<'a> {
            #[serde(flatten)]
            catalog: &'a Catalog,
            model_aliases: BTreeMap<&'a str, String>,
            resource_aliases: BTreeMap<&'a str, String>,
            prompt_aliases: BTreeMap<&'a str, String>,
        }
        Public {
            catalog: self,
            model_aliases: self
                .tools
                .iter()
                .flatten()
                .map(|row| (row.name.as_str(), alias("mcp", id, &row.name)))
                .collect(),
            resource_aliases: self
                .resources
                .iter()
                .flatten()
                .map(|row| (row.uri.as_str(), alias("resource", id, &row.uri)))
                .collect(),
            prompt_aliases: self
                .prompts
                .iter()
                .flatten()
                .map(|row| (row.name.as_str(), alias("prompt", id, &row.name)))
                .collect(),
        }
    }
}

impl Prompt {
    pub(crate) fn parameters(&self) -> Box<RawValue> {
        let properties: BTreeMap<_, _> = self
            .arguments
            .iter()
            .map(|arg| (&arg.name, serde_json::json!({"type":"string"})))
            .collect();
        let required: Vec<_> = self
            .arguments
            .iter()
            .filter(|arg| arg.required)
            .map(|arg| &arg.name)
            .collect();
        serde_json::value::to_raw_value(&serde_json::json!({
            "type":"object","additionalProperties":false,"properties":properties,"required":required,
        })).expect("MCP prompt parameter schema")
    }
}

pub(crate) fn alias(prefix: &str, id: &str, key: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{id}\0{key}").as_bytes()));
    format!("{prefix}_{}", &digest[..24])
}

fn validate_rows<T>(
    rows: &mut [T],
    enabled: bool,
    key: impl Fn(&T) -> &str,
    limit: usize,
    desc: impl Fn(&T) -> &str,
) -> Result<()> {
    let mut seen = HashSet::new();
    if (!enabled && !rows.is_empty())
        || rows
            .iter()
            .any(|row| !clean(key(row), limit) || desc(row).len() > 32768 || !seen.insert(key(row)))
    {
        return Err(protocol());
    }
    rows.sort_by(|left, right| key(left).cmp(key(right)));
    Ok(())
}

fn canonical_object(raw: &mut Box<RawValue>) -> Result<()> {
    let parsed = elysian_go_compat::json::parse(raw.get().as_bytes()).map_err(|_| protocol())?;
    if !matches!(parsed, elysian_go_compat::json::Json::Object(_)) {
        return Err(protocol());
    }
    *raw = RawValue::from_string(parsed.encode()).map_err(|_| protocol())?;
    Ok(())
}

fn schema(raw: &mut Box<RawValue>) -> Result<()> {
    let invalid = || {
        Error::new(
            400,
            "mcp-schema-invalid",
            "MCP JSON Schema 无效、包含外部引用或不支持的约束",
        )
    };
    canonical_object(raw).map_err(|_| invalid())?;
    let value: Value = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
    if value["type"] != "object" || !crate::harness::schema::supported(raw) {
        return Err(invalid());
    }
    Ok(())
}
