use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use serde_json::Value;

use super::{CompressionRule, RuleContext};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BuiltinRule {
    StripAnsi,
    CollapseTestPass,
    CollapseBuildLogs,
    CompactLintDiagnostics,
    FilterLockfileDiff,
    CompactSearchResults,
    CollapseRepeatedLines,
    FilterDirectoryTree,
    CompactMcpJson,
    TruncateJsonArray,
    HeadTailTruncate,
}

impl BuiltinRule {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "strip_ansi" => Some(Self::StripAnsi),
            "collapse_test_pass" => Some(Self::CollapseTestPass),
            "collapse_build_logs" => Some(Self::CollapseBuildLogs),
            "compact_lint_diagnostics" => Some(Self::CompactLintDiagnostics),
            "filter_lockfile_diff" => Some(Self::FilterLockfileDiff),
            "compact_search_results" => Some(Self::CompactSearchResults),
            "collapse_repeated_lines" => Some(Self::CollapseRepeatedLines),
            "filter_directory_tree" => Some(Self::FilterDirectoryTree),
            "compact_mcp_json" => Some(Self::CompactMcpJson),
            "truncate_json_array" => Some(Self::TruncateJsonArray),
            "head_tail_truncate" => Some(Self::HeadTailTruncate),
            _ => None,
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::StripAnsi => "strip_ansi",
            Self::CollapseTestPass => "collapse_test_pass",
            Self::CollapseBuildLogs => "collapse_build_logs",
            Self::CompactLintDiagnostics => "compact_lint_diagnostics",
            Self::FilterLockfileDiff => "filter_lockfile_diff",
            Self::CompactSearchResults => "compact_search_results",
            Self::CollapseRepeatedLines => "collapse_repeated_lines",
            Self::FilterDirectoryTree => "filter_directory_tree",
            Self::CompactMcpJson => "compact_mcp_json",
            Self::TruncateJsonArray => "truncate_json_array",
            Self::HeadTailTruncate => "head_tail_truncate",
        }
    }

    pub(super) const fn is_fallback(self) -> bool {
        matches!(self, Self::HeadTailTruncate)
    }

    pub(super) const fn skip_for_file_read(self) -> bool {
        !matches!(self, Self::HeadTailTruncate)
    }
}

impl CompressionRule for BuiltinRule {
    fn apply(&self, input: &str, context: &RuleContext<'_>) -> Option<String> {
        match self {
            Self::StripAnsi => clean_terminal(input),
            Self::CollapseTestPass => collapse_test_pass(input),
            Self::CollapseBuildLogs => collapse_build_logs(input, context),
            Self::CompactLintDiagnostics => compact_lint_diagnostics(input),
            Self::FilterLockfileDiff => filter_lockfile_diff(input),
            Self::CompactSearchResults => compact_search_results(input, context),
            Self::CollapseRepeatedLines => collapse_repeated_lines(input),
            Self::FilterDirectoryTree => filter_directory_tree(input),
            Self::CompactMcpJson => compact_mcp_json(input, context),
            Self::TruncateJsonArray => truncate_json_array(input),
            Self::HeadTailTruncate => head_tail_truncate(input, context),
        }
    }
}

fn clean_terminal(input: &str) -> Option<String> {
    let stripped = if input.contains('\x1b') {
        let mut text = TerminalText(String::new());
        vte::Parser::new().advance(&mut text, input.as_bytes());
        Cow::Owned(text.0)
    } else {
        Cow::Borrowed(input)
    };

    if !stripped.contains('\r') {
        let mut previous_blank = false;
        let repeated_blank = stripped.split_inclusive('\n').any(|line| {
            let blank = line.trim().is_empty();
            let repeated = previous_blank && blank;
            previous_blank = blank;
            repeated
        });
        if !repeated_blank {
            return match stripped {
                Cow::Borrowed(_) => None,
                Cow::Owned(output) => Some(output),
            };
        }
    }

    let mut previous_blank = false;
    let mut output = String::new();
    for line in stripped.split_inclusive('\n') {
        let raw = line.trim_end_matches(['\r', '\n']);
        let display = raw.rsplit('\r').next().unwrap_or(raw);
        let is_blank = display.trim().is_empty();
        if !is_blank || !previous_blank {
            output.push_str(display);
            if line.ends_with('\n') {
                output.push('\n');
            }
        }
        previous_blank = is_blank;
    }
    (output != input).then_some(output)
}

struct TerminalText(String);

impl vte::Perform for TerminalText {
    fn print(&mut self, character: char) {
        self.0.push(character);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\r' | b'\n' | b'\t') {
            self.0.push(char::from(byte));
        }
    }
}

fn collapse_test_pass(input: &str) -> Option<String> {
    if !input.contains("PASS") && !input.contains(" ... ok") {
        return None;
    }
    let mut output = String::new();
    let mut insertion = None;
    let mut passing = 0;
    for line in input.split_inclusive('\n') {
        let test_line = line.trim();
        let is_pass = test_line.starts_with("--- PASS: ")
            || test_line.starts_with("PASS ")
            || (test_line.starts_with("test ") && test_line.ends_with(" ... ok"))
            || test_line
                .split_once(" PASSED")
                .is_some_and(|(label, _)| label.contains("::"));
        if is_pass {
            insertion.get_or_insert(output.len());
            passing += 1;
        } else {
            output.push_str(line);
        }
    }
    let insertion = insertion?;
    output.insert_str(
        insertion,
        &format!("[Slim omitted {passing} passing tests]\n"),
    );
    Some(output)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BuildKind {
    Cargo,
    JsPackage,
    PythonPackage,
    Docker,
}

fn collapse_build_logs(input: &str, context: &RuleContext<'_>) -> Option<String> {
    let lines: Vec<&str> = input.split_inclusive('\n').collect();
    if lines.len() < 4 {
        return None;
    }

    let mut counts = [0usize; 4];
    let mut classified = Vec::with_capacity(lines.len());
    for &line in &lines {
        let kind = classify_build_noise(line);
        if let Some(kind) = kind {
            counts[kind as usize] += 1;
        }
        classified.push(kind);
    }

    let total_noise: usize = counts.iter().sum();
    let min_noise = if context.is_build_command() { 3 } else { 4 };
    if total_noise < min_noise {
        return None;
    }

    let mut output = String::with_capacity(input.len() / 2);
    let mut index = 0;
    let mut changed = false;
    while index < lines.len() {
        if classified[index].is_some() {
            let start = index;
            let mut run_noise = 0usize;
            while index < lines.len() {
                if classified[index].is_some() {
                    run_noise += 1;
                    index += 1;
                } else if lines[index].trim().is_empty()
                    && index + 1 < lines.len()
                    && classified[index + 1].is_some()
                {
                    index += 1;
                } else {
                    break;
                }
            }
            let run_bytes: usize = lines[start..index].iter().map(|line| line.len()).sum();
            let marker = format!("[Slim omitted {run_noise} build log lines]\n");
            if run_noise >= 3 && marker.len() < run_bytes {
                output.push_str(&marker);
                changed = true;
            } else {
                for &line in &lines[start..index] {
                    output.push_str(line);
                }
            }
        } else {
            output.push_str(lines[index]);
            index += 1;
        }
    }
    (changed && output.len() < input.len()).then_some(output)
}

fn classify_build_noise(line: &str) -> Option<BuildKind> {
    let trimmed = line.trim();
    if trimmed.is_empty() || is_build_diagnostic(trimmed) {
        return None;
    }

    // Cargo build/check/download output
    if [
        "Compiling ",
        "Downloading ",
        "Downloaded ",
        "Checking ",
        "Fresh ",
        "Updating crates.io index",
        "Updating git repository ",
        "Locking ",
        "Unpacking ",
        "Documenting ",
        "Blocking waiting for file lock",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
    {
        return Some(BuildKind::Cargo);
    }

    // npm / pnpm / yarn / bun install logs
    if [
        "Packages: +",
        "Progress: resolved ",
        "Resolving: ",
        "Lockfile is up to date",
        "Already up to date",
        "Scope: all ",
        "npm http ",
        "npm timing ",
        "npm verb ",
        "npm sill ",
        "npm info ",
        "idealTree:",
        "reify:",
        "[1/4] Resolving packages",
        "[2/4] Fetching packages",
        "[3/4] Linking dependencies",
        "[4/4] Building fresh packages",
        "info Fetching ",
        "Resolving dependencies",
        "Saved lockfile",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
        || (trimmed.starts_with("+/") && trimmed.contains('@'))
    {
        return Some(BuildKind::JsPackage);
    }

    // pip / uv / poetry install logs
    if [
        "Collecting ",
        "Using cached ",
        "Requirement already satisfied: ",
        "Preparing metadata ",
        "Getting requirements to build wheel",
        "Building wheel for ",
        "Created wheel for ",
        "Stored in directory: ",
        "Installing build dependencies",
        "Looking in indexes:",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
        || (trimmed.starts_with("Resolved ") && trimmed.contains(" packages in "))
        || (trimmed.starts_with("Prepared ") && trimmed.contains(" packages in "))
        || (trimmed.starts_with("+ ") && trimmed.contains("=="))
        || (trimmed.contains("━━") && (trimmed.contains("kB/s") || trimmed.contains("MB/s")))
    {
        return Some(BuildKind::PythonPackage);
    }

    // Docker BuildKit & legacy docker build logs
    if is_docker_buildkit_line(trimmed)
        || (trimmed.starts_with("=> ") && !trimmed.contains("naming to "))
        || (trimmed.starts_with("Step ") && trimmed.contains('/') && trimmed.contains(" : "))
        || trimmed.starts_with("---> ")
        || trimmed.starts_with("Removing intermediate container ")
        || is_docker_layer_progress(trimmed)
    {
        return Some(BuildKind::Docker);
    }

    None
}

fn is_build_diagnostic(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("error[")
        || lower.starts_with("fatal:")
        || lower.starts_with("warning:")
        || lower.starts_with("warning[")
        || lower.starts_with("warn ")
        || lower.starts_with("warn:")
        || lower.starts_with("npm err!")
        || lower.starts_with("npm error")
        || lower.starts_with("err_pnpm")
        || lower.starts_with("--> ")
        || lower.starts_with("note:")
        || lower.starts_with("help:")
        || lower.starts_with("caused by:")
        || lower.starts_with("traceback ")
        || lower.starts_with("finished ")
        || lower.starts_with("running ")
        || lower.starts_with("successfully ")
        || lower.starts_with("done in ")
        || lower.starts_with("added ")
        || lower.contains(" error:")
        || lower.contains(" error[")
        || lower.contains("failed to ")
        || lower.contains("command failed")
        || lower.contains("panicked at")
        || lower.contains("exit code:")
        || lower.contains("exit status")
        || lower.contains("non-zero")
        || lower.contains("writing image ")
        || lower.contains("naming to ")
}

fn is_docker_buildkit_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let Some(after) = rest[digits..].strip_prefix(' ') else {
        return false;
    };
    !after.is_empty()
}

fn is_docker_layer_progress(trimmed: &str) -> bool {
    let Some((id, status)) = trimmed.split_once(": ") else {
        return false;
    };
    id.len() >= 8
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && [
            "Waiting",
            "Pulling fs layer",
            "Downloading",
            "Verifying Checksum",
            "Download complete",
            "Extracting",
            "Pull complete",
            "Already exists",
        ]
        .iter()
        .any(|prefix| status.starts_with(prefix))
}

fn filter_lockfile_diff(input: &str) -> Option<String> {
    if !input.contains("diff --git ") {
        return None;
    }
    let mut output = String::new();
    let mut skipping = false;
    let mut binary = false;
    let mut dropped = 0;
    for line in input.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("diff --git ") {
            append_omission(&mut output, &mut dropped, "lockfile diff lines");
            skipping = lockfile_header(header.trim_end());
            binary = false;
            output.push_str(line);
        } else if skipping && (is_git_diff_line(line) || (binary && is_git_binary_line(line))) {
            binary |= line.trim_end() == "GIT binary patch";
            dropped += 1;
        } else {
            append_omission(&mut output, &mut dropped, "lockfile diff lines");
            skipping = false;
            output.push_str(line);
        }
    }
    append_omission(&mut output, &mut dropped, "lockfile diff lines");
    (output != input).then_some(output)
}

fn is_git_diff_line(line: &str) -> bool {
    line.trim_end_matches(['\r', '\n']).is_empty()
        || line.starts_with(['+', '-', '@', ' ', '\\'])
        || [
            "index ",
            "new file mode ",
            "deleted file mode ",
            "old mode ",
            "new mode ",
            "similarity index ",
            "rename from ",
            "rename to ",
            "Binary files ",
            "GIT binary patch",
        ]
        .iter()
        .any(|&prefix| line.starts_with(prefix))
}

fn is_git_binary_line(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(size) = line
        .strip_prefix("literal ")
        .or_else(|| line.strip_prefix("delta "))
    {
        return !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit());
    }
    let Some((&prefix, encoded)) = line.as_bytes().split_first() else {
        return false;
    };
    let size = match prefix {
        b'A'..=b'Z' => usize::from(prefix - b'A' + 1),
        b'a'..=b'z' => usize::from(prefix - b'a' + 27),
        _ => return false,
    };
    encoded.len() == size.div_ceil(4) * 5 && encoded.iter().all(u8::is_ascii_graphic)
}

fn lockfile_header(header: &str) -> bool {
    let paths = header
        .strip_prefix("a/")
        .and_then(|paths| paths.rsplit_once(" b/"))
        .or_else(|| {
            header
                .strip_prefix("\"a/")?
                .strip_suffix('"')?
                .rsplit_once("\" \"b/")
        });
    paths.is_some_and(|(left, right)| is_lockfile(left) && is_lockfile(right))
}

fn is_lockfile(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "package-lock.json"
            | "npm-shrinkwrap.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "Cargo.lock"
            | "composer.lock"
            | "Gemfile.lock"
            | "poetry.lock"
            | "uv.lock"
            | "Pipfile.lock"
            | "flake.lock"
            | "go.sum"
    )
}

enum SearchLine<'a> {
    Grep { path: &'a str, rest: &'a str },
    Path(&'a str),
    Other(&'a str),
}

fn compact_search_results(input: &str, context: &RuleContext<'_>) -> Option<String> {
    let trimmed_start = input.trim_start();
    if trimmed_start.starts_with(['{', '['])
        || input.contains("diff --git ")
        || input.contains("├──")
        || input.contains("└──")
        || input.contains("+---")
    {
        return None;
    }

    let raw_lines: Vec<&str> = input
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let non_empty: Vec<&str> = raw_lines
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let min_lines = if context.is_search_tool() { 6 } else { 10 };
    if non_empty.len() < min_lines {
        return None;
    }

    let is_search = context.is_search_tool();
    let mut parsed = Vec::with_capacity(non_empty.len());
    let mut grep_count = 0usize;
    let mut path_count = 0usize;
    for &line in &non_empty {
        if let Some((path, rest)) = parse_grep_line(line, is_search) {
            grep_count += 1;
            parsed.push(SearchLine::Grep { path, rest });
        } else if is_path_line(line) {
            path_count += 1;
            parsed.push(SearchLine::Path(line.trim()));
        } else {
            parsed.push(SearchLine::Other(line));
        }
    }

    let total = non_empty.len();
    let is_grep_mode = grep_count * 10 >= total * 7;
    let is_file_mode = !is_grep_mode && path_count * 10 >= total * 8;
    if !is_grep_mode && !is_file_mode {
        return None;
    }

    let paths: Vec<&str> = parsed
        .iter()
        .filter_map(|entry| match entry {
            SearchLine::Grep { path, .. } if is_grep_mode => Some(*path),
            SearchLine::Path(path) if is_file_mode => Some(*path),
            _ => None,
        })
        .collect();

    let prefix = common_dir_prefix(&paths).filter(|p| {
        let header_cost = "[Slim common prefix: ]\n".len() + p.len();
        p.len() * paths.len() > header_cost + 24
    });

    let mut rendered: Vec<String> = Vec::with_capacity(parsed.len() + 2);
    if is_file_mode {
        let formatted: Vec<String> = parsed
            .iter()
            .map(|entry| match entry {
                SearchLine::Path(path) => strip_prefix_opt(path, prefix).to_owned(),
                SearchLine::Grep { path, rest } => {
                    format!("{}{rest}", strip_prefix_opt(path, prefix))
                }
                SearchLine::Other(other) => (*other).to_owned(),
            })
            .collect();
        const HEAD_FILES: usize = 15;
        const TAIL_FILES: usize = 10;
        if formatted.len() > HEAD_FILES + TAIL_FILES + 5 {
            let omitted = formatted.len() - HEAD_FILES - TAIL_FILES;
            rendered.extend_from_slice(&formatted[..HEAD_FILES]);
            rendered.push(format!(
                "[Slim omitted {omitted} of {} files]",
                formatted.len()
            ));
            rendered.extend_from_slice(&formatted[formatted.len() - TAIL_FILES..]);
        } else {
            rendered = formatted;
        }
    } else {
        // Grep mode: cap per-file spam first, then overall excessive match lists.
        let mut file_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for entry in &parsed {
            if let SearchLine::Grep { path, .. } = entry {
                *file_counts.entry(*path).or_insert(0) += 1;
            }
        }
        let apply_per_file_cap = grep_count > 35;
        let mut seen_per_file: BTreeMap<&str, usize> = BTreeMap::new();
        let mut omitted_per_file: BTreeMap<&str, usize> = BTreeMap::new();
        let mut condensed: Vec<String> = Vec::with_capacity(parsed.len());

        const PER_FILE_HEAD: usize = 5;
        const PER_FILE_TAIL: usize = 2;

        for entry in &parsed {
            match entry {
                SearchLine::Grep { path, rest } => {
                    let display_path = strip_prefix_opt(path, prefix);
                    let total_for_file = file_counts[path];
                    let pos = {
                        let count = seen_per_file.entry(*path).or_insert(0);
                        let current = *count;
                        *count += 1;
                        current
                    };
                    if apply_per_file_cap && total_for_file > PER_FILE_HEAD + PER_FILE_TAIL + 3 {
                        if pos < PER_FILE_HEAD {
                            condensed.push(format!("{display_path}{rest}"));
                        } else if pos == PER_FILE_HEAD {
                            let skipped = total_for_file - PER_FILE_HEAD - PER_FILE_TAIL;
                            omitted_per_file.insert(*path, skipped);
                            condensed.push(format!(
                                "[Slim omitted {skipped} more matches in {display_path}]"
                            ));
                        } else if pos >= total_for_file - PER_FILE_TAIL {
                            condensed.push(format!("{display_path}{rest}"));
                        }
                    } else {
                        condensed.push(format!("{display_path}{rest}"));
                    }
                }
                SearchLine::Path(path) => {
                    condensed.push(strip_prefix_opt(path, prefix).to_owned());
                }
                SearchLine::Other(other) => {
                    condensed.push((*other).to_owned());
                }
            }
        }

        const HEAD_MATCHES: usize = 20;
        const TAIL_MATCHES: usize = 10;
        if condensed.len() > HEAD_MATCHES + TAIL_MATCHES + 10 {
            let omitted = condensed.len() - HEAD_MATCHES - TAIL_MATCHES;
            rendered.extend_from_slice(&condensed[..HEAD_MATCHES]);
            rendered.push(format!(
                "[Slim omitted {omitted} of {} match lines across {} files]",
                condensed.len(),
                file_counts.len()
            ));
            rendered.extend_from_slice(&condensed[condensed.len() - TAIL_MATCHES..]);
        } else {
            rendered = condensed;
        }
    }

    let mut output = String::with_capacity(input.len());
    if let Some(prefix) = prefix {
        let _ = writeln!(output, "[Slim common prefix: {prefix}]");
    }
    for (idx, line) in rendered.iter().enumerate() {
        output.push_str(line);
        if idx + 1 < rendered.len() || input.ends_with('\n') {
            output.push('\n');
        }
    }
    (output.len() < input.len()).then_some(output)
}

fn parse_grep_line(line: &str, allow_unnumbered: bool) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with(['[', '{', '-', '+', '*', '#', '|', '>']) {
        return None;
    }
    let search_start = if has_windows_drive_prefix(trimmed) {
        2
    } else {
        0
    };
    let colon_offset = trimmed[search_start..].find(':')?;
    let colon = search_start + colon_offset;
    let path = &trimmed[..colon];
    if !is_path_line(path) {
        return None;
    }
    let rest = &trimmed[colon..];
    let after_colon = &rest[1..];
    let digits = after_colon.bytes().take_while(u8::is_ascii_digit).count();
    let has_line_number = digits > 0
        && after_colon
            .as_bytes()
            .get(digits)
            .is_some_and(|b| matches!(b, b':' | b'-'));
    if has_line_number || (allow_unnumbered && !after_colon.is_empty()) {
        Some((path, rest))
    } else {
        None
    }
}

fn is_path_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3
        || trimmed.contains('\t')
        || trimmed.contains("  ")
        || trimmed.contains("://")
        || trimmed.contains(": ")
        || trimmed.starts_with(['-', '+', '*', '#', '[', '{', '|', '>', '"', '\''])
    {
        return false;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return true;
    }
    // Single-segment filename with extension (e.g. Cargo.toml)
    trimmed.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !stem.contains(' ')
            && !ext.is_empty()
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn has_windows_drive_prefix(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn common_dir_prefix<'a>(paths: &[&'a str]) -> Option<&'a str> {
    let first = *paths.first()?;
    if paths.len() < 4 {
        return None;
    }
    let mut prefix_len = first.len();
    for &path in &paths[1..] {
        let limit = prefix_len.min(path.len());
        let shared = first.as_bytes()[..limit]
            .iter()
            .zip(path.as_bytes()[..limit].iter())
            .take_while(|(a, b)| a == b)
            .count();
        prefix_len = shared;
        if prefix_len < 12 {
            return None;
        }
    }
    // Snap back to a UTF-8 char boundary and directory separator ('/' or '\\').
    while prefix_len > 0 && !first.is_char_boundary(prefix_len) {
        prefix_len -= 1;
    }
    let candidate = &first[..prefix_len];
    let cut = candidate.rfind(['/', '\\'])?;
    let dir_prefix = &first[..=cut];
    let sep_count = dir_prefix
        .bytes()
        .filter(|b| matches!(b, b'/' | b'\\'))
        .count();
    let meaningful = dir_prefix.len() >= 12
        && (sep_count >= 2 || (has_windows_drive_prefix(dir_prefix) && sep_count >= 1));
    meaningful.then_some(dir_prefix)
}

fn strip_prefix_opt<'a>(path: &'a str, prefix: Option<&str>) -> &'a str {
    prefix.and_then(|p| path.strip_prefix(p)).unwrap_or(path)
}

fn collapse_repeated_lines(input: &str) -> Option<String> {
    let mut output = String::new();
    let mut lines = input.split_inclusive('\n').peekable();
    let mut changed = false;
    while let Some(line) = lines.next() {
        output.push_str(line);
        let mut repeated = 0;
        while lines.peek() == Some(&line) {
            repeated += 1;
            lines.next();
        }
        if repeated == 0 {
            continue;
        }

        let marker = format!("[Slim omitted {repeated} repeated lines]\n");
        if marker.len() < line.len() * repeated {
            output.push_str(&marker);
            changed = true;
        } else {
            for _ in 0..repeated {
                output.push_str(line);
            }
        }
    }
    changed.then_some(output)
}

fn filter_directory_tree(input: &str) -> Option<String> {
    if !input.contains("──") && !input.contains("+---") && !input.contains("\\---") {
        return None;
    }
    let mut output = String::new();
    let mut excluded_depth = None;
    let mut dropped = 0;
    for line in input.split_inclusive('\n') {
        let entry = tree_entry(line);
        if let Some((depth, windows)) = excluded_depth {
            let rail = line.trim();
            let is_rail = !rail.is_empty()
                && rail
                    .chars()
                    .all(|character| character.is_whitespace() || matches!(character, '│' | '|'));
            if entry.is_some_and(|(current, _, kind)| {
                current > depth && (windows || kind != TreeKind::File)
            }) || is_rail
            {
                dropped += 1;
                continue;
            }
            append_omission(&mut output, &mut dropped, "dependency tree entries");
            excluded_depth = None;
        }
        if let Some((depth, name, kind)) = entry
            && kind != TreeKind::File
            && matches!(name, "node_modules" | "target" | ".git")
        {
            excluded_depth = Some((depth, kind == TreeKind::Windows));
        }
        output.push_str(line);
    }
    append_omission(&mut output, &mut dropped, "dependency tree entries");
    (output != input).then_some(output)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Unix,
    Windows,
    File,
}

fn tree_entry(mut line: &str) -> Option<(usize, &str, TreeKind)> {
    let mut depth = 0;
    while let Some(rest) = tree_indent(line) {
        line = rest;
        depth += 1;
    }
    for (connector, kind) in [
        ("├───", TreeKind::Windows),
        ("└───", TreeKind::Windows),
        ("+---", TreeKind::Windows),
        ("\\---", TreeKind::Windows),
        ("├──", TreeKind::Unix),
        ("└──", TreeKind::Unix),
    ] {
        if let Some(name) = line.strip_prefix(connector) {
            let name = name.trim();
            let name = name.split_once(" -> ").map_or(name, |(name, _)| name);
            return Some((depth, name.trim_end_matches(['/', '\\']), kind));
        }
    }
    (depth > 0 && !line.trim().is_empty()).then_some((depth, line.trim(), TreeKind::File))
}

fn tree_indent(line: &str) -> Option<&str> {
    let mut characters = line.chars();
    let first = characters.next()?;
    let is_space = |character| matches!(character, ' ' | '\u{a0}');
    if !matches!(first, '│' | '|') && !is_space(first) {
        return None;
    }
    for _ in 0..3 {
        if !characters.next().is_some_and(is_space) {
            return None;
        }
    }
    Some(characters.as_str())
}

fn compact_mcp_json(input: &str, context: &RuleContext<'_>) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() > 2 * 1024 * 1024 || !trimmed.starts_with(['{', '[']) {
        return None;
    }
    let mut value: Value = serde_json::from_str(trimmed).ok()?;
    let aggressive = context.is_mcp_tool() || looks_like_mcp_or_query_json(&value);
    compact_json_node(&mut value, aggressive, 0, false);
    let compact = serde_json::to_string(&value).ok()?;
    (compact.len() < input.len()).then_some(compact)
}

fn looks_like_mcp_or_query_json(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "content"
                        | "structuredContent"
                        | "results"
                        | "items"
                        | "records"
                        | "rows"
                        | "hits"
                        | "matches"
                        | "nodes"
                        | "edges"
                        | "issues"
                        | "pull_requests"
                        | "documents"
                        | "entries"
                        | "data"
                )
            }) || fields.values().any(|v| {
                v.as_array()
                    .is_some_and(|arr| arr.len() >= 3 && arr.iter().all(Value::is_object))
            })
        }
        Value::Array(items) => items.len() >= 3 && items.iter().all(Value::is_object),
        _ => false,
    }
}

fn compact_json_node(
    value: &mut Value,
    aggressive: bool,
    depth: usize,
    in_multi_object_array: bool,
) {
    match value {
        Value::Object(fields) => {
            // Unwrap and compact embedded JSON payloads inside MCP text content blocks.
            let is_mcp_text_block = fields.get("type").and_then(Value::as_str) == Some("text")
                && fields.get("text").and_then(Value::as_str).is_some();
            if is_mcp_text_block && let Some(Value::String(text)) = fields.get_mut("text") {
                let inner = text.trim();
                if inner.len() >= 400
                    && inner.starts_with(['{', '['])
                    && let Ok(mut parsed) = serde_json::from_str::<Value>(inner)
                {
                    compact_json_node(&mut parsed, true, 0, false);
                    if let Ok(serialized) = serde_json::to_string(&parsed)
                        && serialized.len() < text.len()
                    {
                        *text = serialized;
                    }
                }
            }

            let child_in_array = in_multi_object_array;
            for (key, child) in fields.iter_mut() {
                if child_in_array
                    && let Value::String(text) = child
                    && !is_protected_string_key(key)
                    && let Some(shortened) = trim_bloated_json_string(text)
                {
                    *text = shortened;
                    continue;
                }
                compact_json_node(child, aggressive, depth + 1, false);
            }

            if aggressive || depth > 0 {
                fields.retain(|key, child| {
                    if is_protected_presence_key(key, depth) {
                        return true;
                    }
                    !is_empty_json_value(child)
                });
            }
        }
        Value::Array(items) => {
            let is_multi_object = items.len() >= 3 && items.iter().all(Value::is_object);
            for item in items.iter_mut() {
                compact_json_node(item, aggressive, depth + 1, is_multi_object);
            }
            // Fold medium-sized (6..10) oversized homogeneous object arrays when in MCP/query mode;
            // arrays with >= 10 items are handled consistently by `truncate_json_array` (3 + 3).
            if aggressive && (6..10).contains(&items.len()) {
                let exemplar = &items[0];
                let homogeneous = items.iter().all(|item| similar_json_items(exemplar, item))
                    && exemplar.as_object().is_some_and(|fields| {
                        fields
                            .keys()
                            .any(|key| items.iter().all(|item| item.get(key).is_some()))
                    });
                if homogeneous
                    && serde_json::to_string(items).is_ok_and(|serialized| serialized.len() > 2_400)
                {
                    const KEPT: usize = 2;
                    let total = items.len();
                    let omitted = total - KEPT * 2;
                    items.splice(
                        KEPT..total - KEPT,
                        std::iter::once(Value::String(format!(
                            "[Slim omitted {omitted} of {total} items]"
                        ))),
                    );
                }
            }
        }
        _ => {}
    }
}

fn is_empty_json_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

fn is_protected_presence_key(key: &str, depth: usize) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "error"
            | "errors"
            | "iserror"
            | "is_error"
            | "status"
            | "ok"
            | "success"
            | "code"
            | "exit_code"
            | "exitcode"
    ) {
        return true;
    }
    depth == 0
        && matches!(
            lower.as_str(),
            "results"
                | "items"
                | "rows"
                | "records"
                | "data"
                | "matches"
                | "hits"
                | "nodes"
                | "files"
                | "content"
                | "message"
        )
}

fn is_protected_string_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "error"
            | "errors"
            | "stack"
            | "traceback"
            | "diff"
            | "patch"
            | "code"
            | "source"
            | "query"
            | "sql"
            | "command"
            | "path"
            | "url"
    )
}

fn trim_bloated_json_string(text: &str) -> Option<String> {
    const LIMIT_CHARS: usize = 500;
    const HEAD_CHARS: usize = 200;
    const TAIL_CHARS: usize = 100;
    let total_chars = text.chars().count();
    if total_chars <= LIMIT_CHARS {
        return None;
    }
    let head = text.char_indices().nth(HEAD_CHARS)?.0;
    let tail = text.char_indices().rev().nth(TAIL_CHARS - 1)?.0;
    let omitted = total_chars - HEAD_CHARS - TAIL_CHARS;
    let shortened = format!(
        "{}\n[Slim omitted {omitted} chars]\n{}",
        &text[..head],
        &text[tail..]
    );
    (shortened.len() < text.len()).then_some(shortened)
}

fn truncate_json_array(input: &str) -> Option<String> {
    let input = input.trim();
    if input.len() > 1024 * 1024 || !input.starts_with(['[', '{']) {
        return None;
    }
    let mut value: Value = serde_json::from_str(input).ok()?;
    truncate_arrays(&mut value)
        .then(|| serde_json::to_string(&value).ok())
        .flatten()
}

fn truncate_arrays(value: &mut Value) -> bool {
    if let Value::Object(fields) = value {
        let mut changed = false;
        for field in fields.values_mut() {
            changed |= truncate_arrays(field);
        }
        return changed;
    }
    let Some(items) = value.as_array_mut() else {
        return false;
    };
    const KEPT: usize = 3;
    let total = items.len();
    if total < 2 * KEPT + 4 {
        return false;
    }
    let exemplar = &items[0];
    if !items
        .iter()
        .all(|value| similar_json_items(exemplar, value))
    {
        return false;
    }
    if let Some(fields) = exemplar.as_object()
        && !fields
            .keys()
            .any(|key| items.iter().all(|item| item.get(key).is_some()))
    {
        return false;
    }
    let omitted = total - KEPT * 2;
    items.splice(
        KEPT..total - KEPT,
        std::iter::once(Value::String(format!(
            "[Slim omitted {omitted} of {total} items]"
        ))),
    );
    true
}

fn similar_json_items(first: &Value, second: &Value) -> bool {
    match (first, second) {
        (Value::Object(_), Value::Object(b)) => !["error", "errors"].into_iter().any(|key| {
            b.get(key).is_some_and(|value| match value {
                Value::Null | Value::Bool(false) => false,
                Value::String(text) => !text.is_empty(),
                Value::Array(items) => !items.is_empty(),
                Value::Object(fields) => !fields.is_empty(),
                _ => true,
            })
        }),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len(),
        _ => std::mem::discriminant(first) == std::mem::discriminant(second),
    }
}

fn head_tail_truncate(input: &str, context: &RuleContext<'_>) -> Option<String> {
    input.chars().nth(context.max_chars)?;
    let kept = context.max_chars.saturating_mul(2) / 5;
    let head = input.char_indices().nth(kept)?.0;
    let tail = if kept == 0 {
        input.len()
    } else {
        input.char_indices().rev().nth(kept - 1)?.0
    };
    let omitted = input[head..tail].lines().count();
    let mut marker = format!("\n[Slim omitted {omitted} lines");
    if let Some(path) = context.blob_path {
        let _ = write!(marker, ". Read {} for the original output", path.display());
    }
    marker.push_str("]\n");
    Some(format!("{}{marker}{}", &input[..head], &input[tail..]))
}

fn append_omission(output: &mut String, count: &mut usize, kind: &str) {
    if *count > 0 {
        let _ = writeln!(output, "[Slim omitted {} {kind}]", std::mem::take(count));
    }
}

#[derive(Default)]
struct OmittedDiagnosticGroup {
    omitted: usize,
    files: BTreeSet<String>,
}

fn compact_lint_diagnostics(input: &str) -> Option<String> {
    if let Some(compacted) = compact_rust_diagnostics(input) {
        return Some(compacted);
    }
    compact_line_diagnostics(input)
}

fn compact_rust_diagnostics(input: &str) -> Option<String> {
    if !input.contains(" --> ") {
        return None;
    }
    let lines: Vec<&str> = input.split_inclusive('\n').collect();
    if lines.len() < 12 {
        return None;
    }

    const KEEP_PER_CODE: usize = 3;
    const MIN_TOTAL_DIAGS: usize = 6;

    // Parse into spans: either a Rust diagnostic block or a plain line.
    enum Span<'a> {
        Plain(&'a str),
        Diag {
            code: String,
            file: Option<String>,
            start: usize,
            end: usize,
        },
    }

    let mut spans = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_diags = 0usize;
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim_end_matches(['\r', '\n']);
        if is_rust_diag_header(trimmed)
            && i + 1 < lines.len()
            && lines[i + 1].trim_start().starts_with("--> ")
        {
            let start = i;
            let file = lines[i + 1]
                .trim_start()
                .strip_prefix("--> ")
                .map(|loc| extract_location_file(loc.trim()));
            i += 2;
            while i < lines.len() {
                let next = lines[i].trim_end_matches(['\r', '\n']);
                if next.trim().is_empty() {
                    i += 1;
                    break;
                }
                if is_rust_diag_header(next)
                    && i + 1 < lines.len()
                    && lines[i + 1].trim_start().starts_with("--> ")
                {
                    break;
                }
                i += 1;
            }
            let code = extract_rust_diag_code(&lines[start..i]);
            *counts.entry(code.clone()).or_default() += 1;
            total_diags += 1;
            spans.push(Span::Diag {
                code,
                file,
                start,
                end: i,
            });
        } else {
            spans.push(Span::Plain(lines[i]));
            i += 1;
        }
    }

    if total_diags < MIN_TOTAL_DIAGS || !counts.values().any(|&c| c > KEEP_PER_CODE) {
        return None;
    }

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut omitted_groups: BTreeMap<String, OmittedDiagnosticGroup> = BTreeMap::new();
    let mut omitted_total = 0usize;
    let mut output = String::with_capacity(input.len());

    // Find trailing plain summary lines (e.g. `warning: ... generated 12 warnings`) so we place the
    // Slim summary cleanly before them.
    let trailing_plain_start = spans
        .iter()
        .rposition(|span| matches!(span, Span::Diag { .. }))
        .map_or(spans.len(), |idx| idx + 1);

    for span in &spans[..trailing_plain_start] {
        match span {
            Span::Plain(line) => output.push_str(line),
            Span::Diag {
                code,
                file,
                start,
                end,
            } => {
                let count = seen.entry(code.clone()).or_default();
                *count += 1;
                if *count <= KEEP_PER_CODE {
                    for line in &lines[*start..*end] {
                        output.push_str(line);
                    }
                } else {
                    omitted_total += 1;
                    let group = omitted_groups.entry(code.clone()).or_default();
                    group.omitted += 1;
                    if let Some(path) = file {
                        group.files.insert(path.clone());
                    }
                }
            }
        }
    }

    if omitted_total == 0 {
        return None;
    }

    append_lint_omission_summary(&mut output, omitted_total, &omitted_groups, KEEP_PER_CODE);
    for span in &spans[trailing_plain_start..] {
        if let Span::Plain(line) = span {
            output.push_str(line);
        }
    }

    (output.len() < input.len()).then_some(output)
}

fn is_rust_diag_header(line: &str) -> bool {
    (line.starts_with("warning: ") || line.starts_with("warning[") || line.starts_with("error[E"))
        && !line.contains(" generated ")
}

fn extract_rust_diag_code(block: &[&str]) -> String {
    let first = block[0].trim_end_matches(['\r', '\n']);
    if let Some(rest) = first
        .strip_prefix("error[")
        .or_else(|| first.strip_prefix("warning["))
        && let Some((code, _)) = rest.split_once(']')
        && !code.is_empty()
    {
        return code.to_owned();
    }
    for line in &block[1..] {
        let trimmed = line.trim();
        for marker in ["#[warn(", "#[deny(", "#[forbid("] {
            if let Some((_, after)) = trimmed.split_once(marker)
                && let Some((lint, _)) = after.split_once(')')
            {
                let lint = lint.trim();
                if !lint.is_empty() {
                    return lint.to_owned();
                }
            }
        }
    }
    let body = first.strip_prefix("warning: ").unwrap_or(first);
    let prefix = body
        .split_once('`')
        .map_or(body, |(before, _)| before)
        .trim_end_matches([':', ' ']);
    if prefix.is_empty() {
        "warning".into()
    } else {
        format!("warning: {prefix}")
    }
}

fn extract_location_file(location: &str) -> String {
    let mut parts = location.rsplitn(3, ':');
    let last = parts.next();
    let second = parts.next();
    let rest = parts.next();
    if let (Some(col), Some(line), Some(path)) = (last, second, rest)
        && col.chars().all(|c| c.is_ascii_digit())
        && line.chars().all(|c| c.is_ascii_digit())
    {
        return path.to_owned();
    }
    location.to_owned()
}

struct ParsedLineDiag {
    code: String,
    file: Option<String>,
    line_num: Option<u32>,
    is_eslint: bool,
}

fn compact_line_diagnostics(input: &str) -> Option<String> {
    const KEEP_PER_CODE: usize = 3;
    const MIN_TOTAL_DIAGS: usize = 6;

    let lines: Vec<&str> = input.split_inclusive('\n').collect();
    if lines.len() < MIN_TOTAL_DIAGS {
        return None;
    }

    // Pass 1: count diagnostics per code across the input.
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_diags = 0usize;
    let mut current_eslint_file: Option<&str> = None;
    let mut parsed: Vec<Option<ParsedLineDiag>> = Vec::with_capacity(lines.len());

    for &raw_line in &lines {
        let trimmed = raw_line.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            current_eslint_file = None;
            parsed.push(None);
            continue;
        }
        if let Some(diag) = parse_line_diagnostic(trimmed, current_eslint_file) {
            *counts.entry(diag.code.clone()).or_default() += 1;
            total_diags += 1;
            parsed.push(Some(diag));
            continue;
        }
        if looks_like_eslint_file_header(trimmed) {
            current_eslint_file = Some(trimmed);
        } else if !trimmed.starts_with([' ', '\t']) {
            current_eslint_file = None;
        }
        parsed.push(None);
    }

    if total_diags < MIN_TOTAL_DIAGS || !counts.values().any(|&c| c > KEEP_PER_CODE) {
        return None;
    }

    // Pass 2: rebuild output, keeping first KEEP_PER_CODE occurrences per code and pruning
    // continuation lines, mypy notes for omitted errors, and orphan ESLint file headers.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut omitted_groups: BTreeMap<String, OmittedDiagnosticGroup> = BTreeMap::new();
    let mut omitted_total = 0usize;
    let mut output = String::with_capacity(input.len());

    let last_diag_idx = parsed
        .iter()
        .rposition(Option::is_some)
        .unwrap_or(lines.len().saturating_sub(1));

    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim_end_matches(['\r', '\n']);

        // Handle ESLint section (file header followed by indented ESLint diagnostics).
        if parsed[i].is_none()
            && looks_like_eslint_file_header(trimmed)
            && i + 1 < lines.len()
            && parsed[i + 1].as_ref().is_some_and(|d| d.is_eslint)
        {
            let header_line = lines[i];
            let mut section_kept = String::new();
            let mut j = i + 1;
            while j < lines.len() {
                if let Some(ref diag) = parsed[j]
                    && diag.is_eslint
                {
                    let count = seen.entry(diag.code.clone()).or_default();
                    *count += 1;
                    if *count <= KEEP_PER_CODE {
                        section_kept.push_str(lines[j]);
                    } else {
                        omitted_total += 1;
                        let group = omitted_groups.entry(diag.code.clone()).or_default();
                        group.omitted += 1;
                        if let Some(ref f) = diag.file {
                            group.files.insert(f.clone());
                        }
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            if !section_kept.is_empty() {
                output.push_str(header_line);
                output.push_str(&section_kept);
            } else if j < lines.len() && lines[j].trim().is_empty() {
                // Also drop the blank separator line after a completely omitted file section.
                j += 1;
            }
            if i <= last_diag_idx && j > last_diag_idx {
                append_lint_omission_summary(
                    &mut output,
                    omitted_total,
                    &omitted_groups,
                    KEEP_PER_CODE,
                );
            }
            i = j;
            continue;
        }

        if let Some(ref diag) = parsed[i] {
            let count = seen.entry(diag.code.clone()).or_default();
            *count += 1;
            let keep = *count <= KEEP_PER_CODE;
            if keep {
                output.push_str(lines[i]);
            } else {
                omitted_total += 1;
                let group = omitted_groups.entry(diag.code.clone()).or_default();
                group.omitted += 1;
                if let Some(ref f) = diag.file {
                    group.files.insert(f.clone());
                }
            }
            let diag_file = diag.file.as_deref();
            let diag_line = diag.line_num;
            let mut j = i + 1;
            // Consume indented continuation lines (e.g. tsc multi-line type mismatch details) or
            // immediately following mypy `file:line: note:` lines belonging to this diagnostic.
            while j < lines.len() && parsed[j].is_none() {
                let next_trimmed = lines[j].trim_end_matches(['\r', '\n']);
                let is_indented_cont = !next_trimmed.trim().is_empty()
                    && (next_trimmed.starts_with("  ") || next_trimmed.starts_with('\t'));
                let is_matching_note = is_mypy_note_for(next_trimmed, diag_file, diag_line);
                if is_indented_cont || is_matching_note {
                    if keep {
                        output.push_str(lines[j]);
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            if i <= last_diag_idx && j > last_diag_idx && omitted_total > 0 {
                append_lint_omission_summary(
                    &mut output,
                    omitted_total,
                    &omitted_groups,
                    KEEP_PER_CODE,
                );
            }
            i = j;
            continue;
        }

        output.push_str(lines[i]);
        i += 1;
    }

    if omitted_total == 0 {
        return None;
    }
    (output.len() < input.len()).then_some(output)
}

fn append_lint_omission_summary(
    output: &mut String,
    omitted_total: usize,
    groups: &BTreeMap<String, OmittedDiagnosticGroup>,
    kept_per_code: usize,
) {
    if omitted_total == 0 {
        return;
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let _ = writeln!(
        output,
        "[Slim omitted {omitted_total} repeated lint diagnostics:"
    );
    for (code, group) in groups {
        let files = group.files.len();
        if files > 0 {
            let unit = if files == 1 { "file" } else { "files" };
            let _ = writeln!(
                output,
                "  - {code}: {} more across {files} {unit} ({kept_per_code} shown)",
                group.omitted
            );
        } else {
            let _ = writeln!(
                output,
                "  - {code}: {} more ({kept_per_code} shown)",
                group.omitted
            );
        }
    }
    output.push_str("]\n");
}

fn parse_line_diagnostic(line: &str, current_eslint_file: Option<&str>) -> Option<ParsedLineDiag> {
    if let Some(file) = current_eslint_file
        && let Some(diag) = parse_eslint_line(line, file)
    {
        return Some(diag);
    }
    if let Some(diag) = parse_tsc_line(line) {
        return Some(diag);
    }
    if let Some(diag) = parse_colon_diagnostic_line(line) {
        return Some(diag);
    }
    None
}

fn looks_like_eslint_file_header(line: &str) -> bool {
    if line.is_empty()
        || line.starts_with([' ', '\t', '[', '-', '#', '✖', '×'])
        || line.len() > 260
        || line.contains("  ")
    {
        return false;
    }
    const EXTENSIONS: &[&str] = &[
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue", ".svelte", ".astro",
        ".css", ".scss", ".less", ".json", ".py", ".rs", ".go",
    ];
    let lower = line.to_ascii_lowercase();
    EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn parse_eslint_line(line: &str, file: &str) -> Option<ParsedLineDiag> {
    if !line.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed = line.trim();
    let (loc, rest) = trimmed.split_once(char::is_whitespace)?;
    let (line_s, col_s) = loc.split_once(':')?;
    if line_s.is_empty()
        || col_s.is_empty()
        || !line_s.bytes().all(|b| b.is_ascii_digit())
        || !col_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let rest = rest.trim_start();
    let (severity, msg_and_rule) = rest.split_once(char::is_whitespace)?;
    if !matches!(severity, "error" | "warning" | "warn") {
        return None;
    }
    let msg_and_rule = msg_and_rule.trim();
    let (msg, rule) = msg_and_rule.rsplit_once("  ")?;
    let rule = rule.trim();
    if msg.trim().is_empty() || !is_eslint_rule_id(rule) {
        return None;
    }
    Some(ParsedLineDiag {
        code: rule.to_owned(),
        file: Some(file.to_owned()),
        line_num: line_s.parse().ok(),
        is_eslint: true,
    })
}

fn is_eslint_rule_id(token: &str) -> bool {
    if token.len() < 3 || token.len() > 96 || token.contains(char::is_whitespace) {
        return false;
    }
    let has_separator = token.contains('-') || token.contains('/') || token.contains('_');
    has_separator
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'@' | b'.'))
}

fn parse_tsc_line(line: &str) -> Option<ParsedLineDiag> {
    // Format A: `src/app.ts(42,10): error TS2322: ...`
    if let Some((file_and_loc, rest)) = line.split_once("): ")
        && let Some((file, loc)) = file_and_loc.rsplit_once('(')
        && let Some((line_s, col_s)) = loc.split_once(',')
        && !file.is_empty()
        && !line_s.is_empty()
        && !col_s.is_empty()
        && line_s.bytes().all(|b| b.is_ascii_digit())
        && col_s.bytes().all(|b| b.is_ascii_digit())
        && let Some(code) = extract_ts_code(rest)
    {
        return Some(ParsedLineDiag {
            code,
            file: Some(file.to_owned()),
            line_num: line_s.parse().ok(),
            is_eslint: false,
        });
    }
    // Format B (`tsc --pretty`): `src/app.ts:42:10 - error TS2322: ...`
    if let Some((loc_part, rest)) = line.split_once(" - ")
        && let Some((file, line_num)) = split_file_line_col(loc_part)
        && let Some(code) = extract_ts_code(rest)
    {
        return Some(ParsedLineDiag {
            code,
            file: Some(file.to_owned()),
            line_num: Some(line_num),
            is_eslint: false,
        });
    }
    None
}

fn extract_ts_code(rest: &str) -> Option<String> {
    let after_sev = rest
        .strip_prefix("error ")
        .or_else(|| rest.strip_prefix("warning "))?;
    let (code, _) = after_sev.split_once(':')?;
    let digits = code.strip_prefix("TS")?;
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(code.to_owned())
    } else {
        None
    }
}

fn parse_colon_diagnostic_line(line: &str) -> Option<ParsedLineDiag> {
    // Handles:
    // - Ruff / Flake8 / Pylint: `path.py:42:10: F401 'os' imported but unused`
    // - Mypy: `path.py:42: error: Incompatible types [assignment]`
    // - Pyright: `  path.py:42:10 - error: ... (reportGeneralTypeIssues)`
    // - Rustc short: `src/a.rs:12:5: error[E0425]: ...`
    let trimmed = line.trim_start();
    if let Some((loc_part, rest)) = trimmed.split_once(" - ")
        && (rest.starts_with("error:") || rest.starts_with("warning:"))
        && let Some((file, line_num)) = split_file_line_col(loc_part)
        && let Some(code) = extract_trailing_paren_code(rest)
    {
        return Some(ParsedLineDiag {
            code,
            file: Some(file.to_owned()),
            line_num: Some(line_num),
            is_eslint: false,
        });
    }

    let (file, line_num, rest) = split_colon_location_and_body(trimmed)?;
    // Rust short format: `error[E0425]: ...` or `warning[...]: ...`
    if let Some(after) = rest
        .strip_prefix("error[")
        .or_else(|| rest.strip_prefix("warning["))
        && let Some((code, _)) = after.split_once(']')
        && !code.is_empty()
    {
        return Some(ParsedLineDiag {
            code: code.to_owned(),
            file: Some(file.to_owned()),
            line_num: Some(line_num),
            is_eslint: false,
        });
    }
    // Mypy: `error: message [error-code]`
    if (rest.starts_with("error:") || rest.starts_with("warning:"))
        && let Some(code) = extract_trailing_bracket_code(rest)
    {
        return Some(ParsedLineDiag {
            code,
            file: Some(file.to_owned()),
            line_num: Some(line_num),
            is_eslint: false,
        });
    }
    // Ruff / Flake8 / Pylint: `<CODE> message` or `<CODE>: message`
    let token = rest
        .split_whitespace()
        .next()?
        .trim_end_matches(':')
        .trim_matches(['[', ']']);
    if is_lint_rule_code(token) {
        return Some(ParsedLineDiag {
            code: token.to_owned(),
            file: Some(file.to_owned()),
            line_num: Some(line_num),
            is_eslint: false,
        });
    }
    None
}

fn split_file_line_col(loc: &str) -> Option<(&str, u32)> {
    let (prefix, col_s) = loc.rsplit_once(':')?;
    if col_s.is_empty() || !col_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (file, line_s) = prefix.rsplit_once(':')?;
    if file.is_empty() || line_s.is_empty() || !line_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((file, line_s.parse().ok()?))
}

fn split_colon_location_and_body(line: &str) -> Option<(&str, u32, &str)> {
    let bytes = line.as_bytes();
    // Skip optional Windows drive prefix like `C:\`.
    let start = if bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    let rel_colon = line[start..].find(':')?;
    let colon1 = start + rel_colon;
    let file = &line[..colon1];
    if file.is_empty() || file.contains(char::is_whitespace) {
        return None;
    }
    let after1 = &line[colon1 + 1..];
    let colon2 = after1.find(':')?;
    let line_s = &after1[..colon2];
    if line_s.is_empty() || !line_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let line_num: u32 = line_s.parse().ok()?;
    let after2 = &after1[colon2 + 1..];
    // Optional `:col:` before `: body`
    if let Some(colon3) = after2.find(':')
        && !after2[..colon3].is_empty()
        && after2[..colon3].bytes().all(|b| b.is_ascii_digit())
    {
        let body = after2[colon3 + 1..].trim_start();
        if !body.is_empty() {
            return Some((file, line_num, body));
        }
    }
    let body = after2.trim_start();
    (!body.is_empty()).then_some((file, line_num, body))
}

fn extract_trailing_bracket_code(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    let stripped = trimmed.strip_suffix(']')?;
    let (_, code) = stripped.rsplit_once('[')?;
    if (2..=64).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Some(code.to_owned())
    } else {
        None
    }
}

fn extract_trailing_paren_code(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    let stripped = trimmed.strip_suffix(')')?;
    let (_, code) = stripped.rsplit_once('(')?;
    if code.starts_with("report")
        && code.len() <= 64
        && code.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        Some(code.to_owned())
    } else {
        None
    }
}

fn is_lint_rule_code(token: &str) -> bool {
    let prefix_len = token.bytes().take_while(|b| b.is_ascii_uppercase()).count();
    let rest = &token[prefix_len..];
    (1..=5).contains(&prefix_len)
        && (2..=5).contains(&rest.len())
        && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_mypy_note_for(line: &str, file: Option<&str>, line_num: Option<u32>) -> bool {
    let (Some(file), Some(line_num)) = (file, line_num) else {
        return false;
    };
    let Some((note_file, note_line, body)) = split_colon_location_and_body(line) else {
        return false;
    };
    note_file == file && note_line == line_num && body.starts_with("note:")
}
