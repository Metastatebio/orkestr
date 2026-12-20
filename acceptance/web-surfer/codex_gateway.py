"""Subscription-only Codex decisions for the disposable Web Surfer benchmark."""
import ipaddress
import json
from pathlib import Path
import select
import socket
import socketserver
import subprocess
import sys
import threading
import time

HERE = Path(__file__).resolve().parent
ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"}
MODEL = "gpt-6.2-sol"
MODEL_LABEL = f"chatgpt/codex/{MODEL}/low"
TOKEN_FIELDS = ("input_tokens", "cached_input_tokens", "output_tokens")
CONNECT = b"CONNECT chatgpt.com:443 HTTP/1."
TOOLS = ("shell_tool", "unified_exec", "browser_use", "in_app_browser", "plugins", "hooks",
         "memories", "standalone_web_search", "multi_agent", "apps")


def sandbox():
    return [
        "/usr/bin/bwrap", "--unshare-all", "--cap-drop", "ALL", "--die-with-parent", "--clearenv",
        "--ro-bind", "/usr", "/usr", "--tmpfs", "/usr/local",
        "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/bin", "/bin",
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
        "--setenv", "PATH", ENV["PATH"], "--setenv", "LANG", ENV["LANG"],
        "--setenv", "HOME", "/tmp", "--chdir", "/tmp",
    ]


def relay(left, right):
    inputs = {left: right, right: left}
    while inputs:
        ready, _, _ = select.select(inputs, [], [], 55)
        if not ready:
            return
        for source in ready:
            target = inputs[source]
            data = source.recv(65536)
            if data:
                target.sendall(data)
            else:
                target.shutdown(socket.SHUT_WR)
                del inputs[source]


class Bridge(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            with socket.socket(socket.AF_UNIX) as upstream:
                upstream.settimeout(10)
                upstream.connect("/proxy/socket")
                relay(self.request, upstream)
        except OSError:
            pass


class Tunnel(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            self.request.settimeout(8)
            header = b""
            while b"\r\n\r\n" not in header and len(header) < 8192:
                chunk = self.request.recv(4096)
                if not chunk:
                    return
                header += chunk
            first = header.split(b"\r\n", 1)[0]
            if first not in {CONNECT + b"0", CONNECT + b"1"} or not header.endswith(b"\r\n\r\n"):
                if first in {b"CONNECT ab.chatgpt.com:443 HTTP/1.0", b"CONNECT ab.chatgpt.com:443 HTTP/1.1"}:
                    self.server.telemetry_blocks += 1
                else:
                    self.server.denials += 1
                self.request.sendall(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
                return
            # Resolve and dial the pinned host here, outside the sandbox.
            for family, kind, proto, _, addr in socket.getaddrinfo(
                "chatgpt.com", 443, type=socket.SOCK_STREAM
            ):
                if not ipaddress.ip_address(addr[0]).is_global:
                    self.server.denials += 1
                    return
                with socket.socket(family, kind, proto) as upstream:
                    upstream.settimeout(3)
                    try:
                        upstream.connect(addr)
                    except OSError:
                        continue
                    self.request.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    relay(self.request, upstream)
                    return
        except OSError:
            pass


class Proxy(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True
    block_on_close = False

    def __init__(self, path):
        self.denials = 0
        self.telemetry_blocks = 0
        super().__init__(str(path), Tunnel)


def invoke(auth, socket_dir, schema, prompt, deadline):
    started = time.monotonic()
    command = sandbox() + [
        "--ro-bind", "/etc/ssl/certs", "/etc/ssl/certs",
        "--ro-bind", str(socket_dir), "/proxy", "--tmpfs", "/codex",
        "--ro-bind", str(auth), "/codex/auth.json", "--setenv", "CODEX_HOME", "/codex",
        "--ro-bind", str(HERE / Path(__file__).name), "/gateway.py",
        "--ro-bind", str(schema), "/schema.json", "--", "/usr/bin/python3", "-I", "-S", "-B",
        "/gateway.py", prompt,
    ]
    completed = subprocess.run(command, env=ENV, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, timeout=deadline)
    elapsed = round((time.monotonic() - started) * 1000)
    usage = dict.fromkeys(TOKEN_FIELDS)
    decision = None
    violation = 0
    failure = "codex_no_decision"
    for line in completed.stdout.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event["type"] == "turn.completed":
            usage = {key: event.get("usage", {}).get(key) for key in TOKEN_FIELDS}
        if event["type"] == "item.completed":
            item = event["item"]
            if item["type"] == "agent_message":
                try:
                    decision = json.loads(item["text"])
                except ValueError:
                    pass
        if event["type"].startswith("item.") and event["item"]["type"] not in {"agent_message", "reasoning", "error"}:
            violation = 1
        if event["type"] in {"error", "turn.failed"}:
            message = json.dumps(event).lower()
            if "not supported" in message or "does not exist" in message:
                failure = "codex_model_unavailable"
            elif "401" in message or "authentication" in message or "refresh token" in message:
                failure = "codex_auth_unavailable"
            elif "usage limit" in message or "429" in message or "rate limit" in message:
                failure = "codex_rate_limit"
            else:
                failure = "codex_runtime_error"
    return {
        "elapsed_ms": elapsed, "usage": usage, "violation": violation,
        "failure": failure if completed.returncode or decision is None else None,
        "decision": decision if not violation and not completed.returncode else None,
    }


def isolated_exec(prompt):
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Bridge) as bridge:
        bridge.daemon_threads = True
        threading.Thread(target=bridge.serve_forever, daemon=True).start()
        proxy = f"http://127.0.0.1:{bridge.server_address[1]}"
        command = [
            "/usr/bin/codex", "exec", "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check", "--ignore-user-config", "--ignore-rules", "--ephemeral",
            "--json", "--color", "never", "--output-schema", "/schema.json", "-m", MODEL,
            "-c", 'model_reasoning_effort="low"', "-c", 'model_provider="openai"',
            "-c", 'forced_login_method="chatgpt"', "-c", 'cli_auth_credentials_store="file"',
            "-c", 'chatgpt_base_url="https://chatgpt.com/backend-api/"',
            "-c", 'web_search="disabled"',
        ]
        for name in TOOLS:
            command += ["--disable", name]
        return subprocess.run(command + [prompt], env={
            **ENV, "HOME": "/tmp", "CODEX_HOME": "/codex", "HTTPS_PROXY": proxy, "HTTP_PROXY": proxy,
        }, stdin=subprocess.DEVNULL).returncode


if __name__ == "__main__":
    if not Path("/schema.json").is_file() or not Path("/proxy/socket").exists():
        raise SystemExit("Run through the isolated gateway.")
    raise SystemExit(isolated_exec(sys.argv[1]))
