mod yaml;

use super::{Error, Result, files, normalize_relative, validate_slug};
use crate::{docker, task_records::hex_id};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};
use yaml::Document;

const DOCKERFILE: &str = "Dockerfile";
const OUTSIDE: &str = "构建上下文必须是工作区内的相对路径";
const CONTEXT_LIMIT: &str = "构建上下文超过上限（≤512 个文件、128 MiB），任务将在打包阶段失败";
static BUILD_ARG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^ARG\s+([A-Za-z_][A-Za-z0-9_]*)(?:\s*=\s*(\S+))?").unwrap());
static BUILD_VAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}|\$([A-Za-z_][A-Za-z0-9_]*)").unwrap()
});

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildInput {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) expected_digest: String,
    mode: Mode,
    #[serde(default)]
    pub(super) request_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    dockerfile: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    context: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    compose: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    services: Vec<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Dockerfile,
    Compose,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

impl BuildInput {
    pub(crate) fn decode(value: Value, submit: bool) -> Result<Self> {
        let bad_fields = || invalid("构建请求字段无效");
        let fields = value.as_object().ok_or_else(bad_fields)?;
        let mut input = Self {
            mode: Mode::Dockerfile,
            target: String::new(),
            dockerfile: String::new(),
            context: String::new(),
            compose: String::new(),
            expected_digest: String::new(),
            request_id: String::new(),
            services: Vec::new(),
        };
        let mut mode = String::new();
        for (key, value) in fields {
            let field = match key.to_ascii_lowercase().as_str() {
                "mode" => &mut mode,
                "target" => &mut input.target,
                "dockerfile" => &mut input.dockerfile,
                "context" => &mut input.context,
                "compose" => &mut input.compose,
                "requestid" => &mut input.request_id,
                "expecteddigest" => &mut input.expected_digest,
                "services" => {
                    if value.is_null() {
                        input.services.clear();
                    } else if let Some(services) = value.as_array()
                        && services
                            .iter()
                            .all(|value| value.is_string() || value.is_null())
                    {
                        input.services = services
                            .iter()
                            .map(|service| service.as_str().unwrap_or_default().to_owned())
                            .collect();
                    } else {
                        return Err(bad_fields());
                    }
                    continue;
                }
                _ => return Err(bad_fields()),
            };
            if let Some(value) = value.as_str() {
                field.clear();
                field.push_str(value);
            } else if !value.is_null() {
                return Err(bad_fields());
            }
        }
        if (!submit && !input.request_id.is_empty())
            || (!input.expected_digest.is_empty() && !hex_id(&input.expected_digest))
        {
            return Err(bad_fields());
        }
        input.mode = match mode.as_str() {
            "dockerfile" if input.compose.is_empty() && input.services.is_empty() => {
                Mode::Dockerfile
            }
            "compose"
                if input.target.is_empty()
                    && input.dockerfile.is_empty()
                    && input.context.is_empty() =>
            {
                Mode::Compose
            }
            _ => return Err(bad_fields()),
        };
        Ok(input)
    }

    pub(super) fn mode(&self) -> &'static str {
        match self.mode {
            Mode::Dockerfile => "dockerfile",
            Mode::Compose => "compose",
        }
    }

    pub(super) async fn plan(
        mut self,
        workspace: PathBuf,
        slug: String,
    ) -> Result<(Self, Vec<BuildTarget>)> {
        let (input, rows) = tokio::task::spawn_blocking(move || {
            let rows = match self.mode {
                Mode::Dockerfile => {
                    let row = prepare_dockerfile(&workspace, &slug, &self)?;
                    self.target.clone_from(&row.preview.target);
                    self.dockerfile.clone_from(&row.preview.dockerfile);
                    self.context.clone_from(&row.preview.context);
                    vec![row]
                }
                Mode::Compose => {
                    let rows = prepare_compose(&workspace, &slug, &self.compose, &self.services)?;
                    self.services = rows
                        .iter()
                        .filter(|row| row.selected)
                        .map(|row| row.preview.service.clone())
                        .collect();
                    rows
                }
            };
            Ok::<_, Error>((self, rows))
        })
        .await
        .map_err(io::Error::other)??;
        for row in &rows {
            check_registries(&row.registries).await?;
        }
        Ok((
            input,
            rows.into_iter()
                .filter(|row| row.selected)
                .map(|row| BuildTarget {
                    target: row.preview.target,
                    repository: row.preview.image_repository,
                    dockerfile: row.preview.dockerfile,
                    context: row.preview.context,
                    args: row.args,
                    stage: row.stage,
                })
                .collect(),
        ))
    }

    pub(crate) async fn inspect(
        self,
        slug: String,
        workspace: PathBuf,
        docker: &docker::Service,
    ) -> Result<Value> {
        let (mode, slug, compose, mut rows) = tokio::task::spawn_blocking(move || {
            let rows = match self.mode {
                Mode::Dockerfile => vec![prepare_dockerfile(&workspace, &slug, &self)?],
                Mode::Compose => prepare_compose(&workspace, &slug, &self.compose, &[])?,
            };
            Ok::<_, Error>((self.mode, slug, self.compose, rows))
        })
        .await
        .map_err(io::Error::other)??;

        for row in &rows {
            check_registries(&row.registries).await?;
        }
        for row in &mut rows {
            if row.preview.has_build {
                if row.preview.context_files > 512 || row.preview.context_bytes > 128 << 20 {
                    row.preview.warnings.push(CONTEXT_LIMIT.into());
                }
                let repository = &row.preview.image_repository;
                row.preview.repository_occupied =
                    docker.build_repository_occupied(repository).await?;
                if row.preview.repository_occupied {
                    row.preview.warnings.push(format!(
                        "镜像 {repository} 已被非面板构建的镜像占用，构建将被拒绝"
                    ));
                }
            }
        }
        match mode {
            Mode::Compose => Ok(json!({
                "mode": "compose",
                "slug": slug,
                "compose": compose,
                "services": rows.into_iter().map(|row| row.preview).collect::<Vec<_>>(),
                "warnings": [],
            })),
            Mode::Dockerfile => {
                let row = rows
                    .pop()
                    .expect("Dockerfile preview contains one row")
                    .preview;
                Ok(json!({
                    "mode": "dockerfile", "slug": slug, "target": row.target, "dockerfile": row.dockerfile,
                    "context": row.context, "imageRepository": row.image_repository, "contextFiles": row.context_files,
                    "contextBytes": row.context_bytes, "repositoryOccupied": row.repository_occupied, "warnings": row.warnings,
                }))
            }
        }
    }
}

#[derive(Default)]
struct Prepared {
    preview: Preview,
    registries: Vec<String>,
    selected: bool,
    args: BTreeMap<String, String>,
    stage: String,
}

pub(super) struct BuildTarget {
    pub(super) target: String,
    pub(super) repository: String,
    pub(super) dockerfile: String,
    pub(super) context: String,
    pub(super) args: BTreeMap<String, String>,
    pub(super) stage: String,
}

impl BuildTarget {
    pub(super) async fn validate_snapshot(&self, content: &str) -> Result<()> {
        let mut registries = Vec::new();
        inspect_from(
            content,
            self.args
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect(),
            &mut Vec::new(),
            &mut registries,
        );
        check_registries(&registries).await
    }
}

async fn check_registries(hosts: &[String]) -> Result<()> {
    for host in hosts {
        docker::Service::check_build_registry(host).await?;
    }
    Ok(())
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Preview {
    service: String,
    has_build: bool,
    target: String,
    dockerfile: String,
    context: String,
    image_repository: String,
    context_files: usize,
    context_bytes: u64,
    image_name_in_compose: String,
    repository_occupied: bool,
    warnings: Vec<String>,
}

fn prepare_dockerfile(workspace: &Path, slug: &str, input: &BuildInput) -> Result<Prepared> {
    let target = default(&input.target, "app");
    validate_slug(target).map_err(|_| {
        invalid("镜像目标名只能由小写字母、数字、下划线和连字符组成，且以字母或数字开头")
    })?;
    let requested = input.context.trim();
    let context = match requested {
        "" | "." | "./" => ".",
        path => normalize_relative(path.strip_prefix("./").unwrap_or(path))?,
    };
    let dockerfile = normalize_relative(default(&input.dockerfile, DOCKERFILE))?;
    let mut row = Prepared::default();
    prepare(
        &mut row,
        workspace,
        slug,
        target,
        context,
        dockerfile,
        BTreeMap::new(),
    )?;
    row.selected = true;
    Ok(row)
}

fn prepare_compose(
    workspace: &Path,
    slug: &str,
    path: &str,
    selection: &[String],
) -> Result<Vec<Prepared>> {
    let path = normalize_relative(path)?;
    let content = files::read_content(workspace, path)?;
    let document = Document::parse(&content.content)?;
    let services = if let Some(root) = document.root {
        document
            .mapping(root)
            .ok_or_else(|| invalid("compose 文件解析失败：根节点必须是映射"))?;
        document
            .get(root, "services")
            .map(|node| {
                document
                    .mapping(node)
                    .ok_or_else(|| invalid("compose 文件解析失败：services 必须是映射"))
            })
            .transpose()?
            .unwrap_or_default()
    } else {
        &[]
    };
    let mut selected = HashSet::new();
    for name in selection {
        if !selected.insert(name.as_str()) {
            return Err(invalid(format!("服务 {name} 重复提交")));
        }
    }
    let by_name: BTreeMap<_, _> = services
        .iter()
        .map(|&(name, node)| (document.key(name), node))
        .collect();
    for name in selection {
        if !by_name.contains_key(name.as_str()) {
            return Err(invalid(format!("服务不存在：{name}")));
        }
    }
    for name in selection {
        if document
            .get(by_name[name.as_str()], "build")
            .is_none_or(|node| document.is_null(node))
        {
            return Err(invalid(format!("服务没有 build 配置：{name}")));
        }
    }
    let mut rows = Vec::new();
    let mut targets = HashSet::new();
    for &(name, node) in services {
        let service = document.key(name);
        let mut row = Prepared {
            preview: Preview {
                service: service.into(),
                image_name_in_compose: document
                    .get(node, "image")
                    .and_then(|image| document.scalar(image))
                    .unwrap_or_default()
                    .into(),
                ..Preview::default()
            },
            ..Prepared::default()
        };
        if let Some(build) = document
            .get(node, "build")
            .filter(|build| !document.is_null(*build))
        {
            let spec = BuildSpec::parse(&document, build, service, &mut row.preview.warnings)?;
            for (name, value) in [("context", spec.context), ("dockerfile", spec.dockerfile)] {
                check_variables(service, name, value)?;
            }
            for (key, value) in &spec.args {
                check_variables(service, "args", key)?;
                check_variables(service, "args", value)?;
            }
            let target: String = service
                .chars()
                .flat_map(char::to_lowercase)
                .map(|c| {
                    if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-') {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let invalid_target = || {
                invalid(format!(
                    "服务 {service} 无法转换为合法镜像目标名，请改名后重试"
                ))
            };
            validate_slug(&target).map_err(|_| invalid_target())?;
            let requested = spec.context.trim().trim_matches(['\'', '"']).trim();
            if requested.is_empty() {
                return Err(invalid(format!("服务 {service} 的 build 缺少 context")));
            }
            if requested.starts_with('/') || requested == ".." || requested.starts_with("../") {
                return Err(invalid(OUTSIDE));
            }
            let compose_dir = Path::new(path).parent().expect("relative file has parent");
            let context = join_relative(compose_dir, requested)?;
            let dockerfile = default(
                spec.dockerfile
                    .strip_prefix("./")
                    .unwrap_or(spec.dockerfile),
                DOCKERFILE,
            );
            let dockerfile = join_relative(&context, dockerfile.trim_start_matches('/'))?;
            let context = context.to_str().ok_or_else(|| invalid(OUTSIDE))?;
            let dockerfile =
                normalize_relative(dockerfile.to_str().ok_or_else(|| invalid(OUTSIDE))?)?;
            row.stage = spec.stage.into();
            prepare(
                &mut row,
                workspace,
                slug,
                &target,
                default(context, "."),
                dockerfile,
                spec.args,
            )?;
            row.selected = selection.is_empty() || selected.contains(service);
            if row.selected && !targets.insert(target) {
                return Err(invalid_target());
            }
        }
        rows.push(row);
    }
    if !selection.is_empty() && rows.iter().filter(|row| row.selected).count() != selection.len() {
        return Err(invalid("服务没有 build 配置"));
    }
    Ok(rows)
}

#[derive(Default)]
struct BuildSpec<'a> {
    context: &'a str,
    dockerfile: &'a str,
    args: BTreeMap<&'a str, &'a str>,
    stage: &'a str,
}

impl<'a> BuildSpec<'a> {
    fn parse(
        document: &'a Document,
        node: usize,
        service: &str,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        if let Some(context) = document.scalar(node) {
            return Ok(Self {
                context,
                ..Self::default()
            });
        }
        let fields = document.mapping(node).ok_or_else(|| {
            invalid(format!(
                "compose 文件解析失败：服务 {service} 的 build 段必须是字符串或映射"
            ))
        })?;
        let mut spec = Self::default();
        for &(key, value) in fields {
            let key = document.key(key);
            let scalar = || {
                document.scalar(value).ok_or_else(|| {
                    invalid(format!(
                        "compose 文件解析失败：服务 {service} 的 build.{key} 必须是字符串"
                    ))
                })
            };
            match key {
                "context" => spec.context = scalar()?,
                "dockerfile" => spec.dockerfile = scalar()?,
                "target" => spec.stage = scalar()?,
                "args" => {
                    let fields = document.mapping(value).ok_or_else(|| {
                        invalid(format!(
                            "compose 文件解析失败：服务 {service} 的 build.args 必须是映射"
                        ))
                    })?;
                    spec.args = fields
                        .iter()
                        .map(|&(key, value)| {
                            let value = document.scalar(value).ok_or_else(|| invalid(format!(
                            "compose 文件解析失败：服务 {service} 的 build.args 值必须是标量"
                        )))?;
                            Ok((document.key(key), value))
                        })
                        .collect::<Result<_>>()?;
                }
                "tags" | "cache_from" | "cache_to" | "labels" | "pull" | "no_cache"
                | "platforms" | "shm_size" | "network" => warnings.push(format!(
                    "服务 {service} 的 build.{key} 面板暂不处理，已忽略"
                )),
                _ => {
                    return Err(invalid(format!(
                        "服务 {service} 的 build 含不支持的字段：{key}（仅支持 context、dockerfile、args、target）"
                    )));
                }
            }
        }
        Ok(spec)
    }
}

fn prepare(
    row: &mut Prepared,
    workspace: &Path,
    slug: &str,
    target: &str,
    context: &str,
    dockerfile: &str,
    args: BTreeMap<&str, &str>,
) -> Result<()> {
    let directory = workspace.join(context);
    match fs::metadata(&directory) {
        Ok(info) if info.is_dir() => {}
        Err(cause) if cause.kind() != io::ErrorKind::NotFound => return Err(cause.into()),
        _ => return Err(invalid(format!("构建上下文目录不存在：{context}"))),
    }
    if !fs::canonicalize(&directory)?.starts_with(fs::canonicalize(workspace)?) {
        return Err(invalid(OUTSIDE));
    }
    if context != "." && !Path::new(dockerfile).starts_with(context) {
        return Err(invalid("Dockerfile 必须位于构建上下文目录内"));
    }
    let content = files::read_content(workspace, dockerfile)?;
    inspect_from(
        &content.content,
        args.clone(),
        &mut row.preview.warnings,
        &mut row.registries,
    );
    row.args = args
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    files::visit_regular(&directory, |_, info| {
        row.preview.context_files += 1;
        row.preview.context_bytes = row.preview.context_bytes.saturating_add(info.len());
        Ok(())
    })?;
    row.preview.has_build = true;
    row.preview.target = target.into();
    row.preview.dockerfile = dockerfile.into();
    row.preview.context = context.into();
    row.preview.image_repository = format!("elysian/{slug}/{target}");
    Ok(())
}

fn inspect_from(
    content: &str,
    args: BTreeMap<&str, &str>,
    warnings: &mut Vec<String>,
    registries: &mut Vec<String>,
) {
    let mut variables: BTreeMap<&str, &str> = content
        .lines()
        .filter_map(|line| {
            let matched = BUILD_ARG.captures(line.trim())?;
            Some((matched.get(1)?.as_str(), matched.get(2)?.as_str()))
        })
        .collect();
    variables.extend(args);
    for (index, line) in content.lines().enumerate() {
        let mut fields = line.split_whitespace();
        if !fields
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("from"))
        {
            continue;
        }
        let Some(image) = fields.find(|field| !field.starts_with("--")) else {
            continue;
        };
        let mut image = image.to_owned();
        for _ in 0..8 {
            let Some(expanded) = expand_once(&image, &variables) else {
                break;
            };
            if expanded == image {
                break;
            }
            image = expanded;
        }
        if image.contains('$') {
            warnings.push(format!(
                "第 {} 行 FROM 含未解析变量，面板未校验其镜像源",
                index + 1
            ));
            continue;
        }
        if let Some((host, _)) = image.split_once('/')
            && (host == "localhost" || host.contains(['.', ':']))
            && !matches!(
                host.to_ascii_lowercase().as_str(),
                "docker.io" | "registry-1.docker.io" | "index.docker.io"
            )
        {
            registries.push(host.into());
        }
    }
}

fn expand_once(image: &str, variables: &BTreeMap<&str, &str>) -> Option<String> {
    let mut expanded = String::with_capacity(image.len());
    let mut cursor = 0;
    let limit = files::MAX_TEXT_BYTES as usize;
    for capture in BUILD_VAR.captures_iter(image) {
        let matched = capture.get(0)?;
        let variable = capture.get(1).or_else(|| capture.get(2))?.as_str();
        let literal = &image[cursor..matched.start()];
        let value = variables.get(variable).copied().unwrap_or(matched.as_str());
        if expanded.len() + literal.len() + value.len() > limit {
            return None;
        }
        expanded.push_str(literal);
        expanded.push_str(value);
        cursor = matched.end();
    }
    if expanded.len() + image.len() - cursor > limit {
        return None;
    }
    expanded.push_str(&image[cursor..]);
    Some(expanded)
}

fn check_variables(service: &str, key: &str, value: &str) -> Result<()> {
    if value.contains('$') {
        return Err(invalid(format!(
            "服务 {service} 的 build.{key} 包含变量替换，请写定值后再构建"
        )));
    }
    Ok(())
}

fn join_relative(base: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = base.to_owned();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            Component::ParentDir if path.pop() => {}
            _ => return Err(invalid(OUTSIDE)),
        }
    }
    Ok(path)
}

fn default<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() { fallback } else { value }
}
