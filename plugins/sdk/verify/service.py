#!/usr/bin/env -S python3 -B
"""A complete reverse proxy plug-in, used by proxy.py against a local service."""
from kurouter_plugin import Proxy, PluginError, balance, field


class Demo(Proxy):
    id = "demo"
    stream_only = True
    sites = {"cn": "国内版", "intl": "国际版"}
    fields = {"access_token": "访问令牌", "uid": ("用户编号", False)}
    actions = {"checkin": "签到"}

    def endpoint(self, account, model, stream):
        return self.config["url"] + "/chat"

    def headers(self, account):
        return {"X-Token": account["access_token"], "X-Site": account["site"]}

    def chunk(self, event):
        # The service has its own stream format.
        if "say" in event:
            return {"choices": [{"index": 0, "delta": {"content": event["say"]}, "finish_reason": None}]}
        if event.get("end"):
            return {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}

    def inspect(self, response):
        if response.json().get("why") == "empty":
            raise PluginError.quota(60)

    def list_models(self, http, account):
        return http.get(self.config["url"] + "/models", headers=self.headers(account)).ok().json()

    def login(self, http, site):
        r = http.post(self.config["url"] + "/device", json={"site": site}).ok().json()
        return "https://login.example/?code=" + r["code"], r["code"]

    def finish(self, http, code, site):
        r = http.post(self.config["url"] + "/token", form={"code": code, "site": site})
        if r.status == 400:
            return None
        if r.status == 410:
            raise PluginError.tell("这个登录码已经用过")
        return r.ok().json()

    def refresh(self, http, account):
        return http.post(self.config["url"] + "/token", form={"refresh": account["refresh_token"]}).ok().json()

    def status(self, http, account):
        r = http.get(self.config["url"] + "/usage", headers=self.headers(account)).ok().json()
        return [field("今日签到", "已签到" if r["done"] else "待签到", tone="good" if r["done"] else "plain"),
                balance(r["left"], r["total"])]

    def act(self, http, account, action):
        http.post(self.config["url"] + "/" + action, headers=self.headers(account)).ok()
        return self.status(http, account)


if __name__ == "__main__":
    Demo().run()
