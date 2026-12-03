#!/usr/bin/env python3
"""
Submit the rustc stage-1 build and its full test suite through Elastic Build.

Required:
  RUSTC_SRC   path to a rust-lang/rust checkout (macOS host)
  ELASTIC_SERVER  default http://127.0.0.1:17890

The server must already be running with a local worker.  The script uses the
generic action API, so the build and test jobs are queued, deduplicated, leased
and executed exactly like package builds.
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

SERVER = os.environ.get("ELASTIC_SERVER", "http://127.0.0.1:17890").rstrip("/")
SOURCE = Path(
    os.environ.get(
        "RUSTC_SRC", "/Users/xinranwang/Documents/playground/rustc-elastic-build"
    )
).resolve()
BUILD_TIMEOUT = int(os.environ.get("BUILD_TIMEOUT", "21600"))
TEST_TIMEOUT = int(os.environ.get("TEST_TIMEOUT", "28800"))
POLL_SECONDS = int(os.environ.get("POLL_SECONDS", "30"))

TARGET = {"os": "macos", "arch": "aarch64", "compiler_version": "23.1.7"}


def request(method: str, path: str, payload: dict | None = None) -> dict:
    data = None
    headers = {}
    if payload is not None:
        data = json.dumps(payload).encode()
        headers["content-type"] = "application/json"
    req = urllib.request.Request(SERVER + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            body = response.read()
            return json.loads(body) if body else {}
    except urllib.error.HTTPError as error:
        body = error.read().decode(errors="replace")
        raise RuntimeError(f"{method} {path} -> HTTP {error.code}: {body}") from error


def source_identity() -> list[str]:
    commit = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=SOURCE, text=True
    ).strip()
    config = (SOURCE / "config.toml").read_bytes()
    llvm = subprocess.check_output(
        ["/opt/homebrew/opt/llvm@23/bin/llvm-config", "--version"], text=True
    ).strip()
    return [
        f"rustc-commit:{commit}",
        f"config-sha256:{hashlib.sha256(config).hexdigest()}",
        f"llvm:{llvm}",
    ]


def submit(
    label: str,
    command: str,
    outputs: list[str],
    variant: str,
    timeout: int,
    inputs: list[str],
) -> dict:
    payload = {
        "command": command,
        "cwd": str(SOURCE),
        "env": {"LLVM_LINK_SHARED": "1"},
        "inputs": inputs,
        "outputs": outputs,
        "profile": "release",
        "optimization": 3,
        "target": TARGET,
        "priority": 100,
        "threads": 10,
        "timeout_secs": timeout,
        "artifact_variant": variant,
        "rebuild_cost_ms": 3_600_000,
    }
    response = request("POST", "/api/v1/actions", payload)
    action = response["action"]
    print(
        f"[{label}] submitted action={action['id']} "
        f"key={action['action_key'][:16]} deduplicated={response['deduplicated']}"
    )
    return action


def wait(label: str, action_id: str) -> dict:
    started = time.time()
    last_status = None
    while True:
        action = request("GET", f"/api/v1/actions/{action_id}")
        status = action["status"]
        if status != last_status:
            elapsed = int(time.time() - started)
            print(f"[{label}] status={status} elapsed={elapsed}s")
            last_status = status
        if status in {"succeeded", "failed", "cancelled"}:
            if status != "succeeded":
                print(f"[{label}] FAILED: {action.get('error')}", file=sys.stderr)
            return action
        time.sleep(max(1, POLL_SECONDS))


def main() -> int:
    if not (SOURCE / "x.py").is_file():
        print(f"not a rustc checkout: {SOURCE}", file=sys.stderr)
        return 2
    request("GET", "/health")
    print(f"Elastic Build: {SERVER}")
    print(f"rustc source: {SOURCE}")

    identity = source_identity()

    build = submit(
        "rustc-build",
        "set -o pipefail; ./x.py build --stage 1 > elastic-build-rustc.log 2>&1; "
        "status=$?; tail -n 120 elastic-build-rustc.log; exit $status",
        ["build/aarch64-apple-darwin/stage1/bin/rustc"],
        "rustc-stage1-aarch64-apple-darwin",
        BUILD_TIMEOUT,
        identity + ["step:build-stage1"],
    )
    build = wait("rustc-build", build["id"])
    if build["status"] != "succeeded":
        return 1

    rustc = SOURCE / "build/aarch64-apple-darwin/stage1/bin/rustc"
    version = subprocess.check_output([str(rustc), "-Vv"], text=True)
    print("[rustc-build] built compiler:\n" + version)
    result_artifact = build.get("result_artifact_id")
    if result_artifact:
        print(f"[rustc-build] cached result artifact: {result_artifact}")

    tests = submit(
        "rustc-tests",
        "set -o pipefail; ./x.py test --stage 1 --no-fail-fast "
        "> elastic-build-rustc-tests.log 2>&1; "
        "status=$?; tail -n 160 elastic-build-rustc-tests.log; exit $status",
        [],
        "rustc-stage1-full-tests-aarch64-apple-darwin",
        TEST_TIMEOUT,
        identity + ["step:test-stage1-all"],
    )
    tests = wait("rustc-tests", tests["id"])
    if tests["status"] != "succeeded":
        return 1

    print("[rustc-tests] full stage-1 test suite passed")
    print(f"[rustc-tests] log: {SOURCE / 'elastic-build-rustc-tests.log'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
