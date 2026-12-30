#!/usr/bin/env -S python3 -B
from kurouter_plugin import Plugin


def models(ctx):
    return ["python-echo"]


def execute(ctx):
    text = ctx.payload["messages"][-1]["content"]
    return {"id": "echo", "object": "chat.completion", "created": 0, "model": ctx.model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text},
                         "finish_reason": "stop"}]}


def stream(ctx):
    text = ctx.payload["messages"][-1]["content"]
    for delta, finish in [({"role": "assistant"}, None), ({"content": text}, None), ({}, "stop")]:
        yield {"id": "echo", "object": "chat.completion.chunk", "created": 0, "model": ctx.model,
               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


if __name__ == "__main__":
    Plugin("python-echo", models, execute, stream).run()
