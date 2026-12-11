use serde_json::json;
use tempfile::tempdir;

use super::*;

fn settings(names: &[&str], min_chars: usize, save_overflow_blobs: bool) -> Compression {
    Compression {
        enabled: true,
        rules: names.iter().map(|name| (*name).to_string()).collect(),
        min_chars,
        structured_min_chars: min_chars,
        save_overflow_blobs,
        skip_tools: Vec::new(),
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

#[test]
fn links_tool_context_across_protocols_and_guards_file_reads_with_stable_cache() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let config = Compression::default();

    // A cargo build log (~1.1 KB): above structured_min_chars (800), below min_chars (2000).
    let mut build_log = String::new();
    for idx in 0..24 {
        build_log.push_str(&format!("   Compiling workspace-crate-{idx:02} v0.1.0\n"));
    }
    build_log.push_str("error[E0308]: mismatched types\n  --> src/lib.rs:42:5\n");
    assert!(build_log.chars().count() > 800 && build_log.chars().count() < 2000);

    // 1) Anthropic tool_use("Read") skips log-folding rules to protect file contents,
    //    while tool_use("Bash", command: "cargo build") compresses the exact same text.
    let make_anthropic = || {
        json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "toolu_read", "name": "Read", "input": {"file_path": "tests/fixture.log"}},
                        {"type": "tool_use", "id": "toolu_bash", "name": "Bash", "input": {"command": "cargo build --release"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_read", "content": build_log},
                        {"type": "tool_result", "tool_use_id": "toolu_bash", "content": build_log}
                    ]
                }
            ]
        })
    };
    let mut first = make_anthropic();
    let stats = compressor.compress(&mut first, Protocol::Anthropic, &config);
    assert_eq!(stats.changed_blocks, 1);
    assert_eq!(first["messages"][1]["content"][0]["content"], build_log);
    let bash_out = first["messages"][1]["content"][1]["content"]
        .as_str()
        .unwrap();
    assert!(bash_out.contains("build log lines"), "{bash_out}");
    assert!(bash_out.contains("error[E0308]"), "{bash_out}");
    assert!(bash_out.contains("src/lib.rs:42:5"), "{bash_out}");

    // Prompt Cache determinism: replaying the exact conversation yields byte-identical output.
    let mut replay = make_anthropic();
    assert_eq!(
        compressor.compress(&mut replay, Protocol::Anthropic, &config),
        stats
    );
    assert_eq!(first, replay);

    // 2) OpenAI Chat Completions tool_calls JSON string arguments
    let mut chat = json!({
        "model": "gpt-5.4",
        "messages": [
            {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_chat_1",
                    "type": "function",
                    "function": {"name": "exec_command", "arguments": "{\"cmd\":\"cargo build\"}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_chat_1", "content": build_log}
        ]
    });
    assert_eq!(
        compressor
            .compress(&mut chat, Protocol::OpenAi, &config)
            .changed_blocks,
        1
    );
    assert!(
        chat["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("build log lines")
    );

    // 3) OpenAI Responses API local_shell_call & function_call
    let mut responses = json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "local_shell_call", "call_id": "call_sh", "action": {"command": ["cargo", "build"]}},
            {"type": "local_shell_call_output", "call_id": "call_sh", "output": json!({"stdout": build_log, "exit_code": 1}).to_string()},
            {"type": "function_call", "call_id": "call_rd", "name": "read_file", "arguments": "{\"path\":\"a.txt\"}"},
            {"type": "function_call_output", "call_id": "call_rd", "output": build_log}
        ]
    });
    assert_eq!(
        compressor
            .compress(&mut responses, Protocol::OpenAi, &config)
            .changed_blocks,
        1
    );
    let sh_out: Value =
        serde_json::from_str(responses["input"][1]["output"].as_str().unwrap()).unwrap();
    assert!(
        sh_out["stdout"]
            .as_str()
            .unwrap()
            .contains("build log lines")
    );
    assert_eq!(responses["input"][3]["output"], build_log);
}

#[test]
fn applies_tiered_thresholds_between_structured_rules_and_fallback_truncation() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let config = Compression::default();
    assert_eq!(config.structured_min_chars, 800);
    assert_eq!(config.min_chars, 2_000);

    // Unstructured prose of ~1,200 chars: above 800, below 2,000 -> NOT truncated!
    let prose = (0..25)
        .map(|i| format!("Line {i:02}: distinct developer note explaining architecture detail.\n"))
        .collect::<String>();
    assert!(prose.chars().count() > 800 && prose.chars().count() < 2_000);
    let mut req = chat_request(&prose);
    assert_eq!(
        compressor
            .compress(&mut req, Protocol::OpenAi, &config)
            .changed_blocks,
        0
    );
    assert_eq!(req["messages"][1]["content"], prose);

    // Structured pretty MCP JSON of ~1,200 chars: above 800 -> compressed structurally without head_tail_truncate!
    let mcp_json = serde_json::to_string_pretty(&json!({
        "results": (0..6).map(|i| json!({
            "id": i,
            "title": format!("Issue #{i}"),
            "assignee": null,
            "milestone": null,
            "closed_at": null,
            "description": "",
            "labels": [],
            "metadata": {}
        })).collect::<Vec<_>>()
    }))
    .unwrap();
    assert!(mcp_json.chars().count() > 800 && mcp_json.chars().count() < 2_000);
    let mut req = chat_request(&mcp_json);
    let stats = compressor.compress(&mut req, Protocol::OpenAi, &config);
    assert_eq!(stats.changed_blocks, 1);
    let out = req["messages"][1]["content"].as_str().unwrap();
    assert!(
        !out.contains("Read "),
        "must not invoke fallback blob truncation"
    );
    assert!(!out.contains("assignee"));
    let parsed: Value = serde_json::from_str(out).unwrap();
    assert_eq!(parsed["results"].as_array().unwrap().len(), 6);
}

#[test]
fn compacts_mcp_json_nested_text_boilerplate_and_oversized_fields_while_keeping_errors() {
    let directory = tempdir().unwrap();
    let compressor = Compressor::new(directory.path());
    let config = Compression::default();

    let long_html = format!("<div>{}</div>", "boilerplate html snippet ".repeat(60));
    let inner = serde_json::to_string_pretty(&json!({
        "status": "ok",
        "results": (0..8).map(|i| json!({
            "id": i,
            "title": format!("Search hit {i}"),
            "body": long_html,
            "assignee": null,
            "empty_list": [],
            "empty_obj": {},
            "empty_str": "",
            "nested": {"a": null, "b": ""}
        })).collect::<Vec<_>>()
    }))
    .unwrap();
    let mcp_envelope = serde_json::to_string_pretty(&json!({
        "isError": false,
        "content": [
            {"type": "text", "text": inner}
        ]
    }))
    .unwrap();

    let mut req = json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_mcp", "name": "mcp__github__search_issues", "input": {"q": "slim"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_mcp", "content": mcp_envelope}
            ]}
        ]
    });
    let stats = compressor.compress(&mut req, Protocol::Anthropic, &config);
    assert_eq!(stats.changed_blocks, 1);
    assert!(stats.compressed_bytes * 5 < stats.original_bytes);
    let out_str = req["messages"][1]["content"][0]["content"]
        .as_str()
        .unwrap();
    let parsed: Value = serde_json::from_str(out_str).unwrap();
    assert_eq!(parsed["isError"], false);
    let inner_parsed: Value =
        serde_json::from_str(parsed["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inner_parsed["status"], "ok");
    let results = inner_parsed["results"].as_array().unwrap();
    // 8 oversized items in MCP context -> 2 head + marker + 2 tail = 5 items
    assert_eq!(results.len(), 5);
    assert!(
        results[2]
            .as_str()
            .unwrap()
            .contains("omitted 4 of 8 items")
    );
    assert!(results[0].get("assignee").is_none());
    assert!(results[0].get("nested").is_none());
    assert!(
        results[0]["body"]
            .as_str()
            .unwrap()
            .contains("Slim omitted")
    );

    // Preserve active error objects from array folding!
    let error_items = serde_json::to_string_pretty(&json!({
        "results": (0..8).map(|i| json!({
            "id": i,
            "error": if i == 4 { "timeout connecting to db" } else { "" },
            "summary": format!("query step {i} completed with metadata payload"),
            "extra": null,
            "empty_list": []
        })).collect::<Vec<_>>()
    }))
    .unwrap();
    let report = inspect_text(
        &error_items,
        &config,
        &ToolCallContext {
            tool_name: Some("mcp__pg__query".into()),
            command: None,
        },
        true,
    );
    let out = report.output.unwrap();
    assert!(out.contains("timeout connecting to db"), "{out}");
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["results"].as_array().unwrap().len(), 8);
}

#[test]
fn collapses_cargo_pnpm_pip_and_docker_build_logs_while_keeping_diagnostics() {
    let config = settings(&["strip_ansi", "collapse_build_logs"], 200, false);

    let pnpm = format!(
        "Scope: all 4 workspace projects\nLockfile is up to date, resolution step is skipped\n{}\nERR_PNPM_RECURSIVE_RUN_FIRST_FAIL Command failed with exit code 1\n",
        (0..20)
            .map(|i| format!(
                "Progress: resolved {}, reused {}, downloaded {i}, added {i}\n",
                100 + i,
                80 + i
            ))
            .collect::<String>()
    );
    let pip = format!(
        "{}ERROR: Could not build wheels for pydantic-core\nSuccessfully installed typing-extensions-4.12.2\n",
        (0..15)
            .map(|i| format!("Collecting package-{i}==1.0.{i}\n  Using cached package_{i}-1.0.{i}-py3-none-any.whl (42 kB)\n"))
            .collect::<String>()
    );
    let docker = format!(
        "{}#18 [builder 9/9] RUN cargo build --release\n#18 1.204 error: could not compile `slim`\n => naming to docker.io/library/slim:latest\n",
        (1..=16)
            .map(|i| format!("#{i} [builder {i}/16] CACHED\n#{i} DONE 0.1s\n"))
            .collect::<String>()
    );

    for (input, kept, cmd) in [
        (pnpm, "ERR_PNPM_RECURSIVE_RUN_FIRST_FAIL", "pnpm install"),
        (
            pip,
            "ERROR: Could not build wheels",
            "pip install -r requirements.txt",
        ),
        (docker, "error: could not compile", "docker build ."),
    ] {
        let report = inspect_text(
            &input,
            &config,
            &ToolCallContext {
                tool_name: Some("Bash".into()),
                command: Some(cmd.into()),
            },
            true,
        );
        let output = report.output.unwrap();
        assert!(report.changed, "{cmd}");
        assert!(output.contains("build log lines"), "{cmd}:\n{output}");
        assert!(output.contains(kept), "{cmd}:\n{output}");
    }
}

#[test]
fn compacts_grep_and_glob_results_with_common_prefix_and_folding() {
    let config = settings(&["compact_search_results"], 200, false);

    // 1) Glob file list (Unix paths, 45 files)
    let glob_list = (0..45)
        .map(|i| format!("/Users/dev/projects/acme-monorepo/packages/core/src/module_{i:02}.rs\n"))
        .collect::<String>();
    let glob_report = inspect_text(
        &glob_list,
        &config,
        &ToolCallContext {
            tool_name: Some("Glob".into()),
            command: None,
        },
        true,
    );
    let glob_out = glob_report.output.unwrap();
    assert!(glob_report.changed);
    assert!(
        glob_out
            .contains("[Slim common prefix: /Users/dev/projects/acme-monorepo/packages/core/src/]"),
        "{glob_out}"
    );
    assert!(
        glob_out.contains("[Slim omitted 20 of 45 files]"),
        "{glob_out}"
    );
    assert!(
        glob_out.contains("module_00.rs") && glob_out.contains("module_44.rs"),
        "{glob_out}"
    );

    // 2) Grep matches (Windows drive paths, 60 matches across files with one noisy file)
    let mut grep_lines = String::new();
    for i in 0..25 {
        grep_lines.push_str(&format!(
            "D:\\workspace\\slim\\src\\compress\\rules.rs:{}:    let value = process({i});\n",
            i + 10
        ));
    }
    for i in 0..35 {
        grep_lines.push_str(&format!(
            "D:\\workspace\\slim\\src\\proxy\\handler_{:02}.rs:{}:    forward_request({i});\n",
            i % 10,
            i + 5
        ));
    }
    let grep_report = inspect_text(
        &grep_lines,
        &config,
        &ToolCallContext {
            tool_name: Some("Grep".into()),
            command: None,
        },
        true,
    );
    let grep_out = grep_report.output.unwrap();
    assert!(grep_report.changed);
    assert!(
        grep_out.contains("[Slim common prefix: D:\\workspace\\slim\\src\\]"),
        "{grep_out}"
    );
    assert!(
        grep_out.contains("more matches in compress\\rules.rs"),
        "{grep_out}"
    );
    assert!(grep_out.contains("match lines across"), "{grep_out}");
    assert!(grep_report.compressed_bytes * 2 < grep_report.original_bytes);
}

#[test]
fn compresses_gemini_function_response_with_context_and_records_blob_paths() {
    let temp = tempdir().unwrap();
    let compressor = Compressor::new(temp.path());
    let mut build_log = String::new();
    for idx in 0..30 {
        build_log.push_str(&format!("   Compiling dep-crate-{idx:02} v1.0.0\n"));
    }
    build_log.push_str("error[E0425]: cannot find value `x`\n");
    let huge_output = format!(
        "head marker\n{}tail marker\n",
        "verbose line from shell tool\n".repeat(120)
    );
    let config = Compression {
        enabled: true,
        structured_min_chars: 200,
        min_chars: 1_500,
        save_overflow_blobs: true,
        rules: vec!["collapse_build_logs".into(), "head_tail_truncate".into()],
        skip_tools: Vec::new(),
    };
    let make_request = || {
        json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{ "text": huge_output }]
                },
                {
                    "role": "model",
                    "parts": [
                        {
                            "functionCall": {
                                "name": "run_shell_command",
                                "args": { "command": "cargo build" }
                            }
                        },
                        {
                            "functionCall": {
                                "name": "read_file",
                                "args": { "path": "src/main.rs" }
                            }
                        },
                        {
                            "functionCall": {
                                "id": "call-huge",
                                "name": "run_shell_command",
                                "args": { "command": "dump-logs" }
                            }
                        }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        {
                            "functionResponse": {
                                "name": "run_shell_command",
                                "response": { "output": build_log }
                            }
                        },
                        {
                            "functionResponse": {
                                "name": "read_file",
                                "response": { "output": build_log }
                            }
                        },
                        {
                            "functionResponse": {
                                "id": "call-huge",
                                "name": "run_shell_command",
                                "response": { "output": huge_output }
                            }
                        }
                    ]
                }
            ]
        })
    };

    let mut first = make_request();
    let stats = compressor.compress(&mut first, Protocol::Gemini, &config);
    assert_eq!(stats.changed_blocks, 2);
    assert_eq!(stats.blob_paths.len(), 1);
    assert!(stats.blob_paths[0].is_file());
    // User prompt is never modified.
    assert_eq!(first["contents"][0]["parts"][0]["text"], huge_output);
    // Build log from run_shell_command is collapsed.
    let collapsed = first["contents"][2]["parts"][0]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    assert!(collapsed.len() < build_log.len(), "{collapsed}");
    assert!(collapsed.contains("error[E0425]"), "{collapsed}");
    // read_file is protected from build-log folding below min_chars.
    assert_eq!(
        first["contents"][2]["parts"][1]["functionResponse"]["response"]["output"],
        build_log
    );
    // Huge output triggers head_tail_truncate and embeds the recorded blob path.
    let truncated = first["contents"][2]["parts"][2]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    assert!(truncated.contains(&stats.blob_paths[0].display().to_string()));

    // Cache hit replay produces identical bytes and identical blob_paths.
    let mut replay = make_request();
    let replay_stats = compressor.compress(&mut replay, Protocol::Gemini, &config);
    assert_eq!(replay, first);
    assert_eq!(replay_stats, stats);
}

#[test]
fn skip_tools_bypasses_all_compression_including_head_tail_truncate() {
    let temp = tempdir().unwrap();
    let compressor = Compressor::new(temp.path());
    let huge = "exact line that must not be touched\n".repeat(120);
    let mut config = settings(
        &["collapse_repeated_lines", "head_tail_truncate"],
        200,
        true,
    );
    config.skip_tools = vec!["Read".into(), "mcp__db__*".into()];

    let mut req = json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "t_read", "name": "Read", "input": { "path": "a.rs" } },
                    { "type": "tool_use", "id": "t_db", "name": "mcp__db__query", "input": { "sql": "SELECT 1" } },
                    { "type": "tool_use", "id": "t_bash", "name": "Bash", "input": { "command": "echo hi" } }
                ]
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "t_read", "content": huge },
                    { "type": "tool_result", "tool_use_id": "t_db", "content": huge },
                    { "type": "tool_result", "tool_use_id": "t_bash", "content": huge }
                ]
            }
        ]
    });

    let stats = compressor.compress(&mut req, Protocol::Anthropic, &config);
    assert_eq!(stats.changed_blocks, 1);
    assert_eq!(req["messages"][1]["content"][0]["content"], huge);
    assert_eq!(req["messages"][1]["content"][1]["content"], huge);
    assert_ne!(req["messages"][1]["content"][2]["content"], huge);

    let report = inspect_text(
        &huge,
        &config,
        &ToolCallContext {
            tool_name: Some("mcp__db__describe".into()),
            command: None,
        },
        true,
    );
    assert!(!report.changed);
    assert_eq!(report.output.as_deref(), Some(huge.as_str()));
}

#[test]
fn compacts_tsc_eslint_ruff_mypy_and_clippy_diagnostics_while_preserving_uniques() {
    let config = settings(&["compact_lint_diagnostics"], 200, false);

    // 1) TypeScript (`tsc`) with 10 TS2322 errors + 1 unique TS2304 + summary line
    let mut tsc = String::new();
    for i in 0..10 {
        tsc.push_str(&format!(
            "src/module_{}.ts({},5): error TS2322: Type 'string' is not assignable to type 'number'.\n  Overload 1 of 2 failed for arg {i}.\n",
            i % 4,
            i + 10
        ));
    }
    tsc.push_str("src/entry.ts(3,1): error TS2304: Cannot find name 'MISSING_SYMBOL'.\n");
    tsc.push_str("Found 11 errors in 5 files.\n");

    let tsc_report = inspect_text(
        &tsc,
        &config,
        &ToolCallContext {
            tool_name: Some("Bash".into()),
            command: Some("npx tsc --noEmit".into()),
        },
        true,
    );
    let tsc_out = tsc_report.output.unwrap();
    assert!(tsc_report.changed, "{tsc_out}");
    assert!(tsc_out.contains("TS2304"), "{tsc_out}");
    assert!(tsc_out.contains("Found 11 errors in 5 files."), "{tsc_out}");
    assert!(tsc_out.contains("TS2322: 7 more across"), "{tsc_out}");
    assert!(!tsc_out.contains("arg 9."), "{tsc_out}");

    // 2) ESLint stylish output across multiple files
    let mut eslint = String::new();
    for file_idx in 0..5 {
        eslint.push_str(&format!("src/components/Widget{file_idx}.tsx\n"));
        for line in 1..=3 {
            eslint.push_str(&format!(
                "  {}:4  error  Unexpected any. Specify a different type  @typescript-eslint/no-explicit-any\n",
                line * 10
            ));
        }
        eslint.push('\n');
    }
    eslint.push_str("✖ 15 problems (15 errors, 0 warnings)\n");

    let eslint_report = inspect_text(
        &eslint,
        &config,
        &ToolCallContext {
            tool_name: Some("Bash".into()),
            command: Some("pnpm eslint src".into()),
        },
        true,
    );
    let eslint_out = eslint_report.output.unwrap();
    assert!(eslint_report.changed, "{eslint_out}");
    assert!(
        eslint_out.contains("@typescript-eslint/no-explicit-any: 12 more across 4 files"),
        "{eslint_out}"
    );
    assert!(!eslint_out.contains("Widget4.tsx"), "{eslint_out}");
    assert!(eslint_out.contains("✖ 15 problems"), "{eslint_out}");

    // 3) Ruff / Mypy output
    let mut ruff = String::new();
    for i in 0..9 {
        ruff.push_str(&format!(
            "app/service_{}.py:{}:1: F401 `typing.Any` imported but unused\n",
            i % 3,
            i + 1
        ));
    }
    ruff.push_str("app/core.py:42:8: E999 SyntaxError: invalid syntax\n");
    let ruff_report = inspect_text(
        &ruff,
        &config,
        &ToolCallContext {
            tool_name: Some("Bash".into()),
            command: Some("ruff check .".into()),
        },
        true,
    );
    let ruff_out = ruff_report.output.unwrap();
    assert!(ruff_report.changed, "{ruff_out}");
    assert!(ruff_out.contains("F401: 6 more across"), "{ruff_out}");
    assert!(ruff_out.contains("E999 SyntaxError"), "{ruff_out}");

    // 4) Cargo clippy / rustc multi-line warning blocks
    let mut clippy = String::new();
    for i in 0..7 {
        clippy.push_str(&format!(
            "warning: unused variable: `item_{i}`\n  --> src/file_{}.rs:{}:9\n   |\n{0} |     let item_{i} = 1;\n   |         ^^^^^^ help: if this is intentional, prefix it with an underscore\n   |\n   = note: `#[warn(unused_variables)]` on by default\n\n",
            i % 3,
            i + 10
        ));
    }
    clippy.push_str("warning: `slim` (lib) generated 7 warnings\n");
    let clippy_report = inspect_text(
        &clippy,
        &config,
        &ToolCallContext {
            tool_name: Some("Bash".into()),
            command: Some("cargo clippy".into()),
        },
        true,
    );
    let clippy_out = clippy_report.output.unwrap();
    assert!(clippy_report.changed, "{clippy_out}");
    assert!(
        clippy_out.contains("unused_variables: 4 more across"),
        "{clippy_out}"
    );
    assert!(
        clippy_out.contains("warning: `slim` (lib) generated 7 warnings"),
        "{clippy_out}"
    );

    // 5) File Read tool output must NEVER be touched by compact_lint_diagnostics.
    let read_report = inspect_text(
        &tsc,
        &config,
        &ToolCallContext {
            tool_name: Some("Read".into()),
            command: None,
        },
        true,
    );
    assert!(!read_report.changed);
}
