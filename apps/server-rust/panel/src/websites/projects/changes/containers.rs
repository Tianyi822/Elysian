use super::{
    Error, Websites, conflict, failed, inputs, invalid, io_failure, registry, verify_container,
};
use axum::http::StatusCode;
use serde_json::{Value, json};

impl Websites {
    pub(super) async fn inspect_registered(
        &self,
        row: &registry::Record,
        allow_missing: bool,
    ) -> Result<Option<Value>, Error> {
        let Some(id) = &row.container_id else {
            return Ok(None);
        };
        if !crate::task_records::hex_id(id) {
            return Err(Error::InvalidContainerId);
        }
        let engine = self.engine();
        let inspect = engine.inspect_container(id).await.map_err(Error::Engine)?;
        match &inspect {
            Some(info) => verify_container(row, info, engine.self_id())?,
            None if !allow_missing => return Err(Error::MissingContainer),
            None => {}
        }
        Ok(inspect)
    }

    pub(super) async fn check_removal(
        &self,
        row: &registry::Record,
    ) -> Result<Option<Value>, Error> {
        let info = self.inspect_registered(row, true).await?;
        if info.is_some() && !row.container_name.as_deref().is_some_and(valid_name) {
            return Err(conflict("站点容器身份核对失败"));
        }
        Ok(info)
    }

    pub(super) async fn stop_if_present(&self, id: &str) -> Result<(), Error> {
        match self.engine().set_website_container_running(id, false).await {
            Ok(()) => Ok(()),
            Err(cause) if cause.status() == StatusCode::NOT_FOUND => Ok(()),
            Err(cause) => Err(Error::Engine(cause)),
        }
    }

    pub(super) async fn remove_managed(&self, row: &registry::Record) -> Result<(), Error> {
        let Some(info) = self.check_removal(row).await? else {
            return Ok(());
        };
        let id = row.container_id.as_deref().expect("verified container");
        if is_running(&info) {
            self.stop_if_present(id).await?;
        }
        let engine = self.engine();
        let removal = engine.remove_website_container(id).await;
        match engine.inspect_container(id).await {
            Ok(None) => Ok(()),
            Ok(Some(_)) if removal.is_err() => removal.map_err(Error::Engine),
            _ => Err(failed("站点容器删除结果未确认，请回读实际状态")),
        }
    }

    pub(super) async fn discard_created(&self, row: &registry::Record) -> bool {
        self.remove_managed(row).await.is_ok()
    }

    pub(super) async fn create_container(&self, row: &mut registry::Record) -> Result<(), Error> {
        let name = new_name()?;
        self.create_named_container(row, name).await
    }

    pub(super) async fn create_named_container(
        &self,
        row: &mut registry::Record,
        name: String,
    ) -> Result<(), Error> {
        let port = u16::try_from(row.port)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| invalid("端口需为 1-65535 的整数"))?;
        let source = directory(row);
        if !source.starts_with('/') || source.contains(':') {
            return Err(invalid("站点目录无效"));
        }
        let image = row
            .image_ref
            .as_deref()
            .ok_or_else(|| conflict("站点容器不存在，请删除项目后重建"))?;
        let kind = kind(row);
        let argv = inputs::argv(kind, row.deploy_command.as_deref())?;
        let port_key = format!("{}/tcp", if kind == "html" { 80 } else { port });
        let ip = if row.access_mode == "direct" {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let bind = if kind == "html" {
            "/usr/share/nginx/html:ro"
        } else {
            "/app"
        };
        let version = if kind == "html" {
            "html"
        } else {
            row.runtime_version.as_deref().unwrap_or("html")
        };
        let spec = json!({
            "Image":image,"WorkingDir":"/app","Cmd":argv,
            "Labels":{
                "elysian.managed":"true","elysian.website":"true","elysian.website.project":row.id,
                "elysian.website.kind":kind,"elysian.website.version":version,
            },
            "HostConfig":{
                "Binds":[format!("{source}:{bind}")],
                "PortBindings":{(port_key.clone()):[{"HostIp":ip,"HostPort":port.to_string()}]},
                "RestartPolicy":{"Name":"unless-stopped"},
            },
            "ExposedPorts":{(port_key):{}},
        });
        let created = self
            .engine()
            .create_website_container(&name, &spec)
            .await
            .map_err(Error::Engine)?;
        row.container_id = Some(created);
        row.container_name = Some(name);
        Ok(())
    }

    pub(super) async fn replace(
        &self,
        row: &registry::Record,
        updated: &mut registry::Record,
        info: Option<&Value>,
        proxy_rows: Option<&[registry::Record]>,
        recreate: bool,
        staged: Option<registry::Certificate>,
    ) -> Result<(), Error> {
        let mut created = false;
        let mut stop_attempted = false;
        let mut registered = false;
        let mut previous_proxy = None;
        let engine = self.engine();
        let outcome = async {
            if recreate {
                let original = row
                    .container_id
                    .as_deref()
                    .ok_or_else(|| conflict("站点容器不存在，请删除项目后重建"))?;
                if proxy_rows.is_some() {
                    let image = row
                        .image_ref
                        .as_deref()
                        .ok_or_else(|| conflict("站点容器不存在，请删除项目后重建"))?;
                    self.check_image(image).await?;
                }
                self.create_container(updated).await?;
                created = true;
                if info.is_some_and(is_running) {
                    stop_attempted = true;
                    engine
                        .set_website_container_running(original, false)
                        .await
                        .map_err(Error::Engine)?;
                    let next = updated.container_id.as_deref().expect("new container");
                    engine
                        .set_website_container_running(next, true)
                        .await
                        .map_err(Error::Engine)?;
                    if !self
                        .inspect_registered(updated, false)
                        .await?
                        .as_ref()
                        .is_some_and(is_running)
                    {
                        return Err(failed("新站点容器启动结果未确认"));
                    }
                }
            }
            if let Some(rows) = proxy_rows
                && (row.domain.is_some() || updated.domain.is_some())
            {
                let projected = rows
                    .iter()
                    .map(|item| {
                        if item.id == row.id {
                            updated.clone()
                        } else {
                            item.clone()
                        }
                    })
                    .collect();
                previous_proxy = self.apply_proxy(rows, projected, false).await?;
            }
            self.save(&row.id, Some(updated.clone())).await?;
            registered = true;
            if recreate {
                self.remove_managed(row).await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        let Err(cause) = outcome else {
            return Ok(());
        };
        if !created && !registered && proxy_rows.is_none() {
            return Err(cause);
        }
        let label = if proxy_rows.is_some() {
            "访问配置"
        } else {
            "启动命令"
        };
        if registered
            && recreate
            && !matches!(self.inspect_registered(row, false).await, Ok(Some(_)))
        {
            return Err(failed(format!(
                "{label}保存失败：{cause}；原容器状态未确认，请检查当前登记"
            )));
        }
        if registered && self.save(&row.id, Some(row.clone())).await.is_err() {
            return Err(failed(format!(
                "{label}保存失败：{cause}；登记恢复失败，配置可能不同步"
            )));
        }
        let mut failures = Vec::new();
        if !self.restore_proxy(previous_proxy).await {
            failures.push("Caddy 配置");
        }
        if created && !self.discard_created(updated).await {
            failures.push("新容器");
        }
        if stop_attempted
            && let Some(id) = row.container_id.as_deref()
            && (engine
                .set_website_container_running(id, true)
                .await
                .is_err()
                || !matches!(self.inspect_registered(row, false).await, Ok(Some(ref info)) if is_running(info)))
        {
            failures.push("原容器");
        }
        let _ = self.remove_certificate(staged).await;
        let recovery = if failures.is_empty() {
            if proxy_rows.is_some() {
                "原访问配置已恢复".into()
            } else {
                "原容器已恢复".into()
            }
        } else {
            format!("{}恢复失败，配置可能不同步", failures.join("、"))
        };
        Err(failed(format!("{label}保存失败：{cause}；{recovery}")))
    }
}

pub(super) fn kind(row: &registry::Record) -> &str {
    if row.deployment_target == "static" {
        "html"
    } else {
        &row.kind
    }
}

fn directory(row: &registry::Record) -> &str {
    row.current_release
        .as_ref()
        .map_or(row.root_dir.as_str(), |release| &release.directory)
}

pub(super) fn is_running(inspect: &Value) -> bool {
    inspect["State"]["Running"] == true
}

pub(super) fn release_record(
    row: &registry::Record,
    release: &registry::Release,
) -> registry::Record {
    registry::Record {
        current_release: Some(release.clone()),
        deployment_target: release.target.clone(),
        container_id: Some(release.container_id.clone()),
        container_name: Some(release.container_name.clone()),
        image_ref: Some(release.runtime_image.clone()),
        runtime_version: (release.target != "static").then(|| release.runtime_version.clone()),
        deploy_command: Some(release.command.clone()),
        ..row.clone()
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    name.strip_prefix("elysian-site-").is_some_and(|suffix| {
        suffix.len() == 12
            && suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(super) fn new_name() -> Result<String, Error> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes[..6])
        .map_err(|cause| io_failure(std::io::Error::other(cause.to_string())))?;
    Ok(format!("elysian-site-{:012x}", u64::from_le_bytes(bytes)))
}

pub(super) fn changed_certificate(before: &registry::Record, after: &registry::Record) -> bool {
    before.certificate.as_ref().map(|c| &c.r#ref) != after.certificate.as_ref().map(|c| &c.r#ref)
}
