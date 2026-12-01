"""Capture local developer command outputs for the compression benchmark."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


REPO = Path(__file__).resolve().parents[1]
CARGO = ("cargo",)
TREE = (*CARGO, "tree", "--locked", "--offline")
TEST = (*CARGO, "test", "--locked", "--offline")

COMMANDS = (
    ("test-suite", (*TEST, "--", "--nocapture")),
    ("test-index", (*TEST, "--", "--list")),
    ("cargo-check", (*CARGO, "check", "--locked", "--offline", "--all-targets")),
    ("cargo-metadata", (*CARGO, "metadata", "--format-version", "1", "--locked", "--offline", "--no-deps")),
    ("runtime-dependencies", (*TREE, "--edges", "normal")),
    ("feature-dependencies", (*TREE, "--edges", "features")),
    ("duplicate-dependencies", (*TREE, "--duplicates")),
    ("short-dependency-tree", (*TREE, "--depth", "4")),
    ("reverse-dependencies", (*TREE, "--invert", "tokio")),
    ("colored-dependencies", (*TREE, "--color", "always")),
    ("project-file-list", ("rg", "--files", "docs", "src", "tests", "benches")),
    ("stream-implementation-search", ("rg", "-n", "stream|timeout|retry", "src/proxy", "src/protocol")),
    ("routing-implementation-search", ("rg", "-n", "upstream|provider|Outcome", "src/router", "src/config")),
    ("compression-implementation-search", ("rg", "-n", "snapshot|cache|tool_result|truncat", "src/compress")),
    ("telemetry-implementation-search", ("rg", "-n", "usage|sqlite|INSERT|SELECT", "src/telemetry", "src/tui")),
    ("proxy-source", ("rg", "-n", ".", "src/proxy/mod.rs")),
    ("router-source", ("rg", "-n", ".", "src/router/mod.rs")),
    ("compression-rules-source", ("rg", "-n", ".", "src/compress/rules.rs")),
    ("test-source", ("rg", "-n", ".", "tests")),
    ("dependency-lock-source", ("rg", "-n", ".", "Cargo.lock")),
    ("design-document", ("rg", "-n", ".", "docs/slimgate.md")),
)


def command_environment():
    names = {
        "PATH", "PATHEXT", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "HOME",
        "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "TEMP", "TMP", "TMPDIR", "LANG", "LC_ALL",
        "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "LD_LIBRARY_PATH", "LIB", "INCLUDE",
    }
    return {
        name: value
        for name, value in os.environ.items()
        if name.upper() in names or name.upper().startswith(("CC_", "AR_", "CARGO_TARGET_"))
    }


def normalize_paths(output, scratch=None):
    folders = [
        (os.environ.get("CARGO_HOME"), "<cargo-home>"),
        (os.environ.get("RUSTUP_HOME"), "<rustup-home>"),
        (str(scratch) if scratch else None, "<bench-scratch>"),
        (str(REPO), "<workspace>"),
        (str(Path.home()), "<home>"),
    ]
    for folder, label in folders:
        if folder:
            representations = {folder, folder.replace("\\", "/"), json.dumps(folder, ensure_ascii=False)[1:-1]}
            for text in sorted(representations, key=len, reverse=True):
                output = output.replace(text, label)
    return output


def collect(name, command, destination, env, cwd=REPO, origin="workspace command", exit_codes=(0,)):
    try:
        completed = subprocess.run(
            command, cwd=cwd, env=env, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, timeout=300, check=False,
        )
    except (FileNotFoundError, subprocess.TimeoutExpired) as error:
        print(f"Skipped {name} ({error})")
        return None
    if completed.returncode not in exit_codes:
        print(f"Skipped {name} (exit code {completed.returncode})")
        return None
    scratch = cwd if cwd != REPO else None
    output = normalize_paths(completed.stdout.decode("utf-8", errors="replace"), scratch)
    if not output.strip():
        return None

    path = destination / f"{name}.log"
    path.write_bytes(output.encode("utf-8"))
    return {"file": path.name, "command": list(command), "origin": origin, "exit_code": completed.returncode}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=REPO / "target" / "slimgate-log-corpus")
    args = parser.parse_args()
    destination = args.output.resolve()
    destination.mkdir(parents=True, exist_ok=True)
    env = command_environment()

    entries = []
    for name, command in COMMANDS:
        record = collect(name, command, destination, env)
        if record:
            entries.append(record)

    with tempfile.TemporaryDirectory(dir=destination) as scratch:
        root = Path(scratch)
        (root / "before").mkdir()
        (root / "after").mkdir()
        (root / "before" / "Cargo.lock").write_bytes(b"")
        (root / "after" / "Cargo.lock").write_bytes((REPO / "Cargo.lock").read_bytes())
        record = collect(
            "lockfile-diff",
            ("git", "diff", "--no-index", "--no-ext-diff", "--", "before/Cargo.lock", "after/Cargo.lock"),
            destination, env, cwd=root,
            origin="Git diff of current workspace lockfile against an empty baseline",
            exit_codes=(1,),
        )
        if record:
            entries.append(record)

    (destination / "manifest.json").write_text(
        json.dumps(entries, indent=2, ensure_ascii=False) + "\n", encoding="utf-8",
    )
    print(f"Captured {len(entries)} developer command outputs in {destination}")
    if len(entries) < 20:
        raise SystemExit("The evaluation needs at least 20 locally captured samples.")


if __name__ == "__main__":
    main()
