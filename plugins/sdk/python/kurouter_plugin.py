# MIT License
#
# Copyright (c) 2026 Kurouter contributors
#
# Permission is hereby granted, free of charge, to any person obtaining a copy
# of this software and associated documentation files (the "Software"), to deal
# in the Software without restriction, including without limitation the rights
# to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
# copies of the Software, and to permit persons to whom the Software is
# furnished to do so, subject to the following conditions:
#
# The above copyright notice and this permission notice shall be included in all
# copies or substantial portions of the Software.
#
# THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
# IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
# FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
# AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
# LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
# OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
# SOFTWARE.

"""Kurouter process protocol v1. No third-party modules required.

Most plug-ins put an existing service behind the gateway. For those, subclass
Proxy and fill in what the service needs. Plugin is the layer below it.
"""
import base64
import contextlib
import email.utils
import hashlib
import itertools
import json
import os
import queue
import secrets
import struct
import sys
import threading
import time
import traceback
import urllib.parse

_HEADER = struct.Struct(">QHI")
_LIMIT = 96 * 1024 * 1024
_CONCURRENCY = 128
# One line, event or answer of a service. More than this is no conversation.
_EVENT = 16 * 1024 * 1024
_ANSWER = 64 * 1024 * 1024
# Set by `plugin check`. Hints never carry values, a trace can contain account data.
_CHECK = bool(os.environ.get("KUROUTER_PLUGIN_CHECK"))
_TRACE = bool(os.environ.get("KUROUTER_PLUGIN_TRACE"))
_secrets = set()


def _hint(text):
    """One line for the author during `plugin check`."""
    if _CHECK:
        print("kurouter-hint: " + text, file=sys.stderr, flush=True)


def _report(error, method=""):
    """Where it went wrong in the plug-in's own code, without the frames of this file."""
    frames = [f for f in traceback.extract_tb(error.__traceback__) if f.filename != __file__]
    if _TRACE:
        detail = json.dumps(error.detail, ensure_ascii=False) if isinstance(error, PluginError) else str(error)
        print(_mask(f"--- {method} {type(error).__name__}: {detail}"), *traceback.format_list(frames),
              sep="\n", file=sys.stderr, flush=True)
    text = getattr(error, "hint", None)
    if not text and not isinstance(error, PluginError):
        text = type(error).__name__
    if text and frames:
        text += f"（{os.path.basename(frames[-1].filename)} 第 {frames[-1].lineno} 行 {frames[-1].name}）"
    if text:
        _hint(text)


def _mask(text):
    """What a service says may repeat the token it was given."""
    for value in sorted(_secrets, key=len, reverse=True):
        text = text.replace(value, "***")
    return text


def _strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, (dict, list)):
        for item in value.values() if isinstance(value, dict) else value:
            yield from _strings(item)




def _json(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()


def encode(value):
    """Encode raw bytes or a JSON value for an RPC binary field."""
    return base64.b64encode(value if isinstance(value, bytes) else _json(value)).decode("ascii")


def decode(value):
    return base64.b64decode(value, validate=True)


def auth(storage, identity=None, **fields):
    """Make an Auth (or AuthUpdate) object, preserving any additional fields."""
    if identity is not None:
        fields["ID"] = identity
    return dict(fields, StorageJSON=encode(storage))


class PluginError(Exception):
    def __init__(self, code="request_scoped", status=502, retry_after=None, *, hint=None):
        super().__init__(code)
        self.hint = hint
        self.detail = {"code": code, "http_status": status}
        if retry_after is not None:
            self.detail["retry_after_seconds"] = retry_after

    @classmethod
    def rate_limit(cls, seconds=None):
        """Pass seconds only if the service named them, nothing is sent until they are over."""
        return cls("rate_limit", 429, seconds)

    @classmethod
    def quota(cls, seconds=60):
        return cls("insufficient_quota", 429, seconds)

    @classmethod
    def unauthorized(cls):
        return cls("unauthorized", 401)

    @classmethod
    def tell(cls, message):
        """Shown to the owner when a sign-in or an account action fails. No secrets."""
        error = cls("message", 502)
        error.detail["message"] = str(message)[:200]
        return error


class Context:
    def __init__(self, peer, fields, config):
        self._peer = peer
        self.fields = fields
        self.config = config
        self.model = fields.get("Model")
        raw = fields.get("StorageJSON") or fields.get("RawJSON")
        self.auth = json.loads(decode(raw)) if raw else None
        self.payload = json.loads(decode(fields["Payload"])) if "Payload" in fields else None

    @property
    def original(self):
        return json.loads(decode(self.fields["OriginalRequest"]))

    def call(self, method, **params):
        if "host_callback_id" in self.fields:
            params["host_callback_id"] = self.fields["host_callback_id"]
        return self._peer.call(method, params)

    def http(self, url, body=None, headers=None, method="POST"):
        r = self.call("host.http.do", request=_request(method, url, headers, body))
        return r["StatusCode"], r["Headers"], decode(r["Body"])

    @contextlib.contextmanager
    def http_stream(self, url, body=None, headers=None, method="POST"):
        r = self.call("host.http.do_stream", request=_request(method, url, headers, body))
        key = r["stream_id"]

        def read():
            while True:
                part = self.call("host.http.stream_read", stream_id=key)
                if part.get("error"):
                    raise PluginError("stream_truncated")
                if part.get("done"):
                    return
                yield decode(part["payload"])

        try:
            yield r["status_code"], r["headers"], read()
        finally:
            self.call("host.http.stream_close", stream_id=key)


def _request(method, url, headers, body):
    r = {"Method": method, "URL": url, "Headers": headers or {}}
    if body is not None:
        r["Body"] = encode(body)
    return r


class Plugin:
    """Handlers take a Context. Model handlers return names, stream yields JSON objects or SSE bytes."""

    def __init__(self, identifier, models, execute, stream, *, parse=None, refresh=None,
                 models_for_auth=None, login_start=None, login_poll=None,
                 status=None, action=None, features=None,
                 formats=("openai",), close=None):
        self.id = identifier
        self.models = models
        self.execute = execute
        self.stream = stream
        self.close = close
        self.formats = formats
        self.config = {}
        self.handlers = {
            "auth.parse": parse, "auth.refresh": refresh, "model.for_auth": models_for_auth,
            "auth.login.start": login_start, "auth.login.poll": login_poll,
            "account.status": status, "account.action": action,
        }
        # Declarations for the manager, such as auth_sites or account_actions.
        self.features = dict({"auth_login": login_start is not None,
                              "account_status": status is not None}, **(features or {}))

    def run(self):
        _Peer(self).run()

    def _dispatch(self, peer, method, fields):
        if method == "plugin.register":
            if fields.get("protocol_version") != 1 or fields.get("schema_version") != 10:
                raise PluginError("incompatible_version", 400)
            self.config = json.loads(decode(fields["config_yaml"]))
            scope = "static" if self.handlers["model.for_auth"] is None else (
                "both" if self.models is not None else "account")
            return {"protocol_version": 1, "schema_version": 10, "metadata": {},
                    "capabilities": dict(self.features, executor=True, model_provider=True,
                                         auth_provider=self.handlers["auth.parse"] is not None,
                                         executor_model_scope=scope,
                                         executor_input_formats=self.formats,
                                         executor_output_formats=self.formats)}
        if method == "executor.identifier":
            return {"identifier": self.id}
        ctx = Context(peer, fields, self.config)
        if method == "executor.execute":
            return {"Payload": encode(self.execute(ctx))}
        if method == "executor.execute_stream":
            key = fields["stream_id"]
            for chunk in self.stream(ctx):
                ctx.call("host.stream.emit", stream_id=key, payload=encode(chunk))
            ctx.call("host.stream.close", stream_id=key)
            return {}
        if method in ("model.static", "model.register", "model.for_auth"):
            handler = self.handlers.get(method) or self.models
            if handler is None:
                raise PluginError("unsupported", 400)
            result = handler(ctx)
            if isinstance(result, dict):
                return result
            return {"Models": [{"ID": name} for name in result]}
        handler = self.handlers.get(method)
        if handler is None:
            raise PluginError("unsupported", 400)
        return handler(ctx)


class _Peer:
    def __init__(self, plugin):
        self.plugin = plugin
        self.output = sys.stdout.buffer
        self.writer = threading.Lock()
        self.lock = threading.Lock()
        self.ids = itertools.count(1)
        self.waiting = {}
        self.slots = threading.BoundedSemaphore(_CONCURRENCY)
        self.closed = False

    def send(self, key, name, data):
        if len(data) > _LIMIT or len(name) > 256:
            raise PluginError("request_scoped", 413)
        with self.writer:
            self.output.write(_HEADER.pack(key, len(name), len(data)))
            self.output.write(name)
            self.output.write(data)
            self.output.flush()

    def call(self, method, params):
        reply = queue.Queue(1)
        with self.lock:
            if self.closed or len(self.waiting) >= _CONCURRENCY:
                raise PluginError()
            key = next(self.ids)
            self.waiting[key] = reply
        try:
            self.send(key, method.encode(), _json(params))
            data = reply.get(timeout=3610)
            if not data:
                raise PluginError()
            answer = json.loads(data)
            if not answer.get("ok"):
                raise PluginError()
            return answer["result"]
        finally:
            with self.lock:
                self.waiting.pop(key, None)

    def handle(self, key, name, body):
        try:
            try:
                result = self.plugin._dispatch(self, name.decode(), json.loads(body))
                response = b"\x00" + _json({"ok": True, "result": result})
                if len(response) > _LIMIT:
                    raise PluginError("request_scoped", 413)
            except PluginError as exc:
                _report(exc, name.decode())
                response = b"\x01" + _json({"ok": False, "error": exc.detail})
            except Exception as exc:
                # A traceback can contain request values or account data.
                _report(exc, name.decode())
                response = b'\x01{"ok":false,"error":{"code":"request_scoped","http_status":502}}'
            self.send(key, b"", response)
        except (OSError, PluginError):
            return
        finally:
            self.slots.release()

    def run(self):
        # Keep ordinary print calls away from the framing stream.
        sys.stdout = sys.stderr
        reader = sys.stdin.buffer
        try:
            while True:
                header = reader.read(_HEADER.size)
                if len(header) != _HEADER.size:
                    break
                key, m, n = _HEADER.unpack(header)
                if m > 256 or n > _LIMIT:
                    break
                name, data = reader.read(m), reader.read(n)
                if len(name) != m or len(data) != n or name == b"__close":
                    break
                if not m:
                    with self.lock:
                        target = self.waiting.pop(key, None)
                    if target is not None:
                        target.put(data)
                else:
                    if not self.slots.acquire(blocking=False):
                        break
                    threading.Thread(target=self.handle, args=(key, name, data), daemon=True).start()
        finally:
            with self.lock:
                self.closed = True
                for target in self.waiting.values():
                    target.put(None)
                self.waiting.clear()
            if self.plugin.close is not None:
                self.plugin.close()


# ---- Proxy: a service behind the gateway ------------------------------------

def retry_after(value):
    """Seconds which a Retry-After header names, as a number or a date. None without one."""
    value = (value or "").strip()
    if value.isdecimal():
        return min(int(value[:9]), 3600)
    try:
        return max(1, min(3600, round(email.utils.parsedate_to_datetime(value).timestamp() - time.time())))
    except (TypeError, ValueError, OverflowError):
        return None


class Response:
    def __init__(self, status, headers, body):
        self.status, self.headers, self.body = status, headers, body
        if _TRACE and body and not 200 <= status < 300:
            print(f"--- HTTP {status} {_mask(self.text)[:2000]}", file=sys.stderr, flush=True)

    def header(self, name, default=""):
        for key, values in self.headers.items():
            if key.lower() == name.lower() and values:
                return values[0]
        return default

    @property
    def text(self):
        return self.body.decode("utf-8", "replace")

    def json(self):
        try:
            return json.loads(self.body)
        except ValueError:
            if not 200 <= self.status < 300:
                self.ok()
            # It was accepted, so asking once more could be charged twice.
            raise PluginError("request_scoped", 502, hint="上游的回答不是 JSON") from None

    def _said(self):
        try:
            value = json.loads(self.body)
        except ValueError:
            return None
        for part in (value.get("error"), value) if isinstance(value, dict) else ():
            for text in (part, *(part.get(k) for k in ("message", "detail", "msg"))) if isinstance(part, dict) else (part,):
                if isinstance(text, str) and text:
                    return text[:1000]
        rows = value.get("detail") if isinstance(value, dict) else None
        told = [f"{'.'.join(map(str, row.get('loc') or ()))}: {row.get('msg')}" for row in rows[:5]
                if isinstance(row, dict) and row.get("msg")] if isinstance(rows, list) else ()
        return "; ".join(told)[:1000] or None

    def ok(self):
        """Return the response itself, or raise what its status means to the gateway."""
        if 200 <= self.status < 300:
            return self
        if self.status == 401:
            error = PluginError.unauthorized()
        elif self.status == 402:
            error = PluginError.quota(600)
        elif self.status == 429:
            error = PluginError.rate_limit(retry_after(self.header("Retry-After")))
        else:
            error = PluginError("upstream_error", self.status if 400 <= self.status < 600 else 502)
            if self.status in (400, 404, 413, 422):
                # Why the request was refused. Only its sender gets to read this.
                error.detail["upstream_message"] = self._said()
        error.hint = f"上游返回 HTTP {self.status}"
        raise error


class Http:
    """Requests through the gateway. They use its proxy and end with the call."""

    def __init__(self, ctx):
        self.ctx = ctx

    def request(self, method, url, *, headers=None, json=None, form=None, data=None, params=None):
        url, headers, body = _outgoing(url, headers, json, form, data, params)
        return Response(*self.ctx.http(url, body, headers, method))

    def get(self, url, **options):
        return self.request("GET", url, **options)

    def post(self, url, **options):
        return self.request("POST", url, **options)


def _outgoing(url, headers, value, form, data, params=None):
    headers = {k: v if isinstance(v, (list, tuple)) else [str(v)] for k, v in (headers or {}).items()}
    kind = None
    if value is not None:
        data, kind = _json(value), "application/json"
    elif form is not None:
        data, kind = urllib.parse.urlencode(form).encode(), "application/x-www-form-urlencoded"
    elif isinstance(data, str):
        data = data.encode()
    if kind and not any(k.lower() == "content-type" for k in headers):
        headers["Content-Type"] = [kind]
    if params:
        url += ("&" if "?" in url else "?") + urllib.parse.urlencode(params)
    return url, headers, data


def _lines(chunks):
    """Lines of a byte stream, however it was cut. The last one may lack its end."""
    parts, size = [], 0
    for chunk in chunks:
        *ready, rest = chunk.split(b"\n")
        if ready and size + len(ready[0]) > _EVENT:
            raise PluginError("stream_truncated", 502, hint="上游的一行超过 16 MiB")
        for line in ready:
            yield b"".join([*parts, line]).rstrip(b"\r")
            parts, size = [], 0
        parts.append(rest)
        size += len(rest)
        if size > _EVENT:
            raise PluginError("stream_truncated", 502, hint="上游的一行超过 16 MiB")
    if size:
        yield b"".join(parts).rstrip(b"\r")


def _value(text):
    try:
        return json.loads(text)
    except ValueError:
        raise PluginError("stream_truncated", 502, hint="上游的流里有一条不是 JSON") from None


def sse(chunks):
    """Parse a byte stream of server-sent events into their JSON values."""
    data, size = [], 0
    for line in itertools.chain(_lines(chunks), [b""]):
        if line.startswith(b"data:"):
            data.append(line[5:].strip())
            size += len(line)
            if size > _EVENT:
                raise PluginError("stream_truncated", 502, hint="上游的一条事件超过 16 MiB")
        elif not line and data:
            text, data, size = b"\n".join(data), [], 0
            if text == b"[DONE]":
                if isinstance(chunks, _Body):
                    chunks.done = True
            elif text:
                yield _value(text)


def jsonl(chunks):
    """Parse a byte stream with one JSON value on each line."""
    for line in _lines(chunks):
        if line.strip():
            yield _value(line)


class _Body:
    """The bytes of a stream. Remembers whether the service said it was done."""

    def __init__(self, chunks):
        self._chunks, self.done = chunks, False

    def __iter__(self):
        return iter(self._chunks)


def collect(chunks):
    """Join the chunks of a chat stream into one chat response."""
    out = {"id": "chat", "object": "chat.completion", "created": int(time.time()), "model": "", "choices": []}
    choices, size = {}, 0
    for chunk in chunks:
        if chunk.get("error"):
            raise PluginError("upstream_error", 502, hint="上游在流里返回了错误")
        for key in ("id", "created", "model", "usage", "system_fingerprint"):
            if chunk.get(key):
                out[key] = chunk[key]
        for part in chunk.get("choices") or ():
            choice = choices.setdefault(part.get("index", 0), {
                "index": part.get("index", 0), "message": {"role": "assistant", "content": None},
                "finish_reason": None})
            message = choice["message"]
            size += sum(map(len, _strings(part.get("delta")))) + 64
            if size > _ANSWER or len(choices) > 128:
                raise PluginError("stream_truncated", 502, hint="上游的回答太长")
            for key, value in (part.get("delta") or {}).items():
                if key == "tool_calls":
                    calls = message.setdefault("tool_calls", {})
                    for piece in value or ():
                        if len(calls) > 1024:
                            raise PluginError("stream_truncated", 502, hint="上游的工具调用太多")
                        call = calls.setdefault(piece.get("index", len(calls)), {
                            "id": "", "type": "function", "function": {"name": "", "arguments": []}})
                        call["id"] = piece.get("id") or call["id"]
                        function = piece.get("function") or {}
                        call["function"]["name"] += function.get("name") or ""
                        call["function"]["arguments"].append(function.get("arguments") or "")
                elif key == "role" or value is None:
                    continue
                elif isinstance(value, str):
                    if not isinstance(message.get(key), list):
                        message[key] = []
                    message[key].append(value)
                else:
                    message[key] = value
            choice["finish_reason"] = part.get("finish_reason") or choice["finish_reason"]
    if not choices:
        raise PluginError("stream_truncated", 502, hint="流里没有任何内容（choices 一直是空的）")
    for index in sorted(choices):
        choice = choices[index]
        message = choice["message"]
        for key, value in message.items():
            if key == "tool_calls":
                message[key] = [value[k] for k in sorted(value)]
                for call in message[key]:
                    call["function"]["arguments"] = "".join(call["function"]["arguments"])
            elif isinstance(value, list) and value and isinstance(value[0], str):
                message[key] = "".join(value)
        out["choices"].append(choice)
    return out


def field(label, value, unit="", *, notes=(), tone="plain", ratio=None, hint=""):
    """One value on the account card. tone is plain, good or warn, ratio draws a bar."""
    return {"label": label, "value": str(value), "unit": unit, "notes": list(notes),
            "tone": tone, "ratio": ratio, "hint": hint}


def balance(left, total=None, label="剩余额度", **options):
    """A balance with its bar."""
    if not total:
        return field(label, f"{left:,}", **options)
    return field(label, f"{left:,}", f"/ {total:,}", ratio=left / total, **options)


class Proxy:
    """Put one service behind the gateway.

    Set the attributes, override only what differs, then call run(). A method
    which is not overridden is not offered in the manager either. `account` is
    the stored grant, a dict. `http` sends requests, see Http.
    """

    id = None
    #: Address which answers a conversation.
    url = ""
    #: What that address speaks: openai, claude, openai-response or gemini.
    format = "openai"
    #: Model names. Override list_models when they depend on the account.
    models = ()
    #: False for a service without any account.
    accounts = True
    #: Inputs for adding an account by hand, {"access_token": "访问令牌"}.
    #: Use ("邮箱", False) as the label of a value which may stay visible.
    fields = None
    #: Several services with their own accounts, {"cn": "国内版", "intl": "国际版"}.
    #: The choice is account["site"].
    sites = {}
    #: More buttons on the account card, {"checkin": "签到"}. See act.
    actions = {}
    #: The service can only answer as a stream.
    stream_only = False
    #: How its stream is written: sse ("data: …" lines) or jsonl (one JSON value
    #: on each line). Override events for anything else.
    stream_format = "sse"
    #: Filled from "config" of channel.json before the first call. It also has
    #: data_dir, a private folder which survives restarts.
    config = {}

    def headers(self, account):
        """Headers of a conversation."""
        return {"Authorization": "Bearer " + account["access_token"]} if account else {}

    def endpoint(self, account, model, stream):
        """Address of a conversation, when it is not always self.url."""
        return self.url

    def body(self, payload, account):
        """Change the request before it is sent. The model name is already set."""
        return payload

    def sign(self, request, account):
        """Last look before it is sent: request.url, request.headers and the
        final bytes in request.body, for a service which wants them signed."""

    def inspect(self, response):
        """Look at every answer which is not a stream, refused or not. Raise a
        PluginError when the service means an error, whatever its status."""

    def reply(self, data):
        """Translate a complete answer into self.format."""
        return data

    def events(self, chunks):
        """Take the bytes of a stream apart. Each event goes to chunk."""
        return (jsonl if self.stream_format == "jsonl" else sse)(chunks)

    def chunk(self, event):
        """Translate one stream event into one chunk, a list of them, or None.
        Raise a PluginError when the event is an error."""
        return event

    def list_models(self, http, account):
        """Names of the models this account can use."""
        raise NotImplementedError

    def identity(self, account):
        """What stays the same when a grant is renewed or replaced."""
        for key in ("sub", "uid", "user_id", "id", "account_id", "email"):
            if account.get(key):
                return str(account[key])
        return "key-" + hashlib.sha256(str(account.get("access_token") or sorted(account.items())).encode()).hexdigest()[:32]

    def login(self, http, site):
        """Start a browser sign-in. Return its address and any value finish needs."""
        raise NotImplementedError

    def finish(self, http, state, site):
        """Return the account once the owner has signed in, None while waiting."""
        raise NotImplementedError

    def refresh(self, http, account):
        """Renew the grant. Return the changed values, usually the token response as it is.
        expires_in or expires_at tells the gateway when to come back."""
        raise NotImplementedError

    def status(self, http, account):
        """Values for the account card, made with field() or balance()."""
        raise NotImplementedError

    def act(self, http, account, action):
        """Do one of self.actions, then return the values for the card."""
        raise NotImplementedError

    # ---- Below is the wiring --------------------------------------------------

    def run(self):
        try:
            plugin = self.plugin()
        except ValueError as error:
            _hint(str(error))
            raise
        plugin.run()

    def plugin(self):
        def need(ok, text):
            if not ok:
                raise ValueError(f"{type(self).__name__}.{text}")
        need(self.id and isinstance(self.id, str), "id 没有填")
        need(self.url or self._has("endpoint"), "url 没有填")
        need(self.format in ("openai", "claude", "openai-response", "gemini"),
             "format 只能是 openai、claude、openai-response 或 gemini")
        need(self.stream_format in ("sse", "jsonl"), "stream_format 只能是 sse 或 jsonl")
        need(not self.stream_only or self.format in ("openai", "openai-response"),
             "stream_only 只适用于 openai 和 openai-response")
        need(isinstance(self.models, (list, tuple)) and all(isinstance(m, str) and m for m in self.models),
             'models 要写成列表，例如 ["acme-large"]')
        for name in ("sites", "actions", "fields"):
            need(isinstance(getattr(self, name), dict) or name == "fields" and self.fields is None,
                 name + " 要写成字典")
        need(not self.actions or self._has("act"), "actions 里有按钮，还要写 act()")
        need(self._has("login") == self._has("finish"), "login() 和 finish() 要一起写")
        self._logins = {}
        self._lock = threading.Lock()
        listed = self._has("list_models")
        optional = {}
        features = {}
        if self.accounts:
            has = self._has
            fields = self.fields
            if fields is None:
                fields = {} if has("login") else {"access_token": "访问令牌"}
            features = {
                "auth_sites": [{"id": k, "label": v} for k, v in self.sites.items()],
                "account_actions": [{"id": k, "label": v} for k, v in self.actions.items()],
                "account_fields": [{"id": k, "label": v if isinstance(v, str) else v[0],
                                    "secret": isinstance(v, str) or bool(v[1])} for k, v in fields.items()],
                "model_refresh": listed,
            }
            optional = {
                "parse": self._parse,
                "models_for_auth": self._models if listed else None,
                "refresh": self._refresh if has("refresh") else None,
                "login_start": self._login if has("login") else None,
                "login_poll": self._finish if has("login") else None,
                "status": (lambda ctx: self._card("status", self.status(Http(ctx), ctx.auth))) if has("status") else None,
                "action": (lambda ctx: self._card("act", self.act(Http(ctx), ctx.auth, ctx.fields["Action"])))
                if self.actions else None,
            }
        else:
            need(not listed, "list_models() 需要账号，accounts = False 时请写 models")
        names = list(self.models)
        return _ProxyPlugin(self, self.id, None if listed and not names else lambda ctx: names,
                            self._execute, self._stream, formats=(self.format,), features=features, **optional)

    def _has(self, name):
        return getattr(type(self), name) is not getattr(Proxy, name)

    def _bad(self, name, wanted, value):
        """A method returned something else than it should."""
        code = getattr(type(self), name).__code__
        return PluginError(hint=f"{type(self).__name__}.{name}() 应返回{wanted}，实际返回 {type(value).__name__}"
                                f"（{os.path.basename(code.co_filename)} 第 {code.co_firstlineno} 行）")

    def _card(self, name, fields):
        if isinstance(fields, dict):
            fields = [fields]
        if not isinstance(fields, (list, tuple)) or not all(isinstance(f, dict) and "label" in f for f in fields):
            raise self._bad(name, " field() 或 balance() 组成的列表", fields)
        return {"Fields": list(fields)}

    def _models(self, ctx):
        names = self.list_models(Http(ctx), ctx.auth)
        if isinstance(names, (str, bytes, dict)) or not hasattr(names, "__iter__"):
            raise self._bad("list_models", "模型名列表", names)
        names = list(names)
        for name in names:
            if not isinstance(name, str):
                raise self._bad("list_models", "模型名列表，每项是字符串", name)
        return names

    def _seal(self, account, site=None):
        """The stored form: who it belongs to and when it ends."""
        account = dict(account)
        account["type"] = self.id
        if not account.get("sub"):
            # Named after another value. What the service calls sub may come later.
            account["sub_made"] = True
        if site and self.sites:
            account["site"] = site
        seconds = account.pop("expires_in", None)
        if seconds not in (None, "") and not account.get("expires_at"):
            account["expires_at"] = int(time.time()) + int(float(seconds))
        identity = self.identity(account)
        prefix = str(account["site"]) + ":" if self.sites and account.get("site") else ""
        account["sub"] = identity if identity.startswith(prefix) else prefix + identity
        return account

    def _parse(self, ctx):
        account = self._seal(ctx.auth)
        return {"Handled": True, "Auth": auth(account, account["sub"])}

    def _refresh(self, ctx):
        old = ctx.auth
        fresh = self.refresh(Http(ctx), dict(old))
        if fresh is not None and not isinstance(fresh, dict):
            raise self._bad("refresh", "字典，通常就是令牌接口的回答", fresh)
        fresh = {k: v for k, v in (fresh or {}).items() if v is not None}
        if not fresh:
            raise PluginError.unauthorized()
        kept = dict(old)
        if "expires_in" in fresh or "expires_at" in fresh:
            for key in ("expires_at", "expired", "timestamp"):
                kept.pop(key, None)
        known = old["sub"]
        if old.get("sub_made"):
            fresh.pop("sub", None)
        # Someone else's tokens must never end up under this account.
        same = ["uid", "user_id", "account_id", "email"] + ["site"] * bool(self.sites)
        if old.get("id") and known.endswith(str(old["id"])):
            same.append("id")
        other = any(old.get(k) and fresh.get(k) and str(old[k]) != str(fresh[k]) for k in same)
        account = self._seal(dict(kept, **fresh), old.get("site"))
        if other or account["sub"] != known:
            raise PluginError("identity_changed", 403, hint="refresh() 返回了另一个账号的令牌，没有保存")
        account["sub"] = known
        return {"Auth": auth(account, known)}

    def _login(self, ctx):
        site = ctx.fields["Metadata"]["site"]
        answer = self.login(Http(ctx), site if self.sites else None)
        if not isinstance(answer, tuple) or len(answer) != 2 or not isinstance(answer[0], str):
            raise self._bad("login", "两个值：登录地址，和 finish() 要用的内容", answer)
        url, state = answer
        key = secrets.token_hex(32)
        with self._lock:
            now = time.monotonic()
            self._logins = {k: v for k, v in self._logins.items() if v[0] > now}
            self._logins[key] = (now + 600, state)
        return {"Provider": self.id, "Metadata": {"site": site}, "State": key, "URL": url}

    def _finish(self, ctx):
        key, site = ctx.fields["State"], ctx.fields["Metadata"]["site"]
        with self._lock:
            entry = self._logins.get(key)
        if entry is None:
            raise PluginError.tell("登录已过期，请重新开始")
        account = self.finish(Http(ctx), entry[1], site if self.sites else None)
        if account is None:
            return {"Status": "pending"}
        if not isinstance(account, dict) or not account:
            raise self._bad("finish", "账号字典，没登录完时返回 None", account)
        account = self._seal(account, site)
        with self._lock:
            self._logins.pop(key, None)
        return {"Status": "success", "Auth": auth(account, account["sub"], Provider=self.id)}

    def _outgoing(self, ctx, stream):
        account = ctx.auth or {}
        payload = dict(ctx.payload)
        if self.format != "gemini":
            payload.update(model=ctx.model, stream=stream)
        payload = self.body(payload, account)
        if not isinstance(payload, (dict, list)):
            raise self._bad("body", "请求内容（字典）", payload)
        headers = self.headers(account)
        if not isinstance(headers, dict):
            raise self._bad("headers", "字典", headers)
        request = Request(*_outgoing(self.endpoint(account, ctx.model, stream), headers, payload, None, None))
        self.sign(request, account)
        # A signature is added as a plain string.
        headers = {k: v if isinstance(v, list) else [str(v)] for k, v in request.headers.items()}
        return {"url": request.url, "headers": headers, "body": request.body}

    def _answer(self, response):
        self.inspect(response)
        return response.ok()

    def _execute(self, ctx):
        if not self.stream_only:
            data = self.reply(self._answer(Response(*ctx.http(**self._outgoing(ctx, False)))).json())
            if not isinstance(data, dict):
                raise self._bad("reply", "字典", data)
            if self.format == "openai" and not data.get("choices"):
                if data.get("error") and not data.get("usage"):
                    raise PluginError("upstream_error", 502, hint="上游返回了错误，在 inspect() 里可以认出来")
                # It was accepted and may be charged, so nobody else is asked.
                raise PluginError(hint="回答里没有 choices，上游的格式不同时请写 reply()")
            return data
        with self._open(ctx) as body:
            started = False

            def watched():
                nonlocal started
                for event in self._chunks(body):
                    started = started or not event.get("error") or bool(event.get("usage"))
                    yield event
            try:
                if self.format == "openai":
                    return collect(watched())
                items = {}
                for event in watched():
                    if event.get("type") == "response.output_item.done":
                        items[event.get("output_index", len(items))] = event.get("item")
                    elif event.get("type") in ("response.completed", "response.incomplete"):
                        answer = event["response"]
                        # Some services send the items one by one and close with none.
                        if items and not answer.get("output"):
                            answer = dict(answer, output=[items[i] for i in sorted(items)])
                        return answer
            except PluginError as error:
                # The answer had begun. Another account must not be asked, and charged, again.
                if started and error.detail["code"] not in ("request_scoped", "stream_truncated"):
                    raise PluginError("stream_truncated", 502, hint=error.hint or "回答到一半时出错") from error
                raise
        raise PluginError("stream_truncated", 502, hint="流里没有 response.completed 或 response.incomplete")

    @contextlib.contextmanager
    def _open(self, ctx):
        with ctx.http_stream(**self._outgoing(ctx, True)) as (status, headers, chunks):
            response = Response(status, headers, b"") if 200 <= status < 300 else None
            plain = response and self.stream_format == "sse" and not self._has("events") \
                and response.header("Content-Type").split(";")[0].strip().lower() == "application/json"
            if response is None or plain:
                # Enough to recognize the reason, a refusal is never long.
                body = b""
                for part in chunks:
                    body += part
                    if len(body) > 65536:
                        break
                self._answer(Response(status, headers, body))
                raise PluginError("request_scoped", 502, hint="要的是流，上游回了一份普通 JSON。"
                                  "如果那是错误，在 inspect() 里认出来")
            yield _Body(chunks)

    def _chunks(self, body):
        """Translated events, checked and complete."""
        waiting, ended, tools, seen = set(), set(), set(), False
        for event in self.events(body):
            event = self.chunk(event)
            if event is None:
                continue
            for item in [event] if isinstance(event, dict) else event if isinstance(event, (list, tuple)) else [event]:
                if not isinstance(item, dict):
                    raise self._bad("chunk", "字典、字典列表或 None", item)
                for part in (item.get("choices") or ()) if self.format == "openai" else ():
                    seen, index = True, part.get("index", 0)
                    if part.get("finish_reason"):
                        ended.add(index)
                        waiting.discard(index)
                    elif index not in ended:
                        waiting.add(index)
                    if (part.get("delta") or {}).get("tool_calls"):
                        tools.add(index)
                    if len(waiting) + len(ended) > 128:
                        raise PluginError("stream_truncated", 502, hint="上游的回答分支太多")
                if item.get("error"):
                    waiting.clear()
                if item:
                    yield item
        if waiting and not body.done:
            raise PluginError("stream_truncated", 502,
                              hint="流没有正常结束。最后一块要有 finish_reason，或由上游发 [DONE]")
        if waiting:
            yield {"choices": [{"index": i, "delta": {}, "finish_reason": "tool_calls" if i in tools else "stop"}
                               for i in sorted(waiting)]}
        if not seen and self.format == "openai":
            raise PluginError("stream_truncated", 502, hint="流里没有任何内容，检查 stream_format 和 chunk()")

    def _stream(self, ctx):
        with self._open(ctx) as body:
            # Untouched when there is nothing to translate. The gateway checks how it ends.
            same = self.stream_format == "sse" and not (self._has("chunk") or self._has("events") or _CHECK)
            yield from body if same else self._chunks(body)


class Request:
    """What is about to be sent."""

    def __init__(self, url, headers, body):
        self.url, self.headers, self.body = url, headers, body


class _ProxyPlugin(Plugin):
    def __init__(self, proxy, *args, **options):
        super().__init__(*args, **options)
        self.proxy = proxy

    def _dispatch(self, peer, method, fields):
        if _TRACE and fields.get("StorageJSON"):
            stored = json.loads(decode(fields["StorageJSON"]))
            _secrets.update(v for v in _strings({k: v for k, v in stored.items() if k not in ("type", "site")})
                            if len(v) > 2)
        reply = super()._dispatch(peer, method, fields)
        if method == "plugin.register":
            self.proxy.config = self.config
        return reply
