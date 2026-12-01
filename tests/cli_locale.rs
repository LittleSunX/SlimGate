use std::process::Command;

fn help(args: &[&str], environment_language: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_slimgate"))
        .args(args)
        .env("SLIMGATE_LANG", environment_language)
        .output()
        .expect("run SlimGate help");
    assert!(output.status.success(), "{:?}", output);
    String::from_utf8(output.stdout).expect("help output is UTF-8")
}

#[test]
fn help_uses_environment_language_and_honors_explicit_overrides() {
    let simplified_chinese = help(&["--help"], "zh-CN");
    assert!(simplified_chinese.contains("用法"));
    assert!(simplified_chinese.contains("--lang"));

    let english = help(&["--lang", "en", "--help"], "zh-CN");
    assert!(english.contains("Usage:"));

    let subcommand = help(&["top", "--lang=zh-cn", "--help"], "en");
    assert!(subcommand.contains("用法"));
    assert!(subcommand.contains("--session"));
}
