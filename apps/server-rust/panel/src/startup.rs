mod agent;
mod docker_tools;
mod network;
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
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    io::{self, Write},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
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
const BUILD_TIME: &str = match option_env!("ELYSIAN_BUILD_TIME") {
    Some(value) => value,
    None => "dev",
};
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

pub fn run(candidate: bool) -> Result<i32> {
    let mut argv = env::args_os();
    let executable = argv.next().unwrap_or_default();
    let args: Vec<_> = argv.collect();
    let command = args.first().and_then(|arg| arg.to_str());
    if !candidate
        && command != Some("release-info")
        && Path::new(&executable).file_name() == Some(OsStr::new("ely"))
    {
        if args.len() == 1 && args[0] == "--version" {
            println!("Elysian CLI（ely）\n版本：{COMMIT}\n构建时间：{BUILD_TIME}");
            return Ok(0);
        }
        if command == Some("resetpwd") {
            no_parameters(&args, "ely resetpwd")?;
            let root = cli_home()?;
            if root == Path::new(INSTALLED_HOME) && !nix::unistd::geteuid().is_root() {
                return Err("需要管理员权限：sudo ely resetpwd".into());
            }
            println!(
                "面板凭据文件：{}\n",
                root.join("config/panel-credentials.json").display()
            );
            return Ok(crate::auth::reset::run(&root, enabled("ELYSIAN_AUTH_DEV")));
        }
        return Err("此 Rust 构建尚未提供完整 ely 命令".into());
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
            serde_json::to_writer(
                &mut stdout,
                &json!({
                    "commit": COMMIT, "buildTime": BUILD_TIME,
                    "os": env::consts::OS, "arch": arch, "runtime": "rust"
                }),
            )?;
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
        return Ok(crate::sqlite_worker::run(
            io::stdin().lock(),
            io::stdout().lock(),
            Path::new(&file),
            enabled("ELYSIAN_SQLITE_CREATE"),
        ));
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
        Some(Ipv4Addr::UNSPECIFIED) => Some(bind_public(config.ports.frontend_port).await?),
        Some(host) => Some(TcpListener::bind((host, config.ports.frontend_port)).await?),
        None => None,
    };
    let public_addr = public.as_ref().map(TcpListener::local_addr).transpose()?;
    let ports = Ports {
        frontend_port: public_addr.map_or(config.ports.frontend_port, |addr| addr.port()),
        backend_port: private_addr.port(),
    };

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
    if public.is_some() {
        panel = panel.with_maintenance(Maintenance::new(&config.root));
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
    let gateway = public_addr
        .map(|addr| Gateway::new(addr.port(), private_addr, stop.clone()))
        .transpose()?;
    let (metrics, sampler) = Metrics::start(&config.root, stop.clone())?;
    let docker = Docker::discover(
        config.docker_mode,
        config.docker_socket.clone(),
        DockerPolicy {
            mount_root: config.docker_mount_root,
            reserved_ports: [22, ports.frontend_port, ports.backend_port],
        },
    )
    .await;
    let agent_pool = if let Some(limits) = agent_limits {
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
        let (pool, runtime) =
            agent::assemble(&config.root, docker.clone(), guard, limits, profiles).await?;
        panel = panel.with_agent(pool.service());
        if let Some(runtime) = runtime {
            panel = panel.with_model_runtime(&runtime);
        }
        Some(pool)
    } else {
        None
    };
    let websites = Websites::new(&config.root, config.caddy_socket.clone(), docker.clone());
    let panel = panel
        .with_docker(docker)
        .with_websites(websites.clone())
        .with_metrics(metrics)
        .with_logs(logs.clone())
        .with_dependencies(Dependencies::new(config.docker_socket, config.caddy_socket));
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
    let (frontends, agent, (), file_result) =
        tokio::join!(frontends, agent, websites.runtimes.close(), file_shutdown);
    frontends??;
    agent?;
    file_result?;
    Ok(())
}

async fn bind_public(port: u16) -> io::Result<TcpListener> {
    match bind_dual_stack(port) {
        Err(error)
            if matches!(
                error.raw_os_error().map(nix::errno::Errno::from_raw),
                Some(nix::errno::Errno::EAFNOSUPPORT | nix::errno::Errno::EADDRNOTAVAIL)
            ) =>
        {
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await
        }
        result => result,
    }
}

fn bind_dual_stack(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}
