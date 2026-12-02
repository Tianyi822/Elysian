pub(in crate::websites) mod java;

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Report {
    pub(in crate::websites) candidates: Vec<Candidate>,
    pub(super) warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Candidate {
    pub(in crate::websites) id: String,
    pub(in crate::websites) directory: String,
    pub(in crate::websites) kind: String,
    pub(in crate::websites) tool: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(in crate::websites) tool_version: String,
    pub(in crate::websites) wrapper: bool,
    pub(in crate::websites) entries: Vec<String>,
    pub(in crate::websites) test_steps: Vec<String>,
    pub(in crate::websites) build_steps: Vec<String>,
    pub(in crate::websites) artifacts: Vec<String>,
    pub(in crate::websites) suggested_command: String,
    pub(in crate::websites) warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(in crate::websites) required_version: String,
}

impl Candidate {
    fn new(directory: &str, kind: &str, tool: &str) -> Self {
        Self {
            directory: directory.into(),
            kind: kind.into(),
            tool: tool.into(),
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Files {
    directories: BTreeSet<String>,
    java: BTreeMap<String, Vec<PathBuf>>,
    go_entries: BTreeSet<String>,
    go_tests: BTreeSet<String>,
    python: BTreeSet<String>,
}

pub(super) fn analyze(root: &Path, artifact: bool) -> io::Result<Report> {
    let root = &root.canonicalize()?;
    let mut files = Files::default();
    files.directories.insert(".".into());
    let mut pending = vec![PathBuf::new()];
    while let Some(directory) = pending.pop() {
        let mut children = fs::read_dir(root.join(&directory))?.collect::<io::Result<Vec<_>>>()?;
        children.sort_unstable_by_key(|entry| entry.file_name());
        for entry in children {
            let name = entry.file_name();
            let kind = entry.file_type()?;
            let name = name.to_string_lossy();
            let path = directory.join(&*name);
            if kind.is_dir() {
                if !skip_directory(&name, artifact) {
                    pending.push(path);
                }
            } else if kind.is_file() {
                files.observe(root, &directory, &name, path, artifact);
            }
        }
    }

    let mut report = Report {
        candidates: vec![],
        warnings: vec![],
    };
    for dir in &files.directories {
        let base = root.join(dir);
        let start = report.candidates.len();
        report.candidates.extend(java::source(
            root,
            &base,
            dir,
            files.java.get(dir).map(Vec::as_slice).unwrap_or_default(),
        ));
        if base.join("package.json").is_file() {
            report
                .candidates
                .extend(node(root, &base, dir, &mut report.warnings)?);
        }
        if base.join("go.mod").is_file() {
            report.candidates.push(go(&base, dir, &files));
        }
        if files.python.contains(dir)
            || base.join("requirements.txt").is_file()
            || base.join("pyproject.toml").is_file()
        {
            report.candidates.push(python(&base, dir));
        }
        if report.candidates.len() == start && base.join("index.html").is_file() {
            let mut candidate = Candidate::new(dir, "html", "static");
            candidate.artifacts.push(".".into());
            candidate
                .build_steps
                .push("校验静态目录与 index.html".into());
            report.candidates.push(candidate);
        }
        if artifact && report.candidates.len() == start {
            report.candidates.extend(java::artifacts(&base, dir)?);
        }
    }
    if report.candidates.is_empty() {
        for (kind, tool) in [
            ("node", "npm"),
            ("python", "pip"),
            ("go", "go"),
            ("java", "javac"),
            ("html", "static"),
        ] {
            let mut candidate = Candidate::new(".", kind, tool);
            candidate
                .warnings
                .push("未识别到描述文件，请确认项目类型、入口与步骤".into());
            report.candidates.push(candidate);
        }
    }
    for (index, candidate) in report.candidates.iter_mut().enumerate() {
        candidate.id = format!("candidate-{}", index + 1);
        if artifact {
            candidate.tool = "artifact".into();
            candidate.build_steps.clear();
            candidate.test_steps.clear();
            candidate
                .warnings
                .push("已构建产物：明确跳过测试与构建".into());
        }
    }
    Ok(report)
}

impl Files {
    fn observe(
        &mut self,
        root: &Path,
        directory: &Path,
        name: &str,
        path: PathBuf,
        artifact: bool,
    ) {
        static GO_MAIN: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^package\s+main\b"));
        let dir = if directory.as_os_str().is_empty() {
            "."
        } else {
            directory.to_str().unwrap_or(".")
        };
        if matches!(
            name,
            "pom.xml"
                | "build.gradle"
                | "build.gradle.kts"
                | "package.json"
                | "go.mod"
                | "requirements.txt"
                | "pyproject.toml"
                | "index.html"
        ) || artifact && name.ends_with(".jar")
        {
            self.directories.insert(dir.into());
        }
        if name.ends_with(".java") {
            let key = java::project_root(dir, &text(&root.join(&path)));
            self.directories.insert(key.clone());
            self.java.entry(key).or_default().push(path);
            return;
        }
        if name.ends_with("_test.go") {
            self.go_tests.insert(dir.into());
        } else if name.ends_with(".go") {
            let text = text(&root.join(&path));
            if GO_MAIN.is_match(&text) && text.contains("func main(") {
                self.go_entries.insert(dir.into());
            }
        }
        if name.ends_with(".py") && directory.file_name().is_none_or(|name| name != "tests") {
            self.python.insert(dir.into());
            self.directories.insert(dir.into());
        }
    }
}

fn skip_directory(name: &str, artifact: bool) -> bool {
    match name {
        "target" | "build" => !artifact,
        ".git" | "node_modules" | ".venv" | "venv" | "__pycache__" | ".gradle" | ".idea"
        | ".mvn" => true,
        _ => false,
    }
}

fn node(
    root: &Path,
    base: &Path,
    dir: &str,
    warnings: &mut Vec<String>,
) -> io::Result<Vec<Candidate>> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Package {
        package_manager: Option<String>,
        main: Option<String>,
        scripts: Option<BTreeMap<String, Option<String>>>,
        engines: Option<BTreeMap<String, Option<String>>>,
    }

    let package = serde_json::from_str::<Option<Package>>(&text(&base.join("package.json")))
        .map_err(|_| io::Error::other(format!("{dir}/package.json 无效")))?
        .unwrap_or_default();
    let package_manager = package.package_manager.as_deref().unwrap_or_default();
    let scripts = package.scripts.unwrap_or_default();
    let engines = package.engines.unwrap_or_default();
    let main = package.main.as_deref().unwrap_or_default();
    let mut tools = Vec::new();
    if !package_manager.is_empty() {
        let tool = package_manager.split('@').next().unwrap_or_default();
        if matches!(tool, "npm" | "pnpm" | "yarn" | "bun") {
            tools.push(tool);
        } else {
            warnings.push(format!("不支持 packageManager：{tool}"));
        }
    }
    for (lock, tool) in [
        ("package-lock.json", "npm"),
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
    ] {
        if base.join(lock).is_file() && !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    if tools.is_empty() {
        tools.push("npm");
    }
    let check_main = !main.is_empty()
        && !Path::new(main).is_absolute()
        && base
            .join(main)
            .canonicalize()
            .is_ok_and(|path| path.starts_with(root) && path.is_file());
    Ok(tools
        .iter()
        .map(|tool| {
            let mut candidate = Candidate::new(dir, "node", tool);
            if let Some((manager, version)) = package_manager.split_once('@')
                && manager == *tool
            {
                candidate.tool_version = version.into();
            }
            candidate.required_version = engines
                .get("node")
                .and_then(Option::as_deref)
                .unwrap_or_default()
                .into();
            candidate.build_steps.push("安装依赖".into());
            if scripts.contains_key("test") {
                candidate.test_steps.push(format!("{tool} run test"));
            }
            if scripts.contains_key("build") {
                candidate.build_steps.push(format!("{tool} run build"));
                candidate.artifacts = ["dist", "build", "out"].map(String::from).into();
            }
            if check_main {
                candidate.entries.push(main.into());
                candidate.suggested_command =
                    format!("node {}", shell_quote(&format!("/app/{main}")));
            } else if scripts.contains_key("start") {
                candidate.suggested_command = "npm start".into();
            }
            if tools.len() > 1 {
                candidate
                    .warnings
                    .push("packageManager 与锁文件存在多个工具，请选择".into());
            }
            candidate
        })
        .collect())
}

fn go(base: &Path, dir: &str, files: &Files) -> Candidate {
    static GO_VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^go\s+([0-9.]+)"));
    static TOOLCHAIN: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^toolchain\s+go([0-9.]+)"));
    let module = text(&base.join("go.mod"));
    let declared = capture(&GO_VERSION, &module);
    let toolchain = capture(&TOOLCHAIN, &module);
    let mut candidate = Candidate::new(dir, "go", "go");
    candidate.required_version = if version(toolchain) > version(declared) {
        toolchain
    } else {
        declared
    }
    .into();
    candidate.build_steps.push("go build 目标 main 包".into());
    candidate.artifacts.push("server".into());
    candidate.suggested_command = "/app/server".into();
    if files
        .go_tests
        .iter()
        .any(|path| relative_dir(dir, path).is_some())
    {
        candidate.test_steps.push("go test ./...".into());
    }
    candidate.entries = files
        .go_entries
        .iter()
        .filter_map(|path| relative_dir(dir, path))
        .map(String::from)
        .collect();
    candidate.entries.sort_unstable();
    candidate
}

fn relative_dir<'a>(parent: &str, path: &'a str) -> Option<&'a str> {
    if parent == "." {
        Some(path)
    } else if parent == path {
        Some(".")
    } else {
        path.strip_prefix(parent)?.strip_prefix('/')
    }
}

fn version(value: &str) -> [u64; 3] {
    let mut parts = value.split('.');
    std::array::from_fn(|_| {
        parts
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or_default()
    })
}

fn python(base: &Path, dir: &str) -> Candidate {
    static REQUIRES: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"requires-python\s*=\s*"([^"]+)""#));
    let config = text(&base.join("pyproject.toml"));
    let tool = if base.join("uv.lock").is_file() {
        "uv"
    } else if base.join("poetry.lock").is_file() || config.contains("[tool.poetry]") {
        "poetry"
    } else {
        "pip"
    };
    let mut candidate = Candidate::new(dir, "python", tool);
    candidate
        .build_steps
        .push("创建 /app/.venv 并安装项目依赖".into());
    candidate.required_version = capture(&REQUIRES, &config).into();
    if base.join("pytest.ini").is_file() || base.join("tests").is_dir() || config.contains("pytest")
    {
        candidate
            .test_steps
            .push("/app/.venv/bin/python -m pytest".into());
    }
    for file in ["app.py", "main.py", "server.py"] {
        if base.join(file).is_file() {
            candidate.entries.push(file.into());
        }
    }
    if let [entry] = candidate.entries.as_slice() {
        candidate.suggested_command = format!("/app/.venv/bin/python /app/{entry}");
    }
    candidate
}

fn text(path: &Path) -> String {
    let mut bytes = Vec::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(1 << 20).read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static analysis pattern")
}

fn capture<'a>(pattern: &Regex, text: &'a str) -> &'a str {
    pattern
        .captures(text)
        .and_then(|matches| matches.get(1))
        .map_or("", |value| value.as_str())
}

pub(super) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}
