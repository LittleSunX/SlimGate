use std::{borrow::Cow, fmt::Write};

use serde_json::Value;

use super::{CompressionRule, RuleContext};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum BuiltinRule {
    StripAnsi,
    CollapseTestPass,
    FilterLockfileDiff,
    CollapseRepeatedLines,
    FilterDirectoryTree,
    TruncateJsonArray,
    HeadTailTruncate,
}

impl BuiltinRule {
    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "strip_ansi" => Some(Self::StripAnsi),
            "collapse_test_pass" => Some(Self::CollapseTestPass),
            "filter_lockfile_diff" => Some(Self::FilterLockfileDiff),
            "collapse_repeated_lines" => Some(Self::CollapseRepeatedLines),
            "filter_directory_tree" => Some(Self::FilterDirectoryTree),
            "truncate_json_array" => Some(Self::TruncateJsonArray),
            "head_tail_truncate" => Some(Self::HeadTailTruncate),
            _ => None,
        }
    }
}

impl CompressionRule for BuiltinRule {
    fn apply(&self, input: &str, context: &RuleContext<'_>) -> Option<String> {
        match self {
            Self::StripAnsi => clean_terminal(input),
            Self::CollapseTestPass => collapse_test_pass(input),
            Self::FilterLockfileDiff => filter_lockfile_diff(input),
            Self::CollapseRepeatedLines => collapse_repeated_lines(input),
            Self::FilterDirectoryTree => filter_directory_tree(input),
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
        &format!("[SlimGate omitted {passing} passing tests]\n"),
    );
    Some(output)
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

        let marker = format!("[SlimGate omitted {repeated} repeated lines]\n");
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
            "[SlimGate omitted {omitted} of {total} items]"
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
    let mut marker = format!("\n[SlimGate omitted {omitted} lines");
    if let Some(path) = context.blob_path {
        let _ = write!(marker, ". Read {} for the original output", path.display());
    }
    marker.push_str("]\n");
    Some(format!("{}{marker}{}", &input[..head], &input[tail..]))
}

fn append_omission(output: &mut String, count: &mut usize, kind: &str) {
    if *count > 0 {
        let _ = writeln!(
            output,
            "[SlimGate omitted {} {kind}]",
            std::mem::take(count)
        );
    }
}
