use std::io::Write;
use std::process::{Command, Stdio};

fn help(args: &[&str], environment_language: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args(args)
        .env("SLIM_LANG", environment_language)
        .output()
        .expect("run Slim help");
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout).expect("help output is UTF-8")
}

#[test]
fn help_uses_environment_language_and_honors_explicit_overrides() {
    let simplified_chinese = help(&["--help"], "zh-CN");
    assert!(simplified_chinese.contains("用法"));
    assert!(simplified_chinese.contains("--lang"));
    assert!(simplified_chinese.contains("compress"));

    let english = help(&["--lang", "en", "--help"], "zh-CN");
    assert!(english.contains("Usage:"));
    assert!(english.contains("compress"));

    let subcommand = help(&["top", "--lang=zh-cn", "--help"], "en");
    assert!(subcommand.contains("用法"));
    assert!(subcommand.contains("--session"));

    let compress_zh = help(&["compress", "--lang=zh-CN", "--help"], "en");
    assert!(compress_zh.contains("--dry-run"));
    assert!(compress_zh.contains("命中明细"));

    let compress_en = help(&["compress", "--lang=en", "--help"], "zh-CN");
    assert!(compress_en.contains("--dry-run"));
    assert!(compress_en.contains("--structured-min-chars"));

    let doctor_zh = help(&["doctor", "--lang=zh-CN", "--help"], "en");
    assert!(doctor_zh.contains("--probe"));
    assert!(doctor_zh.contains("连通性"));

    let blobs_zh = help(&["blobs", "--lang=zh-CN", "--help"], "en");
    assert!(blobs_zh.contains("list"));
    assert!(blobs_zh.contains("show"));
    assert!(blobs_zh.contains("clean"));
}

#[test]
fn compress_cli_supports_dry_run_stdin_context_and_protocol_json() {
    let mut build_log = String::new();
    for idx in 0..30 {
        build_log.push_str(&format!("   Compiling dep-crate-{idx:02} v1.0.0\n"));
    }
    build_log.push_str("error[E0425]: cannot find value `x`\n");

    // 1) Stdin dry-run JSON with --tool Bash --command "cargo build"
    let mut child = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args([
            "--lang",
            "en",
            "compress",
            "--dry-run",
            "--json",
            "--tool",
            "Bash",
            "--command",
            "cargo build",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slim compress");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(build_log.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["changed"], true);
    assert!(report.get("output").is_none());
    assert_eq!(report["tool_name"], "Bash");
    assert_eq!(report["rules"][0]["rule"], "collapse_build_logs");

    // 2) Same input with --tool Read should NOT trigger build-log folding below min_chars
    let mut child = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args(["--lang", "zh-CN", "compress", "--dry-run", "--tool", "Read"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slim compress read guard");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(build_log.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("未触发压缩"), "{text}");

    // 3) Full Anthropic request JSON mode via --protocol anthropic
    let request = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "cargo build"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": build_log}
            ]}
        ]
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args([
            "--lang",
            "en",
            "compress",
            "--protocol",
            "anthropic",
            "--dry-run",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slim compress protocol");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["changed_blocks"], 1);
    assert_eq!(report["blocks"][0]["call_id"], "toolu_1");
    assert_eq!(report["blocks"][0]["tool_name"], "Bash");
    assert_eq!(report["blocks"][0]["command"], "cargo build");

    // 4) Full Gemini request JSON mode via --protocol gemini
    let gemini_req = serde_json::json!({
        "contents": [
            {"role": "model", "parts": [
                {"functionCall": {"name": "run_shell_command", "args": {"command": "cargo build"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "run_shell_command", "response": {"output": build_log}}}
            ]}
        ]
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_slim"))
        .args([
            "--lang",
            "en",
            "compress",
            "--protocol",
            "gemini",
            "--dry-run",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slim compress gemini");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(gemini_req.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["changed_blocks"], 1);
    assert_eq!(report["blocks"][0]["tool_name"], "run_shell_command");
    assert_eq!(report["blocks"][0]["command"], "cargo build");
}
