#!/usr/bin/env -S python3 -B
"""把一个已有的服务接进网关。改地址和请求头就能用，其余按需要打开。"""
from kurouter_plugin import Proxy, PluginError, balance


class Service(Proxy):
    id = "proxy-echo"
    # 对话接口的地址，以及它说哪种协议：openai、claude、openai-response、gemini。
    url = "https://echo.invalid/v1/chat/completions"
    format = "openai"
    models = ["proxy-echo"]
    # 在网页上手动添加账号时要填的内容，填的值就是 account["access_token"]。
    fields = {"access_token": "访问令牌"}

    # 服务不需要账号时去掉 fields，改成：
    # accounts = False

    # 请求头默认是 Authorization: Bearer 加 access_token，不一样时改这里：
    # def headers(self, account):
    #     return {"X-Api-Key": account["access_token"]}

    # 请求要改一改再发：
    # def body(self, payload, account):
    #     payload["user"] = account["sub"]
    #     return payload

    # 模型跟着账号走（这时可以去掉上面的 models）：
    # def list_models(self, http, account):
    #     rows = http.get("https://api.example.com/v1/models", headers=self.headers(account)).ok().json()
    #     return [row["id"] for row in rows["data"]]

    # 网页登录：先给出登录地址，用户登录后换成账号。
    # def login(self, http, site):
    #     r = http.post("https://api.example.com/device/code", json={"client_id": "…"}).ok().json()
    #     return r["verification_uri_complete"], r["device_code"]
    #
    # def finish(self, http, device_code, site):
    #     r = http.post("https://api.example.com/token", form={"device_code": device_code})
    #     if r.status == 400:
    #         return None  # 用户还没登录完
    #     return r.ok().json()  # 至少要有 access_token，有 refresh_token 和 expires_in 就能自动续期

    # 自动续期，返回新的令牌：
    # def refresh(self, http, account):
    #     return http.post("https://api.example.com/token",
    #                      form={"grant_type": "refresh_token", "refresh_token": account["refresh_token"]}).ok().json()

    # 账号卡片上的额度：
    # def status(self, http, account):
    #     r = http.get("https://api.example.com/usage", headers=self.headers(account)).ok().json()
    #     return [balance(r["remaining"], r["total"])]

    # 服务用自己的方式表示额度用完，哪怕状态码是 200：
    # def inspect(self, response):
    #     if '"code":1005' in response.text:
    #         raise PluginError.quota(3600)

    # 流不是 "data: …" 而是一行一个 JSON，或格式和 Chat 不同：
    # stream_format = "jsonl"
    #
    # def chunk(self, event):
    #     if event.get("error"):
    #         raise PluginError.rate_limit()
    #     return {"choices": [{"index": 0, "delta": {"content": event["text"]},
    #                          "finish_reason": "stop" if event["end"] else None}]}


if __name__ == "__main__":
    Service().run()
