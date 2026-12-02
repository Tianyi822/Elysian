use super::{Candidate, capture, pattern, text};
use regex::Regex;
use std::{
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use zip::{ZipReadOptions, unstable::read::ZipIterable};

static PACKAGE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^\s*package\s+([\w.]+)\s*;"));
static MAIN: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bstatic\s+void\s+main\s*\("));
static MAVEN_JAVA: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"<maven\.compiler\.(?:release|target|source)>\s*(?:1\.)?(\d+)"));
static MAVEN_VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"apache-maven-([0-9.]+)-"));
static GRADLE_JAVA: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"(?:JavaLanguageVersion\.of|JavaVersion\.VERSION_)[(]?(?:1_)?([0-9]+)")
});
static GRADLE_VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"gradle-([0-9.]+)-"));
static APPLICATION: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bapplication\b"));
static MANIFEST_MAIN: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?mi)^Main-Class:\s*([^\r\n]+)"));

pub(super) fn project_root(directory: &str, contents: &str) -> String {
    let package = capture(&PACKAGE, contents).replace('.', "/");
    let key = if package.is_empty() {
        directory
    } else if directory == package {
        "."
    } else {
        directory
            .strip_suffix(&format!("/{package}"))
            .unwrap_or(directory)
    };
    if key == "src" || key.starts_with("src/") {
        ".".into()
    } else {
        key.split("/src/").next().unwrap_or(key).into()
    }
}

pub(super) fn source(root: &Path, base: &Path, dir: &str, paths: &[PathBuf]) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    if base.join("pom.xml").is_file() {
        candidates.push(maven(base, dir));
    }
    if base.join("build.gradle").is_file() || base.join("build.gradle.kts").is_file() {
        candidates.push(gradle(base, dir));
    }
    if candidates.is_empty() && !paths.is_empty() {
        let mut candidate = Candidate::new(dir, "java", "javac");
        candidate.artifacts.push("app.jar".into());
        candidate.build_steps = ["javac 编译包结构与本地 lib/*.jar", "复制资源并打包 JAR"]
            .map(String::from)
            .into();
        let mut paths = paths.iter().collect::<Vec<_>>();
        paths.sort_unstable();
        for path in paths {
            let contents = text(&root.join(path));
            if MAIN.is_match(&contents) {
                let class = path.file_stem().unwrap_or_default().to_string_lossy();
                let package = capture(&PACKAGE, &contents);
                let entry = if package.is_empty() {
                    class.into_owned()
                } else {
                    format!("{package}.{class}")
                };
                candidate.entries.push(entry);
            }
        }
        if let [entry] = candidate.entries.as_slice() {
            candidate.suggested_command = format!("java -cp '/app/app.jar:/app/lib/*' {entry}");
        }
        candidates.push(candidate);
    }
    candidates
}

fn maven(base: &Path, dir: &str) -> Candidate {
    let contents = text(&base.join("pom.xml"));
    let wrapper = base.join(".mvn/wrapper/maven-wrapper.properties");
    let mut candidate = Candidate::new(dir, "java", "maven");
    candidate.wrapper = base.join("mvnw").is_file() && wrapper.is_file();
    if candidate.wrapper {
        candidate.tool_version = capture(&MAVEN_VERSION, &text(&wrapper)).into();
    }
    candidate.required_version = capture(&MAVEN_JAVA, &contents).into();
    if contents.contains("<packaging>war</packaging>") {
        candidate
            .warnings
            .push("WAR / Tomcat 部署不在支持范围内".into());
    }
    candidate.build_steps = ["clean verify", "导出运行依赖"].map(String::from).into();
    if base.join("src/test").is_dir() {
        candidate
            .test_steps
            .push("Maven verify 生命周期中的测试与检查".into());
    }
    candidate.artifacts.push("target/*.jar".into());
    candidate
}

fn gradle(base: &Path, dir: &str) -> Candidate {
    let contents = text(&base.join("build.gradle")) + &text(&base.join("build.gradle.kts"));
    let wrapper = base.join("gradle/wrapper/gradle-wrapper.properties");
    let mut candidate = Candidate::new(dir, "java", "gradle");
    candidate.wrapper = base.join("gradlew").is_file()
        && base.join("gradle/wrapper/gradle-wrapper.jar").is_file()
        && wrapper.is_file();
    if candidate.wrapper {
        candidate.tool_version = capture(&GRADLE_VERSION, &text(&wrapper)).into();
    }
    candidate.required_version = capture(&GRADLE_JAVA, &contents).into();
    candidate.build_steps.push("clean build --no-daemon".into());
    if APPLICATION.is_match(&contents) {
        candidate.build_steps.push("installDist --no-daemon".into());
        candidate.artifacts.push("build/install/*".into());
    } else {
        candidate.artifacts.push("build/libs/*.jar".into());
        candidate
            .warnings
            .push("普通 JAR 需要主类与运行依赖；可指定自定义步骤导出依赖".into());
    }
    if base.join("src/test").is_dir() {
        candidate
            .test_steps
            .push("Gradle build 依赖的测试与检查".into());
    }
    candidate
}

pub(super) fn artifacts(base: &Path, dir: &str) -> io::Result<Option<Candidate>> {
    let mut jars = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".jar") {
            jars.push(name);
        }
    }
    if jars.is_empty() {
        return Ok(None);
    }
    jars.sort_unstable();
    let mut candidate = Candidate::new(dir, "java", "artifact");
    let mut required = 0;
    for jar in &jars {
        let (main, version) = jar_info(&base.join(jar)).unwrap_or_default();
        required = required.max(version);
        if !main.is_empty() {
            candidate.entries.push(main);
            if jars.len() == 1 {
                candidate.suggested_command = format!("java -jar /app/{jar}");
            }
        }
    }
    if required > 0 {
        candidate.required_version = required.to_string();
    }
    candidate.artifacts = jars;
    Ok(Some(candidate))
}

pub(in crate::websites) fn jar_info(path: &Path) -> zip::result::ZipResult<(String, u16)> {
    let mut archive = ZipIterable::try_new(BufReader::new(File::open(path)?), Default::default())?;
    let reader = BufReader::new(File::open(path)?);
    let mut entries = archive.files_with_reader(reader, ZipReadOptions::default())?;
    let mut main = None;
    let mut required = 0;
    while let Some(file) = entries.next() {
        let Ok(mut file) = file else { continue };
        let Ok(name) = file.name() else { continue };
        if main.is_none() && name.eq_ignore_ascii_case("META-INF/MANIFEST.MF") {
            let mut bytes = Vec::new();
            main = Some(
                if (&mut file).take(64 << 10).read_to_end(&mut bytes).is_ok() {
                    let manifest = String::from_utf8_lossy(&bytes)
                        .replace("\r\n ", "")
                        .replace("\n ", "");
                    capture(&MANIFEST_MAIN, &manifest).to_owned()
                } else {
                    String::new()
                },
            );
        } else if name.ends_with(".class")
            && !name.starts_with("META-INF/versions/")
            && name.rsplit('/').next() != Some("module-info.class")
        {
            let mut header = [0; 8];
            if file.read_exact(&mut header).is_ok() && header[..4] == [0xca, 0xfe, 0xba, 0xbe] {
                required =
                    required.max(u16::from_be_bytes([header[6], header[7]]).saturating_sub(44));
            }
        }
    }
    Ok((main.unwrap_or_default(), required))
}
