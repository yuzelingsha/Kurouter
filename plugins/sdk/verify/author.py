#!/usr/bin/env python3
"""What `plugin check` tells the author of a reverse proxy, right or wrong.

Needs the debug server only. Everything stays on this machine."""
import concurrent.futures
import http.server
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import urllib.parse
import urllib.parse

from run import HOST, SERVER

HERE = Path(__file__).resolve().parent


class Service(http.server.BaseHTTPRequestHandler):
    """Tokens can be renewed once, streams end as the path says."""
    polls, live = {}, {"r0": "me"}

    def log_message(self, *_):
        pass

    def answer(self, value, status=200, kind="application/json"):
        data = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        path = self.path
        if path == "/device":
            self.answer({"url": f"http://{HOST}:{self.server.server_port}/approve", "code": "c1"})
        elif path == "/token":
            code = json.loads(body)["code"]
            Service.polls[code] = Service.polls.get(code, 0) + 1
            ready = Service.polls[code] > 1
            self.answer({"access_token": "good", "uid": "me", "expires_in": 3600} if ready else {}, 200 if ready else 202)
        elif path.startswith("/renew"):
            old = json.loads(body)["refresh_token"]
            user = Service.live.pop(old, None)
            if not user:
                self.answer({"error": "used"}, 400)
                return
            Service.live[old + "+"] = user
            answer = {"access_token": "good", "refresh_token": old + "+", "expires_in": 3600, "uid": user}
            answer.update(urllib.parse.parse_qsl(urllib.parse.urlsplit(path).query))
            self.answer(answer)
        elif path != "/free" and self.headers.get("Authorization") != "Bearer good":
            self.answer({"error": "bad token " + self.headers.get("Authorization", "")}, 401)
        elif path == "/checkin":
            self.answer({"left": 7})
        elif path == "/slow":
            self.answer({"error": "slow", "wait": 37})
        elif path == "/500":
            self.answer(b"<html>oops</html>", 500, "text/html")
        elif path.startswith("/lines"):
            rows = [{"op": "think", "text": "想"}, {"op": "say", "text": "pi"}, {"op": "say", "text": "ng"}, {"op": "end"}]
            if path.endswith("error"):
                rows = [{"op": "say", "text": "pi"}, {"op": "error"}]
            self.answer("\n".join(json.dumps(r, ensure_ascii=False) for r in rows).encode(), kind="application/x-ndjson")
        elif not json.loads(body).get("stream"):
            self.answer({"choices": [{"index": 0, "message": {"role": "assistant", "content": "ping"},
                                      "finish_reason": "stop"}]})
        else:
            part = {"choices": [{"index": 0, "delta": {"content": "ping"}, "finish_reason": None}]}
            text = "data: " + json.dumps(part) + "\n\n"
            if path == "/done":
                text += "data: [DONE]\n\n"
            elif path == "/usage":
                # The reason first, then counts under the same index.
                for reason, usage in (("stop", None), (None, {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2})):
                    part["choices"][0].update(delta={}, finish_reason=reason)
                    text += "data: " + json.dumps(dict(part, usage=usage)) + "\n\n"
            elif path == "/items":
                item = {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ping", "annotations": []}]}
                text = "".join("data: " + json.dumps(e) + "\n\n" for e in (
                    {"type": "response.created", "response": {"id": "r", "object": "response", "status": "in_progress", "output": []}},
                    {"type": "response.output_item.added", "output_index": 0, "item": dict(item, content=[])},
                    {"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "ping"},
                    {"type": "response.output_item.done", "output_index": 0, "item": item},
                    {"type": "response.completed", "response": {"id": "r", "object": "response", "status": "completed", "output": []}}))
            elif path == "/charged":
                text = 'data: {"error": {"message": "busy"}, "usage": {"total_tokens": 9}}\n\n'
            elif path in ("/chat", "/free"):
                part["choices"][0].update(delta={}, finish_reason="stop")
                text += "data: " + json.dumps(part) + "\n\n"
            self.answer(text.encode(), kind="text/event-stream")


LINES = '''
    stream_only = True
    stream_format = "jsonl"
    def chunk(self, event):
        if event["op"] == "error":
            raise PluginError.rate_limit(37)
        key = {"think": "reasoning_content", "say": "content"}.get(event["op"])
        return {"choices": [{"index": 0, "delta": {key: event["text"]} if key else {},
                             "finish_reason": None if key else "stop"}]}
'''
RENEW = '''
    def refresh(self, http, account):
        return http.post(BASE + "/renew", json={"refresh_token": account["refresh_token"]}).ok().json()
'''
LOGIN = '''
    sites = {"cn": "国内", "intl": "国际"}
    actions = {"checkin": "签到"}
    def login(self, http, site):
        r = http.post(BASE + "/device").ok().json()
        return r["url"], r["code"] + site
    def finish(self, http, code, site):
        r = http.post(BASE + "/token", json={"code": code})
        return None if r.status == 202 else r.ok().json()
    def act(self, http, account, action):
        return balance(http.post(BASE + "/" + action, headers=self.headers(account)).ok().json()["left"])
'''
KEEP = """
    def identity(self, account):
        return account["sub"]
"""
OK = {"access_token": "good", "uid": "me"}
DUE = {"access_token": "old", "uid": "me", "refresh_token": "r0", "expires_in": 0}

# name, path, extra code, account, options, what must be said, what must not, exit code
CASES = [
    ("最简单的反代", "/chat", "", OK, ["--call", "m"], ["非流式 executor.execute 回显 ping", "流式 executor.execute_stream 回显 ping"], [], 0),
    ("只发 [DONE] 也算结束", "/done", "", OK, ["--call", "m"], ["流式 executor.execute_stream 回显 ping"], [], 0),
    ("半截流要失败", "/half", "", OK, ["--call", "m"], ["流没有正常结束"], ["execute_stream 回显"], 1),
    ("半截流拼不成完整回答", "/half", "    stream_only = True\n", OK, ["--call", "m"], ["流没有正常结束"], ["PASS 非流式"], 1),
    ("一行一个 JSON", "/lines", LINES, OK, ["--call", "m"], ["非流式 executor.execute 回显 ping", "流式 executor.execute_stream"], [], 0),
    ("回答到一半出错不能重发", "/lines/error", LINES, OK, ["--call", "m"], ["返回 502"], ["返回 429"], 1),
    ("状态 200 里的错误", "/slow", '''
    def inspect(self, response):
        if response.json().get("error") == "slow":
            raise PluginError.rate_limit(response.json()["wait"])
''', OK, ["--call", "m"], ["返回 429"], [], 1),
    ("inspect 不影响真正的 500", "/500", "    def inspect(self, response):\n        response.json()\n", OK, ["--call", "m"], ["上游返回 HTTP 500", "返回 500"], [], 1),
    ("令牌不对", "/chat", "", {"access_token": "secret-token", "uid": "me"}, ["--call", "m"], ["上游返回 HTTP 401"], ["secret-token"], 1),
    ("--trace 遮住令牌", "/chat", "", {"access_token": "secret-token", "uid": "me"}, ["--call", "m", "--trace"], ["bad token Bearer ***"], ["secret-token"], 1),
    ("models 写成字符串", "/chat", '    models = "m"\n', None, [], ["models 要写成列表"], [], 1),
    ("chunk 返回字符串", "/chat", '    def chunk(self, event):\n        return "x"\n', OK, ["--call", "m"], ["Service.chunk() 应返回字典、字典列表或 None，实际返回 str（plugin.py 第 8 行）"], [], 1),
    ("reply 返回字符串", "/chat", '    def reply(self, data):\n        return "x"\n', OK, ["--call", "m"], ["Service.reply() 应返回字典，实际返回 str"], [], 1),
    ("status 返回字符串", "/chat", '    def status(self, http, account):\n        return "x"\n', OK, [], ["Service.status() 应返回"], [], 1),
    ("字段名写错", "/chat", '    fields = {"api_keey": "密钥"}\n    def headers(self, account):\n        return {"X": account["api_keey"]}\n', OK, ["--call", "m"],
     ["fields 里的 api_keey 在账号文件里没有", "KeyError（plugin.py 第", "headers）"], [], 1),
    ("语法错误", "/chat", "    def broken(\n", None, [], ["插件中止 SyntaxError（plugin.py 第"], [], 1),
    ("过期账号不偷偷续期", "/chat", RENEW, DUE, ["--call", "m"], ["账号已过期"], ["PASS 流式"], 1),
    ("换成别人的令牌要拒绝", "/chat", RENEW.replace("/renew", "/renew?uid=other"), dict(DUE, refresh_token="r1"), ["--refresh"], ["另一个账号的令牌"], ["已写回"], 1),
    ("sub 换人要拒绝", "/chat", RENEW.replace("/renew", "/renew?sub=other"), dict(DUE, refresh_token="r2", sub="me"), ["--refresh"], ["另一个账号的令牌"], ["已写回"], 1),
    ("id 换人要拒绝", "/chat", RENEW.replace("/renew", "/renew?id=other"), dict(access_token="old", id="me", refresh_token="r3", expires_in=0), ["--refresh"], ["另一个账号的令牌"], ["已写回"], 1),
    ("续期后才知道 sub 不算换人", "/chat", RENEW.replace("/renew", "/renew?sub=x9"), dict(DUE, refresh_token="r4"), ["--refresh", "--call", "m"], ["已写回", "execute_stream 回显 ping"], [], 0),
    ("自己写的 identity 也能续期", "/chat", RENEW + KEEP, dict(DUE, refresh_token="r5", sub="me"), ["--refresh"], ["已写回"], [], 0),
    ("结束原因之后还有用量", "/usage", "", OK, ["--call", "m"], ["流式 executor.execute_stream 回显 ping"], [], 0),
    ("报错时已经计费，不能重发", "/charged", "    stream_only = True\n", OK, ["--call", "m"], ["返回 502"], [], 1),
    ("结尾没带内容也能拼回来", "/items", "    stream_only = True\n    format = 'openai-response'\n", OK, ["--call", "m"], ["非流式 executor.execute 回显 ping"], [], 0),
    ("不要账号的服务也能联网试", "/free", "    accounts = False\n", None, ["--online", "--call", "m"], ["非流式 executor.execute 回显 ping", "流式 executor.execute_stream 回显 ping"], [], 0),
    ("要账号就不能只写 --online", "/chat", "", None, ["--online", "--call", "m"], ["这个插件要有账号才能联网检查"], [], 1),
    ("按钮要有账号", "/chat", LOGIN, None, ["--action", "checkin"], ["--action 要和 --account"], [], 1),
    ("要选站点", "/chat", LOGIN, None, ["--login", "--account", "new.json"], ["请用 --site 选择站点 cn、intl"], [], 1),
]


def prepare(root, name, base, path, extra):
    folder = root / name
    folder.mkdir()
    (folder / "kurouter_plugin.py").write_bytes((HERE.parent / "python/kurouter_plugin.py").read_bytes())
    # No execute bit on purpose.
    (folder / "plugin.py").write_text(
        f"from kurouter_plugin import Proxy, PluginError, balance\nBASE = {base!r}\n\nclass Service(Proxy):\n"
        f"    id = 'demo'\n    url = BASE + {path!r}\n    models = ['m']\n{extra}\nif __name__ == '__main__':\n    Service().run()\n",
        encoding="utf-8")
    (folder / "channel.json").write_text(json.dumps(
        {"id": "demo", "label": "Demo", "version": "1", "kind": "process", "path": "plugin.py"}))
    return folder


def check(folder, *options):
    out = subprocess.run([SERVER, "plugin", "check", "channel.json", *options], cwd=folder,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60)
    return out.returncode, out.stdout


def judge(label, code, output, wanted, never, expected):
    missing = [t for t in wanted if t not in output] + ["不该有 " + t for t in never if t in output]
    if code != expected or missing:
        return f"FAIL {label} 退出 {code} {missing}\n{output}"
    return "PASS " + label


def case(root, base, index):
    label, path, extra, account, options, wanted, never, expected = CASES[index]
    folder = prepare(root, f"case{index}", base, path, extra)
    if account:
        (folder / "account.json").write_text(json.dumps(account))
        options = ["--account", "account.json", *options]
    return judge(label, *check(folder, *options), wanted, never, expected)


def renewal(root, base):
    """A one-time refresh token survives any number of checks."""
    folder = prepare(root, "renewal", base, "/chat", RENEW)
    file = folder / "account.json"
    file.write_text(json.dumps(DUE))
    for turn in range(2):
        code, output = check(folder, "--account", "account.json", "--refresh", "--call", "m")
        result = judge("续期写回账号文件，可以反复检查", code, output, ["新授权已写回账号文件", "流式 executor.execute_stream 回显 ping"], [], 0)
        if result.startswith("FAIL") or json.loads(file.read_text())["refresh_token"] != "r0" + "+" * (turn + 1):
            return result + file.read_text()
    code, output = check(folder, "--account", "account.json", "--call", "m")
    return judge("续期写回账号文件，可以反复检查", code, output, ["还没检查 续期（--refresh）"], ["已写回"], 0)


def readonly(root, base):
    """Nothing is renewed when the new grant could not be kept."""
    folder = prepare(root, "readonly", base, "/chat", RENEW)
    link = folder / "locked"
    link.mkdir()
    (link / "account.json").write_text(json.dumps(dict(DUE, refresh_token="r6")))
    link.chmod(0o500)
    code, output = check(folder, "--account", "locked/account.json", "--refresh")
    link.chmod(0o700)
    result = judge("账号文件写不了就不续期", code, output, ["账号文件写不了，没有续期"], ["已写回"], 1)
    return result if "r6" in Service.live else result + "\nFAIL 令牌已经用掉"


def signin(root, base):
    folder = prepare(root, "signin", base, "/chat", LOGIN)
    code, output = check(folder, "--login", "--site", "cn", "--account", "me.json", "--action", "checkin", "--call", "m")
    result = judge("登录、按钮、对话一次试完", code, output,
                   ["/approve", "网页登录，账号已保存", "按钮 签到 剩余额度 7", "流式 executor.execute_stream 回显 ping"], ["还没检查"], 0)
    saved = json.loads((folder / "me.json").read_text()) if (folder / "me.json").exists() else {}
    return result if saved.get("sub") == "cn:me" else f"{result}\nFAIL 保存的账号 {saved.keys()}"


def main():
    with tempfile.TemporaryDirectory(dir=Path.cwd(), prefix=".sdk-verify-") as tmp, \
            http.server.ThreadingHTTPServer((HOST, 0), Service) as service, \
            concurrent.futures.ThreadPoolExecutor(8) as pool:
        threading.Thread(target=service.serve_forever, args=(0.1,), daemon=True).start()
        root, base = Path(tmp), f"http://{HOST}:{service.server_port}"
        Service.live.update({f"r{i}": "me" for i in range(1, 7)})
        jobs = [pool.submit(case, root, base, i) for i in range(len(CASES))]
        jobs += [pool.submit(renewal, root, base), pool.submit(readonly, root, base), pool.submit(signin, root, base)]
        results = [job.result() for job in jobs]
        service.shutdown()
    print("\n".join(results))
    sys.exit(any(r.startswith("FAIL") or "\nFAIL" in r for r in results))


if __name__ == "__main__":
    main()
