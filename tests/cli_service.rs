use std::{
    env, fs,
    io::Write,
    net::{SocketAddr, TcpStream},
    path::Path,
    process::Stdio,
    time::Duration,
};

use axum::{
    Json, Router,
    http::HeaderMap,
    routing::{get, post},
};
use serde_json::Value;
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const AGENT_EXIT: i32 = 37;
const AGENT_DIRECTORY: &str = "SLIM_CLI_TEST_AGENT_DIRECTORY";

fn cli(data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slim"));
    command
        .arg("--data-dir")
        .arg(data)
        .args(["--lang", "en"])
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn init_writes_a_configuration_once() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    let mut command = cli(data.path());
    command
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args(["init", "--protocol", "both"]);
    let result = timeout(STARTUP_TIMEOUT, command.output()).await??;
    assert!(result.status.success(), "{result:?}");

    let config_path = data.path().join("config.yaml");
    let initial = fs::read(&config_path)?;
    let config = slim::config::Config::load(&config_path)?;
    assert_eq!(config.providers.len(), 2);

    let mut command = cli(data.path());
    command.args(["init", "--protocol", "openai"]);
    let result = timeout(STARTUP_TIMEOUT, command.output()).await??;
    assert!(!result.status.success(), "{result:?}");
    assert_eq!(fs::read(config_path)?, initial);
    Ok(())
}

fn configuration(upstream: SocketAddr, model: &str) -> String {
    format!(
        "server: {{listen: '127.0.0.1:0'}}\nproviders: [{{name: local, protocol: openai, base_url: 'http://{upstream}', model_map: {{test-model: {model}}}}}]\n"
    )
}

fn watched_config(scratch: &Path) -> std::io::Result<(std::path::PathBuf, std::path::PathBuf)> {
    let directory = scratch.join("config");
    fs::create_dir(&directory)?;
    let actual = directory.join("config.yaml");
    #[cfg(unix)]
    let requested = {
        let alias = scratch.join("alias");
        std::os::unix::fs::symlink(&directory, &alias)?;
        alias.join("config.yaml")
    };
    #[cfg(windows)]
    let requested = directory.join("Config.yaml");
    #[cfg(not(any(unix, windows)))]
    let requested = actual.clone();
    Ok((actual, requested))
}

#[tokio::test]
async fn detached_start_reports_readiness_and_reloads_replaced_config() -> anyhow::Result<()> {
    let upstream = TcpListener::bind("127.0.0.1:0").await?;
    let upstream_address = upstream.local_addr()?;
    tokio::spawn(async move {
        let router = Router::new().route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move { Json(body) }),
        );
        axum::serve(upstream, router).await.unwrap();
    });

    let scratch = tempfile::tempdir()?;
    let (actual, requested) = watched_config(scratch.path())?;
    fs::write(&actual, configuration(upstream_address, "before"))?;
    let mut launcher = cli(&scratch.path().join("data"))
        .arg("--config")
        .arg(requested)
        .args(["start", "--background"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = BufReader::new(launcher.stdout.take().unwrap());
    let mut ready = String::new();
    timeout(STARTUP_TIMEOUT, stdout.read_line(&mut ready)).await??;
    let (_, details) = ready
        .split_once("Slim is listening at ")
        .ok_or_else(|| anyhow::anyhow!("missing readiness line: {ready:?}"))?;
    let (address, pid) = details
        .split_once(" (PID ")
        .ok_or_else(|| anyhow::anyhow!("missing address and PID: {ready:?}"))?;
    let daemon = Daemon(pid.split(')').next().unwrap_or_default().parse()?);
    let address: SocketAddr = address.parse()?;
    assert!(timeout(STARTUP_TIMEOUT, launcher.wait()).await??.success());
    let mut remaining = String::new();
    timeout(
        Duration::from_secs(5),
        stdout.read_to_string(&mut remaining),
    )
    .await??;

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let fetch_model = || async {
        let response = client
            .post(format!("http://{address}/v1/chat/completions"))
            .header("content-type", "application/json")
            .body(r#"{"model":"test-model"}"#)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let json: Value = serde_json::from_str(&response)?;
        Ok::<_, anyhow::Error>(json["model"].as_str().unwrap_or_default().to_owned())
    };
    assert_eq!(fetch_model().await?, "before");

    let mut replacement = NamedTempFile::new_in(actual.parent().unwrap())?;
    replacement.write_all(configuration(upstream_address, "after").as_bytes())?;
    replacement.persist(actual)?;
    timeout(Duration::from_secs(10), async {
        loop {
            if fetch_model().await? == "after" {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await??;
    drop(daemon);
    timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect(address).await.is_ok() {
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    Ok(())
}

struct Daemon(u32);

impl Drop for Daemon {
    fn drop(&mut self) {
        #[cfg(unix)]
        // The PID is read from our own launcher's readiness message.
        unsafe {
            libc::kill(self.0 as libc::pid_t, libc::SIGTERM);
        }
        #[cfg(windows)]
        {
            let Ok(mut taskkill) = std::process::Command::new("taskkill.exe")
                .args(["/PID", &self.0.to_string(), "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match taskkill.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = taskkill.kill();
                        return;
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn wrap_propagates_proxy_urls_and_preserves_an_interactive_agent() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    fs::write(
        data.path().join("config.yaml"),
        configuration("127.0.0.1:1".parse()?, "unused"),
    )?;
    let mut command = cli(data.path());
    command
        .env(AGENT_DIRECTORY, data.path())
        .env("ANTHROPIC_BASE_URL", "http://old-anthropic.example")
        .env("OPENAI_BASE_URL", "http://old-openai.example/v1")
        .args(["wrap", "--"])
        .arg(env::current_exe()?)
        .args(["--ignored", "--exact", "wrapped_agent_fixture"]);
    #[cfg(unix)]
    command.process_group(0);
    let mut wrapper = command.spawn()?;

    let ready = data.path().join("agent-ready");
    let address_path = data.path().join("agent-proxy-address");
    wait_for_file(&ready).await?;
    let address: SocketAddr = fs::read_to_string(address_path)?.parse()?;
    #[cfg(unix)]
    {
        let group = wrapper.id().unwrap() as libc::pid_t;
        // The wrapper and fixture form an isolated foreground process group.
        assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
        wait_for_file(&data.path().join("agent-interrupted")).await?;
        sleep(Duration::from_millis(2300)).await;
        assert!(wrapper.try_wait()?.is_none(), "Ctrl+C stopped the agent");
    }
    fs::write(data.path().join("agent-exit"), [])?;
    let status = timeout(STARTUP_TIMEOUT, wrapper.wait()).await??;
    assert_eq!(status.code(), Some(AGENT_EXIT));
    assert!(TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_err());
    Ok(())
}

#[tokio::test]
async fn wrap_resolves_claude_shim_and_passes_temporary_settings_file() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    fs::write(
        data.path().join("config.yaml"),
        configuration("127.0.0.1:1".parse()?, "unused"),
    )?;
    let bin = data.path().join("bin");
    fs::create_dir_all(&bin)?;
    let recorded_path = data.path().join("recorded-settings-path.txt");
    let recorded_body = data.path().join("recorded-settings-body.json");

    #[cfg(windows)]
    {
        fs::write(bin.join("claude"), "#!/bin/sh\n")?;
        fs::write(bin.join("claude.ps1"), "# powershell shim\n")?;
        fs::write(
            bin.join("claude.cmd"),
            format!(
                "@echo off\r\nif not \"%~1\"==\"--settings\" exit /b 91\r\necho %~2> \"{}\"\r\ncopy /y \"%~2\" \"{}\" >nul\r\nexit /b 0\r\n",
                recorded_path.display(),
                recorded_body.display()
            ),
        )?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = bin.join("claude");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nif [ \"$1\" != \"--settings\" ]; then exit 91; fi\nprintf '%s' \"$2\" > '{}'\ncp \"$2\" '{}'\n",
                recorded_path.display(),
                recorded_body.display()
            ),
        )?;
        let mut permissions = fs::metadata(&shim)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&shim, permissions)?;
    }

    let mut paths = vec![bin];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    let joined_path = env::join_paths(paths)?;

    let mut command = cli(data.path());
    command
        .env("PATH", joined_path)
        .args(["wrap", "--", "claude", "-p", "hi"]);
    let output = timeout(STARTUP_TIMEOUT, command.output()).await??;
    assert!(
        output.status.success(),
        "status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let temp_settings_path = fs::read_to_string(&recorded_path)?.trim().to_owned();
    assert!(!Path::new(&temp_settings_path).exists());
    let settings: Value = serde_json::from_str(&fs::read_to_string(&recorded_body)?)?;
    let base = settings["env"]["ANTHROPIC_BASE_URL"]
        .as_str()
        .expect("ANTHROPIC_BASE_URL must be written to temporary settings");
    let address: SocketAddr = base.strip_prefix("http://").unwrap().parse()?;
    assert!(address.ip().is_loopback());
    Ok(())
}

#[tokio::test]
async fn wrap_injects_codex_config_override_without_modifying_config_toml() -> anyhow::Result<()> {
    let data = tempfile::tempdir()?;
    fs::write(
        data.path().join("config.yaml"),
        configuration("127.0.0.1:1".parse()?, "unused"),
    )?;
    let codex_home = data.path().join("codex-home");
    fs::create_dir_all(&codex_home)?;
    let original_toml = "model_provider = \"deepseek\"\n\n[model_providers.deepseek]\nbase_url = \"https://api.deepseek.com/v1\"\n";
    let codex_config = codex_home.join("config.toml");
    fs::write(&codex_config, original_toml)?;

    let bin = data.path().join("bin");
    fs::create_dir_all(&bin)?;
    let recorded_args = data.path().join("codex-args.txt");
    let recorded_api_base = data.path().join("codex-api-base.txt");

    #[cfg(windows)]
    fs::write(
        bin.join("codex.cmd"),
        format!(
            "@echo off\r\necho %*> \"{}\"\r\necho %OPENAI_API_BASE%> \"{}\"\r\nexit /b 0\r\n",
            recorded_args.display(),
            recorded_api_base.display()
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = bin.join("codex");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s %s' \"$1\" \"$2\" > '{}'\nprintf '%s' \"$OPENAI_API_BASE\" > '{}'\n",
                recorded_args.display(),
                recorded_api_base.display()
            ),
        )?;
        let mut permissions = fs::metadata(&shim)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&shim, permissions)?;
    }

    let mut paths = vec![bin];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    let joined_path = env::join_paths(paths)?;

    let output = timeout(
        STARTUP_TIMEOUT,
        cli(data.path())
            .env("PATH", joined_path)
            .env("CODEX_HOME", &codex_home)
            .args(["wrap", "--", "codex", "exec", "hello"])
            .output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let args_line = fs::read_to_string(&recorded_args)?;
    let api_base = fs::read_to_string(&recorded_api_base)?.trim().to_owned();
    assert!(
        args_line.contains("-c") && args_line.contains("model_providers.deepseek.base_url="),
        "unexpected codex args: {args_line:?}"
    );
    assert!(
        args_line.contains(&api_base),
        "codex override {args_line:?} should point to {api_base:?}"
    );
    assert_eq!(fs::read_to_string(&codex_config)?, original_toml);
    Ok(())
}

#[tokio::test]
async fn wrap_injects_opencode_config_content_without_modifying_opencode_json() -> anyhow::Result<()>
{
    let data = tempfile::tempdir()?;
    fs::write(
        data.path().join("config.yaml"),
        configuration("127.0.0.1:1".parse()?, "unused"),
    )?;
    let opencode_config = data.path().join("opencode.jsonc");
    let original_jsonc = r#"{
  // Custom OpenCode provider
  "provider": {
    "deepseek": {
      "npm": "@ai-sdk/openai-compatible",
      "options": { "baseURL": "https://api.deepseek.com/v1", },
    },
  },
}"#;
    fs::write(&opencode_config, original_jsonc)?;

    let bin = data.path().join("bin");
    fs::create_dir_all(&bin)?;
    let recorded_override = data.path().join("opencode-override.json");
    let recorded_gemini_base = data.path().join("gemini-base.txt");

    #[cfg(windows)]
    fs::write(
        bin.join("opencode.cmd"),
        format!(
            "@echo off\r\nsetlocal enabledelayedexpansion\r\necho !OPENCODE_CONFIG_CONTENT!> \"{}\"\r\necho !GOOGLE_GEMINI_BASE_URL!> \"{}\"\r\nexit /b 0\r\n",
            recorded_override.display(),
            recorded_gemini_base.display()
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = bin.join("opencode");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s' \"$OPENCODE_CONFIG_CONTENT\" > '{}'\nprintf '%s' \"$GOOGLE_GEMINI_BASE_URL\" > '{}'\n",
                recorded_override.display(),
                recorded_gemini_base.display()
            ),
        )?;
        let mut permissions = fs::metadata(&shim)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&shim, permissions)?;
    }

    let mut paths = vec![bin];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    let joined_path = env::join_paths(paths)?;

    let output = timeout(
        STARTUP_TIMEOUT,
        cli(data.path())
            .env("PATH", joined_path)
            .env("OPENCODE_CONFIG", &opencode_config)
            .env_remove("OPENCODE_CONFIG_CONTENT")
            .args(["wrap", "--", "opencode", "."])
            .output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let override_raw = fs::read_to_string(&recorded_override)?;
    let gemini_base = fs::read_to_string(&recorded_gemini_base)?.trim().to_owned();
    let parsed: Value = serde_json::from_str(override_raw.trim())?;
    assert_eq!(
        parsed["provider"]["deepseek"]["options"]["baseURL"],
        format!("{gemini_base}/v1")
    );
    assert_eq!(fs::read_to_string(&opencode_config)?, original_jsonc);
    Ok(())
}

#[tokio::test]
async fn background_status_stop_and_stats_lifecycle() -> anyhow::Result<()> {
    let upstream = TcpListener::bind("127.0.0.1:0").await?;
    let upstream_address = upstream.local_addr()?;
    tokio::spawn(async move {
        let router = Router::new().route(
            "/v1/chat/completions",
            post(|| async move {
                Json(serde_json::json!({
                    "id": "chatcmpl-1",
                    "usage": {"prompt_tokens": 200, "completion_tokens": 20}
                }))
            }),
        );
        axum::serve(upstream, router).await.unwrap();
    });

    let scratch = tempfile::tempdir()?;
    let data_dir = scratch.path().join("data");
    fs::create_dir_all(&data_dir)?;
    fs::write(
        data_dir.join("config.yaml"),
        configuration(upstream_address, "gpt-5.4"),
    )?;

    let started = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir).args(["start", "--background"]).output(),
    )
    .await??;
    assert!(
        started.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&started.stderr)
    );
    let ready = String::from_utf8_lossy(&started.stdout);
    let (_, details) = ready
        .split_once("Slim is listening at ")
        .ok_or_else(|| anyhow::anyhow!("missing readiness line: {ready:?}"))?;
    let (address, pid) = details
        .split_once(" (PID ")
        .ok_or_else(|| anyhow::anyhow!("missing address and PID: {ready:?}"))?;
    let _guard = Daemon(pid.split(')').next().unwrap_or_default().parse()?);
    let address: SocketAddr = address.parse()?;

    let status_running = timeout(STARTUP_TIMEOUT, cli(&data_dir).arg("status").output()).await??;
    assert!(status_running.status.success());
    let running_text = String::from_utf8_lossy(&status_running.stdout);
    assert!(
        running_text.contains("Slim is running at"),
        "{running_text}"
    );

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    client
        .post(format!("http://{address}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model"}"#)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    timeout(Duration::from_secs(5), async {
        loop {
            let stats = cli(&data_dir).args(["stats", "--json"]).output().await?;
            if stats.status.success()
                && let Ok(parsed) = serde_json::from_slice::<Value>(&stats.stdout)
                && parsed["attempts"].as_u64().unwrap_or(0) >= 1
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    let stopped = timeout(STARTUP_TIMEOUT, cli(&data_dir).arg("stop").output()).await??;
    assert!(
        stopped.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        String::from_utf8_lossy(&stopped.stdout).contains("Stopped Slim"),
        "{}",
        String::from_utf8_lossy(&stopped.stdout)
    );

    let status_stopped = timeout(STARTUP_TIMEOUT, cli(&data_dir).arg("status").output()).await??;
    assert!(status_stopped.status.success());
    assert!(
        String::from_utf8_lossy(&status_stopped.stdout).contains("Slim is not running"),
        "{}",
        String::from_utf8_lossy(&status_stopped.stdout)
    );
    Ok(())
}

#[tokio::test]
async fn shell_install_and_uninstall_preserve_existing_profile() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join(".zshrc");
    let original = "export EDITOR=vim\n";
    fs::write(&profile, original)?;

    let installed = timeout(
        STARTUP_TIMEOUT,
        cli(dir.path())
            .args(["shell", "install", "--shell", "zsh", "--agents", "claude"])
            .arg("--profile")
            .arg(&profile)
            .output(),
    )
    .await??;
    assert!(installed.status.success(), "{installed:?}");
    let after_install = fs::read_to_string(&profile)?;
    assert!(after_install.starts_with(original));
    assert!(after_install.contains("slim wrap -- claude"));

    let uninstalled = timeout(
        STARTUP_TIMEOUT,
        cli(dir.path())
            .args(["shell", "uninstall", "--shell", "zsh"])
            .arg("--profile")
            .arg(&profile)
            .output(),
    )
    .await??;
    assert!(uninstalled.status.success(), "{uninstalled:?}");
    assert_eq!(fs::read_to_string(&profile)?, original);
    Ok(())
}

#[tokio::test]
async fn wrap_disable_env_runs_command_directly_without_config() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let marker = dir.path().join("direct.txt");
    let script = dir.path().join(if cfg!(windows) {
        "direct.cmd"
    } else {
        "direct.sh"
    });
    #[cfg(windows)]
    fs::write(
        &script,
        format!(
            "@echo off\r\necho ok> \"{}\"\r\nexit /b 0\r\n",
            marker.display()
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &script,
            format!("#!/bin/sh\necho ok > '{}'\n", marker.display()),
        )?;
        let mut perms = fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms)?;
    }
    let output = timeout(
        STARTUP_TIMEOUT,
        cli(dir.path())
            .env("SLIM_DISABLE", "1")
            .args(["wrap", "--"])
            .arg(&script)
            .output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(marker.is_file());
    Ok(())
}

#[tokio::test]
async fn doctor_probes_upstreams_and_blobs_lists_shows_and_cleans() -> anyhow::Result<()> {
    let upstream = TcpListener::bind("127.0.0.1:0").await?;
    let upstream_address = upstream.local_addr()?;
    tokio::spawn(async move {
        let router = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer probe-secret-key");
                assert_eq!(headers["x-title"], "Slim Probe");
                Json(serde_json::json!({ "data": [{ "id": "gpt-5.4" }] }))
            }),
        );
        axum::serve(upstream, router).await.unwrap();
    });

    let scratch = tempfile::tempdir()?;
    let data_dir = scratch.path().join("data");
    let blobs_dir = data_dir.join("blobs");
    fs::create_dir_all(&blobs_dir)?;
    let hash_a = "a".repeat(64);
    let hash_b = "b".repeat(64);
    fs::write(
        blobs_dir.join(format!("{hash_a}.txt")),
        "first blob line\nsecond line\n",
    )?;
    fs::write(
        blobs_dir.join(format!("{hash_b}.txt")),
        "another blob body\n",
    )?;
    fs::write(blobs_dir.join("ignored.log"), "not managed\n")?;

    fs::write(
        data_dir.join("config.yaml"),
        format!(
            "providers:\n  - name: mock\n    protocol: openai\n    base_url: 'http://{upstream_address}'\n    api_key: 'probe-secret-key'\n    extra_headers:\n      X-Title: 'Slim Probe'\ncompression:\n  skip_tools: ['Read']\n"
        ),
    )?;

    // 1) slim doctor --probe --json
    let doctor = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir)
            .args(["doctor", "--probe", "--json"])
            .output(),
    )
    .await??;
    assert!(
        doctor.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor_stdout = String::from_utf8(doctor.stdout)?;
    assert!(!doctor_stdout.contains("probe-secret-key"));
    let report: Value = serde_json::from_str(&doctor_stdout)?;
    assert_eq!(report["healthy"], true);
    assert_eq!(report["config"]["valid"], true);
    assert_eq!(report["config"]["skip_tools_count"], 1);
    assert_eq!(report["storage"]["blobs_count"], 2);
    assert_eq!(report["providers"][0]["name"], "mock");
    assert_eq!(report["providers"][0]["extra_headers_count"], 1);
    assert_eq!(report["providers"][0]["probe"]["reachable"], true);
    assert_eq!(report["providers"][0]["probe"]["ok"], true);
    assert_eq!(report["providers"][0]["probe"]["status"], 200);

    // 2) slim blobs list --json
    let listed = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir).args(["blobs", "list", "--json"]).output(),
    )
    .await??;
    assert!(listed.status.success(), "{listed:?}");
    let list_json: Value = serde_json::from_slice(&listed.stdout)?;
    assert_eq!(list_json["total_count"], 2);
    assert_eq!(list_json["shown"], 2);

    // 3) slim blobs show <prefix>
    let shown = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir).args(["blobs", "show", "aaaaaaaa"]).output(),
    )
    .await??;
    assert!(shown.status.success(), "{shown:?}");
    assert_eq!(
        String::from_utf8(shown.stdout)?,
        "first blob line\nsecond line\n"
    );

    // 4) slim blobs show rejects path traversal / invalid IDs
    let rejected = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir)
            .args(["blobs", "show", "../config.yaml"])
            .output(),
    )
    .await??;
    assert!(!rejected.status.success());

    // 5) slim blobs clean --all removes managed blobs only
    let cleaned = timeout(
        STARTUP_TIMEOUT,
        cli(&data_dir).args(["blobs", "clean", "--all"]).output(),
    )
    .await??;
    assert!(cleaned.status.success(), "{cleaned:?}");
    assert!(String::from_utf8_lossy(&cleaned.stdout).contains("Removed 2 blob(s)"));
    assert!(!blobs_dir.join(format!("{hash_a}.txt")).exists());
    assert!(!blobs_dir.join(format!("{hash_b}.txt")).exists());
    assert!(blobs_dir.join("ignored.log").exists());
    Ok(())
}

async fn wait_for_file(path: &Path) -> Result<(), tokio::time::error::Elapsed> {
    timeout(STARTUP_TIMEOUT, async {
        while !path.is_file() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

#[tokio::test]
#[ignore = "run only as the child in the wrap integration test"]
async fn wrapped_agent_fixture() {
    let directory = std::path::PathBuf::from(env::var_os(AGENT_DIRECTORY).unwrap());
    let base = env::var("ANTHROPIC_BASE_URL").unwrap();
    let address: SocketAddr = base.strip_prefix("http://").unwrap().parse().unwrap();
    assert!(address.ip().is_loopback());
    assert_eq!(env::var("OPENAI_BASE_URL").unwrap(), format!("{base}/v1"));
    TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    #[cfg(unix)]
    let mut interrupt =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
    fs::write(directory.join("agent-proxy-address"), address.to_string()).unwrap();
    fs::write(directory.join("agent-ready"), []).unwrap();

    #[cfg(unix)]
    {
        assert!(
            timeout(STARTUP_TIMEOUT, interrupt.recv())
                .await
                .unwrap()
                .is_some()
        );
        fs::write(directory.join("agent-interrupted"), []).unwrap();
    }
    wait_for_file(&directory.join("agent-exit")).await.unwrap();
    std::process::exit(AGENT_EXIT);
}
