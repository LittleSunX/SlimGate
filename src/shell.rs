use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use slim::locale::Language;

const BEGIN_MARKER: &str = "# >>> slim shell integration >>>";
const END_MARKER: &str = "# <<< slim shell integration <<<";
const LEGACY_BEGIN_MARKER: &str = "# >>> slimgate shell integration >>>";
const LEGACY_END_MARKER: &str = "# <<< slimgate shell integration <<<";

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ShellKind {
    #[value(name = "powershell")]
    PowerShell,
    Bash,
    Zsh,
}

impl ShellKind {
    pub fn detect() -> Self {
        #[cfg(windows)]
        {
            Self::PowerShell
        }
        #[cfg(not(windows))]
        {
            if let Ok(shell) = env::var("SHELL") {
                let lower = shell.to_ascii_lowercase();
                if lower.ends_with("/zsh") || lower == "zsh" {
                    return Self::Zsh;
                }
                if lower.ends_with("/bash") || lower == "bash" {
                    return Self::Bash;
                }
            }
            if cfg!(target_os = "macos") {
                Self::Zsh
            } else {
                Self::Bash
            }
        }
    }

    pub fn reload_hint(self, profile: &Path) -> String {
        match self {
            Self::PowerShell => ". $PROFILE".into(),
            Self::Bash | Self::Zsh => format!("source {}", profile.display()),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::PowerShell => "powershell",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
        }
    }
}

pub fn integration_status(
    shell: Option<ShellKind>,
    profile_override: Option<&Path>,
    language: Language,
) -> Result<(ShellKind, Vec<(PathBuf, bool)>)> {
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let targets = resolve_profile_paths(shell, profile_override, language)?;
    let mut statuses = Vec::with_capacity(targets.len());
    for path in targets {
        let installed = fs::read_to_string(&path).is_ok_and(|content| {
            content.lines().any(|line| {
                let trimmed = line.trim();
                trimmed == BEGIN_MARKER || trimmed == LEGACY_BEGIN_MARKER
            })
        });
        statuses.push((path, installed));
    }
    Ok((shell, statuses))
}

pub fn default_agents() -> Vec<String> {
    vec!["claude".into(), "codex".into()]
}

pub fn render_snippet(shell: ShellKind, agents: &[String]) -> Result<String> {
    let agents = validate_agents(agents)?;
    let mut body = String::new();
    body.push_str(BEGIN_MARKER);
    body.push('\n');
    for (index, agent) in agents.iter().enumerate() {
        if index > 0 {
            body.push('\n');
        }
        match shell {
            ShellKind::PowerShell => {
                body.push_str(&format!(
                    "function {agent} {{\n    if ($env:SLIM_DISABLE -eq '1') {{\n        $cmd = Get-Command {agent} -CommandType Application,ExternalScript | Select-Object -First 1\n        if ($cmd) {{ & $cmd @args }}\n        return\n    }}\n    slim wrap -- {agent} @args\n}}\n"
                ));
            }
            ShellKind::Bash | ShellKind::Zsh => {
                body.push_str(&format!(
                    "{agent}() {{\n  if [ \"${{SLIM_DISABLE:-}}\" = \"1\" ]; then\n    command {agent} \"$@\"\n  else\n    slim wrap -- {agent} \"$@\"\n  fi\n}}\n"
                ));
            }
        }
    }
    body.push_str(END_MARKER);
    body.push('\n');
    Ok(body)
}

pub fn install(
    shell: Option<ShellKind>,
    agents: &[String],
    profile_override: Option<&Path>,
    language: Language,
) -> Result<(ShellKind, Vec<PathBuf>)> {
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let snippet = render_snippet(shell, agents)?;
    let targets = resolve_profile_paths(shell, profile_override, language)?;
    for path in &targets {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "{} {}",
                    language.text("Could not create", "无法创建"),
                    parent.display()
                )
            })?;
        }
        let existing = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "{} {}",
                        language.text("Could not read", "无法读取"),
                        path.display()
                    )
                });
            }
        };
        let updated = upsert_managed_block(&existing, &snippet);
        fs::write(path, updated).with_context(|| {
            format!(
                "{} {}",
                language.text("Could not write", "无法写入"),
                path.display()
            )
        })?;
    }
    Ok((shell, targets))
}

pub fn uninstall(
    shell: Option<ShellKind>,
    profile_override: Option<&Path>,
    language: Language,
) -> Result<Vec<PathBuf>> {
    let shell = shell.unwrap_or_else(ShellKind::detect);
    let targets = resolve_profile_paths(shell, profile_override, language)?;
    let mut updated_paths = Vec::new();
    for path in targets {
        let existing = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "{} {}",
                        language.text("Could not read", "无法读取"),
                        path.display()
                    )
                });
            }
        };
        let (updated, changed) = remove_managed_block(&existing);
        if changed {
            fs::write(&path, updated).with_context(|| {
                format!(
                    "{} {}",
                    language.text("Could not write", "无法写入"),
                    path.display()
                )
            })?;
            updated_paths.push(path);
        }
    }
    Ok(updated_paths)
}

fn validate_agents(agents: &[String]) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for raw in agents {
        for part in raw.split(',') {
            let name = part.trim();
            if name.is_empty() {
                continue;
            }
            if !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                bail!("Invalid agent command name: {name:?}");
            }
            if !result.iter().any(|existing: &String| existing == name) {
                result.push(name.to_owned());
            }
        }
    }
    if result.is_empty() {
        bail!("At least one agent command name is required");
    }
    Ok(result)
}

fn resolve_profile_paths(
    shell: ShellKind,
    profile_override: Option<&Path>,
    language: Language,
) -> Result<Vec<PathBuf>> {
    if let Some(path) = profile_override {
        return Ok(vec![path.to_path_buf()]);
    }
    let home = home_dir()
        .context(language.text("Could not determine home directory", "无法确定用户主目录"))?;
    match shell {
        ShellKind::Bash => Ok(vec![home.join(".bashrc")]),
        ShellKind::Zsh => {
            let root = env::var_os("ZDOTDIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or(home);
            Ok(vec![root.join(".zshrc")])
        }
        ShellKind::PowerShell => {
            #[cfg(windows)]
            {
                let documents = windows_documents_dir(&home);
                Ok(vec![
                    documents
                        .join("PowerShell")
                        .join("Microsoft.PowerShell_profile.ps1"),
                    documents
                        .join("WindowsPowerShell")
                        .join("Microsoft.PowerShell_profile.ps1"),
                ])
            }
            #[cfg(not(windows))]
            {
                Ok(vec![
                    home.join(".config")
                        .join("powershell")
                        .join("Microsoft.PowerShell_profile.ps1"),
                ])
            }
        }
    }
}

#[cfg(windows)]
fn windows_documents_dir(home: &Path) -> PathBuf {
    let onedrive = home.join("OneDrive").join("Documents");
    if onedrive.join("PowerShell").is_dir() || onedrive.join("WindowsPowerShell").is_dir() {
        return onedrive;
    }
    home.join("Documents")
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
}

fn upsert_managed_block(existing: &str, block: &str) -> String {
    let (cleaned, _) = remove_managed_block(existing);
    if cleaned.trim().is_empty() {
        return block.to_owned();
    }
    let mut output = cleaned;
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output.push('\n');
    output.push_str(block);
    output
}

fn remove_managed_block(existing: &str) -> (String, bool) {
    let mut output = Vec::new();
    let mut inside = false;
    let mut removed = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed == BEGIN_MARKER || trimmed == LEGACY_BEGIN_MARKER {
            inside = true;
            removed = true;
            continue;
        }
        if inside {
            if trimmed == END_MARKER || trimmed == LEGACY_END_MARKER {
                inside = false;
            }
            continue;
        }
        output.push(line);
    }
    if !removed {
        return (existing.to_owned(), false);
    }
    while output.last().is_some_and(|line| line.trim().is_empty()) {
        output.pop();
    }
    if output.is_empty() {
        return (String::new(), true);
    }
    let mut joined = output.join("\n");
    joined.push('\n');
    (joined, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_powershell_and_posix_snippets_with_disable_escape_hatch() -> Result<()> {
        let ps = render_snippet(ShellKind::PowerShell, &["claude".into(), "codex".into()])?;
        assert!(ps.contains("function claude {"));
        assert!(ps.contains("function codex {"));
        assert!(ps.contains("SLIM_DISABLE"));
        assert!(ps.contains("slim wrap -- claude @args"));

        let zsh = render_snippet(ShellKind::Zsh, &["claude".into()])?;
        assert!(zsh.contains("claude() {"));
        assert!(zsh.contains("command claude \"$@\""));
        assert!(zsh.contains("slim wrap -- claude \"$@\""));

        assert!(render_snippet(ShellKind::Bash, &["claude; rm -rf /".into()]).is_err());
        Ok(())
    }

    #[test]
    fn upserts_and_removes_managed_block_idempotently() -> Result<()> {
        let block = render_snippet(ShellKind::Zsh, &["claude".into()])?;
        let existing = "export PATH=\"$HOME/.local/bin:$PATH\"\n";
        let once = upsert_managed_block(existing, &block);
        let twice = upsert_managed_block(&once, &block);
        assert_eq!(once, twice);
        assert!(once.starts_with(existing));

        let (restored, changed) = remove_managed_block(&once);
        assert!(changed);
        assert_eq!(restored, existing);

        let (untouched, changed_again) = remove_managed_block(&restored);
        assert!(!changed_again);
        assert_eq!(untouched, existing);

        let legacy = format!(
            "{existing}\n{LEGACY_BEGIN_MARKER}\nclaude() {{ slimgate wrap -- claude \"$@\"; }}\n{LEGACY_END_MARKER}\n"
        );
        let migrated = upsert_managed_block(&legacy, &block);
        assert!(!migrated.contains("slimgate"));
        assert!(migrated.contains("slim wrap -- claude"));
        Ok(())
    }
}
