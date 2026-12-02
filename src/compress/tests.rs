use serde_json::json;
use tempfile::tempdir;

use super::*;

fn settings(names: &[&str], min_chars: usize, save_overflow_blobs: bool) -> Compression {
    Compression {
        enabled: true,
        rules: names.iter().map(|name| (*name).to_string()).collect(),
        min_chars,
        save_overflow_blobs,
    }
}

fn chat_request(output: &str) -> Value {
    json!({
        "model": "gpt-test",
        "messages": [
            { "role": "user", "content": output },
            { "role": "tool", "tool_call_id": "call_1", "content": output }
        ]
    })
}

#[test]
fn finds_tool_text_without_changing_other_content_blocks() {
    let temp = tempdir().unwrap();
    let compressor = Compressor::new(temp.path());
    let log = "the same console output\n".repeat(100);
    let settings = settings(&["collapse_repeated_lines"], 100, false);
    let image = json!({"type": "image", "source": {"type": "base64", "data": "image-bytes"}});
    let mut anthropic = json!({"messages": [{"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": [
            {"type": "text", "text": log}, image,
            {"type": "text", "text": "small output"}
        ]},
        {"type": "text", "text": log}
    ]}]});
    let stats = compressor.compress(&mut anthropic, Protocol::Anthropic, &settings);
    assert_eq!(
        stats.original_bytes,
        (log.len() + "small output".len()) as u64
    );
    assert_eq!(stats.changed_blocks, 1);
    let blocks = &anthropic["messages"][0]["content"];
    let tool_blocks = &blocks[0]["content"];
    assert_eq!(blocks[0]["is_error"], true);
    assert_eq!(tool_blocks[1], image);
    assert_eq!(tool_blocks[2]["text"], "small output");
    assert_eq!(blocks[1]["text"], log);

    let mut openai = chat_request(&log);
    let stats = compressor.compress(&mut openai, Protocol::OpenAi, &settings);
    assert_eq!(stats.changed_blocks, 1);
    assert_eq!(openai["messages"][0]["content"], log);
    assert!(
        openai["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("99 repeated lines")
    );

    let mut responses = json!({"input": [
        {"type": "function_call_output", "call_id": "call_1", "output": log},
        {"type": "custom_tool_call_output", "call_id": "call_2", "output": [
            {"type": "input_text", "text": log},
            {"type": "input_image", "image_url": "test-image"}
        ]},
        {"type": "message", "role": "user", "content": log}
    ]});
    let stats = compressor.compress(&mut responses, Protocol::OpenAi, &settings);
    assert_eq!(stats.changed_blocks, 2);
    assert_eq!(
        responses["input"][1]["output"][1]["image_url"],
        "test-image"
    );
    assert_eq!(responses["input"][2]["content"], log);
}

#[test]
fn survives_restart_and_recreates_a_missing_snapshot() {
    let temp = tempdir().unwrap();
    let disk = temp.path();
    let original = format!("开头\n{}末尾\n", "一次长文本\n".repeat(300));
    let settings = settings(&["head_tail_truncate"], 250, true);
    let mut first = chat_request(&original);
    let stats = Compressor::new(disk).compress(&mut first, Protocol::OpenAi, &settings);
    assert_eq!(stats.changed_blocks, 1);
    assert!(stats.estimated_tokens_saved() > 0);
    let compressed = first["messages"][1]["content"].as_str().unwrap();
    assert!(compressed.starts_with("开头") && compressed.ends_with("末尾\n"));

    let blob = std::fs::read_dir(disk.join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(compressed.contains(&blob.display().to_string()));
    assert_eq!(std::fs::read_to_string(&blob).unwrap(), original);
    assert_eq!(
        std::fs::read_dir(disk.join("compression-cache"))
            .unwrap()
            .count(),
        1
    );

    let second_compressor = Compressor::new(disk);
    let mut second = chat_request(&original);
    assert_eq!(
        second_compressor.compress(&mut second, Protocol::OpenAi, &settings),
        stats
    );
    assert_eq!(first, second);

    std::fs::remove_file(&blob).unwrap();
    let mut third = chat_request(&original);
    second_compressor.compress(&mut third, Protocol::OpenAi, &settings);
    assert_eq!(std::fs::read_to_string(&blob).unwrap(), original);
    assert_eq!(first, third);

    let mut different = chat_request(&original);
    let mut settings = settings;
    settings.save_overflow_blobs = false;
    second_compressor.compress(&mut different, Protocol::OpenAi, &settings);
    assert_ne!(first, different);
    assert!(
        !different["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Read ")
    );
}

#[test]
fn keeps_the_overflow_when_the_snapshot_write_fails() {
    let directory = tempdir().unwrap();
    let unavailable = directory.path().join("file");
    std::fs::write(&unavailable, "a regular file").unwrap();
    let compressor = Compressor::new(unavailable);
    let original = "different text than a valid path or blob\n".repeat(100);
    let mut request = chat_request(&original);
    let config = settings(&["head_tail_truncate"], 200, true);
    let stats = compressor.compress(&mut request, Protocol::OpenAi, &config);
    assert_eq!(stats.changed_blocks, 0);
    assert_eq!(request, chat_request(&original));
}

#[test]
fn applies_structure_rules_and_preserves_failure_context() {
    let temp = tempdir().unwrap();
    let compressor = Compressor::new(temp.path());
    let config = settings(&RULE_NAMES[..RULE_NAMES.len() - 1], 100, false);
    let cases = [
        (
            format!(
                "\x1b[32mcomplete\x1b[0m\n\n\n{}\rupdated\n\tmore details\n",
                "progress display ".repeat(20)
            ),
            "complete\n\nupdated\n\tmore details\n",
            "progress display",
        ),
        (
            format!(
                "{}--- FAIL: TestRegression (0s)\n details\n",
                "--- PASS: TestExample (0s)\n".repeat(20)
            ),
            "FAIL: TestRegression",
            "PASS: TestExample",
        ),
        (
            format!(
                "diff --git a/Cargo.lock b/Cargo.lock\n{}FAIL: formatter\ndiff --git a/src/lib.rs b/src/lib.rs\n+source change\n",
                "+dependency archive checksum\n".repeat(20)
            ),
            "FAIL: formatter\ndiff --git a/src/lib.rs",
            "dependency archive checksum",
        ),
        (
            format!(
                ".\n├── node_modules\n{}└── src\n    └── lib.rs\n",
                (0..20)
                    .map(|i| format!("│   ├── dependency-file-{i}.js\n"))
                    .collect::<String>()
            ),
            "└── src\n    └── lib.rs\n",
            "dependency-file-",
        ),
        (
            serde_json::to_string(
                &(0..20)
                    .map(|id| json!({"id": id, "message": "logged value"}))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
            "omitted 14 of 20 items",
            "\"id\":10",
        ),
    ];
    for (input, kept, omitted) in cases {
        let mut request = chat_request(&input);
        let stats = compressor.compress(&mut request, Protocol::OpenAi, &config);
        let output = request["messages"][1]["content"].as_str().unwrap();
        assert_eq!(stats.changed_blocks, 1, "{output}");
        assert!(output.contains(kept), "{output}");
        assert!(!output.contains(omitted), "{output}");
    }
}

#[test]
fn measures_trigger_threshold_in_unicode_characters() {
    let temp = tempdir().unwrap();
    let compressor = Compressor::new(temp.path());
    let log = "小\n".repeat(60);
    let mut request = chat_request(&log);
    let config = settings(&["collapse_repeated_lines"], 120, false);
    let stats = compressor.compress(&mut request, Protocol::OpenAi, &config);
    assert_eq!(stats.changed_blocks, 0);
    assert_eq!(request, chat_request(&log));
}

#[test]
fn handles_windows_file_rows_nbsp_git_binary_and_wrapped_lists() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let rules = [
        "filter_directory_tree",
        "filter_lockfile_diff",
        "truncate_json_array",
    ];
    let config = settings(&rules, 70, false);
    let windows = format!(
        "C:\\demo\n├───node_modules\n{}│\n│   └───bin\n│           dependency-private.exe\n└───src\n        app.rs\n",
        "│       dependency-private.js\n".repeat(8)
    );
    let linux = format!(
        ".\n├── target\n{}└── src\n    └── app.rs\n",
        "│\u{a0}\u{a0} ├── dependency-private.rs\n".repeat(8)
    );
    let binary = format!(
        "diff --git a/bun.lockb b/bun.lockb\nGIT binary patch\nliteral 8\n{}\ndelta 8\n{}diff --git a/src/lib.rs b/src/lib.rs\n+app.rs\n",
        "Habcdefghij\n".repeat(8),
        "Habcdefghij\n".repeat(8)
    );
    for (input, removed) in [
        (windows, "dependency-private"),
        (linux, "dependency-private"),
        (binary, "Habcdefghij"),
    ] {
        let mut body = chat_request(&input);
        assert_eq!(
            compressor
                .compress(&mut body, Protocol::OpenAi, &config)
                .changed_blocks,
            1
        );
        let output = body["messages"][1]["content"].as_str().unwrap();
        assert!(output.contains("app.rs"));
        assert!(!output.contains(removed));
    }
    let json_input = json!({
        "paths": (0..20).map(|i| format!("file-name-{i}.rs")).collect::<Vec<_>>(),
        "items": (0..20).map(|i| if i % 2 == 0 { json!({"id": i, "optional": "field"}) } else { json!({"id": i}) }).collect::<Vec<_>>(),
        "source": "list",
    });
    let mut body = chat_request(&json_input.to_string());
    compressor.compress(&mut body, Protocol::OpenAi, &config);
    let result: Value =
        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["source"], "list");
    assert_eq!(result["paths"].as_array().unwrap().len(), 7);
    assert_eq!(result["items"].as_array().unwrap().len(), 7);
    assert_eq!(result["items"][6]["id"], 19);
}

#[test]
fn preserves_indented_diagnostics_after_the_final_windows_tree_branch() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let config = settings(&["filter_directory_tree"], 70, false);
    let diagnostics = "    {\"error\":\"important diagnostics\"}\r\n    at src/main.rs:28\r\n";

    for separator in ["\r\n", "            \r\n"] {
        let input = format!(
            "C:\\demo\r\n\\---node_modules\r\n{}    |   \r\n    \\---child\r\n            private.log\r\n{separator}{diagnostics}",
            "    |   dependency-private.js\r\n".repeat(8),
        );
        let mut body = chat_request(&input);
        let stats = compressor.compress(&mut body, Protocol::OpenAi, &config);

        assert_eq!(stats.changed_blocks, 1);
        let output = body["messages"][1]["content"].as_str().unwrap();
        assert!(!output.contains("dependency-private.js"));
        assert!(!output.contains("private.log"));
        assert!(output.ends_with(&format!("{separator}{diagnostics}")));
    }
}

#[test]
fn compresses_both_shell_result_types_and_preserves_outcomes_and_json() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let original = "repeat repeated shell line\n".repeat(50);
    let mut body = json!({"input": [
        {"type":"local_shell_call_output", "id": "legacy", "output": json!({"stdout": original, "exit_code": 3}).to_string()},
        {"type":"shell_call_output", "call_id":"shell", "output": [{"stdout":"short", "stderr":original, "outcome":{"type":"exit", "exit_code":2}}]}
    ]});
    let stats = compressor.compress(
        &mut body,
        Protocol::OpenAi,
        &settings(&["collapse_repeated_lines"], 100, false),
    );
    assert_eq!(stats.changed_blocks, 2);
    let legacy: Value = serde_json::from_str(body["input"][0]["output"].as_str().unwrap()).unwrap();
    assert_eq!(legacy["exit_code"], 3);
    assert!(legacy["stdout"].as_str().unwrap().contains("omitted"));
    assert!(
        body["input"][1]["output"][0]["stderr"]
            .as_str()
            .unwrap()
            .contains("omitted")
    );
    assert_eq!(body["input"][1]["output"][0]["outcome"]["exit_code"], 2);
}

#[test]
fn applies_array_rules_to_opaque_serialized_shell_output() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let entries = (0..20)
        .map(|id| json!({"id": id, "name": format!("generated-file-{id}.rs")}))
        .collect::<Vec<_>>();
    let paths = (0..20)
        .map(|id| format!("generated-file-{id}.rs"))
        .collect::<Vec<_>>();
    let mut body = json!({"input": [
        {"type":"local_shell_call_output", "id":"objects", "output": json!(entries).to_string()},
        {"type":"shell_call_output", "call_id":"wrapped", "output": json!({"files": paths, "exit_code": 3}).to_string()},
        {"type":"local_shell_call_output", "id":"strings", "output": json!(paths).to_string()},
    ]});
    let stats = compressor.compress(
        &mut body,
        Protocol::OpenAi,
        &settings(&["truncate_json_array"], 100, false),
    );

    assert_eq!(stats.changed_blocks, 3);
    let decoded = |index: usize| -> Value {
        serde_json::from_str(body["input"][index]["output"].as_str().unwrap()).unwrap()
    };
    assert_eq!(decoded(0).as_array().unwrap().len(), 7);
    assert_eq!(decoded(0)[6]["id"], 19);
    assert_eq!(decoded(1)["files"].as_array().unwrap().len(), 7);
    assert_eq!(decoded(1)["exit_code"], 3);
    assert_eq!(decoded(2).as_array().unwrap().len(), 7);
}

#[test]
fn snapshots_opaque_serialized_shell_output_before_truncating() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let original = json!({"log": "unstructured command diagnostic\n".repeat(50)}).to_string();
    let mut body = json!({"input": [
        {"type":"local_shell_call_output", "id":"opaque", "output": original},
    ]});
    let stats = compressor.compress(
        &mut body,
        Protocol::OpenAi,
        &settings(&["head_tail_truncate"], 180, true),
    );

    assert_eq!(stats.changed_blocks, 1);
    assert!(
        body["input"][0]["output"]
            .as_str()
            .unwrap()
            .contains("omitted")
    );
    let snapshot = std::fs::read_dir(directory.path().join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(std::fs::read_to_string(snapshot).unwrap(), original);
}

#[test]
fn blob_quota_preserves_live_pointers_and_reuses_expired_space() {
    use std::{
        fs::{self, FileTimes, OpenOptions},
        time::{Duration, SystemTime},
    };
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let first = "first unique line of shell output\n".repeat(40);
    let second = "next output from the terminal run\n".repeat(30);
    let storage = Storage {
        blob_max_bytes: first.len() as u64,
        blob_retention_days: 1,
        ..Storage::default()
    };
    let config = settings(&["head_tail_truncate"], 180, true);
    let mut request = chat_request(&first);
    assert_eq!(
        compressor
            .compress_with_storage(&mut request, Protocol::OpenAi, &config, &storage)
            .changed_blocks,
        1
    );
    let path = fs::read_dir(directory.path().join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut blocked = chat_request(&second);
    assert_eq!(
        compressor
            .compress_with_storage(&mut blocked, Protocol::OpenAi, &config, &storage)
            .changed_blocks,
        0
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), first);
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(
            FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(2 * 86400)),
        )
        .unwrap();
    compressor.maintain_storage(&storage);
    assert!(!path.exists());
    assert_eq!(
        compressor
            .compress_with_storage(&mut blocked, Protocol::OpenAi, &config, &storage)
            .changed_blocks,
        1
    );
}
