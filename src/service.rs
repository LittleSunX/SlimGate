use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::RwLock;
use slimgate::{config::Config, locale::Language, proxy::Runtime, telemetry::Telemetry};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("telemetry.sqlite3")
}

struct Service {
    address: SocketAddr,
    language: Language,
    stop: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
    reload: Option<JoinHandle<()>>,
    maintenance: [JoinHandle<()>; 2],
    telemetry: Telemetry,
    instance: String,
    writer: std::thread::JoinHandle<()>,
}

impl Service {
    async fn start(
        path: &Path,
        data_dir: &Path,
        session: Option<String>,
        language: Language,
    ) -> Result<Self> {
        let config = Config::load(path).with_context(|| {
            format!(
                "{} {}",
                language.text("Could not load", "无法加载"),
                path.display()
            )
        })?;
        warn_mixed_routes(&config, language);
        let configured = config.server.listen;
        let address = if session.is_some() {
            let ip = if configured.ip().is_loopback() {
                configured.ip()
            } else {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            };
            SocketAddr::new(ip, 0)
        } else {
            configured
        };
        let listener = TcpListener::bind(address).await.with_context(|| {
            format!(
                "{} {address}",
                language.text("Could not listen on", "无法监听")
            )
        })?;
        create_data_dir(data_dir, language)?;
        let (telemetry, writer) =
            Telemetry::start_with_storage(&db_path(data_dir), &config.storage)
                .context(language.text("Could not initialize telemetry", "无法初始化统计数据库"))?;
        let runtime = Runtime::new(
            config,
            data_dir.to_owned(),
            Some(telemetry.clone()),
            session.clone(),
        )?;
        let reload = match watch_config(
            path,
            configured,
            runtime.clone(),
            telemetry.clone(),
            language,
        ) {
            Ok(task) => Some(task),
            Err(error) => {
                tracing::warn!(%error, "{}", language.text("Configuration hot reload is unavailable", "配置热重载不可用"));
                None
            }
        };
        let app = runtime.app();
        let address = listener.local_addr()?;
        let instance = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let health = tokio::spawn({
            let telemetry = telemetry.clone();
            let instance = instance.clone();
            let runtime = runtime.clone();
            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    telemetry.publish_health(&instance, runtime.provider_health());
                }
            }
        });
        let storage = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let runtime = runtime.clone();
                if let Err(error) =
                    tokio::task::spawn_blocking(move || runtime.maintain_storage()).await
                {
                    tracing::warn!(%error, "Compression storage maintenance ended unexpectedly");
                }
            }
        });
        let (stop, stopping) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stopping.await;
                })
                .await
        });
        tracing::info!(listen = %address, session = session.as_deref(), "{}", language.text("SlimGate is listening", "SlimGate 正在监听"));
        Ok(Self {
            address,
            language,
            stop,
            server,
            reload,
            maintenance: [health, storage],
            telemetry,
            instance,
            writer,
        })
    }

    async fn finish(self) -> Result<()> {
        let Self {
            language,
            stop,
            mut server,
            reload,
            maintenance,
            telemetry,
            instance,
            writer,
            ..
        } = self;
        if let Some(reload) = reload {
            reload.abort();
            let _ = reload.await;
        }
        for task in maintenance {
            task.abort();
            let _ = task.await;
        }
        let _ = stop.send(());
        let served = match timeout(Duration::from_secs(5), &mut server).await {
            Ok(served) => Some(served),
            Err(_) => {
                server.abort();
                let _ = server.await;
                tracing::warn!(
                    "{}",
                    language.text(
                        "Timed out waiting for active connections to close",
                        "等待活动连接关闭超时"
                    )
                );
                None
            }
        };
        telemetry.remove_health(&instance).await;
        telemetry.shutdown().await;
        let joined = tokio::task::spawn_blocking(move || writer.join().is_ok()).await?;
        anyhow::ensure!(
            joined,
            "{}",
            language.text(
                "The telemetry writer ended unexpectedly",
                "统计写入线程意外退出"
            )
        );
        if let Some(result) = served {
            result??;
        }
        Ok(())
    }
}

fn create_data_dir(path: &Path, language: Language) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).with_context(|| {
        format!(
            "{} {}",
            language.text("Could not create", "无法创建"),
            path.display()
        )
    })
}

fn watch_config(
    path: &Path,
    listen: SocketAddr,
    runtime: Arc<Runtime>,
    telemetry: Telemetry,
    language: Language,
) -> Result<JoinHandle<()>> {
    let path = std::path::absolute(path)?;
    let targets = watched_files(&path)?;
    let watched = Arc::new(RwLock::new(targets.clone()));
    let event_targets = watched.clone();
    let (events, mut changes) = mpsc::channel(1);
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(
        move |result: notify::Result<Event>| match result {
            Ok(event)
                if !event.kind.is_access()
                    && event.paths.iter().any(|path| {
                        event_targets
                            .read()
                            .iter()
                            .any(|target| target.matches(path))
                    }) =>
            {
                let _ = events.try_send(());
            }
            Err(error) => {
                tracing::warn!(%error, "{}", language.text("Could not watch configuration", "无法监视配置文件"))
            }
            _ => {}
        },
    )?;
    update_watches(&mut watcher, &[], &targets)?;
    Ok(tokio::spawn(async move {
        while changes.recv().await.is_some() {
            sleep(Duration::from_millis(100)).await;
            while changes.try_recv().is_ok() {}
            let source = path.clone();
            match tokio::task::spawn_blocking(move || {
                (Config::load(&source), watched_files(&source))
            })
            .await
            {
                Ok((result, targets)) => {
                    if let Ok(targets) = targets {
                        let previous = watched.read().clone();
                        if let Err(error) = update_watches(&mut watcher, &previous, &targets) {
                            tracing::warn!(%error, "Could not refresh configuration watches");
                        } else {
                            *watched.write() = targets;
                        }
                    }
                    let config = match result {
                        Ok(config) => config,
                        Err(error) => {
                            tracing::warn!(%error, "{}", language.text("Kept the previous configuration after a reload error", "配置重载失败，继续使用原配置"));
                            continue;
                        }
                    };
                    warn_mixed_routes(&config, language);
                    if config.server.listen != listen {
                        tracing::info!(listen = %config.server.listen, "{}", language.text("Listen address will take effect after restart", "监听地址将在重启后生效"));
                    }
                    let storage = config.storage.clone();
                    runtime.reload(config);
                    telemetry.update_storage(&storage).await;
                    tracing::info!(
                        "{}",
                        language.text(
                            "Reloaded SlimGate configuration",
                            "已重新加载 SlimGate 配置"
                        )
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, "{}", language.text("Configuration reload task ended unexpectedly", "配置重载任务意外退出"))
                }
            }
        }
    }))
}

#[derive(Clone)]
struct WatchedFile {
    directory: PathBuf,
    name: OsString,
}

impl WatchedFile {
    fn matches(&self, path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| native_name_eq(&self.name, name))
            && path.parent().is_some_and(|parent| {
                native_name_eq(self.directory.as_os_str(), parent.as_os_str())
                    || fs::canonicalize(parent).is_ok_and(|parent| {
                        native_name_eq(self.directory.as_os_str(), parent.as_os_str())
                    })
            })
    }
}

fn watched_files(path: &Path) -> io::Result<Vec<WatchedFile>> {
    watched_files_with(path, |path| fs::canonicalize(path))
}

fn watched_files_with(
    path: &Path,
    canonicalize: impl Fn(&Path) -> io::Result<PathBuf>,
) -> io::Result<Vec<WatchedFile>> {
    let file = |path: &Path| -> io::Result<WatchedFile> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "configuration path must name a file",
            ));
        };
        Ok(WatchedFile {
            directory: canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()),
            name: name.to_owned(),
        })
    };
    let mut targets = vec![file(path)?];
    if let Ok(resolved) = canonicalize(path)
        && !targets[0].matches(&resolved)
    {
        targets.push(file(&resolved)?);
    }
    Ok(targets)
}

fn update_watches(
    watcher: &mut RecommendedWatcher,
    old: &[WatchedFile],
    new: &[WatchedFile],
) -> notify::Result<()> {
    let parent_paths = |files: &[WatchedFile]| {
        files
            .iter()
            .map(|file| file.directory.clone())
            .collect::<std::collections::HashSet<_>>()
    };
    let old = parent_paths(old);
    let new = parent_paths(new);
    let mut added = Vec::new();
    for directory in new.difference(&old) {
        if let Err(error) = watcher.watch(directory, RecursiveMode::NonRecursive) {
            for directory in added {
                let _ = watcher.unwatch(directory);
            }
            return Err(error);
        }
        added.push(directory);
    }
    for directory in old.difference(&new) {
        let _ = watcher.unwatch(directory);
    }
    Ok(())
}

#[cfg(windows)]
fn native_name_eq(left: &OsStr, right: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    if left == right {
        return true;
    }
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // Windows paths are short enough for the lengths required by CompareStringOrdinal.
    unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        ) == CSTR_EQUAL
    }
}

#[cfg(not(windows))]
fn native_name_eq(left: &OsStr, right: &OsStr) -> bool {
    left == right
}

fn warn_mixed_routes(config: &Config, language: Language) {
    for (route, rule) in config.mixed_protocol_routes() {
        tracing::warn!(route, model = %rule.match_model, "{}", language.text(
            "Route contains multiple protocols. Failover stays within the incoming request protocol.",
            "路由混合了多种协议。故障切换只在请求所属的协议内进行。",
        ));
    }
}

pub async fn foreground(
    path: &Path,
    data_dir: &Path,
    notify_ready: bool,
    language: Language,
) -> Result<()> {
    let service = Service::start(path, data_dir, None, language).await?;
    if notify_ready {
        println!("{}", service.address);
        io::stdout().flush()?;
    }
    shutdown(language).await;
    service.finish().await
}

pub async fn background(path: &Path, data_dir: &Path, language: Language) -> Result<()> {
    create_data_dir(data_dir, language)?;
    let log_path = data_dir.join("slimgate.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| {
            format!(
                "{} {}",
                language.text("Could not open", "无法打开"),
                log_path.display()
            )
        })?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .arg("--config")
        .arg(path)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--lang", language.tag(), "start", "--notify-ready"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log));
    detach(&mut command)
        .context(language.text("Could not detach from the terminal", "无法脱离终端"))?;
    let mut child = Command::from(command).spawn().context(language.text(
        "Could not launch SlimGate in the background",
        "无法在后台启动 SlimGate",
    ))?;
    let pid = child
        .id()
        .context(language.text("The background process already exited", "后台进程已经退出"))?;
    let mut line = String::new();
    let stdout = child.stdout.take().context(language.text(
        "Could not read the background process status",
        "无法读取后台进程状态",
    ))?;
    let mut reader = BufReader::new(stdout);
    let ready = timeout(Duration::from_secs(15), reader.read_line(&mut line)).await;
    if !matches!(ready, Ok(Ok(read)) if read > 0) || line.trim().parse::<SocketAddr>().is_err() {
        let _ = child.kill().await;
        bail!(
            "{} {}",
            language.text(
                "The background process did not start. See",
                "后台进程启动失败，详情见"
            ),
            log_path.display()
        );
    }
    let address = line.trim();
    let log_path = log_path.display();
    match language {
        Language::English => {
            println!("SlimGate is listening at {address} (PID {pid}). Log: {log_path}")
        }
        Language::SimplifiedChinese => {
            println!("SlimGate 正在监听 {address}（PID {pid}）。日志位于 {log_path}")
        }
    }
    Ok(())
}

#[cfg(unix)]
fn detach(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    // setsid is async-signal-safe and creates a session detached from the terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(())
}

#[cfg(windows)]
fn detach(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::{
        Foundation::{
            ERROR_INVALID_HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        },
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };

    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // The daemon gets private standard streams. Clear inheritance on the
        // original handles so its parent can finish reading redirected output.
        let handle = unsafe { GetStdHandle(stream) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INVALID_HANDLE as i32) {
                return Err(error);
            }
        }
    }

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    Ok(())
}

pub async fn wrap(
    path: &Path,
    data_dir: &Path,
    args: &[OsString],
    language: Language,
) -> Result<i32> {
    let (program, args) = args.split_first().context(language.text(
        "Provide an Agent command to wrap",
        "请提供要启动的 Agent 命令",
    ))?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let session = format!("wrap-{timestamp}-{}", std::process::id());
    let service = Service::start(path, data_dir, Some(session), language).await?;
    let base = format!("http://{}", service.address);
    let result = run_agent(program, args, &base, language).await;
    let stopped = service.finish().await;
    let status = result?;
    stopped?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
    }
    #[cfg(not(unix))]
    Ok(status.code().unwrap_or(1))
}

async fn run_agent(
    program: &OsString,
    args: &[OsString],
    base: &str,
    language: Language,
) -> Result<ExitStatus> {
    // The agent shares the foreground process group and handles Ctrl+C itself.
    #[cfg(unix)]
    let (_interrupt, mut terminate) = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    #[cfg(windows)]
    let _interrupt = tokio::signal::windows::ctrl_c().ok();
    let mut child = Command::new(program)
        .args(args)
        .env("ANTHROPIC_BASE_URL", base)
        .env("OPENAI_BASE_URL", format!("{base}/v1"))
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "{} {program:?}",
                language.text("Could not start", "无法启动")
            )
        })?;
    #[cfg(unix)]
    return Ok(tokio::select! {
        result = child.wait() => result?,
        _ = terminate.recv() => {
            if let Some(pid) = child.id() {
                // This is the live child PID returned by spawn.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            }
            match timeout(Duration::from_secs(2), child.wait()).await {
                Ok(result) => result?,
                Err(_) => {
                    child.kill().await?;
                    child.wait().await?
                }
            }
        }
    });
    #[cfg(not(unix))]
    Ok(child.wait().await?)
}

async fn shutdown(language: Language) {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::debug!(%error, "{}", language.text("Ctrl+C listener unavailable", "无法监听 Ctrl+C"));
        // Detached Windows processes have no console control events.
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watches_absolute_config_path_when_canonicalization_is_denied() -> io::Result<()> {
        let path = std::path::absolute("config/config.yaml")?;
        let targets = watched_files_with(&path, |_| Err(io::ErrorKind::PermissionDenied.into()))?;

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].directory.as_path(), path.parent().unwrap());
        #[cfg(windows)]
        assert!(targets[0].matches(&path.with_file_name("Config.yaml")));
        assert!(targets[0].matches(&path));
        assert!(!targets[0].matches(&path.with_file_name("other.yaml")));
        Ok(())
    }
}
