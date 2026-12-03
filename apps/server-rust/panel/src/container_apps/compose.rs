use serde::Serialize;
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

const COVERAGE: &str = concat!(
    "只判定 volumes 短语法与长语法 source、以及 env_file 引用的路径是否存在；",
    "含变量替换、锚点引用、flow 风格与 build 段的行列入未能判定清单（build 段请用构建预览），请人工核对",
);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Volume,
    EnvFile,
    Build,
}

#[derive(Serialize)]
struct Reference {
    raw: String,
    kind: Kind,
    line: usize,
    path: PathBuf,
    scope: PathBuf,
    exists: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckResult {
    compose_path: String,
    compose_dir: PathBuf,
    references: Vec<Reference>,
    undetermined: Vec<String>,
    coverage: &'static str,
}

pub(super) fn check(workspace: &Path, relative: &str, content: &str) -> CheckResult {
    let compose = Path::new(relative);
    let directory = compose.parent().expect("relative file has parent");
    let mut result = CheckResult {
        compose_path: relative.into(),
        compose_dir: if directory.as_os_str().is_empty() {
            workspace.to_owned()
        } else {
            workspace.join(directory)
        },
        references: Vec::new(),
        undetermined: Vec::new(),
        coverage: COVERAGE,
    };
    let mut mode = None;
    for (index, raw_line) in content.split('\n').enumerate() {
        let number = index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches([' ', '\t']).len();
        if mode.is_some_and(|(_, previous)| indent <= previous) {
            mode = None;
        }
        if let Some((key, value)) = split_key(line) {
            let kind = match key {
                "volumes" => Some(Kind::Volume),
                "env_file" => Some(Kind::EnvFile),
                "build" => {
                    mode = Some((Kind::Build, indent));
                    result.note(number, line, "（build 段由构建任务解析，自检不判定）");
                    continue;
                }
                "source" => {
                    if matches!(mode, Some((Kind::Volume, _))) {
                        result.inspect(workspace, directory, Kind::Volume, value, number);
                    }
                    continue;
                }
                "target" => continue,
                _ => None,
            };
            if let Some(kind) = kind {
                mode = Some((kind, indent));
                result.inspect(workspace, directory, kind, value, number);
                continue;
            }
        } else if !line.starts_with('-') {
            continue;
        }
        if let Some((kind @ (Kind::Volume | Kind::EnvFile), _)) = mode {
            result.inspect(
                workspace,
                directory,
                kind,
                line.strip_prefix('-').unwrap_or(line),
                number,
            );
        }
    }
    result
}

impl CheckResult {
    fn note(&mut self, number: usize, value: &str, reason: &str) {
        self.undetermined
            .push(format!("第 {number} 行：{value}{reason}"));
    }

    fn inspect(
        &mut self,
        workspace: &Path,
        directory: &Path,
        kind: Kind,
        value: &str,
        number: usize,
    ) {
        let value = strip_comment(value.trim()).trim_matches(['\'', '"']);
        if value.is_empty() {
            return;
        }
        if value.contains(['$', '&', '{', '}', '[', ']']) || value.starts_with(['*', '!', '?']) {
            self.note(number, value, "");
            return;
        }
        let source = if matches!(kind, Kind::Volume) {
            value.split(':').next().expect("source segment")
        } else {
            value
        };
        if matches!(source, "." | "..") || source.starts_with("../") || source.starts_with('/') {
            self.note(number, source, "（指向工作区之外或上级路径，面板不判定）");
            return;
        }
        let Some(relative) = source.strip_prefix("./") else {
            return;
        };
        let mut within = directory.to_path_buf();
        for component in Path::new(relative.trim_start_matches('/')).components() {
            match component {
                Component::Normal(name) => within.push(name),
                Component::ParentDir if !within.pop() => {
                    self.note(number, source, "（解析后超出工作区范围）");
                    return;
                }
                _ => {}
            }
        }
        let exists = match fs::metadata(workspace.join(&within)) {
            Ok(_) => true,
            Err(cause) if cause.kind() == ErrorKind::NotFound => false,
            Err(_) => {
                self.note(number, source, "（无法读取该路径状态）");
                return;
            }
        };
        self.references.push(Reference {
            raw: value.into(),
            kind,
            line: number,
            path: if within.as_os_str().is_empty() {
                relative.into()
            } else {
                within
            },
            scope: workspace.to_owned(),
            exists,
        });
    }
}

fn split_key(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || key.starts_with('-') || key.contains(['\'', '"', '#']) {
        return None;
    }
    Some((key, value.trim()))
}

fn strip_comment(value: &str) -> &str {
    let mut quote = None;
    for (index, byte) in value.bytes().enumerate() {
        match quote {
            Some(open) if open == byte => quote = None,
            Some(_) => {}
            None if matches!(byte, b'\'' | b'"') => quote = Some(byte),
            None if byte == b'#' && (index == 0 || value.as_bytes()[index - 1] == b' ') => {
                return value[..index].trim();
            }
            None => {}
        }
    }
    value
}
