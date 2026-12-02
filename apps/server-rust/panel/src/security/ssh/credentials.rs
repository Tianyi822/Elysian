use super::{
    Key, LoginKey, Ssh, config, effective_settings, fingerprint, key_accounts, root_policy, run,
    ssh_key_id,
};
use crate::{
    accounts::{getent, records},
    maintenance::Permit,
    random_id::uuid_v4,
    security::{
        keys::{Directory, visible_key},
        users::{Error, controls, password_strength},
    },
};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder},
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

pub(crate) enum CredentialChange {
    ResetRootPassword(String),
    CreateRootKey,
    CreateKey { name: String, user: String },
    RemoveKey(String),
}

impl Ssh {
    pub(crate) async fn change_credentials(
        &self,
        change: CredentialChange,
        permit: Option<Permit>,
    ) -> Result<Value, Error> {
        let ssh = self.clone();
        self.0
            .users
            .serialize(permit, async move {
                match change {
                    CredentialChange::ResetRootPassword(password) => {
                        ssh.reset_root_password(&password).await
                    }
                    CredentialChange::CreateRootKey => ssh.create_root_key().await,
                    CredentialChange::CreateKey { name, user } => {
                        ssh.create_key(&name, &user).await
                    }
                    CredentialChange::RemoveKey(id) => ssh.remove_key(&id).await,
                }
            })
            .await
    }

    async fn reset_root_password(&self, password: &str) -> Result<Value, Error> {
        let strength = password_strength(password)?;
        self.root_auth_locked().await?;
        let input = format!("root:{password}\n");
        run("chpasswd", &[], Some(input.as_bytes()))
            .await
            .map_err(|_| Error::Failed("chpasswd 执行失败：宿主操作未完成".into()))?;
        self.write_stamp("ssh-root-password-reset-at")
            .await
            .map_err(|error| {
                Error::Failed(format!(
                    "Root 密码已修改，但记录重置时间失败，请使用新密码登录：{error}"
                ))
            })?;
        let auth = self.root_auth_locked().await.map_err(|error| {
            Error::Failed(format!(
                "Root 密码已修改，但读取认证状态失败，请使用新密码登录：{error}"
            ))
        })?;
        Ok(json!({"auth": auth, "strength": strength}))
    }

    async fn create_root_key(&self) -> Result<Value, Error> {
        let accounts = getent(&["passwd", "root"]).await?;
        let root = records(&accounts)
            .find(|entry| entry.name == "root" && entry.uid == 0)
            .ok_or_else(|| Error::Invalid("未找到系统账号：root".into()))?;
        let policy = root_policy(&effective_settings(Some("root")).await?)?;
        config::validate_key_file(root.name, root.home).await?;
        let key = self.generate_key(None, "root").await?;
        edit(
            root.home,
            root.uid,
            root.gid,
            Change::ReplaceFirst(key.public_key.clone()),
        )
        .await?;
        Ok(json!({
            "policy": policy,
            "key": key,
            "passwordResetAt": self.stamp("ssh-root-password-reset-at").await,
        }))
    }

    async fn create_key(&self, name: &str, user: &str) -> Result<Value, Error> {
        let trimmed = name.trim();
        if !(1..=32).contains(&trimmed.chars().count()) {
            return Err(Error::Invalid("密钥名称需为 1-32 个字符".into()));
        }
        if controls(name) {
            return Err(Error::Invalid("密钥名称不能包含换行或控制字符".into()));
        }
        let passwd = getent(&["passwd"]).await?;
        let account = key_accounts(&passwd)
            .find(|account| account.name == user)
            .ok_or_else(|| Error::Invalid(format!("归属账号不存在：{user}")))?;
        if self
            .keys_locked()
            .await?
            .keys
            .iter()
            .any(|key| key.name == trimmed)
        {
            return Err(Error::Invalid(format!("密钥名称已存在：{trimmed}")));
        }
        config::validate_key_file(account.name, account.home).await?;
        let key = self.generate_key(Some(account.name), trimmed).await?;
        edit(
            account.home,
            account.uid,
            account.gid,
            Change::Append(key.public_key.clone()),
        )
        .await?;
        Ok(json!({
            "key": LoginKey {
                id: ssh_key_id(Some(account.name), &key.public_key),
                name: trimmed.into(),
                user_id: account.name.into(),
                key,
            }
        }))
    }

    async fn remove_key(&self, id: &str) -> Result<Value, Error> {
        let passwd = getent(&["passwd"]).await?;
        for account in key_accounts(&passwd) {
            let lines = super::key_lines(&account).await;
            if let Some(line) = lines
                .into_iter()
                .find(|line| ssh_key_id(Some(account.name), line) == id)
            {
                config::validate_key_file(account.name, account.home).await?;
                edit(account.home, account.uid, account.gid, Change::Remove(line)).await?;
                return Ok(json!({"ok": true}));
            }
        }
        Err(Error::Invalid(format!("未找到登录密钥 {id}")))
    }

    async fn generate_key(&self, user: Option<&str>, name: &str) -> Result<Key, Error> {
        let workspace = Scratch::new(&self.0.root.join("tmp"))?;
        let path = workspace.0.join("key");
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("密钥工作目录路径无效"))?;
        let comment = format!("elysian-{name}");
        run(
            "ssh-keygen",
            &["-t", "ed25519", "-C", &comment, "-N", "", "-f", path],
            None,
        )
        .await
        .map_err(|_| Error::Failed("ssh-keygen 执行失败：宿主操作未完成".into()))?;
        let private_key = tokio::fs::read_to_string(path).await?;
        let public_key = tokio::fs::read_to_string(workspace.0.join("key.pub"))
            .await?
            .trim()
            .to_owned();
        drop(workspace);
        let (algorithm, fingerprint) = fingerprint(&public_key)
            .await
            .ok_or_else(|| io::Error::other("新生成的 SSH 公钥无法通过指纹核验"))?;
        Ok(Key {
            algorithm,
            fingerprint,
            created_at: self.first_seen(ssh_key_id(user, &public_key)),
            public_key,
            private_key: Some(private_key),
        })
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> io::Result<Self> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(parent)?;
        let path = parent.join(format!("ssh-keygen-{}", uuid_v4()?));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("清除 SSH 密钥生成目录失败：{error}");
        }
    }
}

enum Change {
    Append(String),
    ReplaceFirst(String),
    Remove(String),
}

async fn edit(home: &str, uid: u32, gid: u32, change: Change) -> Result<(), Error> {
    let home = PathBuf::from(home);
    tokio::task::spawn_blocking(move || {
        let dir = if matches!(&change, Change::Remove(_)) {
            Directory::for_account(&home, uid)?
                .ok_or_else(|| io::Error::other("授权密钥已变更，请刷新后重试"))?
        } else {
            Directory::for_write(&home, uid)?
        };
        let original = dir.read()?;
        let bytes = original.as_deref().unwrap_or_default();
        let updated = update(bytes, change)?;
        dir.replace(original.as_deref(), &updated, uid, gid)
    })
    .await
    .map_err(io::Error::other)??;
    Ok(())
}

fn update(original: &[u8], change: Change) -> io::Result<Vec<u8>> {
    let mut updated = Vec::with_capacity(original.len().saturating_add(128));
    if let Change::Append(line) = change {
        let text = elysian_go_compat::repair_utf8(original);
        let trimmed =
            text.trim_end_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{a0}']);
        if !trimmed.is_empty() {
            let end = original.len() - (text.len() - trimmed.len());
            updated.extend_from_slice(&original[..end]);
            updated.push(b'\n');
        }
        updated.extend_from_slice(line.as_bytes());
        updated.push(b'\n');
        return Ok(updated);
    }
    let mut found = false;
    for line in original.split_inclusive(|byte| *byte == b'\n') {
        if !found {
            let text = elysian_go_compat::repair_utf8(line);
            match &change {
                Change::ReplaceFirst(key) if visible_key(&text).is_some() => {
                    updated.extend_from_slice(key.as_bytes());
                    if line.ends_with(b"\n") {
                        updated.push(b'\n');
                    }
                    found = true;
                    continue;
                }
                Change::Remove(key) if text.trim() == key => {
                    if !line.ends_with(b"\n") && updated.ends_with(b"\n") {
                        updated.pop();
                    }
                    found = true;
                    continue;
                }
                _ => (),
            }
        }
        updated.extend_from_slice(line);
    }
    if !found {
        match change {
            Change::ReplaceFirst(key) => return Ok(format!("{key}\n").into_bytes()),
            _ => return Err(io::Error::other("授权密钥已变更，请刷新后重试")),
        }
    }
    Ok(updated)
}
