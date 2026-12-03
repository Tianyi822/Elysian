#!/usr/bin/env python3
"""Compare two installed Linux binaries on an isolated host with UFW disabled."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler
import json
import math
import os
from pathlib import Path
import platform
import re
import socket
import socketserver
import statistics
import subprocess
import tempfile
from threading import Event, Thread
import time

import websocket


SAMPLE_SECONDS = 0.025
IDLE_SECONDS = 8
REQUESTS = 200
BATCHES = 4
TOOLS_PER_BATCH = 4
ENGINE_DELAY_SECONDS = 0.15
TERMINALS = 4
PTY_BYTES = 131072
PTY_ROUNDS = 4
TIMEOUT = 20
PROBE_PATH = "/api/terminals/sessions"


class EngineHandler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def address_string(self):
        return "local fixture"

    def do_GET(self):
        path = re.sub(r"^/v\d+\.\d+", "", self.path.partition("?")[0])
        if path == "/images/json":
            time.sleep(ENGINE_DELAY_SECONDS)
        status, value = {
            "/version": (200, {"ApiVersion": "1.52"}),
            "/containers/json": (200, []),
            "/images/json": (200, []),
            "/volumes": (200, {"Volumes": []}),
            "/networks": (200, []),
            "/config/": (200, {}),
        }.get(path, (404, {"message": "fixture endpoint not configured"}))
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Panel:
    def __init__(self, port):
        self.origin = f"http://127.0.0.1:{port}"
        self.host = f"127.0.0.1:{port}"
        self.http = HTTPConnection("127.0.0.1", port, timeout=10)
        self.cookie = ""

    def request(self, path, payload=None, expected=200):
        headers = {"Origin": self.origin, "Cookie": self.cookie}
        if payload is not None:
            headers["Content-Type"] = "application/json"
        self.http.request("GET" if payload is None else "POST", path,
                          None if payload is None else json.dumps(payload), headers)
        response = self.http.getresponse()
        body = response.read()
        if response.status != expected:
            raise RuntimeError(f"{path}: HTTP {response.status}: {body[:400]!r}")
        if path == "/api/auth/login":
            self.cookie = response.getheader("Set-Cookie").split(";", 1)[0]
        return json.loads(body)

    def open_terminal(self):
        terminal = websocket.create_connection(
            f"ws://{self.host}/api/terminals/ws?protocol=3",
            cookie=self.cookie, origin=self.origin, timeout=10,
        )
        try:
            terminal.send(json.dumps({"type": "open"}))
            deadline = time.monotonic() + TIMEOUT
            while time.monotonic() < deadline:
                message = terminal.recv()
                if isinstance(message, bytes):
                    terminal.send(json.dumps({"type": "ack", "bytes": len(message)}))
                    continue
                control = json.loads(message)
                if control["type"] == "ready" and control["protocol"] == 3:
                    return terminal, control["session"]["id"]
            raise RuntimeError("Terminal did not send a ready frame")
        except BaseException:
            terminal.close()
            raise


def terminal_load(terminal):
    marker = b"ELY_BENCH_" + b"END"
    for _ in range(PTY_ROUNDS):
        terminal.send_binary(
            f"head -c {PTY_BYTES} /dev/zero | tr '\\000' Z; printf '\\nELY_BENCH_%s\\n' END\n".encode()
        )
        output = bytearray()
        deadline = time.monotonic() + TIMEOUT
        while marker not in output:
            if time.monotonic() >= deadline:
                raise RuntimeError("Terminal workload timed out")
            message = terminal.recv()
            if isinstance(message, bytes):
                terminal.send(json.dumps({"type": "ack", "bytes": len(message)}))
                output.extend(message)
        if b"Z" * PTY_BYTES not in output:
            raise RuntimeError("Terminal output was incomplete")


def rss_kib(pid):
    try:
        with (Path("/proc") / str(pid) / "smaps_rollup").open() as stats:
            for line in stats:
                if line.startswith("Rss:"):
                    return int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        pass
    return 0


def sample(pid):
    children = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdecimal():
            try:
                # Only the process name can contain spaces or parentheses.
                parent = int((entry / "stat").read_text().rsplit(")", 1)[1].split()[1])
                children.setdefault(parent, []).append(int(entry.name))
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
    descendants = children.get(pid, []).copy()
    for child in descendants:
        descendants.extend(children.get(child, ()))
    panel = rss_kib(pid)
    return panel, panel + sum(map(rss_kib, descendants)), len(descendants)


def measure(pid, workload):
    samples = [sample(pid)]
    stop = Event()

    def collect():
        while not stop.wait(SAMPLE_SECONDS):
            samples.append(sample(pid))

    with ThreadPoolExecutor(max_workers=1) as pool:
        collector = pool.submit(collect)
        try:
            workload()
            samples.append(sample(pid))
        finally:
            stop.set()
            collector.result()
    if min(row[0] for row in samples) <= 0:
        raise RuntimeError("Could not read panel RSS throughout the workload")
    return {
        "samples": len(samples),
        "panelMedianMiB": round(statistics.median(row[0] for row in samples) / 1024, 2),
        "panelPeakMiB": round(max(row[0] for row in samples) / 1024, 2),
        "treePeakMiB": round(max(row[1] for row in samples) / 1024, 2),
        "descendantsObserved": max(row[2] for row in samples),
    }


def run_batches(panel):
    run_ids = []
    for index in range(BATCHES):
        receipt = panel.request("/api/agent/runs", {
            "requestId": f"benchmark-{index}", "kind": "tool-batch",
            "steps": [{"tool": "docker_images_list"} for _ in range(TOOLS_PER_BATCH)],
        }, expected=202)
        run_ids.append(receipt["id"])
    deadline = time.monotonic() + TIMEOUT
    for run_id in run_ids:
        path = f"/api/agent/runs/{run_id}"
        while time.monotonic() < deadline:
            run = panel.request(path)
            if run["status"] == "succeeded":
                break
            if run["status"] not in ("queued", "running"):
                raise RuntimeError(f"Unexpected batch status {run['status']}: {run.get('error')}")
            time.sleep(0.05)
        else:
            raise RuntimeError("Agent workload timed out")
        calls = panel.request(f"{path}/calls")["items"]
        if len(calls) != TOOLS_PER_BATCH or any(call.get("result") != [] for call in calls):
            raise RuntimeError("Agent workload did not produce all expected results")


def run_terminals(panel):
    with ExitStack() as cleanup, ThreadPoolExecutor(max_workers=TERMINALS) as pool:
        connections = []
        for _ in range(TERMINALS):
            terminal, session_id = panel.open_terminal()
            cleanup.callback(terminal.close)
            cleanup.callback(panel.request, f"{PROBE_PATH}/kill", {"session": session_id})
            connections.append(terminal)
        if len(panel.request(PROBE_PATH)["sessions"]) != TERMINALS:
            raise RuntimeError("Terminal workload did not open all requested sessions")
        list(pool.map(terminal_load, connections))


def latency(panel):
    for _ in range(20):
        panel.request(PROBE_PATH)
    samples = []
    for _ in range(REQUESTS):
        before = time.perf_counter_ns()
        panel.request(PROBE_PATH)
        samples.append((time.perf_counter_ns() - before) / 1_000_000)
    samples.sort()
    return {"path": PROBE_PATH, "requests": len(samples),
            "p50Ms": round(statistics.median(samples), 3),
            "p95Ms": round(samples[math.ceil(len(samples) * 0.95) - 1], 3)}


def free_ports():
    with socket.socket() as first, socket.socket() as second:
        first.bind(("127.0.0.1", 0))
        second.bind(("127.0.0.1", 0))
        return first.getsockname()[1], second.getsockname()[1]


def wait_for_health(panel, log, process):
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline and process.poll() is None:
        try:
            if panel.request("/api/health").get("ok") is True:
                return
        except (OSError, HTTPException):
            # A failed connect may leave HTTPConnection in its request-sent state.
            panel.http.close()
            time.sleep(0.05)
    diagnostics = "\n".join(line for line in log.read_text().splitlines()
                            if not line.startswith("初始密码："))
    raise RuntimeError(f"Panel did not become healthy:\n{diagnostics}")


def compare_one(binary):
    with tempfile.TemporaryDirectory(prefix="ely-perf-", dir="/tmp") as scratch, ExitStack() as cleanup:
        home = Path(scratch)
        frontend, backend = free_ports()
        config = home / ".Elysian/config"
        config.mkdir(parents=True)
        (config / "panel-network.json").write_text(json.dumps({
            "frontendPort": frontend, "backendPort": backend,
        }))
        (config / "agent").mkdir()
        (config / "agent/runtime.json").write_text('{"version":1,"concurrency":2}')
        endpoint = str(home / "engine.sock")
        engine = socketserver.ThreadingUnixStreamServer(endpoint, EngineHandler)
        thread = Thread(target=engine.serve_forever)
        thread.start()
        cleanup.callback(engine.server_close)
        cleanup.callback(thread.join)
        cleanup.callback(engine.shutdown)
        panel = Panel(frontend)
        cleanup.callback(panel.http.close)
        log = home / "panel.log"
        with log.open("wb") as output:
            process = subprocess.Popen([binary], stdout=output, stderr=subprocess.STDOUT,
                                       env={"HOME": scratch,
                                            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                                            "ELYSIAN_BARE_METAL": "1", "ELYSIAN_DOCKER_SOCKET": endpoint,
                                            "ELYSIAN_CADDY_SOCKET": endpoint,
                                            "ELYSIAN_DOCKER_MOUNT_ROOT": scratch},
                                       start_new_session=True)
            try:
                wait_for_health(panel, log, process)
                password = next(line.removeprefix("初始密码：") for line in log.read_text().splitlines()
                                if line.startswith("初始密码："))
                if panel.request("/api/auth/login", {"username": "admin", "password": password})["ok"] is not True:
                    raise RuntimeError("Panel login failed")
                idle = measure(process.pid, lambda: time.sleep(IDLE_SECONDS))
                requests = latency(panel)
                agent = measure(process.pid, lambda: run_batches(panel))
                terminals = measure(process.pid, lambda: run_terminals(panel))
                if agent["descendantsObserved"] < 1 or terminals["descendantsObserved"] < TERMINALS:
                    raise RuntimeError("Sampler did not observe the workload subprocesses")
                return {"idle": idle, "requests": requests, "agent": agent, "terminals": terminals}
            finally:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    raise RuntimeError("Panel failed to stop within 10 seconds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("go", type=Path, help="Frozen Go main binary")
    parser.add_argument("rust", type=Path, help="Rust candidate main binary")
    args = parser.parse_args()
    if platform.system() != "Linux":
        parser.error("requires Linux /proc")
    runs = {"go": [], "rust": []}
    binaries = {name: getattr(args, name).resolve(strict=True) for name in runs}
    for order in (("go", "rust"), ("rust", "go")):
        for name in order:
            runs[name].append(compare_one(binaries[name]))
    print(json.dumps({
        "machine": platform.machine(), "kernel": platform.release(),
        "samplingIntervalMs": SAMPLE_SECONDS * 1000, "idleSeconds": IDLE_SECONDS,
        "agentBatches": BATCHES, "toolsPerBatch": TOOLS_PER_BATCH,
        "engineImageDelayMs": ENGINE_DELAY_SECONDS * 1000,
        "terminalSessions": TERMINALS, "bytesPerTerminal": PTY_BYTES * PTY_ROUNDS,
        "runs": runs,
    }, indent=2))


if __name__ == "__main__":
    main()
