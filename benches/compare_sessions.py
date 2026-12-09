"""Compare two-turn tool-output sessions through SlimGate with compression on and off."""

import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import uuid
from urllib.request import ProxyHandler, Request, build_opener
from urllib.parse import urlsplit


def example_steps(base_url):
    messages = [
        {"role": "system", "content": "Reply only with the requested value."},
        {"role": "user", "content": "Read the test log using read_log."},
        {"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function",
         "function": {"name": "read_log", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "call_1", "content":
         "\n".join(f"test module_{n:04}::round_trip ... ok" for n in range(700))
         + "\nFAIL checkout::retry\nFATAL_CODE=E_RETRY_17\nLOCATION=src/checkout.rs:81"},
    ]
    steps = []
    host = urlsplit(base_url).hostname
    options = {"max_completion_tokens" if host == "api.openai.com" else "max_tokens": 512}
    if host == "api.deepseek.com":
        options["thinking"] = {"type": "disabled"}
    for field, expected in [("FATAL_CODE", "E_RETRY_17"), ("LOCATION", "src/checkout.rs:81")]:
        messages.append({"role": "user", "content": f"Return just the value of {field} from the log."})
        steps.append({"request": {"messages": messages.copy(), **options}, "expected": expected})
        # Replay identical history in round two even if the first answer was wrong.
        messages.append({"role": "assistant", "content": expected})
    return steps


def run_session(model, fixture, isolation_id, result_file):
    answers = []
    local = build_opener(ProxyHandler({}))
    for step in json.loads(Path(fixture).read_text(encoding="utf-8")):
        payload = dict(step["request"], model=model, stream=False)
        messages = payload["messages"]
        # A distinct prefix per arm limits cross-run reuse of the vendor's prompt cache.
        prefix = f"Session {isolation_id}. "
        if messages[0]["role"] in ("system", "developer") and isinstance(messages[0]["content"], str):
            messages[0]["content"] = prefix + messages[0]["content"]
        else:
            messages.insert(0, {"role": "system", "content": prefix})
        req = Request(os.environ["OPENAI_BASE_URL"] + "/chat/completions",
                      data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
        with local.open(req, timeout=120) as response:
            message = json.load(response)["choices"][0]["message"]
        answers.append((message.get("content") or "").strip() == step["expected"])
    Path(result_file).write_text(json.dumps(answers), encoding="utf-8")


def run_arm(args, provider, fixture, enabled, directory):
    directory.mkdir()
    config = directory / "config.yaml"
    config.write_text(json.dumps({
        "server": {"listen": "127.0.0.1:0", "first_byte_timeout": "120s"},
        "providers": [provider], "compression": {"enabled": enabled},
    }), encoding="utf-8")
    results = directory / "answers.json"
    subprocess.run([args.binary, "--data-dir", str(directory), "--config", str(config),
                    "wrap", "--", sys.executable, str(Path(__file__).resolve()), "_session",
                    args.model, str(fixture), uuid.uuid4().hex, str(results)], check=True)
    answers = json.loads(results.read_text(encoding="utf-8"))
    with closing(sqlite3.connect(directory / "telemetry.sqlite3")) as db:
        rows = db.execute("""
            SELECT input_tokens, cache_read_input_tokens, output_tokens, cost_usd,
                   COALESCE(bytes_before - bytes_after, 0)
            FROM requests WHERE failed=0 AND cancelled=0 ORDER BY id
        """).fetchall()
    if len(rows) != len(answers) or any(row[0] is None or row[2] is None for row in rows):
        raise RuntimeError("Incomplete provider token usage for this comparison")
    keys = ["input_tokens", "cached_tokens", "output_tokens", "estimated_cost_usd", "bytes_removed"]
    return [dict(zip(keys, row), task_passed=passed) for row, passed in zip(rows, answers)]


def summarize_arm(rows):
    totals = {}
    for key in ["input_tokens", "cached_tokens", "output_tokens", "estimated_cost_usd", "bytes_removed"]:
        values = [row[key] for row in rows]
        if key == "cached_tokens":
            totals[key] = (
                None if all(value is None for value in values) else sum(value or 0 for value in values)
            )
        else:
            totals[key] = None if None in values else sum(values)
    totals["cache_hit_ratio"] = (
        totals["cached_tokens"] / totals["input_tokens"]
        if totals["input_tokens"] and totals["cached_tokens"] is not None
        else None
    )
    totals["tasks_passed"] = sum(row["task_passed"] for row in rows)
    return totals


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="slimgate")
    parser.add_argument("--base-url", required=True, help="OpenAI-compatible upstream URL")
    parser.add_argument("--key-env", help="Name of the environment variable holding the upstream key")
    parser.add_argument("--model", required=True)
    parser.add_argument("--rates", type=float, nargs=3, metavar=("INPUT", "CACHED", "OUTPUT"),
                        help="USD per million tokens at a fixed tariff")
    parser.add_argument("--pairs", type=int, default=2, help="Each pair runs the session twice")
    parser.add_argument("--fixture", type=Path, help="JSON list of request/expected text pairs")
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    provider = {"name": "benchmark", "protocol": "openai", "base_url": args.base_url}
    if args.key_env:
        if not os.environ.get(args.key_env):
            parser.error(f"Set {args.key_env} before running the benchmark")
        provider["api_key"] = "${" + args.key_env + "}"
    if args.rates:
        provider["pricing"] = {args.model: dict(zip(["input", "cached_input", "output"], args.rates))}

    report = {"model": args.model, "pairs": []}
    with tempfile.TemporaryDirectory() as root:
        if args.fixture:
            fixture = args.fixture.resolve()
            steps = json.loads(fixture.read_text(encoding="utf-8"))
            if not isinstance(steps, list) or not steps or not all(
                isinstance(s, dict) and isinstance(s.get("expected"), str)
                and isinstance(s.get("request"), dict) and isinstance(s["request"].get("messages"), list)
                and s["request"]["messages"] for s in steps
            ):
                parser.error("Each fixture step needs request.messages and expected text")
        else:
            fixture = Path(root) / "session.json"
            fixture.write_text(json.dumps(example_steps(args.base_url)), encoding="utf-8")
        for index in range(args.pairs):
            pair = {}
            for enabled in ([False, True] if index % 2 == 0 else [True, False]):
                arm = "compressed" if enabled else "original"
                pair[arm] = run_arm(args, provider, fixture, enabled, Path(root) / f"{index}-{arm}")
            report["pairs"].append(pair)
    for arm in ("original", "compressed"):
        rows = [row for pair in report["pairs"] for row in pair[arm]]
        report[arm] = summarize_arm(rows)
    before, after = report["original"]["estimated_cost_usd"], report["compressed"]["estimated_cost_usd"]
    report["estimated_cost_difference_usd"] = before - after if before is not None and after is not None else None
    print(json.dumps(report, indent=2))
    return 0 if all(row["task_passed"] for p in report["pairs"] for rows in p.values() for row in rows) else 1


if __name__ == "__main__":
    if sys.argv[1:2] == ["_session"]:
        run_session(*sys.argv[2:])
    else:
        sys.exit(main())
