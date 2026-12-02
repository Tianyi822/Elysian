use super::{Candidate, Config, tool_default};

pub(super) fn render(c: &Candidate, cfg: &Config, arch: &str) -> String {
    let version = if cfg.tool_version.is_empty() {
        tool_default(c)
    } else {
        &cfg.tool_version
    };
    let entry = if cfg.entry.is_empty() && c.entries.len() == 1 {
        &c.entries[0]
    } else {
        &cfg.entry
    };
    let mut tests = c.test_steps.join("\n");
    let mut install = String::new();
    let mut build = String::new();
    match c.tool.as_str() {
        "javac" => {
            tests.clear();
            build = format!(
                r#"mkdir -p .elysian/classes lib
find . -name '*.java' -not -path './.elysian/*' -not -path './src/test/*' | sed 's/\\/\\\\/g; s/"/\\"/g; s/.*/"&"/' > .elysian/sources
javac -encoding UTF-8 -cp 'lib/*' -d .elysian/classes @.elysian/sources
if [ -d src/main/resources ]; then cp -R src/main/resources/. .elysian/classes/; fi
if [ -d resources ]; then cp -R resources/. .elysian/classes/; fi
jar cfe app.jar {} -C .elysian/classes ."#,
                quote(entry)
            );
        }
        "maven" => {
            tests.clear();
            let mvn = if c.wrapper {
                "sh ./mvnw"
            } else {
                "/app/.elysian-tools/maven/bin/mvn"
            };
            let skip = if cfg.skip_tests { " -DskipTests" } else { "" };
            build = format!(
                "{mvn} -B clean verify{skip}\n{mvn} -B dependency:copy-dependencies -DincludeScope=runtime -DoutputDirectory=dependencies"
            );
        }
        "gradle" => {
            tests.clear();
            let gradle = if c.wrapper {
                "sh ./gradlew"
            } else {
                "/app/.elysian-tools/gradle/bin/gradle"
            };
            let skip = if cfg.skip_tests { " -x test" } else { "" };
            build = format!("{gradle} clean build --no-daemon{skip}");
            if c.build_steps.len() > 1 {
                build.push_str(&format!("\n{gradle} installDist --no-daemon"));
            }
        }
        tool @ ("npm" | "pnpm" | "yarn" | "bun") => {
            let modern_yarn = tool == "yarn" && super::super::request::major(version) >= 2;
            if modern_yarn {
                install = format!(
                    "npm install -g corepack@0.34.0\ncorepack enable --install-directory /app/.elysian-tools/npm/bin\ncorepack prepare {} --activate\n",
                    quote(&format!("yarn@{version}"))
                );
            } else if tool != "npm" || !version.is_empty() {
                install = format!("npm install -g {}\n", quote(&format!("{tool}@{version}")));
            }
            install.push_str(match tool {
                "npm" => "if [ -f package-lock.json ]; then npm ci; else npm install; fi",
                "yarn" if modern_yarn => "yarn install --immutable",
                "yarn" => "yarn install --frozen-lockfile",
                "pnpm" => "pnpm install --frozen-lockfile",
                _ => "bun install --frozen-lockfile",
            });
            if c.build_steps.iter().any(|step| step.contains(" run build")) {
                build = format!("{tool} run build");
            }
        }
        "go" => {
            install = "export GOTOOLCHAIN=local\ngo mod download".into();
            tests = "go test ./...".into();
            let entry = if entry.is_empty() { "." } else { entry };
            let main = format!("./{}", entry.strip_prefix("./").unwrap_or(entry));
            build = format!(
                "CGO_ENABLED=0 GOOS=linux GOARCH={} go build -trimpath -o server {}",
                quote(arch),
                quote(&main)
            );
        }
        "pip" | "uv" | "poetry" => {
            install =
                "python -m venv --copies /app/.venv\nexport PATH=/app/.venv/bin:$PATH\n".into();
            let command = match c.tool.as_str() {
                "uv" => format!("python -m pip install {}\nUV_PROJECT_ENVIRONMENT=/app/.venv uv sync --frozen", quote(&format!("uv=={version}"))),
                "poetry" => format!("python -m pip install {}\npoetry config virtualenvs.create false\npoetry install --no-interaction", quote(&format!("poetry=={version}"))),
                _ => "if [ -f requirements.txt ]; then python -m pip install -r requirements.txt; fi\nif [ -f pyproject.toml ] && grep -Eq 'build-system|project' pyproject.toml; then python -m pip install .; fi".into(),
            };
            install.push_str(&command);
            build = r#"if [ -f pyproject.toml ] && grep -Eq '\[build-system\]|\[project\]|\[tool.poetry\]' pyproject.toml; then python -m pip wheel --no-deps --wheel-dir .elysian-wheels .; fi"#.into();
        }
        _ => tests.clear(),
    }
    if let Some(steps) = &cfg.test_steps {
        tests = steps.join("\n");
    }
    if let Some(steps) = &cfg.build_steps {
        build = steps.join("\n");
    }
    let mut script =
        format!("set -eu\nexport PATH=/app/.elysian-tools/npm/bin:$PATH\ncd /app\n{install}\n");
    if !tests.is_empty() && !cfg.skip_tests {
        script.push_str(&format!(
            "printf '\\n[测试开始]\\n'\n{tests}\nprintf '\\n[测试完成]\\n'\n"
        ));
    }
    script.push_str(&format!(
        "printf '\\n[构建开始]\\n'\n{build}\nprintf '\\n[构建完成]\\n'\n"
    ));
    script.push_str("mkdir -p /app/.elysian-export\ntar --hard-dereference --exclude=./.elysian-export -chf /app/.elysian-export/app.tar -C /app .\n");
    script
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}
