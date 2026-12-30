#!/usr/bin/env -S python3 -B
import json
from kurouter_plugin import Plugin, PluginError, auth, retry_after


def parse(ctx):
    if not ctx.auth.get("sub") or not ctx.auth.get("access_token"):
        raise PluginError.unauthorized()
    return {"Handled": True, "Auth": auth(ctx.auth, ctx.auth["sub"])}


def models(ctx):
    return ["account-echo"]


def upstream(ctx):
    return {"url": ctx.config["url"], "body": dict(ctx.payload, model=ctx.model),
            "headers": {"Authorization": ["Bearer " + ctx.auth["access_token"]],
                        "Content-Type": ["application/json"]}}


def check_status(status, headers):
    if status == 401:
        raise PluginError.unauthorized()
    if status == 429:
        # Only what the upstream says itself, the gateway chooses otherwise.
        raise PluginError.rate_limit(retry_after(headers.get("Retry-After", [""])[0]))
    if status != 200:
        raise PluginError()


def execute(ctx):
    status, headers, body = ctx.http(**upstream(ctx))
    check_status(status, headers)
    return json.loads(body)


def stream(ctx):
    with ctx.http_stream(**upstream(ctx)) as (status, headers, chunks):
        check_status(status, headers)
        yield from chunks


if __name__ == "__main__":
    Plugin("account-echo", models, execute, stream, parse=parse, models_for_auth=models).run()
