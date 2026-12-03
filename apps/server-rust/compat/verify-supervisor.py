#!/usr/bin/env python3
"""Exercise a real supervisor as unprivileged PID 1 in isolated Linux containers."""
import base64
import io
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import tarfile
import tempfile
import time

BASELINE = json.loads(Path(__file__).with_name("supervisor.json").read_text())
IMAGE = os.environ.get("ELYSIAN_GO_TEST_IMAGE") or "golang:1.27.4-bookworm"

def run_case(binary, name, command, mode="stdio", inputs=(), initial=None, proxy=False, start=None, stop_on_output=None):
    with tempfile.TemporaryDirectory(prefix="elysian-supervisor-") as scratch:
        root = Path(scratch)
        root.chmod(0o755)
        for path, content in (initial or {}).items():
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(content)
            target.chmod(0o644)
        container = "elysian-supervisor-" + os.urandom(8).hex()
        args = ["docker", "run", "--rm", "--name", container, "-i", "--network", "none",
                "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
                "--user", "65532:65532", "--memory", "256m", "--pids-limit", "64",
                "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=67108864,mode=1777",
                "--tmpfs", "/workspace:rw,nosuid,nodev,size=134217728,mode=0700,uid=65532,gid=65532",
                "-v", f"{binary}:/supervisor:ro", "-v", f"{root}:/bundle/initial-workspace:ro",
                IMAGE, "/supervisor", "agent-exec-supervisor"]
        process = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def send(frame):
            encoded = frame if isinstance(frame, str) else json.dumps(frame, separators=(",", ":"))
            process.stdin.write(encoded.encode() + b"\n")
            process.stdin.flush()

        try:
            send(start if start is not None else dict(kind="start", mode=mode, command=command, environment={"PILOT_VALUE": "fixture"}))
            for frame in inputs:
                send(frame)
            output = {"stdout": bytearray(), "stderr": bytearray(), "workspace": bytearray()}
            terminal, targets, tunnels, pending = None, [], {}, bytearray()
            deadline = time.monotonic() + 25
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while terminal is None:
                    if not selector.select(max(0, deadline - time.monotonic())):
                        raise AssertionError(f"{name} timed out")
                    chunk = os.read(process.stdout.fileno(), 65536)
                    if not chunk:
                        break
                    pending.extend(chunk)
                    while b"\n" in pending:
                        line, _, rest = pending.partition(b"\n")
                        pending = bytearray(rest)
                        assert len(line) <= 512 << 10
                        frame = json.loads(line)
                        kind = frame["kind"]
                        if kind in output:
                            output[kind].extend(base64.b64decode(frame.get("data", "")))
                            if kind == "stdout" and stop_on_output is not None:
                                if stop_on_output == "disconnect":
                                    process.stdin.close()
                                else:
                                    send(stop_on_output)
                                stop_on_output = None
                        elif kind in ("exit", "error"):
                            terminal = frame
                        elif kind == "proxy-open":
                            assert proxy, frame
                            targets.append([frame["scheme"], frame["host"], frame["port"]])
                            tunnels[frame["id"]] = [frame, bytearray()]
                            reply = dict(kind="proxy-opened", id=frame["id"])
                            if frame["host"] != "allowed.example":
                                reply["error"] = "denied"
                            send(reply)
                        elif kind == "proxy-data":
                            opened, data = tunnels[frame["id"]]
                            data.extend(base64.b64decode(frame["data"]))
                            if opened["scheme"] == "https":
                                if len(data) < 4:
                                    continue
                                assert data == b"ping", data
                                body = b"pong"
                            else:
                                if b"\r\n\r\n" not in data:
                                    continue
                                assert data.startswith(b"GET /fixture HTTP/1.1\r\n"), data
                                assert b"proxy-authorization:" not in data.lower(), data
                                assert b"host: allowed.example\r\n" in data.lower(), data
                                body = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nauthorized"
                            send(dict(kind="proxy-data", id=frame["id"], data=base64.b64encode(body).decode()))
                            send(dict(kind="proxy-close", id=frame["id"]))
                        elif kind != "proxy-close":
                            raise AssertionError(frame)
            if not process.stdin.closed:
                process.stdin.close()
            status = process.wait(timeout=5)
            diagnostics = process.stderr.read().decode(errors="replace")
            assert not pending, pending
            files = {}
            if output["workspace"] and terminal and terminal["kind"] == "exit":
                with tarfile.open(fileobj=io.BytesIO(output["workspace"])) as archive:
                    for entry in archive:
                        assert entry.isfile() and entry.mode == 0o600, entry
                        files[entry.name] = archive.extractfile(entry).read().hex()
            result = dict(status=status, terminal=terminal, stdout=output["stdout"].hex(),
                          stderr=output["stderr"].hex(), files=files, targets=targets)
            print("supervisor-receipt", name, json.dumps(result, sort_keys=True), flush=True)
            assert result == BASELINE[name], (name, result, BASELINE[name])
            return result, diagnostics
        finally:
            if process.poll() is None:
                subprocess.run(["docker", "rm", "-f", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
                process.kill()
                process.wait()


def main():
    binary = str(Path(sys.argv[1]).resolve())
    payload = b"binary\0\xff\n"
    result, diagnostics = run_case(binary, "stdio", ["bash", "-c", 'test "$PILOT_VALUE" = fixture; cat; printf err >&2'],
                                  inputs=[dict(kind="stdin", data=base64.b64encode(payload).decode()), dict(kind="stdin-close")])
    assert result["status"] == 0 and result["terminal"] == {"kind": "exit"}, diagnostics
    assert bytes.fromhex(result["stdout"]) == payload
    assert bytes.fromhex(result["stderr"]) == b"err"
    script = '''set -eu
test "$(id -u)" = 65532
test ! -e /var/run/docker.sock
test "$PWD" = /workspace
test "$(cat input.txt)" = input
printf result > output.txt
setsid sh -c 'printf ready > /tmp/descendant-ready; sleep 10; printf forbidden > /workspace/escaped.txt' &
while test ! -e /tmp/descendant-ready; do sleep 0.01; done
printf script
exit 7
'''
    began = time.monotonic()
    result, diagnostics = run_case(binary, "workspace", ["bash", "-c", script], "script", initial={"input.txt": b"input"})
    assert result["status"] == 0 and result["terminal"] == {"kind": "exit", "exitCode": 7}, diagnostics
    assert time.monotonic() - began < 5, "escaped descendant kept output open"
    assert result["files"] == {"input.txt": b"input".hex(), "output.txt": b"result".hex()}, result
    for name, script in [("symlink", "ln -s /etc/passwd escaped"), ("hardlink", "printf data > a; ln a b"), ("fifo", "mkfifo pipe")]:
        result, diagnostics = run_case(binary, name, ["bash", "-c", script], "script")
        assert result["status"] == 1 and result["terminal"] == {"kind": "error"}, diagnostics
    script = '''set -eu
curl -fsS --proxy-header 'Proxy-Authorization: secret' http://allowed.example/fixture
printf '\\n'
curl -sS -o /tmp/denied -w '%{http_code}' http://denied.example/fixture
'''
    result, diagnostics = run_case(binary, "http-proxy", ["bash", "-c", script], proxy=True)
    assert result["status"] == 0 and bytes.fromhex(result["stdout"]) == b"authorized\n403", (result, diagnostics)
    assert result["targets"] == [["http", "allowed.example", 80], ["http", "denied.example", 80]]
    script = '''set -eu
port=${HTTP_PROXY##*:}
exec 3<>/dev/tcp/127.0.0.1/$port
printf 'CONNECT allowed.example:443 HTTP/1.1\\r\\nHost: allowed.example:443\\r\\n\\r\\n' >&3
IFS= read -r line <&3
[[ "$line" = *200* ]]
while IFS= read -r line <&3; do [[ "$line" = $'\\r' ]] && break; done
printf ping >&3
dd bs=1 count=4 <&3 2>/dev/null
'''
    result, diagnostics = run_case(binary, "connect-proxy", ["bash", "-c", script], proxy=True)
    assert result["status"] == 0 and bytes.fromhex(result["stdout"]) == b"pong", (result, diagnostics)
    assert result["targets"] == [["https", "allowed.example", 443]]
    result, diagnostics = run_case(binary, "missing-command", ["/absent/command"])
    assert result["status"] == 1 and result["terminal"] == {"kind": "error"}, diagnostics
    for name, stop in [("disconnect", "disconnect"), ("invalid-frame", {"kind": "unrecognized"})]:
        began = time.monotonic()
        result, diagnostics = run_case(binary, name, ["bash", "-c", "printf ready; sleep 10"], stop_on_output=stop)
        assert time.monotonic() - began < 5, "cancelled command survived"
        assert result["status"] == 1 and result["terminal"] is None, (result, diagnostics)
        assert bytes.fromhex(result["stdout"]) == b"ready"
    start = r'{"Kind":"wrong","kind":"start","mode":"stdio","command":["bash","-c","printf \"$A$B$EMPTY\"",null],"environment":{"A":"a","EMPTY":null},"environment":{"B":"b"},"kind":null}'
    result, diagnostics = run_case(binary, "go-json-fields", [], start=start)
    assert result["status"] == 0 and bytes.fromhex(result["stdout"]) == b"ab", (result, diagnostics)
    result, diagnostics = run_case(binary, "unknown-start-field", [], start={"kind":"start", "mode":"stdio", "command":["true"], "extra":None})
    assert result["status"] == 1 and result["terminal"] is None, (result, diagnostics)
    print("Supervisor container cases passed", flush=True)


if __name__ == "__main__":
    main()
