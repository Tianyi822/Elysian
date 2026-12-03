mod agent;
mod cli;
mod cli_help;
mod docker_tools;
pub(crate) mod network;
pub use docker_tools::DockerBatchTools;

use crate::{
    auth::Auth,
    docker::{Docker, Mode as DockerMode, Policy as DockerPolicy},
    files::Files,
    gateway::{self, Gateway},
    http::{Assets, Entry, Panel, Ports},
    logs::Logs,
    maintenance::Maintenance,
    metrics::Metrics,
    platform::dependencies::Dependencies,
    websites::Websites,
};
use network::{default_ports, init_ports, read_ports};
use serde_json::json;
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    io::{self, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const COMMIT: &str = match option_env!("ELYSIAN_BUILD_COMMIT") {
    Some(commit) => commit,
    None => "dev",
};
pub(crate) const BUILD_TIME: &str = match option_env!("ELYSIAN_BUILD_TIME") {
    Some(value) => value,
    None => "dev",
};
pub(crate) const RELEASE_TAG: &str = match option_env!("ELYSIAN_RELEASE_TAG") {
    Some(value) => value,
    None => "",
};
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

pub fn run(candidate: bool) -> Result<i32> {
    let mut argv = env::args_os();
    let executable = argv.next().unwrap_or_default();
    let args: Vec<_> = argv.collect();
    let command = args.first().and_then(|arg| arg.to_str());
    if let Some(
        command @ ("docker-firewall-check"
        | "docker-firewall-sync"
        | "docker-firewall-watch"
        | "docker-firewall-remove"),
    ) = command
    {
        if !cfg!(target_os = "linux") || !nix::unistd::geteuid().is_root() {
            return Err("Docker 防火墙命令需要 Linux root".into());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            if command == "docker-firewall-check" {
                if args.len() > 2 {
                    return Err(io::Error::other(
                        "Docker 防火墙预检仅接受本机 Docker socket 路径",
                    ));
                }
                let path = if let Some(path) = args.get(1).filter(|path| !path.is_empty()) {
                    path.clone()
                } else {
                    env_or("ELYSIAN_DOCKER_SOCKET", "/var/run/docker.sock")
                };
                crate::firewall::check(Path::new(&path)).await
            } else {
                if args.len() != 1 {
                    return Err(io::Error::other("Docker 防火墙维护命令不接受额外参数"));
                }
                let mut terminate = signal(SignalKind::terminate())?;
                let mut interrupt = signal(SignalKind::interrupt())?;
                let stop = CancellationToken::new();
                let notified = stop.clone();
                let signals = tokio::spawn(async move {
                    tokio::select! { _ = terminate.recv() => (), _ = interrupt.recv() => () };
                    notified.cancel();
                });
                let result = if command == "docker-firewall-remove" {
                    crate::firewall::remove().await
                } else {
                    crate::firewall::run(command == "docker-firewall-watch", stop).await
                };
                signals.abort();
                result
            }
        })?;
        return Ok(0);
    }
    if !candidate
        && command != Some("release-info")
        && Path::new(&executable).file_name() == Some(OsStr::new("ely"))
    {
        return Ok(cli::run(&args));
    }
    match command {
        Some("__agent-worker") => {
            no_parameters(&args, "Agent Worker")?;
            return Ok(elysian_agent_worker::run(
                io::stdin().lock(),
                io::stdout().lock(),
                io::stderr().lock(),
            ));
        }
        Some("agent-exec-supervisor") => {
            no_parameters(&args, "容器 supervisor")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(elysian_execution::serve())?;
            return Ok(0);
        }
        Some("release-info") if !candidate => {
            no_parameters(&args, "发布信息命令")?;
            let arch = match env::consts::ARCH {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                other => other,
            };
            let mut stdout = io::stdout().lock();
            let mut info = json!({
                "commit": COMMIT, "buildTime": BUILD_TIME,
                "os": env::consts::OS, "arch": arch, "runtime": "rust"
            });
            if !RELEASE_TAG.is_empty() {
                info["releaseTag"] = json!(RELEASE_TAG);
            }
            if cfg!(target_os = "linux") {
                info["dockerFirewall"] = json!("v1");
            }
            serde_json::to_writer(&mut stdout, &info)?;
            writeln!(stdout)?;
            return Ok(0);
        }
        _ => {}
    }
    if command == Some("__sqlite-worker") {
        no_parameters(&args, "SQLite Worker")?;
        if !candidate {
            mode()?;
        }
        let file = env::var_os("ELYSIAN_SQLITE_FILE").unwrap_or_default();
        crate::sqlite_worker::enter_configured_jail()?;
        return Ok(crate::sqlite_worker::run(
            io::stdin().lock(),
            io::stdout().lock(),
            Path::new(&file),
            enabled("ELYSIAN_SQLITE_CREATE"),
        ));
    }
    if !candidate && command == Some("maintenance-resource-version") {
        no_parameters(&args, "维护资源版本")?;
        println!("1");
        return Ok(0);
    }
    if !candidate
        && let Some(
            command @ ("maintenance-worker" | "maintenance-recover" | "maintenance-finalize"),
        ) = command
    {
        mode()?;
        let id = match (command, &args[1..]) {
            ("maintenance-recover", []) => None,
            ("maintenance-worker" | "maintenance-finalize", [id]) => {
                Some(id.to_str().ok_or("任务编号无效")?)
            }
            _ => return Err("维护命令参数无效".into()),
        };
        let root = panel_home()?;
        let socket = env_or("ELYSIAN_DOCKER_SOCKET", "/var/run/docker.sock");
        let socket = Path::new(&socket);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                if command == "maintenance-worker" {
                    crate::maintenance::worker::run(&root, socket, id.expect("validated worker ID"))
                        .await
                } else {
                    crate::maintenance::recovery::run(&root, socket, id).await
                }
            })?;
        return Ok(0);
    }
    if !candidate
        && let Some(
            command @ ("maintenance-install-check"
            | "maintenance-bootstrap"
            | "maintenance-bootstrap-save"
            | "maintenance-bootstrap-restore"),
        ) = command
    {
        mode()?;
        let root = panel_home()?;
        let ports = read_ports(&root)?;
        let operands = &args[1..];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            use crate::firewall::panel_ports;
            match (command, operands) {
                ("maintenance-bootstrap", []) => panel_ports::bootstrap(ports).await,
                ("maintenance-bootstrap-save", [path]) => {
                    panel_ports::save(ports, Path::new(path)).await
                }
                ("maintenance-bootstrap-restore", [path]) => {
                    panel_ports::restore(Path::new(path)).await
                }
                ("maintenance-install-check", [] | [_]) => {
                    let early = operands
                        .first()
                        .is_some_and(|arg| arg == "--before-platform-dependencies");
                    if !operands.is_empty() && !early {
                        return Err(io::Error::other(
                            "安装预检仅接受 --before-platform-dependencies 阶段参数",
                        ));
                    }
                    let socket = env_or("ELYSIAN_DOCKER_SOCKET", "/var/run/docker.sock");
                    crate::maintenance::install::check(&root, Path::new(&socket), ports, early)
                        .await
                }
                ("maintenance-install-check", _) => Err(io::Error::other(
                    "安装预检仅接受 --before-platform-dependencies 阶段参数",
                )),
                ("maintenance-bootstrap", _) => Err(io::Error::other("维护引导命令不接受额外参数")),
                _ => Err(io::Error::other("防火墙引导备份命令需要文件路径")),
            }
        })?;
        return Ok(0);
    }
    if !candidate && matches!(command, Some("panel-ports" | "panel-init")) {
        let command = command.unwrap();
        no_parameters(&args, command)?;
        mode()?;
        let root = panel_home()?;
        if command == "panel-init" {
            init_ports(&root)?;
        } else {
            let ports = read_ports(&root)?;
            println!("{} {}", ports.frontend_port, ports.backend_port);
        }
        return Ok(0);
    }
    if !candidate && command == Some("resetpwd") {
        no_parameters(&args, "resetpwd")?;
        mode()?;
        return Ok(crate::auth::reset::run(
            &panel_home()?,
            enabled("ELYSIAN_AUTH_DEV"),
        ));
    }

    let config = if candidate {
        Config::candidate(&args)?
    } else {
        if !args.is_empty() {
            return Err("未知 Elysian 命令".into());
        }
        Config::production()?
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(config))?;
    Ok(0)
}

fn no_parameters(args: &[OsString], command: &str) -> Result<()> {
    if args.len() != 1 {
        return Err(format!("{command}不接受额外参数").into());
    }
    Ok(())
}

fn enabled(key: &str) -> bool {
    env::var_os(key).as_deref() == Some(OsStr::new("1"))
}

fn env_or(key: &str, default: &str) -> OsString {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.into())
}

fn panel_home() -> Result<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or("无法解析用户主目录：HOME 未设置")?;
    Ok(PathBuf::from(home).join(".Elysian"))
}

const INSTALLED_HOME: &str = "/var/lib/elysian/.Elysian";

fn cli_home() -> Result<PathBuf> {
    if let Some(path) = env::var_os("ELYSIAN_PANEL_HOME").filter(|value| !value.is_empty()) {
        return Ok(path.into());
    }
    if Path::new(INSTALLED_HOME).exists() {
        return Ok(INSTALLED_HOME.into());
    }
    panel_home()
}

fn mode() -> Result<bool> {
    let bare_metal = enabled("ELYSIAN_BARE_METAL");
    if bare_metal && enabled("ELYSIAN_DOCKER") {
        return Err(
            "ELYSIAN_DOCKER=1 与 ELYSIAN_BARE_METAL=1 不能同时设置，请只声明一种运行模式".into(),
        );
    }
    Ok(bare_metal)
}

fn docker_mode(bare_metal: bool) -> DockerMode {
    if bare_metal {
        DockerMode::Host
    } else if enabled("ELYSIAN_DOCKER") && Path::new("/.dockerenv").exists() {
        DockerMode::Container
    } else {
        DockerMode::Demo
    }
}

struct Config {
    candidate: bool,
    root: PathBuf,
    ports: Ports,
    listen_host: String,
    public_host: Option<Ipv4Addr>,
    auth_dev: bool,
    secure_cookie: bool,
    docker_socket: PathBuf,
    docker_mode: DockerMode,
    docker_mount_root: String,
    caddy_socket: PathBuf,
}

impl Config {
    fn production() -> Result<Self> {
        let bare_metal = mode()?;
        let root = panel_home()?;
        let ports = if bare_metal {
            read_ports(&root)?
        } else {
            default_ports()
        };
        let listen_host = if bare_metal {
            "127.0.0.1".into()
        } else {
            env_or("ELYSIAN_LISTEN_HOST", "127.0.0.1")
                .into_string()
                .map_err(|_| "ELYSIAN_LISTEN_HOST 无效")?
        };
        Ok(Self {
            candidate: false,
            root,
            ports,
            listen_host,
            public_host: bare_metal.then_some(Ipv4Addr::UNSPECIFIED),
            auth_dev: enabled("ELYSIAN_AUTH_DEV"),
            secure_cookie: enabled("ELYSIAN_COOKIE_SECURE"),
            docker_socket: env_or("ELYSIAN_DOCKER_SOCKET", "/var/run/docker.sock").into(),
            docker_mode: docker_mode(bare_metal),
            docker_mount_root: env_or("ELYSIAN_DOCKER_MOUNT_ROOT", "/srv")
                .to_string_lossy()
                .into_owned(),
            caddy_socket: env_or("ELYSIAN_CADDY_SOCKET", "/run/caddy/admin.sock").into(),
        })
    }

    fn candidate(args: &[OsString]) -> Result<Self> {
        let bare_metal = mode()?;
        let [root, public, private] = args else {
            return Err(
                "用法：elysian-candidate <测试数据目录> <公开入口端口> <私有入口端口>".into(),
            );
        };
        let root = PathBuf::from(root).canonicalize()?;
        if !root.is_dir() {
            return Err("测试数据目录不可用".into());
        }
        let frontend_port = public.to_str().ok_or("公开入口端口无效")?.parse()?;
        let backend_port = private.to_str().ok_or("私有入口端口无效")?.parse()?;
        Ok(Self {
            candidate: true,
            root,
            ports: Ports {
                frontend_port,
                backend_port,
            },
            listen_host: "127.0.0.1".into(),
            public_host: Some(Ipv4Addr::LOCALHOST),
            auth_dev: false,
            secure_cookie: false,
            docker_socket: env_or("ELYSIAN_DOCKER_SOCKET", "/var/run/docker.sock").into(),
            docker_mode: docker_mode(bare_metal),
            docker_mount_root: env_or("ELYSIAN_DOCKER_MOUNT_ROOT", "/srv")
                .to_string_lossy()
                .into_owned(),
            caddy_socket: env_or("ELYSIAN_CADDY_SOCKET", "/run/caddy/admin.sock").into(),
        })
    }
}

async fn serve(config: Config) -> Result<()> {
    let assets = Assets::embedded();
    if !assets.contains_index() {
        return Err("构建时需指定含 index.html 的 ELYSIAN_WEB_DIST".into());
    }
    let agent_limits = (config.docker_mode != DockerMode::Demo)
        .then(|| agent::limits(&config.root))
        .transpose()?;
    let private =
        TcpListener::bind((config.listen_host.as_str(), config.ports.backend_port)).await?;
    let private_addr = private.local_addr()?;
    let public = match config.public_host {
        Some(Ipv4Addr::UNSPECIFIED) => {
            Some(gateway::bind_public(config.ports.frontend_port).await?)
        }
        Some(host) => Some(TcpListener::bind((host, config.ports.frontend_port)).await?),
        None => None,
    };
    let public_addr = public.as_ref().map(TcpListener::local_addr).transpose()?;
    let ports = Ports {
        frontend_port: public_addr.map_or(config.ports.frontend_port, |addr| addr.port()),
        backend_port: private_addr.port(),
    };
    if cfg!(target_os = "linux") && !config.candidate && config.docker_mode == DockerMode::Host {
        crate::firewall::start(&config.docker_socket)
            .await
            .map_err(|error| io::Error::other(format!("Docker 发布端口接管失败：{error}")))?;
    }

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let created = !config.candidate && Auth::first_boot(&config.root, config.auth_dev)?;
    let logs = Logs::open(&config.root);
    if created {
        logs.runtime("info", "server.lifecycle", "面板初始密码已生成（admin）");
    }
    let mut panel = Panel::open(
        &config.root,
        config.auth_dev,
        config.secure_cookie,
        assets,
        ports,
        COMMIT.into(),
    )?;
    let mut installed_maintenance = None;
    let mut maintenance = Maintenance::new(&config.root);
    if public.is_some() && !config.candidate && config.docker_mode == DockerMode::Host {
        maintenance = maintenance.installed(&config.docker_socket);
        installed_maintenance = Some(maintenance.clone());
    }
    panel = panel.with_maintenance(maintenance.clone());
    if config.docker_mode != DockerMode::Demo {
        panel = panel.with_terminals();
        let mut worker = crate::sqlite_worker::process::Options::current()?;
        worker.identity = Some((2001, 2001));
        panel = panel.with_sqlite(&config.root, worker);
    }
    let files = if config.docker_mode != DockerMode::Demo {
        let home = env_or("HOME", "/root");
        let files = Files::new(Path::new(&home), &config.root);
        panel = panel.with_files(files.clone());
        Some(files)
    } else {
        None
    };
    let stop = CancellationToken::new();
    let cli_registration = installed_maintenance.map(|maintenance| {
        let stop = stop.clone();
        tokio::spawn(async move {
            loop {
                if stop.is_cancelled() {
                    break;
                }
                match maintenance.register_committed_cli(None, COMMIT).await {
                    Err(crate::maintenance::operations::Error::Conflict) => (),
                    Err(error) => {
                        eprintln!("Elysian CLI 注册：{error:?}");
                        break;
                    }
                    Ok(_) => break,
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => (),
                }
            }
        })
    });
    let gateway = public_addr
        .map(|addr| Gateway::new(addr.port(), private_addr, stop.clone()))
        .transpose()?;
    let (metrics, sampler) = Metrics::start(&config.root, stop.clone())?;
    let users = (cfg!(target_os = "linux") && config.docker_mode != DockerMode::Demo)
        .then(crate::security::users::Users::default);
    let firewall = if cfg!(target_os = "linux") && config.docker_mode != DockerMode::Demo {
        let host = config.docker_mode == DockerMode::Host;
        let entry = if host {
            ports.frontend_port
        } else {
            ports.backend_port
        };
        let service = crate::firewall::Service::open(
            &config.root,
            ports.frontend_port,
            ports.backend_port,
            entry,
            host,
        );
        if !config.candidate {
            service
                .restore()
                .await
                .map_err(|error| io::Error::other(error.message))?;
        }
        Some(service)
    } else {
        None
    };
    let ssh = users.as_ref().map(|users| {
        use crate::security::ssh::{Mode, Ssh};
        let mode = match config.docker_mode {
            DockerMode::Host => Mode::BareMetal,
            _ => Mode::Docker,
        };
        Ssh::new(&config.root, mode, users.clone(), firewall.clone())
    });
    let provision = provision_barrier(&config.root);
    if config.docker_mode != DockerMode::Demo
        && let Err(error) = provision.initialize()
    {
        logs.runtime(
            "error",
            "database.provision",
            &format!("数据库部署账本不可用：{error}"),
        );
    }
    let docker = Docker::discover_with_state(
        config.docker_mode,
        config.docker_socket.clone(),
        DockerPolicy {
            mount_root: config.docker_mount_root.clone(),
            reserved_ports: [22, ports.frontend_port, ports.backend_port],
        },
        &config.root,
        provision.clone(),
    )
    .await;
    let databases =
        crate::database::containers::Service::new(&config.root, docker.clone(), firewall.clone())
            .map(|service| std::sync::Arc::new(service.with_provision(provision)));
    let firewall_watch = tokio::spawn({
        let (docker, stop, logs) = (docker.clone(), stop.clone(), logs.clone());
        async move { docker.watch_firewall(stop, logs).await }
    });
    let websites = Arc::new(Websites::new(
        &config.root,
        config.caddy_socket.clone(),
        docker.clone(),
        firewall.clone(),
    ));
    let website_tools = websites.available();
    if website_tools && let Err(error) = websites.recover_sources().await {
        logs.runtime("error", "websites.sources", &error.to_string());
    }
    let container_apps = Arc::new(crate::container_apps::Service::new(
        &config.root,
        Path::new(&config.docker_mount_root),
    ));
    if !config.candidate
        && let Err(error) = container_apps.recover_builds(logs.clone()).await
    {
        logs.runtime("error", "container-apps.builds", &error.to_string());
    }
    let dependencies = Dependencies::new(config.docker_socket.clone(), config.caddy_socket.clone());
    let agent_pool = if let Some(limits) = agent_limits {
        let host_tools = crate::tools::HostTools {
            dependencies: Some(dependencies.clone()),
            logs: Some(logs.clone()),
            firewall: firewall.clone(),
            web: true,
            panel: Some(crate::tools::PanelReads {
                maintenance,
                ports,
                commit: COMMIT,
            }),
        };
        let mcp_path = config.root.join("config/agent/mcp-servers.json");
        let mcp =
            match tokio::task::spawn_blocking(move || crate::mcp::Store::open(&mcp_path)).await? {
                Ok(store) => {
                    let store = Arc::new(store);
                    panel = panel.with_mcp(store.clone());
                    Some(store)
                }
                Err(error) => {
                    logs.runtime("error", "agent.mcp", error.message);
                    None
                }
            };
        let skills_path = config.root.join("config/agent/skills.json");
        let packages = config.root.join("data/skills");
        let skills = match tokio::task::spawn_blocking(move || {
            crate::skills::Store::open(&skills_path, &packages)
        })
        .await?
        {
            Ok(store) => {
                let store = Arc::new(store);
                panel = panel.with_skills(store.clone());
                Some(store)
            }
            Err(error) => {
                logs.runtime("error", "agent.skills", error.message);
                None
            }
        };
        let panel_root = config.root.clone();
        let mount_root = config.docker_mount_root.clone();
        let execution_config = match tokio::task::spawn_blocking(move || {
            crate::execution_config::Store::open_in_panel(&panel_root, Path::new(&mount_root))
        })
        .await?
        {
            Ok(store) => {
                let store = Arc::new(store);
                panel = panel.with_execution_config(store.clone());
                Some(store)
            }
            Err(error) => {
                logs.runtime("error", "agent.execution", error.message);
                None
            }
        };
        let guard =
            (config.docker_mode == DockerMode::Host).then(|| Maintenance::new(&config.root));
        let profiles =
            match crate::harness::model::Store::open(&config.root.join("config/agent/models.json"))
            {
                Ok(store) => {
                    panel = panel.with_model_profiles(store.clone());
                    Some(store)
                }
                Err(error) => {
                    logs.runtime("error", "agent.models", &error.to_string());
                    None
                }
            };
        let agent_files = files.clone().map(crate::tools::FileTools::from_dispatch);
        let agent_file_tools = agent_files.is_some() && execution_config.is_some();
        let agent_security = ssh
            .clone()
            .zip(users.clone())
            .map(|(ssh, users)| crate::tools::SecurityTools::new(ssh, users));
        let security_tools = agent_security.is_some();
        let execution_engine = if docker.service().is_some() {
            match std::env::current_exe().and_then(|exe| {
                elysian_execution::engine::Engine::new(config.docker_socket.clone(), exe)
                    .map_err(io::Error::other)
            }) {
                Ok(engine) => Some(engine.with_mount_root(config.docker_mount_root.clone().into())),
                Err(error) => {
                    logs.runtime("error", "agent.mcp.execution", &error.to_string());
                    None
                }
            }
        } else {
            None
        };
        let (mut pool, runtime, extensions, execution_recovery) = agent::assemble(
            &config.root,
            docker.clone(),
            guard,
            limits,
            profiles,
            agent::DomainServices {
                files: agent_files,
                security: agent_security,
                firewall: firewall.clone(),
                databases: databases.clone(),
                websites: website_tools.then(|| websites.clone()),
                apps: container_apps.clone(),
                host_tools: host_tools.clone(),
                skills,
                mcp,
                execution_socket: config.docker_socket.clone(),
                execution_engine: execution_engine.clone(),
                execution_config,
            },
        )
        .await?;
        if let Some(error) = execution_recovery {
            logs.runtime("error", "agent.execution.recovery", &error.to_string());
        } else if let Some(engine) = execution_engine {
            panel = panel.with_mcp_engine(engine);
        }
        let recovery = Some(Arc::new(agent::TaskDomains {
            databases: databases.clone(),
            legacy_database_state: config.root.join("state"),
            websites: website_tools.then(|| websites.clone()),
            apps: container_apps.clone(),
            docker: docker.clone(),
        })
            as Arc<dyn crate::harness::reconciliation::DomainTasks>);
        if let Some(domain) = &recovery {
            pool.watch_task_reconciliations(domain.clone());
        }
        panel = panel
            .with_agent(pool.service())
            .with_agent_task_recovery(recovery);
        let (snapshot, environment, catalog) = crate::harness::chat::current_resolver(
            crate::tools::CurrentTools {
                docker: true,
                docker_lifecycle: docker.service().is_some(),
                security: security_tools,
                databases: databases.is_some(),
                websites: website_tools,
                apps: true,
                files: agent_file_tools,
                host_tools,
            },
            Some(extensions),
        )?;
        panel = panel.with_agent_tool_catalog(catalog);
        if let Some(runtime) = runtime {
            panel = panel
                .with_model_runtime(&runtime)
                .with_chat_snapshot(snapshot)
                .with_chat_environment(environment);
        }
        Some(pool)
    } else {
        None
    };
    let panel = panel
        .with_docker(docker.clone())
        .with_container_apps(container_apps.clone())
        .with_firewall(firewall.clone())
        .with_database_service(databases)
        .with_users(users.clone())
        .with_ssh(ssh)
        .with_websites(websites.clone())
        .with_metrics(metrics)
        .with_logs(logs.clone())
        .with_dependencies(dependencies);
    if config.candidate {
        println!(
            "Rust 候选服务 public={} private={private_addr}",
            public_addr.unwrap()
        );
        logs.runtime("info", "server.lifecycle", "Elysian Rust 候选服务已启动");
    } else {
        let started = format!("Elysian server 已监听 http://{private_addr}");
        println!("{started}");
        logs.runtime(
            "info",
            "server.lifecycle",
            &format!("Elysian 服务已启动：http://{private_addr}"),
        );
    }
    let servers = async {
        if let Some((public, gateway)) = public.zip(gateway) {
            let private_stop = CancellationToken::new();
            tokio::try_join!(
                async {
                    let result = gateway::serve(public, gateway.public(), stop.clone()).await;
                    private_stop.cancel();
                    result?;
                    gateway.finish().await;
                    Ok::<_, io::Error>(())
                },
                gateway::serve(
                    private,
                    panel.private_router(gateway.clone()),
                    private_stop.clone()
                )
            )
            .map(|_| ())
        } else {
            gateway::serve(private, panel.router(Entry::Single), stop.clone()).await
        }
    };
    tokio::pin!(servers);
    let served = tokio::select! {
        result = &mut servers => Some(result),
        _ = interrupt.recv() => None,
        _ = terminate.recv() => None,
    };
    if let Err(error) = panel.close_terminals().await {
        logs.runtime(
            "warning",
            "server.lifecycle",
            &format!("关闭终端会话：{error}"),
        );
    }
    stop.cancel();
    if let Some(pool) = &agent_pool {
        pool.stop();
    }
    let frontends = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        let server = async {
            match served {
                Some(result) => result,
                None => servers.await,
            }
        };
        let (served, sampling) = tokio::join!(server, sampler);
        if let Some(registration) = cli_registration {
            registration.await?;
        }
        if let Some(service) = &firewall {
            service.close().await;
        }
        served?;
        sampling?;
        Ok::<_, io::Error>(())
    });
    let agent = async {
        if let Some(pool) = agent_pool {
            // A callback can use the full cancellation grace before its Worker is reaped.
            tokio::time::timeout(Duration::from_secs(20), pool.close()).await??;
        }
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    };
    let file_shutdown = async {
        if let Some(files) = &files {
            tokio::time::timeout(SHUTDOWN_TIMEOUT, files.close_transfers()).await?;
        }
        Ok::<(), tokio::time::error::Elapsed>(())
    };
    let (frontends, agent, (), file_result, (), (), firewall, ()) = tokio::join!(
        frontends,
        agent,
        websites.close(),
        file_shutdown,
        docker.close(),
        container_apps.close_builds(),
        firewall_watch,
        panel.close_skills()
    );
    if let Some(users) = &users {
        users.close().await;
    }
    frontends??;
    firewall?;
    agent?;
    file_result?;
    Ok(())
}

pub async fn discover_docker(
    mode: DockerMode,
    socket: PathBuf,
    policy: DockerPolicy,
    root: &Path,
) -> Docker {
    Docker::discover_with_state(mode, socket, policy, root, provision_barrier(root)).await
}

fn provision_barrier(root: &Path) -> std::sync::Arc<crate::database::ProvisionBarrier> {
    std::sync::Arc::new(crate::database::ProvisionBarrier::new(
        root.join("state/agent-database-provisions"),
    ))
}
