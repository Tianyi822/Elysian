mod monitor;
mod resources;

use super::{
    boolean_flag, cli_home,
    panel::{self, Health, Info, Panel, Task, Update, UpdateInput},
    terminal::{Choice, Key, Terminal, choose, safe},
};
use crate::atomic_file::{ReplaceError, replace};
use monitor::{Monitor, Retry};
use nix::fcntl::{Flock, FlockArg};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::sleep};

type Result<T> = crate::startup::Result<T>;
const UPDATE: &str = "/api/panel/update";
const POLL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Options {
    pub(super) yes: bool,
    source: String,
    channel: String,
    stop_panel: bool,
    targets: BTreeSet<String>,
}

impl Options {
    pub(super) fn parse(args: &[OsString]) -> Result<Option<Self>> {
        let mut options = Self::default();
        let mut help = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let arg = arg.to_str().ok_or("参数无效")?;
            let flag = arg
                .strip_prefix("--")
                .or_else(|| arg.strip_prefix('-'))
                .filter(|flag| !flag.is_empty())
                .ok_or("命令不接受额外位置参数")?;
            if flag == "-" {
                if args.next().is_some() {
                    return Err("命令不接受额外位置参数".into());
                }
                break;
            }
            let (key, value) = flag
                .split_once('=')
                .map_or((flag, None), |(key, value)| (key, Some(value)));
            match key {
                "h" | "help" | "yes" | "y" | "stop-panel" => {
                    let enabled = boolean_flag(value.unwrap_or("true"))
                        .ok_or_else(|| format!("参数无效：{arg}"))?;
                    match key {
                        "h" | "help" => help = enabled,
                        "stop-panel" => options.stop_panel = enabled,
                        _ => options.yes = enabled,
                    }
                }
                "source" | "channel" | "stop-container" | "stop-service" => {
                    let value = value
                        .or_else(|| args.next().and_then(|value| value.to_str()))
                        .ok_or_else(|| format!("参数缺少值：{arg}"))?;
                    match key {
                        "source" => options.source = value.to_owned(),
                        "channel" => options.channel = value.to_owned(),
                        "stop-container" if value.len() == 64 && hex(value) => {
                            options.targets.insert(format!("container:{value}"));
                        }
                        "stop-container" => {
                            return Err("--stop-container 必须为完整的 64 位容器 ID".into());
                        }
                        _ if service(value) => {
                            options.targets.insert(format!("service:{value}"));
                        }
                        _ => return Err("--stop-service 必须为精确的 .service 单元名".into()),
                    }
                }
                _ => return Err(format!("参数无效：{arg}").into()),
            }
        }
        if !matches!(options.source.as_str(), "" | "github" | "gitee") {
            return Err("--source 只能为 github 或 gitee".into());
        }
        if !matches!(options.channel.as_str(), "" | "release" | "commit") {
            return Err("--channel 必须为 release 或 commit".into());
        }
        Ok((!help).then_some(options))
    }

    fn stops_business(&self) -> bool {
        self.stop_panel || !self.targets.is_empty()
    }
}

fn hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn service(value: &str) -> bool {
    value.strip_suffix(".service").is_some_and(|name| {
        !name.is_empty()
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.@:-".contains(&byte))
    })
}

#[derive(Deserialize, Serialize)]
struct Session {
    #[serde(rename = "baseURL")]
    base: String,
    cookie: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    version: u32,
    #[serde(rename = "baseURL")]
    base: String,
    panel_home: PathBuf,
    input: UpdateInput,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    task_id: String,
}

struct Store {
    directory: PathBuf,
    _lock: Flock<File>,
}

impl Store {
    fn open() -> Result<Self> {
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .ok_or("无法解析用户主目录：HOME 未设置")?;
        let directory = PathBuf::from(home).join(".elysian/cli");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("upgrade.lock"))?;
        let lock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, error)| {
            if error == nix::errno::Errno::EWOULDBLOCK {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "另一 ely upgrade 正在运行，请在原终端查看进度",
                )
            } else {
                error.into()
            }
        })?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn load(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.directory.join(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn save(&self, name: &str, data: &impl Serialize) -> io::Result<()> {
        replace(&self.directory.join(name), &serde_json::to_vec(data)?)
            .map_err(|error| match error {
                ReplaceError::BeforeRename(error) | ReplaceError::DirectorySync(error) => error,
            })
    }

    fn clear(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.directory.join(name)) {
            Ok(()) => File::open(&self.directory)?.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn read_state(&self, base: &str, home: &Path) -> Result<Option<State>> {
        let Some(bytes) = self.load("upgrade.json")? else {
            return Ok(None);
        };
        let path = self.directory.join("upgrade.json");
        let state = serde_json::from_slice::<State>(&bytes)
            .ok()
            .filter(|state| {
                state.version == 1
                    && !state.base.is_empty()
                    && (!state.task_id.is_empty() || !state.input.request_id.is_empty())
            })
            .ok_or_else(|| format!("更新恢复记录损坏，已保留原文件：{}", path.display()))?;
        if state.base != base || state.panel_home != home {
            return Err(format!("更新恢复记录属于其他面板，请先核对：{}", path.display()).into());
        }
        Ok(Some(state))
    }
}

pub(super) async fn run(options: Options, interactive: bool) -> Result<i32> {
    let store = Store::open()?;
    let home = cli_home()?;
    let terminal = interactive.then(Terminal::open).transpose()?;
    let panel = match authenticate(&store, &home, terminal.as_ref()).await? {
        Flow::Continue(panel) => panel,
        Flow::Exit(code) => return Ok(code),
    };
    let info = panel.get::<Info>("/api/panel/", &[]).await?;
    if !info.available {
        return Err(if info.reason.is_empty() {
            "仅支持 systemd 安装版，请先完成维护能力引导".into()
        } else {
            info.reason
        }
        .into());
    }
    let saved = store.read_state(&panel.base, &home)?;
    let resume = saved.is_some();
    let mut state = if let Some(saved) = saved {
        println!("恢复上次更新请求，沿用已保存的来源、目标和请求编号。");
        saved
    } else {
        State {
            version: 1,
            base: panel.base.clone(),
            panel_home: home,
            input: UpdateInput::default(),
            task_id: String::new(),
        }
    };
    if resume && state.task_id.is_empty() {
        if let Some(task) = panel.by_request(&state.input.request_id).await? {
            bind_task(&store, &mut state, task)?;
        } else if let Some(terminal) = &terminal {
            if !options.yes {
                match choose(
                    terminal,
                    "恢复更新请求",
                    "尚未找到上次请求。重试将沿用原目标和请求编号。",
                    &["取消，保留请求", "重试原请求"],
                    false,
                    0,
                )
                .await?
                {
                    Choice::Pick(1) => (),
                    Choice::Interrupt => return Ok(130),
                    _ => return Ok(0),
                }
            }
        } else if !options.channel.is_empty() && options.channel != state.input.channel {
            return Err("存在未确认的更新，请使用原策略重试。".into());
        }
    }
    if !resume {
        if let Some(task) = info.active_task {
            bind_task(&store, &mut state, task)?;
            println!("已有面板维护任务，继续查看：{}", safe(&state.task_id));
        } else {
            state.input = match prepare(&panel, &info, &options, terminal.as_ref()).await? {
                Flow::Continue(input) => input,
                Flow::Exit(code) => return Ok(code),
            };
            store.save("upgrade.json", &state).map_err(|error| {
                io::Error::other(format!("无法保存恢复记录，未提交更新：{error}"))
            })?;
        }
    }
    let monitor = Monitor::new(terminal.as_ref());
    if let Some(terminal) = &terminal {
        let (retry, mut requested) = mpsc::channel(1);
        tokio::select! {
            result = follow(&panel, &store, state, &monitor, Some(&mut requested), resume, false) => result,
            result = monitor.keys(terminal, retry) => result,
        }
    } else {
        follow(
            &panel,
            &store,
            state,
            &monitor,
            None,
            resume,
            resume && options.yes,
        )
        .await
    }
}

enum Flow<T> {
    Continue(T),
    Exit(i32),
}

async fn authenticate(
    store: &Store,
    home: &Path,
    terminal: Option<&Terminal>,
) -> Result<Flow<Panel>> {
    loop {
        if let Some(terminal) = terminal {
            terminal.screen("Elysian / CLI 登录\n\n正在连接面板…\n")?;
        }
        let connect = async {
            let (base, _) = panel::discover(home)
                .await?
                .ok_or("面板未启动，请检查 sudo systemctl status elysian")?;
            let mut panel = Panel::new(base)?;
            if let Some(session) = store
                .load("session.json")?
                .and_then(|bytes| serde_json::from_slice::<Session>(&bytes).ok())
            {
                panel.cookie = session.cookie;
            }
            if !panel.cookie.is_empty() && !panel.session().await? {
                panel.cookie.clear();
                store.clear("session.json")?;
            }
            Ok(panel)
        };
        let result: Result<Panel> = if let Some(terminal) = terminal {
            tokio::select! {
                result = connect => result,
                code = cancel_login(terminal) => return Ok(Flow::Exit(code?)),
            }
        } else {
            connect.await
        };
        match (result, terminal) {
            (Ok(panel), _) if !panel.cookie.is_empty() => return Ok(Flow::Continue(panel)),
            (Ok(panel), Some(terminal)) => return login_form(terminal, store, panel).await,
            (Ok(_), None) => {
                return Err("尚未登录，请在交互终端运行 ely upgrade 完成登录后重试。".into());
            }
            (Err(error), None) => return Err(error),
            (Err(error), Some(terminal)) => {
                terminal.screen(&format!(
                    "Elysian / CLI 登录\n\n{}\n\nr 重试 · Esc 返回\n",
                    safe(&error.to_string())
                ))?;
                loop {
                    match terminal.key().await? {
                        Key::Byte(b'r') => break,
                        Key::Back => return Ok(Flow::Exit(0)),
                        Key::Interrupt => return Ok(Flow::Exit(130)),
                        _ => (),
                    }
                }
            }
        }
    }
}

async fn cancel_login(terminal: &Terminal) -> io::Result<i32> {
    loop {
        match terminal.key().await? {
            Key::Back => return Ok(0),
            Key::Interrupt => return Ok(130),
            _ => (),
        }
    }
}

async fn login_form(terminal: &Terminal, store: &Store, mut panel: Panel) -> Result<Flow<Panel>> {
    let mut fields = [Vec::new(), Vec::new()];
    let mut password = false;
    let mut message = String::new();
    loop {
        let marker = |active| if active { "❯" } else { " " };
        terminal.screen(&format!("Elysian / CLI 登录\n\n{} 用户名：{}\n{} 密码：{}\n{message}\nTab 切换 · Enter 登录 · Esc 返回\n",
            marker(!password), safe(&String::from_utf8_lossy(&fields[0])), marker(password),
            "•".repeat(String::from_utf8_lossy(&fields[1]).chars().count())))?;
        let key = terminal.key().await?;
        let field = &mut fields[usize::from(password)];
        match key {
            Key::Back => return Ok(Flow::Exit(0)),
            Key::Interrupt => return Ok(Flow::Exit(130)),
            Key::Tab => password = !password,
            Key::Down => password = true,
            Key::Up => password = false,
            Key::Byte(value) if value >= 32 && field.len() < 4096 => field.push(value),
            Key::Backspace if !field.is_empty() => {
                let mut start = field.len() - 1;
                while start > 0 && field[start] & 0xc0 == 0x80 {
                    start -= 1;
                }
                field.truncate(start);
            }
            Key::Accept if fields.iter().all(|field| !field.is_empty()) => {
                let (Ok(username), Ok(password)) = (
                    std::str::from_utf8(&fields[0]),
                    std::str::from_utf8(&fields[1]),
                ) else {
                    message = "用户名与密码必须为有效 UTF-8".into();
                    continue;
                };
                terminal.screen("Elysian / CLI 登录\n\n正在登录…\n")?;
                let login = tokio::select! {
                    result = panel.authenticate(username, password) => result,
                    code = cancel_login(terminal) => return Ok(Flow::Exit(code?)),
                };
                match login {
                    Ok(()) => {
                        store.save(
                            "session.json",
                            &Session {
                                base: panel.base.clone(),
                                cookie: panel.cookie.clone(),
                            },
                        )?;
                        return Ok(Flow::Continue(panel));
                    }
                    Err(error) => message = safe(&error.to_string()),
                }
            }
            Key::Accept => message = "请输入用户名与密码".into(),
            _ => (),
        }
    }
}

async fn prepare(
    panel: &Panel,
    info: &Info,
    options: &Options,
    terminal: Option<&Terminal>,
) -> Result<Flow<UpdateInput>> {
    if options.channel == "commit" {
        return Err("仅支持正式发版，请去掉 --channel commit 后重试。".into());
    }
    if info.resource_preflight_version == 0 && options.stops_business() {
        return Err("当前面板不支持更新资源预检，未提交停机授权；请先手动释放负载。".into());
    }
    if info.update_delivery == "precompiled/v1" && options.stops_business() {
        return Err("预编译更新不接受停机清单。".into());
    }
    let source = if options.source.is_empty() {
        "github"
    } else {
        &options.source
    };
    let query = [("source", source), ("channel", "release")];
    let source_label = if source == "gitee" { "Gitee" } else { "GitHub" };
    println!("正在检查更新 · {source_label} · 正式发版");
    let update: Update = panel.get(UPDATE, &query).await?;
    if update.source != source || update.channel != "release" {
        return Err("更新检查响应的来源或策略不匹配，请重新检查。".into());
    }
    if !update.available {
        println!("无需更新：{}", safe(&update.message));
        return Ok(Flow::Exit(0));
    }
    if !matches!(update.target_commit.len(), 40 | 64)
        || !hex(&update.target_commit)
        || update.release_tag.is_empty()
    {
        return Err("检查结果缺少完整目标版本，未提交更新。".into());
    }
    let mut input = UpdateInput {
        source: update.source,
        channel: update.channel,
        target_commit: update.target_commit,
        release_tag: update.release_tag,
        ..UpdateInput::default()
    };
    let delivery = if info.update_delivery == "precompiled/v1" {
        "下载并校验预编译安装包，准备完成后短暂重启。更新失败会恢复原版本。"
    } else {
        "当前更新器在服务器构建新版本。更新失败按维护机制恢复原版本。"
    };
    let mut summary = format!(
        "来源：{source_label} · 正式发版\n当前提交：{}\n目标提交：{}\n正式发版：{}\n\n{}\n\n{delivery}",
        safe(&update.current_commit),
        input.target_commit,
        safe(&input.release_tag),
        safe(&update.message)
    );
    if info.resource_preflight_version > 0 {
        let target = serde_json::json!({"source": input.source, "channel": input.channel, "targetCommit": input.target_commit, "releaseTag": input.release_tag});
        let report = panel.post("/api/panel/update/preflight", &target).await?;
        let resources = resources::select(report, options, terminal).await?;
        let (plan, report) = match resources {
            Flow::Continue(resource) => resource,
            Flow::Exit(code) => return Ok(Flow::Exit(code)),
        };
        summary.push_str("\n\n");
        summary.push_str(&report);
        input.resource_plan = Some(plan);
    }
    if let Some(terminal) = terminal.filter(|_| !options.yes) {
        let mut selected = 0;
        loop {
            match choose(
                terminal,
                "确认更新",
                &summary,
                &["取消更新", "更新并重启"],
                true,
                selected,
            )
            .await?
            {
                Choice::Pick(1) => break,
                Choice::Details(row) => {
                    selected = row;
                    #[derive(Deserialize)]
                    struct Commit {
                        sha: String,
                        time: String,
                        message: String,
                    }
                    let text = match panel
                        .get::<Option<Vec<Commit>>>("/api/panel/commits", &query)
                        .await
                    {
                        Ok(Some(commits)) if !commits.is_empty() => safe(
                            &commits
                                .into_iter()
                                .map(|commit| {
                                    format!(
                                        "{}  {}\n{}\n\n",
                                        commit.sha, commit.time, commit.message
                                    )
                                })
                                .collect::<String>(),
                        ),
                        Ok(_) => "暂无更新说明".into(),
                        Err(error) => safe(&error.to_string()),
                    };
                    if !terminal.text("更新说明", &text).await? {
                        return Ok(Flow::Exit(130));
                    }
                }
                Choice::Interrupt => return Ok(Flow::Exit(130)),
                _ => return Ok(Flow::Exit(0)),
            }
        }
    } else {
        println!("{summary}");
    }
    input.request_id = crate::random_id::uuid_v4()?.replace('-', "");
    Ok(Flow::Continue(input))
}

fn bind_task(store: &Store, state: &mut State, task: Task) -> Result<()> {
    if task.id.is_empty() {
        return Err("更新已响应，但未返回任务编号；保留请求等待核实".into());
    }
    state.task_id = task.id;
    store.save("upgrade.json", state)?;
    Ok(())
}

async fn follow(
    panel: &Panel,
    store: &Store,
    mut state: State,
    monitor: &Monitor<'_>,
    mut interactive: Option<&mut mpsc::Receiver<()>>,
    mut uncertain: bool,
    retry_cli: bool,
) -> Result<i32> {
    let pending_since = Instant::now();
    let mut submit = state.task_id.is_empty();
    let mut retried_cli = false;
    let mut offset = 0;
    while state.task_id.is_empty() {
        if submit {
            match panel.post::<Task>(UPDATE, &state.input).await {
                Ok(task) if !task.id.is_empty() => {
                    bind_task(store, &mut state, task)?;
                    break;
                }
                Err(error)
                    if error
                        .status()
                        .is_some_and(|status| status.is_client_error())
                        && !status_is_uncertain(&error) =>
                {
                    if !uncertain {
                        store.clear("upgrade.json")?;
                        return Err(error.into());
                    }
                    monitor.notice(&error.to_string(), Retry::None)?;
                }
                _ => (),
            }
            uncertain = true;
            monitor.notice("提交结果未确认，正在按原请求编号核实。", Retry::None)?;
        }
        match panel.by_request(&state.input.request_id).await {
            Ok(Some(task)) => {
                bind_task(store, &mut state, task)?;
                break;
            }
            Ok(None) => (),
            Err(error)
                if error.disconnected()
                    || error
                        .status()
                        .is_some_and(|status| status.is_server_error()) => {}
            Err(error) => return Err(error.into()),
        }
        if pending_since.elapsed() >= Duration::from_secs(180) {
            return Err(
                "提交结果仍未确认，恢复记录已保留；再次运行 ely upgrade 核实或重试原请求".into(),
            );
        }
        submit = if let Some(requested) = interactive.as_mut() {
            monitor.notice("提交结果未确认，正在按原请求编号核实。", Retry::Submit)?;
            let retry = tokio::time::timeout(POLL, requested.recv())
                .await
                .is_ok_and(|value| value.is_some());
            monitor.disable_retry();
            retry
        } else {
            sleep(POLL).await;
            false
        };
    }
    loop {
        let report = match panel.report(&state.task_id, offset).await {
            Ok(report) => report,
            Err(error) if error.disconnected() => {
                monitor.notice(
                    "连接暂时中断，正在等待面板恢复；更新任务仍由服务器执行。",
                    Retry::None,
                )?;
                sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let task = report.task;
        if task.id != state.task_id
            || report.next_offset < offset
            || (report.has_more && report.next_offset == offset)
        {
            return Err("维护任务或日志游标响应无效，恢复记录已保留".into());
        }
        offset = report.next_offset;
        monitor.status(&task, &report.logs)?;
        if report.has_more {
            continue;
        }
        match task.state.as_str() {
            "queued" | "running" => {
                sleep(POLL).await;
                continue;
            }
            "succeeded" => (),
            "failed" | "rolled-back" | "recovery-failed" => {
                if task.state != "recovery-failed" {
                    store.clear("upgrade.json")?;
                }
                return Err(format!("{}：{}", state_label(&task.state), task.error).into());
            }
            _ => return Err("维护任务状态无效，恢复记录已保留".into()),
        }
        if let Some(registration) = task.cli_registration {
            if registration.status == "pending" {
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            if registration.status == "failed" {
                let message = format!(
                    "面板已更新，CLI 注册失败：{}；再次运行 ely upgrade 可继续处理",
                    registration.error
                );
                if let Some(requested) = interactive.as_mut() {
                    monitor.notice(&message, Retry::Registration)?;
                    let retry = requested.recv().await.is_some();
                    monitor.disable_retry();
                    if !retry {
                        return Ok(0);
                    }
                    if let Err(error) = panel.retry_registration(&task.id).await {
                        monitor.notice(&error.to_string(), Retry::None)?;
                        sleep(Duration::from_secs(1)).await;
                    }
                } else if retry_cli && !retried_cli {
                    retried_cli = true;
                    panel.retry_registration(&task.id).await?;
                } else {
                    return Err(message.into());
                }
                continue;
            }
        }
        if task.kind == "update" {
            let health: Health = match panel.get("/api/health", &[]).await {
                Err(error) if error.disconnected() => {
                    monitor.notice("任务已完成，等待面板恢复后核对运行版本。", Retry::None)?;
                    sleep(POLL).await;
                    continue;
                }
                result => result?,
            };
            if !health.ok || health.commit.is_empty() || health.commit != task.target_commit {
                return Err(format!(
                    "面板运行版本 {} 未通过目标 {} 的健康核对；恢复指针已保留，请核对任务日志",
                    health.commit, task.target_commit
                )
                .into());
            }
        }
        store.clear("upgrade.json")?;
        println!(
            "{}",
            if task.kind == "update" {
                "面板维护已完成，运行版本已核对。"
            } else {
                "面板维护已完成。"
            }
        );
        return Ok(0);
    }
}

fn status_is_uncertain(error: &panel::Error) -> bool {
    matches!(
        error.status(),
        Some(StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS)
    )
}

fn state_label(state: &str) -> String {
    match state {
        "queued" => "等待执行",
        "running" => "正在执行",
        "succeeded" => "已完成",
        "failed" => "执行失败",
        "rolled-back" => "已恢复原配置或版本",
        "recovery-failed" => "恢复失败，需要在服务器处理",
        _ => state,
    }
    .into()
}

fn phase_label(phase: &str) -> String {
    safe(match phase {
        "downloading-release" => "下载安装包",
        "preparing-release" => "校验并准备新版本",
        "checking" => "检查部署环境",
        "downloading" => "下载源码",
        "building" => "构建新版本",
        "firewall" => "调整防火墙",
        "stopping" => "停止面板",
        "activating" => "切换配置与版本",
        "verifying" => "检查服务健康",
        "finished" => "已结束",
        "preparing-resources" => "准备更新资源",
        "restoring-resources" => "恢复临时停止的业务",
        _ => phase,
    })
}
