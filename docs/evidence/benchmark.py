#!/usr/bin/env python3
"""Measure verified ap operations against a temporary on-disk daemon."""
import argparse
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import uuid


class Peer:
    def __init__(self, endpoint, name):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(3)
        self.socket.connect(str(endpoint))
        self.file = self.socket.makefile("rb")
        self.ident = 0
        assert self.call("hello", {"role": "cli", "session": f"pi:{name}"})["role"] == "cli"

    def call(self, method, params):
        self.ident += 1
        request = {"jsonrpc": "2.0", "id": self.ident, "method": method, "params": params}
        self.socket.sendall(json.dumps(request).encode() + b"\n")
        response = json.loads(self.file.readline())
        assert response.get("id") == self.ident, response
        assert "result" in response, response
        return response["result"]

    def close(self):
        self.file.close()
        self.socket.close()


def timed(fn, limit):
    samples = []
    for index in range(limit):
        start = time.perf_counter_ns()
        fn(index)
        samples.append((time.perf_counter_ns() - start) / 1_000_000)
    samples.sort()
    return {"n": limit, "p50_ms": round(samples[math.ceil(limit * 0.50) - 1], 3),
            "p99_ms": round(samples[math.ceil(limit * 0.99) - 1], 3), "max_ms": round(samples[-1], 3)}


def run(binary, count):
    with tempfile.TemporaryDirectory(prefix="ap-bench-", dir="/tmp") as directory:
        root = Path(directory)
        env = {"AGENT_POST_HOME": str(root / "state"), "AGENT_POST_RUNTIME_DIR": str(root / "rt"),
               "AGENT_POST_IDLE_MS": "60000", "PI_SESSION_ID": "bench-sender", "PATH": os.defpath}
        endpoint = root / "rt" / "post.sock"
        daemon = subprocess.Popen([binary, "daemon", "--foreground"], env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        sender = None
        try:
            deadline = time.monotonic() + 4
            while not endpoint.exists():
                assert daemon.poll() is None and time.monotonic() < deadline, "daemon did not listen"
                time.sleep(0.01)
            sender = Peer(endpoint, "bench-sender")
            brief = sender.call("ap.join", {"room": "bench"})
            assert brief["changed"]
            address = brief["address"]
            def post(index):
                ident = str(uuid.uuid4())
                result = sender.call("ap.post", {"id": ident, "target": "bench", "body": "x" * 256})
                assert result["changed"] and result["id"] == ident and result["seq"] == index + 1
            def who(_index):
                result = sender.call("ap.who", {"room": "bench"})
                assert result["items"][0]["address"] == address
            def read(_index):
                result = sender.call("ap.peek", {})
                assert result["total"] == 0 and result["items"] == []
            def command(args):
                result = subprocess.run([binary, *args], env=env, stdin=subprocess.DEVNULL,
                                        capture_output=True, check=True, timeout=3)
                assert result.stderr == b"", result.stderr
                envelope = json.loads(result.stdout)
                assert envelope["ok"] and envelope["meta"]["unread"] == 0, envelope
                return envelope["data"]
            def who_cli(_index):
                result = command(["who", "bench"])
                assert result["items"][0]["address"] == address
            def read_cli(_index):
                result = command(["read"])
                assert result["items"] == []
            post_samples = timed(post, count)
            assert sender.call("ap.status", {})["posts"] == count
            results = {"post_rpc": post_samples, "who_rpc": timed(who, count), "read_rpc": timed(read, count)}
            results.update(who_cli=timed(who_cli, count), read_cli=timed(read_cli, count))
            return results
        finally:
            if sender is not None:
                sender.close()
            if daemon.poll() is None:
                daemon.terminate()
            try:
                _, errors = daemon.communicate(timeout=4)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.communicate()
                raise
            assert daemon.returncode in (0, 143), errors.decode(errors="replace")
            assert not endpoint.exists(), "socket survived daemon shutdown"


def main():
    flags = argparse.ArgumentParser()
    flags.add_argument("binary", type=lambda path: str(Path(path).resolve(strict=True)))
    flags.add_argument("--samples", type=int, default=150)
    flags.add_argument("--runs", type=int, default=5)
    args = flags.parse_args()
    assert args.samples >= 100 and args.runs >= 1
    for index in range(args.runs):
        result = run(args.binary, args.samples)
        print(json.dumps({"run": index + 1, **result}), flush=True)


if __name__ == "__main__":
    main()
