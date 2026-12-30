#!/usr/bin/env python3
"""Run from the checkout on Linux after building the debug server and Rust example."""
import http.client
import http.server
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

ROOT = Path(__file__).resolve().parents[3]
SERVER = ROOT / "target/debug/kurouter"
EXAMPLES = ROOT / "plugins/sdk/examples"
HOST = "127.0.0.1"
STEP = "初始化"


def begin(name):
    global STEP
    STEP = name


def require(condition, reason):
    if not condition:
        raise AssertionError(reason)


def passed():
    print("PASS", STEP, flush=True)


def wait_for(fn, seconds=10):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        value = fn()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError("等待超时")


def timeout(*_):
    raise TimeoutError()


def stop(proc):
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        # Each invocation owns its session, including its channel workers.
        if proc.poll() is None and os.getpgid(proc.pid) == proc.pid:
            os.killpg(proc.pid, signal.SIGKILL)
        proc.wait(timeout=2)


class Instance:
    def __init__(self, root):
        self.root = root
        self.data = root / "data"
        self.channels = root / "channels"
        self.env = {"PATH": os.environ["PATH"], "HOME": str(root), "TMPDIR": str(root),
                    "XDG_DATA_HOME": str(root), "XDG_CONFIG_HOME": str(root),
                    "NO_PROXY": "*", "LANG": "C.UTF-8"}

    def start(self, *args, capture=False):
        return subprocess.Popen([SERVER, *args], cwd=self.root, env=self.env,
                                stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL, start_new_session=True)

    def command(self, *args):
        proc = self.start(*args, capture=True)
        try:
            output, _ = proc.communicate(timeout=12)
            require(proc.returncode == 0, "命令执行失败 " + str(args[0]))
            return output.decode().strip()
        finally:
            stop(proc)

    def install(self, path):
        self.command("plugin", "install", path, "--channel-dir", self.channels)

    def pipes(self):
        require(SERVER.is_file(), "请先构建 kurouter")
        require((ROOT / "target/debug/examples/rust-echo").is_file(),
                "请先执行 cargo build --offline -p kurouter-plugin --example rust-echo")
        for name in ("python", "rust", "account", "proxy"):
            begin(f"{name} 插件握手、模型、双模式回显")
            path = EXAMPLES / (name + ".json")
            output = self.command("plugin", "check", path, "--call", name + "-echo")
            require(output.count("回显 ping") == 2, "未收到两次回显")
            if name not in ("account", "proxy"):
                self.install(path)
            passed()

    def request(self, path, payload=None, *, manage=False, abort=False):
        port = self.web if manage else self.port
        conn = http.client.HTTPConnection(HOST, port, timeout=12)
        if manage:
            headers = {"Origin": f"http://{HOST}:{self.web}",
                       "Content-Type": "application/x-www-form-urlencoded"}
            if hasattr(self, "cookie"):
                headers["Cookie"] = self.cookie
            data = urllib.parse.urlencode(payload)
        else:
            headers = {"Authorization": "Bearer " + self.key, "Content-Type": "application/json"}
            data = None if payload is None else json.dumps(payload)
        try:
            conn.request("GET" if data is None else "POST", path, data, headers)
            with conn.getresponse() as response:
                if abort:
                    require(response.status == 200 and response.readline(65536).startswith(b"data:"),
                            "未收到首个流事件")
                    return
                body = response.read(1024 * 1024)
                return response.status, response.headers, body
        finally:
            conn.close()

    def chat(self, model, stream=False, text="ping", abort=False):
        return self.request("/v1/chat/completions", {"model": model, "stream": stream,
                            "messages": [{"role": "user", "content": text}]}, abort=abort)

    def echo(self, model, stream=False):
        code, headers, body = self.chat(model, stream)
        require(code == 200, f"HTTP {code}")
        if stream:
            require(headers.get_content_type() == "text/event-stream", "响应类型错误")
            lines = [line[5:].strip() for line in body.splitlines() if line.startswith(b"data:")]
            require(lines and lines[-1] == b"[DONE]" and lines.count(b"[DONE]") == 1, "结束标记错误")
            text = "".join(choice["delta"].get("content", "") or ""
                           for line in lines[:-1] for choice in json.loads(line)["choices"])
        else:
            text = json.loads(body)["choices"][0]["message"]["content"]
        require(text == "ping", "回显内容错误")

    def worker(self, name):
        path = os.fsencode(self.root / "programs" / name / "1" /
                           ("echo.py" if name == "python-echo" else "account.py"))
        parent = self.server.pid
        require(self.server.poll() is None, "临时网关意外退出")
        for children in Path(f"/proc/{parent}/task").glob("*/children"):
            try:
                ids = children.read_text().split()
            except FileNotFoundError:
                continue
            for child in ids:
                try:
                    pid = int(child)
                    if os.getpgid(pid) != parent:
                        continue
                    if path in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0"):
                        return pid
                except (FileNotFoundError, ProcessLookupError):
                    continue
        return None

    def listening(self):
        # Only send the temporary keys after both sockets belong to our server.
        require(self.server.poll() is None, "临时服务未能启动")
        proc = Path(f"/proc/{self.server.pid}")
        owned = set()
        for entry in (proc / "fd").iterdir():
            try:
                target = os.readlink(entry)
            except FileNotFoundError:
                continue
            if target.startswith("socket:["):
                owned.add(target[8:-1])
        ports = set()
        for line in (proc / "net/tcp").read_text().splitlines()[1:]:
            fields = line.split()
            if fields[3] == "0A" and fields[9] in owned:
                ports.add(int(fields[1].split(":")[1], 16))
        return {self.port, self.web} <= ports

    def models(self):
        try:
            status, _, body = self.request("/v1/models")
        except (ConnectionError, http.client.HTTPException):
            return set()
        return {row["id"] for row in json.loads(body)["data"]} if status == 200 else set()

    def live(self, upstream):
        begin("临时网关与 /v1/models")
        require(hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal"),
                "请在提供 pidfd 的 Linux 和 Python 3.9+ 上运行")
        spec = json.loads((EXAMPLES / "account.json").read_text())
        spec.update(path=str(EXAMPLES / "account.py"), idle_seconds=5)
        spec["config"]["url"] = f"http://{HOST}:{upstream.server_port}/v1/chat/completions"
        account = self.root / "account.json"
        account.write_text(json.dumps(spec))
        self.install(account)
        with socket.socket() as gw, socket.socket() as web:
            gw.bind((HOST, 0))
            web.bind((HOST, 0))
            self.port, self.web = gw.getsockname()[1], web.getsockname()[1]
            self.command("init", "--data-dir", self.data, "--gateway-port", str(self.port))
            self.key = self.command("key", "--data-dir", self.data)
            admin = self.command("admin-key", "--data-dir", self.data)
        self.server = self.start("run", "--data-dir", self.data, "--web-port", str(self.web),
                                 "--channel-dir", self.channels)
        try:
            wait_for(self.listening)
            wait_for(lambda: {"python-echo", "rust-echo"} <= self.models())
            passed()
            for name in ("python-echo", "rust-echo"):
                for stream in (False, True):
                    begin(name + (" 流式" if stream else " 非流式"))
                    self.echo(name, stream)
                    passed()

            begin("杀掉进程后下一请求恢复")
            pid = wait_for(lambda: self.worker("python-echo"))
            fd = os.pidfd_open(pid)
            try:
                require(self.worker("python-echo") == pid, "进程身份已变化")
                signal.pidfd_send_signal(fd, signal.SIGKILL)
            finally:
                os.close(fd)
            wait_for(lambda: self.worker("python-echo") is None, 3)
            self.echo("python-echo")
            replacement = self.worker("python-echo")
            require(replacement and replacement != pid, "未拉起新进程")
            passed()

            begin("空闲回收与再次唤醒")
            wait_for(lambda: self.worker("python-echo") is None, 12)
            self.echo("python-echo", True)
            awake = self.worker("python-echo")
            require(awake and awake != replacement, "未重新唤醒")
            passed()

            begin("临时账号导入与本机 HTTP 回调")
            status, headers, _ = self.request("/manage/login", {"key": admin}, manage=True)
            require(status == 303, f"本机管理登录 HTTP {status}")
            self.cookie = headers["Set-Cookie"].split(";")[0]
            auth = {"type": "account-echo", "sub": "local-test", "access_token": "demo-only"}
            status, _, _ = self.request("/manage/plugin/import",
                                         {"id": "account-echo", "auth": json.dumps(auth)}, manage=True)
            require(status == 303, f"导入 HTTP {status}")
            wait_for(lambda: "account-echo" in self.models())
            self.echo("account-echo")
            self.echo("account-echo", True)
            passed()

            begin("限流、冷却及恢复")
            code, headers, body = self.chat("account-echo", text="limit")
            require(code == 429 and json.loads(body)["error"]["type"] == "rate_limit_error"
                    and headers.get("Retry-After") == "2", f"首次限流 HTTP {code}")
            # The only account: a short delay is waited out instead of refused.
            began = time.monotonic()
            self.echo("account-echo")
            require(0.5 < time.monotonic() - began < 4, "没有等到限流结束")
            passed()

            begin("中途断开释放上游和插件")
            self.chat("account-echo", True, "cancel", abort=True)
            wait_for(lambda: upstream.cancelled.is_set() and self.worker("account-echo") is None, 14)
            self.echo("account-echo")
            passed()
        finally:
            stop(self.server)


class Upstream(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        if self.path != "/v1/chat/completions" or self.headers.get("Authorization") != "Bearer demo-only":
            self.send_error(401)
            return
        data = json.loads(self.rfile.read(min(65536, int(self.headers["Content-Length"]))))
        text = data["messages"][0]["content"]
        if text == "limit":
            self.send_response(429)
            self.send_header("Retry-After", "2")
            self.end_headers()
            return
        self.send_response(200)
        stream = data.get("stream", False)
        self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
        self.end_headers()
        if not stream:
            self.wfile.write(json.dumps({"model": "account-echo", "choices": [{"index": 0,
                "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}]}).encode())
            return
        chunk = {"model": "account-echo", "choices": [{"index": 0, "delta": {"content": text},
                 "finish_reason": None if text == "cancel" else "stop"}]}
        frame = ("data: " + json.dumps(chunk) + "\n\n").encode()
        try:
            for _ in range(300 if text == "cancel" else 1):
                self.wfile.write(frame)
                time.sleep(0.05)
            self.wfile.write(b"data: [DONE]\n\n")
        except ConnectionError:
            if text == "cancel":
                self.server.cancelled.set()


def main():
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(51)
    try:
        with tempfile.TemporaryDirectory(dir=Path.cwd(), prefix=".sdk-verify-") as tmp:
            instance = Instance(Path(tmp))
            instance.pipes()
            if sys.argv[1:] != ["--pipes"]:
                begin("启动本机假上游")
                with http.server.ThreadingHTTPServer((HOST, 0), Upstream) as upstream:
                    upstream.cancelled = threading.Event()
                    thread = threading.Thread(target=upstream.serve_forever, args=(0.1,), daemon=True)
                    thread.start()
                    try:
                        passed()
                        instance.live(upstream)
                    finally:
                        upstream.shutdown()
                        thread.join(timeout=1)
    except (Exception, KeyboardInterrupt) as error:
        reason = str(error) if isinstance(error, AssertionError) else type(error).__name__
        print("FAIL", STEP, reason, file=sys.stderr)
        return 1
    finally:
        signal.alarm(0)
    print("PASS 清理临时实例和文件")
    return 0


if __name__ == "__main__":
    sys.exit(main())
