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
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use slimgate::{
    config::Config,
    locale::Language,
    proxy::Runtime,
    telemetry::{
        Telemetry,
        stats::{StatsScope, format_one_line_summary, read_stats},
    },
};
use tempfile::TempPath;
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

fn pid_path(data_dir: &Path) -> PathBuf {
    data_dir.join("slimgate.pid")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PidRecord {
    pid: u32,
    listen: SocketAddr,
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
    pid_file: Option<PathBuf>,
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
        let pid_file = if session.is_none() {
            let record = PidRecord {
                pid: std::process::id(),
                listen: address,
            };
            let path = pid_path(data_dir);
            if let Err(error) = write_pid_record(&path, &record) {
                tracing::warn!(%error, "Could not write SlimGate PID file");
                None
            } else {
                Some(path)
            }
        } else {
            None
        };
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
            pid_file,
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
            pid_file,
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
        if let Some(path) = pid_file {
            remove_own_pid_record(&path, std::process::id());
        }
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
    if let Some(active) = active_daemon(data_dir).await {
        match language {
            Language::English => println!(
                "SlimGate is already running at {} (PID {})",
                active.listen, active.pid
            ),
            Language::SimplifiedChinese => println!(
                "SlimGate 已在后台运行，监听 {}（PID {}）",
                active.listen, active.pid
            ),
        }
        return Ok(());
    }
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

pub async fn status(data_dir: &Path, language: Language) -> Result<()> {
    match active_daemon(data_dir).await {
        Some(active) => match language {
            Language::English => {
                println!(
                    "SlimGate is running at {} (PID {})",
                    active.listen, active.pid
                );
            }
            Language::SimplifiedChinese => {
                println!(
                    "SlimGate 运行中 · 监听 {} · PID {}",
                    active.listen, active.pid
                );
            }
        },
        None => match language {
            Language::English => println!(
                "SlimGate is not running (run 'slimgate start -b' or 'slimgate wrap -- claude')"
            ),
            Language::SimplifiedChinese => println!(
                "SlimGate 未在后台运行（可运行 slimgate start -b 启动，或直接用 slimgate wrap -- claude）"
            ),
        },
    }
    if let Ok(Some(summary)) = read_stats(&db_path(data_dir), &StatsScope::Days(1))
        && summary.attempts > 0
    {
        match language {
            Language::English => println!(
                "Today: {} requests · ~{} tokens saved",
                summary.attempts, summary.estimated_tokens_saved
            ),
            Language::SimplifiedChinese => println!(
                "今日统计：{} 次请求 · 预计节省约 {} tokens",
                summary.attempts, summary.estimated_tokens_saved
            ),
        }
    }
    Ok(())
}

pub async fn stop(data_dir: &Path, language: Language) -> Result<()> {
    let Some(active) = active_daemon(data_dir).await else {
        println!(
            "{}",
            language.text("SlimGate is not running", "SlimGate 未在运行")
        );
        return Ok(());
    };
    terminate_daemon(active.pid, active.listen, language).await?;
    remove_own_pid_record(&pid_path(data_dir), active.pid);
    match language {
        Language::English => println!("Stopped SlimGate (PID {})", active.pid),
        Language::SimplifiedChinese => println!("已停止 SlimGate（PID {}）", active.pid),
    }
    Ok(())
}

fn write_pid_record(path: &Path, record: &PidRecord) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix("slimgate-pid-")
        .tempfile_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    serde_json::to_writer(&mut temp, record)?;
    temp.flush()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn read_pid_record(path: &Path) -> Option<PidRecord> {
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn remove_own_pid_record(path: &Path, pid: u32) {
    if read_pid_record(path).is_some_and(|record| record.pid == pid) {
        let _ = fs::remove_file(path);
    }
}

async fn active_daemon(data_dir: &Path) -> Option<PidRecord> {
    let path = pid_path(data_dir);
    let record = read_pid_record(&path)?;
    if is_pid_running(record.pid) && is_listening(record.listen).await {
        return Some(record);
    }
    let _ = fs::remove_file(&path);
    None
}

async fn is_listening(address: SocketAddr) -> bool {
    let probe = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), address.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), address.port())
        }
        _ => address,
    };
    matches!(
        timeout(
            Duration::from_millis(250),
            tokio::net::TcpStream::connect(probe)
        )
        .await,
        Ok(Ok(_))
    )
}

#[cfg(unix)]
fn is_pid_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // kill(pid, 0) checks process existence without sending a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn is_pid_running(pid: u32) -> bool {
    let Ok(output) = std::process::Command::new("tasklist.exe")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    text.contains(&format!("\"{pid}\"")) && text.contains("slimgate")
}

#[cfg(not(any(unix, windows)))]
fn is_pid_running(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
async fn terminate_daemon(pid: u32, address: SocketAddr, language: Language) -> Result<()> {
    let pid_t = libc::pid_t::try_from(pid)
        .context(language.text("Invalid PID in slimgate.pid", "slimgate.pid 中的 PID 无效"))?;
    // The PID was verified to be listening on SlimGate's configured socket.
    if unsafe { libc::kill(pid_t, libc::SIGTERM) } != 0
        && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    {
        return Err(io::Error::last_os_error())
            .context(language.text("Could not stop SlimGate", "无法停止 SlimGate"));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !is_pid_running(pid) && !is_listening(address).await {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
    unsafe {
        libc::kill(pid_t, libc::SIGKILL);
    }
    Ok(())
}

#[cfg(windows)]
async fn terminate_daemon(pid: u32, address: SocketAddr, language: Language) -> Result<()> {
    let status = Command::new("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context(language.text("Could not run taskkill", "无法执行 taskkill"))?;
    if !status.success() && is_pid_running(pid) {
        bail!(
            "{} (PID {pid})",
            language.text("Could not stop SlimGate", "无法停止 SlimGate")
        );
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !is_listening(address).await {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
async fn terminate_daemon(_pid: u32, _address: SocketAddr, language: Language) -> Result<()> {
    bail!(language.text(
        "Stopping background processes is unsupported on this platform",
        "当前平台不支持停止后台进程"
    ))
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
    if std::env::var("SLIMGATE_DISABLE").is_ok_and(|value| value.trim() == "1") {
        let status = run_direct_agent(program, args, language).await?;
        return Ok(exit_code_from_status(status));
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let session = format!("wrap-{timestamp}-{}", std::process::id());
    let service = Service::start(path, data_dir, Some(session.clone()), language).await?;
    let base = format!("http://{}", service.address);
    let result = run_agent(program, args, &base, data_dir, language).await;
    let stopped = service.finish().await;
    let status = result?;
    stopped?;
    if let Ok(Some(summary)) = read_stats(&db_path(data_dir), &StatsScope::Session(session))
        && summary.attempts > 0
    {
        eprintln!("{}", format_one_line_summary(&summary, language));
    }
    Ok(exit_code_from_status(status))
}

fn exit_code_from_status(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(1)
    }
}

async fn run_direct_agent(
    program: &OsString,
    args: &[OsString],
    language: Language,
) -> Result<ExitStatus> {
    #[cfg(unix)]
    let _interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    #[cfg(windows)]
    let _interrupt = tokio::signal::windows::ctrl_c().ok();
    let resolved = resolve_program(program);
    let mut child = Command::new(&resolved)
        .args(args)
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "{} {program:?}",
                language.text("Could not start", "无法启动")
            )
        })?;
    Ok(child.wait().await?)
}

async fn run_agent(
    program: &OsString,
    args: &[OsString],
    base: &str,
    data_dir: &Path,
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
    let resolved = resolve_program(program);
    let (launch_args, _claude_settings) = prepare_claude_args(&resolved, args, base, data_dir)?;
    let no_proxy = loopback_no_proxy(
        std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok())
            .as_deref(),
    );
    let mut child = Command::new(&resolved)
        .args(&launch_args)
        .env("ANTHROPIC_BASE_URL", base)
        .env("OPENAI_BASE_URL", format!("{base}/v1"))
        .env("NO_PROXY", &no_proxy)
        .env("no_proxy", &no_proxy)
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

fn resolve_program(program: &OsStr) -> OsString {
    #[cfg(windows)]
    {
        resolve_windows_program(
            program,
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("PATHEXT").as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        program.to_os_string()
    }
}

#[cfg(any(windows, test))]
fn resolve_windows_program(
    program: &OsStr,
    path_env: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> OsString {
    let path = Path::new(program);
    if path.extension().is_some() {
        return program.to_os_string();
    }
    let extensions = windows_executable_extensions(pathext);
    if path.components().count() > 1 {
        if path.is_file() {
            return program.to_os_string();
        }
        return find_with_extensions(path, &extensions)
            .map(PathBuf::into_os_string)
            .unwrap_or_else(|| program.to_os_string());
    }
    if let Some(path_env) = path_env {
        for directory in std::env::split_paths(path_env) {
            if let Some(found) = find_with_extensions(&directory.join(program), &extensions) {
                return found.into_os_string();
            }
        }
    }
    program.to_os_string()
}

#[cfg(any(windows, test))]
fn windows_executable_extensions(pathext: Option<&OsStr>) -> Vec<String> {
    let raw = pathext
        .and_then(OsStr::to_str)
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    let mut extensions = Vec::new();
    for item in raw.split(';') {
        let trimmed = item.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), ".exe" | ".com" | ".cmd" | ".bat")
            && !extensions.contains(&lower)
        {
            extensions.push(lower);
        }
    }
    if extensions.is_empty() {
        return vec![".exe".into(), ".com".into(), ".cmd".into(), ".bat".into()];
    }
    extensions
}

#[cfg(any(windows, test))]
fn find_with_extensions(base: &Path, extensions: &[String]) -> Option<PathBuf> {
    for extension in extensions {
        let mut candidate = base.as_os_str().to_os_string();
        candidate.push(extension);
        let candidate = PathBuf::from(candidate);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn is_claude_program(program: &OsStr) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let stem = name
        .rsplit_once('.')
        .filter(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat" | "com"
            )
        })
        .map_or(name, |(stem, _)| stem);
    #[cfg(windows)]
    {
        stem.eq_ignore_ascii_case("claude")
    }
    #[cfg(not(windows))]
    {
        stem == "claude"
    }
}

fn should_inject_claude_settings(args: &[OsString]) -> bool {
    if let Some(first) = args.first().and_then(|arg| arg.to_str())
        && matches!(
            first,
            "accept-program"
                | "agents"
                | "attach"
                | "auth"
                | "auto-mode"
                | "doctor"
                | "gateway"
                | "help"
                | "import"
                | "install"
                | "kill"
                | "logs"
                | "mcp"
                | "plugin"
                | "plugins"
                | "purge"
                | "respawn"
                | "rm"
                | "setup-token"
                | "stop"
                | "ultrareview"
                | "update"
                | "upgrade"
        )
    {
        return false;
    }
    for arg in args {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            break;
        }
        if matches!(text, "-h" | "--help" | "-v" | "--version") {
            return false;
        }
    }
    true
}

fn prepare_claude_args(
    program: &OsStr,
    args: &[OsString],
    base: &str,
    data_dir: &Path,
) -> Result<(Vec<OsString>, Option<TempPath>)> {
    if !is_claude_program(program) || !should_inject_claude_settings(args) {
        return Ok((args.to_vec(), None));
    }
    let mut existing = None;
    for (index, arg) in args.iter().enumerate() {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            break;
        }
        if text == "--settings" {
            existing = args
                .get(index + 1)
                .map(|value| (index, true, value.as_os_str()));
            break;
        }
        if let Some(value) = text.strip_prefix("--settings=") {
            existing = Some((index, false, OsStr::new(value)));
            break;
        }
    }
    if let Some((index, separate, value)) = existing {
        let Some(mut settings) = load_settings_object(value) else {
            return Ok((args.to_vec(), None));
        };
        if !set_anthropic_base_url(&mut settings, base) {
            return Ok((args.to_vec(), None));
        }
        let temp = write_claude_settings(data_dir, &Value::Object(settings))?;
        let mut launch_args = args.to_vec();
        if separate {
            launch_args[index + 1] = temp.as_os_str().to_os_string();
        } else {
            let mut flag = OsString::from("--settings=");
            flag.push(temp.as_os_str());
            launch_args[index] = flag;
        }
        return Ok((launch_args, Some(temp)));
    }
    let settings = json!({
        "env": {
            "ANTHROPIC_BASE_URL": base,
        }
    });
    let temp = write_claude_settings(data_dir, &settings)?;
    let mut launch_args = Vec::with_capacity(args.len() + 2);
    launch_args.push(OsString::from("--settings"));
    launch_args.push(temp.as_os_str().to_os_string());
    launch_args.extend(args.iter().cloned());
    Ok((launch_args, Some(temp)))
}

fn load_settings_object(value: &OsStr) -> Option<Map<String, Value>> {
    if let Some(text) = value.to_str().map(str::trim)
        && text.starts_with('{')
    {
        return serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|json| json.as_object().cloned());
    }
    let content = fs::read_to_string(Path::new(value)).ok()?;
    serde_json::from_str::<Value>(&content)
        .ok()
        .and_then(|json| json.as_object().cloned())
}

fn set_anthropic_base_url(settings: &mut Map<String, Value>, base: &str) -> bool {
    let env = settings
        .entry("env")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(env) = env.as_object_mut() else {
        return false;
    };
    env.insert("ANTHROPIC_BASE_URL".into(), Value::String(base.to_owned()));
    true
}

fn write_claude_settings(data_dir: &Path, settings: &Value) -> Result<TempPath> {
    let mut file = tempfile::Builder::new()
        .prefix("wrap-claude-")
        .suffix(".json")
        .tempfile_in(data_dir)
        .context("Could not create temporary Claude settings file")?;
    serde_json::to_writer(&mut file, settings)
        .context("Could not write temporary Claude settings")?;
    file.flush()
        .context("Could not flush temporary Claude settings")?;
    Ok(file.into_temp_path())
}

fn loopback_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<String> = existing
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    for host in ["127.0.0.1", "localhost"] {
        if !entries.iter().any(|entry| entry.eq_ignore_ascii_case(host)) {
            entries.push(host.into());
        }
    }
    entries.join(",")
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

    #[test]
    fn injects_and_merges_temporary_claude_settings_without_touching_user_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = "http://127.0.0.1:45678";

        let (args, temp) = prepare_claude_args(
            OsStr::new("claude.cmd"),
            &[OsString::from("-p"), OsString::from("hello")],
            base,
            dir.path(),
        )?;
        let temp = temp.expect("claude launch should receive temporary settings");
        let temp_path = temp.to_path_buf();
        assert_eq!(args.len(), 4);
        assert_eq!(args[0], "--settings");
        assert_eq!(args[1], temp_path.as_os_str());
        assert_eq!(args[2], "-p");
        assert_eq!(args[3], "hello");
        let written: Value = serde_json::from_str(&fs::read_to_string(&temp_path)?)?;
        assert_eq!(written["env"]["ANTHROPIC_BASE_URL"], base);
        drop(temp);
        assert!(!temp_path.exists());

        let user_settings = dir.path().join("custom.json");
        let original =
            r#"{"model":"opus","env":{"ANTHROPIC_BASE_URL":"https://old.example","FOO":"bar"}}"#;
        fs::write(&user_settings, original)?;
        let (merged_args, merged_temp) = prepare_claude_args(
            OsStr::new("claude"),
            &[
                OsString::from("--settings"),
                user_settings.as_os_str().to_os_string(),
            ],
            base,
            dir.path(),
        )?;
        let merged_temp = merged_temp.expect("existing --settings should be merged into temp file");
        assert_eq!(merged_args[1], merged_temp.as_os_str());
        let merged: Value = serde_json::from_str(&fs::read_to_string(&merged_temp)?)?;
        assert_eq!(merged["model"], "opus");
        assert_eq!(merged["env"]["FOO"], "bar");
        assert_eq!(merged["env"]["ANTHROPIC_BASE_URL"], base);
        assert_eq!(fs::read_to_string(&user_settings)?, original);

        let (inline_args, inline_temp) = prepare_claude_args(
            OsStr::new("/usr/local/bin/claude"),
            &[OsString::from("--settings={\"model\":\"sonnet\"}")],
            base,
            dir.path(),
        )?;
        let inline_temp = inline_temp.expect("inline --settings= should be merged into temp file");
        assert_eq!(
            inline_args[0],
            OsString::from(format!("--settings={}", inline_temp.display()))
        );
        let inline: Value = serde_json::from_str(&fs::read_to_string(&inline_temp)?)?;
        assert_eq!(inline["model"], "sonnet");
        assert_eq!(inline["env"]["ANTHROPIC_BASE_URL"], base);

        let (_, skipped_help) = prepare_claude_args(
            OsStr::new("claude"),
            &[OsString::from("--help")],
            base,
            dir.path(),
        )?;
        assert!(skipped_help.is_none());

        let (_, skipped_subcommand) = prepare_claude_args(
            OsStr::new("claude"),
            &[OsString::from("mcp"), OsString::from("list")],
            base,
            dir.path(),
        )?;
        assert!(skipped_subcommand.is_none());

        let (_, skipped_other) = prepare_claude_args(
            OsStr::new("codex"),
            &[OsString::from("exec")],
            base,
            dir.path(),
        )?;
        assert!(skipped_other.is_none());
        Ok(())
    }

    #[test]
    fn resolves_windows_cmd_shim_and_respects_pathext_order() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let npm = dir.path().join("npm");
        let native = dir.path().join("native");
        fs::create_dir_all(&npm)?;
        fs::create_dir_all(&native)?;
        fs::write(npm.join("claude"), "#!/bin/sh\n")?;
        fs::write(npm.join("claude.ps1"), "# powershell\n")?;
        fs::write(npm.join("claude.cmd"), "@echo off\r\n")?;
        fs::write(native.join("claude.exe"), "exe")?;

        let path_npm_first = std::env::join_paths([&npm, &native]).unwrap();
        let resolved = resolve_windows_program(
            OsStr::new("claude"),
            Some(&path_npm_first),
            Some(OsStr::new(".COM;.EXE;.BAT;.CMD;.PS1")),
        );
        assert_eq!(resolved, npm.join("claude.cmd").into_os_string());

        let path_native_first = std::env::join_paths([&native, &npm]).unwrap();
        let resolved_native = resolve_windows_program(
            OsStr::new("claude"),
            Some(&path_native_first),
            Some(OsStr::new(".COM;.EXE;.BAT;.CMD")),
        );
        assert_eq!(resolved_native, native.join("claude.exe").into_os_string());
        Ok(())
    }

    #[test]
    fn appends_loopback_hosts_to_no_proxy_without_duplicates() {
        assert_eq!(loopback_no_proxy(None), "127.0.0.1,localhost");
        assert_eq!(
            loopback_no_proxy(Some("internal.corp, 127.0.0.1")),
            "internal.corp,127.0.0.1,localhost"
        );
    }

    #[test]
    fn pid_record_round_trips_and_only_removes_matching_pid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = pid_path(dir.path());
        let record = PidRecord {
            pid: 4242,
            listen: "127.0.0.1:8787".parse()?,
        };
        write_pid_record(&path, &record)?;
        assert_eq!(read_pid_record(&path), Some(record));
        remove_own_pid_record(&path, 9999);
        assert!(path.exists());
        remove_own_pid_record(&path, 4242);
        assert!(!path.exists());
        Ok(())
    }
}
