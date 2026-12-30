#!/usr/bin/env python3
"""Drive a complete reverse proxy plug-in through the gateway and the manager.

Needs the debug server only. Everything stays on this machine."""
import http.server
import json
from pathlib import Path
import signal
import socket
import sys
import tempfile
import threading
import time
import urllib.parse

import run
from run import HOST, begin, passed, require, stop, wait_for

HERE = Path(__file__).resolve().parent
ICON = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M2 2h20v20H2z"/></svg>'


class Service(http.server.BaseHTTPRequestHandler):
    """A service with its own login, tokens and stream format."""
    ready, used, tokens, done, renewed = False, set(), {"t0": "u0"}, set(), 0

    def log_message(self, *_):
        pass

    def answer(self, value, status=200):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def user(self):
        return Service.tokens.get(self.headers.get("X-Token"))

    def do_GET(self):
        user = self.user()
        if not user:
            self.answer({}, 401)
        elif self.path == "/models":
            self.answer(["demo-" + self.headers["X-Site"]])
        else:
            self.answer({"done": user in Service.done, "left": 1200, "total": 5000})

    def grant(self, user, seconds):
        Service.renewed += 1
        token = f"t{Service.renewed}"
        Service.tokens[token] = user
        self.answer({"access_token": token, "refresh_token": "r-" + user, "expires_in": seconds, "uid": user})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/device":
            self.answer({"code": "code-" + json.loads(body)["site"]})
        elif self.path == "/token":
            form = dict(urllib.parse.parse_qsl(body.decode()))
            if "refresh" in form:
                self.grant(form["refresh"][2:], 86400)
            elif not Service.ready:
                self.answer({}, 400)
            else:
                # Ends soon, so that the gateway has to renew it.
                self.grant("user-" + form["site"], 30)
        elif not self.user():
            self.answer({}, 401)
        elif self.path == "/checkin":
            Service.done.add(self.user())
            self.answer({})
        else:
            text = json.loads(body)["messages"][-1]["content"]
            if text == "empty":
                self.answer({"why": "empty"}, 403)
                return
            if text == "long":
                self.answer({"error": {"message": "超过最大上下文长度 " + "Ab1" * 10}}, 400)
                return
            self.send_response(200)
            self.end_headers()
            for event in [{"say": text[:2]}, {"say": text[2:]}, {"end": True}]:
                self.wfile.write(b"data: " + json.dumps(event).encode() + b"\r\n\r\n")


class Instance(run.Instance):
    def page(self, path):
        status, _, body = self.request(path, method="GET", manage=True)
        require(status == 200, f"{path} HTTP {status}")
        return body.decode()

    def post(self, path, **fields):
        status, headers, body = self.request(path, fields, manage=True)
        return status, headers.get("Location", ""), body.decode()

    def request(self, path, payload=None, *, manage=False, abort=False, method=None):
        if method != "GET":
            return super().request(path, payload, manage=manage, abort=abort)
        import http.client
        conn = http.client.HTTPConnection(HOST, self.web, timeout=6)
        try:
            conn.request("GET", path, headers={"Cookie": self.cookie})
            with conn.getresponse() as response:
                return response.status, response.headers, response.read()
        finally:
            conn.close()

    def drive(self, port):
        folder = self.channels / "demo"
        folder.mkdir(parents=True)
        for name in ("service.py", "kurouter_plugin.py"):
            target = folder / name
            target.write_bytes((HERE / name).read_bytes())
            target.chmod(0o755)
        (folder / "icon.svg").write_text(ICON)
        manifest = {"id": "demo", "label": "Demo", "kind": "process", "path": "service.py", "icon": "icon.svg",
                    "idle_seconds": 60, "config": {"url": f"http://{HOST}:{port}"}}
        (folder / "channel.json").write_text(json.dumps(manifest))
        account = self.root / "account.json"
        account.write_text(json.dumps({"access_token": "t0", "uid": "u0", "site": "cn"}))

        begin("离线检查不需要账号")
        output = self.command("plugin", "check", folder / "channel.json")
        require("模型由账号决定" in output, output)
        passed()
        begin("用账号真实调用")
        output = self.command("plugin", "check", folder / "channel.json", "--account", account, "--call", "demo-cn")
        require(output.count("回显 ping") == 2 and "剩余额度 1,200 / 5,000" in output, output)
        passed()

        begin("启动网关")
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
            status, headers, _ = self.request("/manage/login", {"key": admin}, manage=True)
            require(status == 303, f"管理登录 HTTP {status}")
            self.cookie = headers["Set-Cookie"].split(";")[0]
            passed()

            begin("页面按声明显示")
            cn = "/manage/access?account_tab=plugin-demo:cn"
            page = wait_for(lambda: self.page(cn) if "Demo 国内版" in self.page(cn) else None)
            for text in ("Demo 国际版", "登录国内版", "访问令牌", "用户编号", "/manage/plugin/icon/demo?v="):
                require(text in page, "页面缺少 " + text)
            address = page.split('src="')[1].split('"')[0]
            status, headers, body = self.request(address, method="GET")
            require(status == 200 and body.decode() == ICON and headers["Content-Type"] == "image/svg+xml", "图标错误")
            require("script" not in headers["Content-Security-Policy"], "图标的安全策略错误")
            passed()

            begin("网页登录")
            login = dict(id="demo", site="demo:cn")
            _, _, body = self.post("/manage/plugin/login", action="start", **login)
            require("https://login.example/?code=code-cn" in body and "login.example" in body, "没有给出登录地址")
            ticket = body.split('name="request" value="')[1].split('"')[0]
            _, _, body = self.post("/manage/plugin/login", action="complete", request=ticket)
            require("还没收到授权" in body, "未登录时应继续等待")
            Service.ready = True
            status, place, body = self.post("/manage/plugin/login", action="complete", request=ticket)
            require(status == 303 and "plugin-demo:cn" in urllib.parse.unquote(place), f"登录 HTTP {status} {place}")
            wait_for(lambda: "demo-cn" in self.models(), 25)
            passed()

            begin("到期前自动续期")
            require(Service.renewed >= 2, "没有续期")
            require("由 Kurouter 续期" in self.page(cn), "没有显示续期")
            passed()

            begin("只支持流式的上游")
            self.echo("demo-cn")
            self.echo("demo-cn", True)
            passed()

            begin("额度和按钮")
            page = self.page(cn)
            require("还没查过" in page and ">查询<" in page and ">签到<" in page, "没有显示按钮")
            name = page.split('name="account" value="')[1].split('"')[0]
            status, place, body = self.post("/manage/plugin/act", id="demo", account=name, action="status")
            require(status == 303, f"查询 HTTP {status}")
            page = self.page(cn)
            require("待签到" in page and "1,200" in page and "/ 5,000" in page and 'width="24"' in page, "额度显示错误")
            status, _, _ = self.post("/manage/plugin/act", id="demo", account=name, action="checkin")
            require(status == 303 and "已签到" in self.page(cn), "签到没有生效")
            status, _, _ = self.post("/manage/plugin/act", id="demo", account=name, action="other")
            require(status == 400, "未声明的操作应拒绝")
            passed()

            begin("手动填写账号，另一个站点")
            Service.tokens["typed"] = "u9"
            typed = {"id": "demo", "site": "demo:intl", "grant.access_token": "typed", "grant.uid": "u9"}
            status, _, body = self.post("/manage/plugin/import", **dict(typed, **{"grant.uid": ""}))
            require(status == 400 and "请填写用户编号" in body, "漏填时应提示")
            status, place, _ = self.post("/manage/plugin/import", **typed)
            require(status == 303 and "demo:intl" in urllib.parse.unquote(place), f"添加 HTTP {status} {place}")
            wait_for(lambda: "demo-intl" in self.models())
            self.echo("demo-intl")
            passed()

            begin("额度用完")
            code, _, body = self.chat("demo-intl", text="empty")
            require(code == 429 and json.loads(body)["error"]["code"] == "insufficient_quota", f"HTTP {code}")
            self.echo("demo-cn")
            passed()

            begin("上游说的原因带给客户端")
            for stream in (False, True):
                code, _, body = self.chat("demo-cn", stream, text="long")
                error = json.loads(body)["error"]
                require(code == 400 and error["code"] == "context_length_exceeded"
                        and error["message"].endswith("超过最大上下文长度 ***"), f"HTTP {code} {error}")
            self.echo("demo-cn")
            passed()

            begin("各页面都能打开")
            for path in ("overview", "requests", "access", "models", "plugins", "api"):
                self.page("/manage/" + path)
            require("Demo 国内版" in self.page("/manage/models?q=demo"), "模型页没有站点名")
            passed()
        finally:
            stop(self.server)


def main():
    signal.signal(signal.SIGALRM, run.timeout)
    signal.alarm(80)
    try:
        with tempfile.TemporaryDirectory(dir=Path.cwd(), prefix=".sdk-verify-") as tmp:
            with http.server.ThreadingHTTPServer((HOST, 0), Service) as service:
                threading.Thread(target=service.serve_forever, args=(0.1,), daemon=True).start()
                try:
                    Instance(Path(tmp)).drive(service.server_port)
                finally:
                    service.shutdown()
    except Exception as error:
        print("FAIL", run.STEP, type(error).__name__, error, flush=True)
        sys.exit(1)
    finally:
        signal.alarm(0)


if __name__ == "__main__":
    main()
