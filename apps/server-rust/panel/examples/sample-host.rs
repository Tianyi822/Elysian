//! Local read-only entry point. The fixed dispatch lives only for this example.
use elysian_panel::{
    platform::{Platform, SystemSource},
    tools::{Authority, Binding, Catalogs, NAME, Registry, catalog_digest, digest},
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), String> {
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or("无法解析用户主目录")?).join(".Elysian");
    let args = json!({"scope": "host"});
    let catalog = catalog_digest();
    let dispatch = Binding {
        run: "example".into(),
        operation: "sample".into(),
        dispatch: "sample-1".into(),
        tool: NAME.into(),
        arguments_digest: digest(&serde_json::to_vec(&args).map_err(|e| e.to_string())?),
        snapshot_digest: catalog.clone(),
        catalog: catalog.clone(),
    };
    let saved = dispatch.clone();
    let authority = Authority::new(move |candidate| {
        if *candidate == saved {
            Ok(())
        } else {
            Err("本地采样授权不匹配".into())
        }
    });
    let registry = Registry::new(authority.clone(), Vec::new());
    let catalogs = Catalogs::new(registry, Platform::new(Arc::new(SystemSource), home));
    let lease = catalogs.acquire(&catalog, CancellationToken::new()).await?;
    let tool = lease.lookup(NAME).ok_or("采样工具不可用")?;
    let outcome = tool
        .execute(authority.issue(dispatch)?, args, CancellationToken::new())
        .await;
    lease.release().await?;
    catalogs.close().await?;
    println!("{}", outcome?);
    Ok(())
}
