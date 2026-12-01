use super::versions::{
    Catalog, Entry, INVALID, Kind, Maintenance, descending, java_normalized, line, mark,
    python_end, triple,
};
use reqwest::{Client, Url, header::LINK};
use serde_json::{Map, Value};
use std::{collections::HashSet, future::Future, time::Duration};
use time::{Date, macros::format_description};

const REGISTRY: &str = "registry-1.docker.io";
const MAX_PAGES: usize = 128;
const MAX_BODY: usize = 32 * 1024 * 1024;
pub(super) const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

struct Response {
    status: u16,
    next: Option<String>,
    body: Vec<u8>,
}

trait Source {
    fn get(
        &self,
        url: &Url,
        bearer: Option<&str>,
    ) -> impl Future<Output = Result<Response, String>> + Send;
}

impl Source for Client {
    async fn get(&self, url: &Url, bearer: Option<&str>) -> Result<Response, String> {
        let failure = || format!("无法连接官方版本来源：{}", url.host_str().unwrap_or(""));
        let mut request = self.get(url.clone());
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await.map_err(|_| failure())?;
        let status = response.status().as_u16();
        let next = response
            .headers()
            .get(LINK)
            .and_then(|value| value.to_str().ok())
            .and_then(next_link)
            .map(str::to_owned);
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| failure())? {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(failure());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response { status, next, body })
    }
}

fn next_link(header: &str) -> Option<&str> {
    static NEXT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"<([^>]+)>;\s*rel="next""#).unwrap());
    NEXT.captures(header)?.get(1).map(|url| url.as_str())
}

pub async fn fetch(as_of: Date) -> Result<Catalog, String> {
    let client = tokio::task::spawn_blocking(|| {
        Client::builder()
            .https_only(true)
            .referer(false)
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let registry = attempt.previous().first().and_then(Url::host_str) == Some(REGISTRY);
                if attempt.previous().len() >= 10 || (registry && !registry_url(attempt.url())) {
                    return attempt.error("官方版本来源重定向无效");
                }
                attempt.follow()
            }))
            .build()
    })
    .await
    .map_err(|_| "官方版本目录客户端无法初始化")?
    .map_err(|_| "官方版本目录客户端无法初始化")?;
    tokio::time::timeout(FETCH_TIMEOUT, fetch_from(&client, as_of))
        .await
        .map_err(|_| "官方版本目录获取超时")?
}

fn registry_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(REGISTRY)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

async fn fetch_from(source: &impl Source, as_of: Date) -> Result<Catalog, String> {
    let (
        java_tags,
        node_tags,
        go_tags,
        python_tags,
        java_names,
        java_info,
        node,
        schedule,
        go,
        python,
    ) = tokio::try_join!(
        tags(source, Kind::Java),
        tags(source, Kind::Node),
        tags(source, Kind::Go),
        tags(source, Kind::Python),
        java_names(source),
        json(
            source,
            "https://api.adoptium.net/v3/info/available_releases"
        ),
        json(source, "https://nodejs.org/dist/index.json"),
        json(
            source,
            "https://raw.githubusercontent.com/nodejs/Release/main/schedule.json"
        ),
        json(source, "https://go.dev/dl/?mode=json&include=all"),
        json(
            source,
            "https://www.python.org/api/v2/downloads/release/?is_published=true&limit=1000"
        ),
    )?;
    let day = as_of
        .format(format_description!("[year]-[month]-[day]"))
        .map_err(|_| INVALID)?;
    let java_info = java_info
        .as_object()
        .ok_or("官方版本目录不是有效 JSON：api.adoptium.net")?;
    let schedule = schedule
        .as_object()
        .ok_or("官方版本目录不是有效 JSON：raw.githubusercontent.com")?;
    let node = rows(&node)?;
    let go = rows(&go)?;
    let python = rows(&python)?;
    let mut java_entries = entries(
        Kind::Java,
        &java_tags,
        &day,
        java_names.iter().filter_map(|release| {
            let raw = release
                .strip_prefix("jdk")
                .map(|name| name.strip_prefix('-').unwrap_or(name))
                .unwrap_or(release);
            let version = java_normalized(raw)?;
            let base = raw.replacen('+', "_", 1);
            let tag = ["jre", "jdk"]
                .map(|suffix| format!("{base}-{suffix}"))
                .into_iter()
                .find(|tag| java_tags.contains(tag))?;
            Some((version, tag))
        }),
    )?;
    let java_lines: HashSet<_> = java_info
        .get("available_lts_releases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(java_info.get("most_recent_feature_release"))
        .filter_map(Value::as_f64)
        .filter(|number| *number != 0.0)
        .map(|number| (number as i64).to_string())
        .collect();
    mark(&mut java_entries, Kind::Java, |line| {
        java_lines.contains(line)
    });

    let mut node_entries = entries(
        Kind::Node,
        &node_tags,
        &day,
        node.iter().filter_map(|row| {
            let version = text(row, "version").strip_prefix('v')?;
            (triple(version) && text(row, "date") <= day.as_str())
                .then(|| (version.into(), version.into()))
        }),
    )?;
    mark(&mut node_entries, Kind::Node, |line| {
        schedule
            .get(&format!("v{line}"))
            .and_then(Value::as_object)
            .is_some_and(|window| {
                text(window, "start") <= day.as_str() && text(window, "end") >= day.as_str()
            })
    });

    let mut go_entries = entries(
        Kind::Go,
        &go_tags,
        &day,
        go.iter().filter_map(|row| {
            let version = text(row, "version").strip_prefix("go")?;
            let version = if version.matches('.').count() == 1 {
                format!("{version}.0")
            } else {
                version.into()
            };
            (flag(row, "stable") && triple(&version)).then(|| (version.clone(), version))
        }),
    )?;
    let mut go_lines: Vec<_> = go_entries
        .iter()
        .map(|entry| line(Kind::Go, &entry.version))
        .collect();
    go_lines.sort_by(|a, b| descending(a, b));
    go_lines.dedup();
    go_lines.truncate(2);
    mark(&mut go_entries, Kind::Go, |line| {
        go_lines.iter().any(|supported| supported == line)
    });

    let mut python_first = std::collections::HashMap::new();
    let mut python_entries = entries(
        Kind::Python,
        &python_tags,
        &day,
        python.iter().filter_map(|row| {
            let version = text(row, "name").strip_prefix("Python ")?;
            if !version.starts_with("3.")
                || !triple(version)
                || flag(row, "pre_release")
                || !flag(row, "is_published")
            {
                return None;
            }
            let released = text(row, "release_date");
            let released = released.get(..10).unwrap_or(released);
            if let Some(line) = version.strip_suffix(".0") {
                python_first.entry(line).or_insert(released);
            }
            (released <= day.as_str()).then(|| (version.into(), format!("{version}-slim")))
        }),
    )?;
    mark(&mut python_entries, Kind::Python, |line| {
        python_first
            .get(line)
            .and_then(|first| python_end(first))
            .is_some_and(|end| end >= as_of)
    });

    let catalog = Catalog {
        java: java_entries,
        node: node_entries,
        go: go_entries,
        python: python_entries,
    };
    catalog.validate()?;
    Ok(catalog)
}

fn entries(
    kind: Kind,
    tags: &HashSet<String>,
    day: &str,
    candidates: impl Iterator<Item = (String, String)>,
) -> Result<Vec<Entry>, String> {
    let mut seen = HashSet::new();
    let result: Vec<_> = candidates
        .filter_map(|(version, tag)| {
            (tags.contains(&tag) && seen.insert(version.clone())).then(|| Entry {
                version,
                image: format!("{}:{tag}", kind.repository()),
                maintenance: Maintenance::Legacy,
                checked_at: day.into(),
            })
        })
        .collect();
    if result.is_empty() {
        return Err(format!("{} 正式版本目录为空，拒绝覆盖", kind.name()));
    }
    Ok(result)
}

async fn json(source: &impl Source, url: &str) -> Result<Value, String> {
    read_json(source, &official_url(url), None)
        .await
        .map(|(data, _)| data)
}

async fn read_json(
    source: &impl Source,
    url: &Url,
    token: Option<&str>,
) -> Result<(Value, Option<String>), String> {
    let response = source.get(url, token).await?;
    let host = url.host_str().unwrap_or("");
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "官方版本目录读取失败：{host}（HTTP {}）",
            response.status
        ));
    }
    let data = serde_json::from_slice(&response.body)
        .map_err(|_| format!("官方版本目录不是有效 JSON：{host}"))?;
    Ok((data, response.next))
}

async fn tags(source: &impl Source, kind: Kind) -> Result<HashSet<String>, String> {
    let repository = kind.repository();
    let auth = format!(
        "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/{repository}:pull"
    );
    let auth = json(source, &auth).await?;
    let token = auth
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or("官方镜像库凭据响应无效")?;
    let mut url = official_url(&format!(
        "https://{REGISTRY}/v2/library/{repository}/tags/list?n=10000"
    ));
    let mut pages = HashSet::new();
    let mut tags = HashSet::new();
    while pages.len() < MAX_PAGES && pages.insert(url.clone()) {
        let (data, next) = read_json(source, &url, Some(token)).await?;
        let list = data
            .get("tags")
            .and_then(Value::as_array)
            .ok_or("官方镜像标签响应无效")?;
        for item in list {
            tags.insert(item.as_str().ok_or("官方镜像标签响应无效")?.into());
        }
        let Some(next) = next else {
            return Ok(tags);
        };
        url = url
            .join(&next)
            .ok()
            .filter(registry_url)
            .ok_or("官方镜像库分页地址无效")?;
    }
    Err("官方镜像库分页无效或超过上限".into())
}

async fn java_names(source: &impl Source) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for page in 0..MAX_PAGES {
        let url = official_url(&format!(
            "https://api.adoptium.net/v3/info/release_names?architecture=x64&heap_size=normal&image_type=jdk&jvm_impl=hotspot&os=linux&page={page}&page_size=20&release_type=ga&sort_order=DESC"
        ));
        let response = source.get(&url, None).await?;
        if response.status == 404 && !names.is_empty() {
            return Ok(names);
        }
        if !(200..300).contains(&response.status) {
            return Err(format!(
                "Java 正式发布目录读取失败（HTTP {}）",
                response.status
            ));
        }
        let data: Option<Map<String, Value>> =
            serde_json::from_slice(&response.body).map_err(|_| "Java 正式发布目录不是有效 JSON")?;
        let list = match data.as_ref().and_then(|data| data.get("releases")) {
            None | Some(Value::Null) => return Ok(names),
            Some(Value::Array(list)) => list,
            _ => return Err("Java 正式发布目录不是有效 JSON".into()),
        };
        let Some(first) = list.first() else {
            return Ok(names);
        };
        if first.as_str().is_some_and(|name| seen.contains(name)) {
            return Err("Java 正式发布目录分页重复".into());
        }
        for item in list {
            let name = item.as_str().ok_or("Java 正式发布目录响应无效")?;
            seen.insert(name.to_owned());
            names.push(name.into());
        }
    }
    Err("Java 正式发布目录页数超过上限".into())
}

fn official_url(url: &str) -> Url {
    Url::parse(url).expect("valid official source URL")
}

fn rows(value: &Value) -> Result<Vec<&Map<String, Value>>, String> {
    value
        .as_array()
        .ok_or("官方版本目录响应无效")?
        .iter()
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| "官方版本目录响应无效".into())
        })
        .collect()
}

fn text<'a>(row: &'a Map<String, Value>, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(row: &Map<String, Value>, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::macros::date;

    struct Fixture;

    impl Source for Fixture {
        async fn get(&self, url: &Url, bearer: Option<&str>) -> Result<Response, String> {
            let mut status = 200;
            let mut next = None;
            let data = match (url.host_str().unwrap(), url.path()) {
                ("auth.docker.io", "/token") => json!({"token":"fixture"}),
                (REGISTRY, "/v2/library/eclipse-temurin/tags/list") => {
                    assert_eq!(bearer, Some("fixture"));
                    json!({"tags":["21_35-jdk","21_35-jre","21.0.2_13-jdk","8u401-b10-jre","26_1-jre"]})
                }
                (REGISTRY, "/v2/library/node/tags/list") => {
                    assert_eq!(bearer, Some("fixture"));
                    if url.query() == Some("n=10000") {
                        next = Some("?last=23.0.0".into());
                        json!({"tags":["20.0.0","23.0.0","24.0.0","22.0.0-rc.1"]})
                    } else {
                        assert_eq!(url.query(), Some("last=23.0.0"));
                        json!({"tags":["20.10.0","18.0.0","20.0.0"]})
                    }
                }
                (REGISTRY, "/v2/library/golang/tags/list") => {
                    json!({"tags":["1.22.1","1.22.0","1.21.1","1.20.1","1.25.0"]})
                }
                (REGISTRY, "/v2/library/python/tags/list") => {
                    json!({"tags":["3.9.7-slim","3.10.0-slim","3.10.1-slim","3.12.1","2.7.18-slim","3.11.0-slim"]})
                }
                ("api.adoptium.net", "/v3/info/release_names") => {
                    if url
                        .query_pairs()
                        .any(|(key, value)| key == "page" && value == "0")
                    {
                        json!({"releases":["jdk-21+35","jdk-21.0.2+13","jdk8u401-b10","jdk-26+1-ea"]})
                    } else {
                        status = 404;
                        Value::Null
                    }
                }
                ("api.adoptium.net", "/v3/info/available_releases") => {
                    json!({"available_lts_releases":[8,21],"most_recent_feature_release":23})
                }
                ("nodejs.org", "/dist/index.json") => json!([
                    {"version":"v23.0.0","date":"2024-10-01"},
                    {"version":"v24.0.0","date":"2027-01-01"},
                    {"version":"v22.0.0-rc.1","date":"2024-01-01"},
                    {"version":"v20.0.0","date":"2023-04-01"},
                    {"version":"v20.10.0","date":"2023-10-01"},
                    {"version":"v18.0.0","date":"2021-04-01"},
                    {"version":"v10.0.0","date":"2020-01-01"}
                ]),
                ("raw.githubusercontent.com", "/nodejs/Release/main/schedule.json") => {
                    json!({"v20":{"start":"2023-04-01","end":"2026-04-30"},"v18":{"start":"2021-04-01","end":"2024-04-30"}})
                }
                ("go.dev", "/dl/") => json!([
                    {"version":"go1.25","stable":false},
                    {"version":"go1.22","stable":true},
                    {"version":"go1.22.1","stable":true},
                    {"version":"go1.21.1","stable":true},
                    {"version":"go1.20.1","stable":true}
                ]),
                ("www.python.org", "/api/v2/downloads/release/") => json!([
                    {"name":"Python 2.7.18","is_published":true,"release_date":"2020-04-20"},
                    {"name":"Python 3.9.0","is_published":true,"release_date":"2020-10-05"},
                    {"name":"Python 3.9.7","is_published":true,"release_date":"2021-08-30"},
                    {"name":"Python 3.10.0","is_published":true,"release_date":"2021-10-04T11:00:00"},
                    {"name":"Python 3.10.1","is_published":true,"release_date":"2021-12-06"},
                    {"name":"Python 3.11.0","is_published":true,"release_date":"2027-01-01"},
                    {"name":"Python 3.12.1","is_published":true,"release_date":"2023-11-01"}
                ]),
                _ => panic!("unexpected official source {url}"),
            };
            Ok(Response {
                status,
                next,
                body: serde_json::to_vec(&data).unwrap(),
            })
        }
    }

    fn choices(entries: &[Entry]) -> Vec<(&str, Maintenance)> {
        entries
            .iter()
            .map(|entry| (entry.version.as_str(), entry.maintenance))
            .collect()
    }

    #[tokio::test]
    async fn official_releases_require_exact_images_and_mark_one_patch_per_maintained_line() {
        use Maintenance::{Legacy, Maintained};
        let result = fetch_from(&Fixture, date!(2026 - 04 - 30)).await.unwrap();
        assert_eq!(
            choices(&result.java),
            [
                ("21.0.2+13", Maintained),
                ("8u401-b10", Maintained),
                ("21.0.0+35", Legacy)
            ]
        );
        assert_eq!(result.java[2].image, "eclipse-temurin:21_35-jre");
        assert_eq!(
            choices(&result.node),
            [
                ("20.10.0", Maintained),
                ("23.0.0", Legacy),
                ("20.0.0", Legacy),
                ("18.0.0", Legacy)
            ]
        );
        assert_eq!(
            choices(&result.go),
            [
                ("1.22.1", Maintained),
                ("1.21.1", Maintained),
                ("1.22.0", Legacy),
                ("1.20.1", Legacy)
            ]
        );
        assert_eq!(
            choices(&result.python),
            [
                ("3.10.1", Maintained),
                ("3.10.0", Legacy),
                ("3.9.7", Legacy)
            ]
        );
        let later = fetch_from(&Fixture, date!(2026 - 11 - 01)).await.unwrap();
        assert!(later.python.iter().all(|entry| entry.maintenance == Legacy));
        assert!(later.node.iter().all(|entry| entry.maintenance == Legacy));
        assert_eq!(
            next_link(r#"</v2/rig>; rel="prev", <?last=x>; rel="next""#),
            Some("?last=x")
        );
    }

    struct RegistryNext(&'static str);

    impl Source for RegistryNext {
        async fn get(&self, url: &Url, bearer: Option<&str>) -> Result<Response, String> {
            if url.host_str() == Some("auth.docker.io") {
                return Fixture.get(url, bearer).await;
            }
            assert_eq!(url.host_str(), Some(REGISTRY));
            assert_eq!(bearer, Some("fixture"));
            Ok(Response {
                status: 200,
                next: Some(self.0.into()),
                body: br#"{"tags":[]}"#.to_vec(),
            })
        }
    }

    #[tokio::test]
    async fn docker_pagination_keeps_bearer_on_registry_and_rejects_repeated_pages() {
        assert_eq!(
            tags(
                &RegistryNext("https://elsewhere.example/tags"),
                Kind::Python
            )
            .await
            .unwrap_err(),
            "官方镜像库分页地址无效"
        );
        assert_eq!(
            tags(&RegistryNext("?n=10000"), Kind::Python)
                .await
                .unwrap_err(),
            "官方镜像库分页无效或超过上限"
        );
    }
}
