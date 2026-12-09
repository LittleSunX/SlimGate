"""Exercise both benchmark arms with the built CLI and a local upstream."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import unittest

import compare_sessions


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        log = next(m["content"] for m in body["messages"] if m["role"] == "tool")
        query = body["messages"][-1]["content"]
        field = "FATAL_CODE" if "FATAL_CODE" in query else "LOCATION"
        answer = re.search(rf"{field}=(\S+)", log)[1]
        data = json.dumps({"choices": [{"message": {"content": answer}}],
                           "usage": {"prompt_tokens": len(log), "completion_tokens": 8,
                                     "prompt_cache_hit_tokens": 1}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class ComparisonTest(unittest.TestCase):
    def test_summarize_arm_treats_partial_missing_cached_tokens_as_zero(self):
        rows = [
            {
                "input_tokens": 1000,
                "cached_tokens": None,
                "output_tokens": 10,
                "estimated_cost_usd": 0.001,
                "bytes_removed": 500,
                "task_passed": True,
            },
            {
                "input_tokens": 1000,
                "cached_tokens": 800,
                "output_tokens": 10,
                "estimated_cost_usd": 0.0005,
                "bytes_removed": 500,
                "task_passed": True,
            },
        ]
        summary = compare_sessions.summarize_arm(rows)
        self.assertEqual(summary["cached_tokens"], 800)
        self.assertAlmostEqual(summary["cache_hit_ratio"], 0.4)

        all_missing = [dict(row, cached_tokens=None) for row in rows]
        missing_summary = compare_sessions.summarize_arm(all_missing)
        self.assertIsNone(missing_summary["cached_tokens"])
        self.assertIsNone(missing_summary["cache_hit_ratio"])

    def test_report_and_task_mismatch(self):
        binary = Path(os.environ.get("SLIMGATE_BINARY", "target/debug/slimgate")).resolve()
        if os.name == "nt" and not binary.suffix:
            binary = binary.with_suffix(".exe")
        with ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as upstream:
            thread = threading.Thread(target=upstream.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join, 5)
            url = f"http://127.0.0.1:{upstream.server_port}"
            command = [sys.executable, str(Path(compare_sessions.__file__)), "--binary", str(binary),
                       "--base-url", url, "--model", "fixture", "--pairs", "1", "--rates", "1", "0.1", "2"]
            env = dict(os.environ, NO_PROXY="127.0.0.1", no_proxy="127.0.0.1")
            try:
                result = subprocess.run(command, check=True, capture_output=True, text=True, env=env, timeout=60)
                report = json.loads(result.stdout)
                self.assertEqual(report["original"]["tasks_passed"], 2)
                self.assertEqual(report["compressed"]["tasks_passed"], 2)
                self.assertEqual(report["original"]["bytes_removed"], 0)
                self.assertGreater(report["compressed"]["bytes_removed"], 0)
                self.assertGreater(report["estimated_cost_difference_usd"], 0)
                with tempfile.TemporaryDirectory() as directory:
                    fixture = Path(directory) / "session.json"
                    steps = compare_sessions.example_steps(url)
                    steps[0]["expected"] = "incorrect"
                    fixture.write_text(json.dumps(steps), encoding="utf-8")
                    result = subprocess.run(command + ["--fixture", str(fixture)], capture_output=True,
                                            text=True, env=env, timeout=60)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertEqual(json.loads(result.stdout)["compressed"]["tasks_passed"], 1)
            finally:
                upstream.shutdown()


if __name__ == "__main__":
    unittest.main()
