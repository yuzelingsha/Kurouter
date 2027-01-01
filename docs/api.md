# 接口与兼容

## 接入地址

| 客户端 | 地址 | 密钥放在 |
| --- | --- | --- |
| OpenAI Chat、Responses | `http://127.0.0.1:8317/v1` | `Authorization: Bearer` |
| Claude Messages | `http://127.0.0.1:8317` | `Authorization: Bearer` 或 `x-api-key` |
| Gemini | `http://127.0.0.1:8317/v1beta` | `x-goog-api-key` |

| 接口 | 路径 |
| --- | --- |
| 模型列表 | `GET /v1/models`、`GET /v1beta/models` |
| 聊天 | `POST /v1/chat/completions` |
| Claude | `POST /v1/messages`、`POST /v1/messages/count_tokens` |
| Responses | `POST /v1/responses`、`POST /v1/responses/compact` |
| Gemini | `POST /v1beta/models/{模型}:generateContent` 等 |
| 图片 | `POST /v1/images/generations`、`POST /v1/images/edits` |
| 探活 | `GET /healthz`，只说明端口活着，不需要密钥 |

Codex 用的 `/backend-api/codex/` 前缀也支持 Responses 和图片接口。

```sh
curl -N http://127.0.0.1:8317/v1/chat/completions \
  -H "Authorization: Bearer $KUROUTER_KEY" -H 'Content-Type: application/json' \
  -d '{"model":"my-chat","messages":[{"role":"user","content":"Hello"}],"stream":true}'

curl http://127.0.0.1:8317/v1/messages \
  -H "x-api-key: $KUROUTER_KEY" -H 'anthropic-version: 2023-06-01' -H 'Content-Type: application/json' \
  -d '{"model":"my-claude","max_tokens":256,"messages":[{"role":"user","content":"Hello"}]}'
```

模型列表和单个模型查询都会按[当前 API Key 的可用范围](usage.md#api-key)过滤。网关先按客户端请求的模型名和允许的渠道选出线路，再检查协议与能力并决定重试顺序。没有符合范围的线路时返回 `404 model_not_found`，直接填写模型名也不能调用。

## 协议转换

客户端用的协议上游本来就支持时，请求原样转发。不支持时自动转换，**转换不了的内容会报错并说明是哪个字段**，不会悄悄丢掉会影响结果的设置。

| 内容 | Chat、Claude、Responses 互转 |
| --- | --- |
| 文本、内联图片、函数工具、流式输出 | 支持 |
| `null` 字段，以及 `user`、`metadata`、`seed`、`store`、`service_tier`、缓存标识等 | 忽略，不影响回答 |
| `stop`、`logprobs`、非零的 `frequency_penalty` 等会改变结果的参数 | 上游不支持就报错 |
| 托管工具、服务端会话状态 | 需要原生协议 |
| 发给 Claude 的网络图片地址、对话中途的 system 消息 | 报错，请用内联图片，把系统消息放在开头 |

对话可以中途换到另一家上游。正文、思考摘要和工具调用会保留，上一家附带的加密思考、签名和引用会去掉。

### ChatGPT 账号

从 ChatGPT 账号接入的模型，`/v1/responses` 和 `/v1/chat/completions` 都能调用。

- 不支持 temperature、top-p、输出上限和停止词，用聊天接口传这些会报错。
- 工具选择支持 `auto`、`none`、`required`，不能指定必须用某一个函数。
- 思考摘要在 `reasoning_content` 里。要完整保留加密思考，请把 `extra_content.openai.output` 原样带回历史消息，或者直接用 Responses 接口。

### Antigravity 账号

Gemini、Chat、Claude 和 Responses 接口都能调用。

- 支持文本、函数工具、Base64 图片、思考、输出上限、temperature、top-p、top-k 和停止词。
- 不下载网络图片，不支持托管工具、严格工具模式和 `previous_response_id`。Responses 请求请用 `store: false` 并每次发送完整历史。
- 工具编号、思考签名和 `encrypted_content` 带有上游需要的信息，请**原样带回**，不要改写。
- 要一字不差地保留历史，请用 Gemini 接口。

各编程工具没有逐一认证过兼容性，请以实际使用为准。

## 默认限制

| 项目 | 默认值 |
| --- | --- |
| 并发请求 | 16，可在网关参数里改 |
| 请求大小 | 32 MiB，可改 |
| 单次请求超时、空闲超时 | 300 秒、90 秒，可改 |
| 普通回答、图片回答 | 16 MiB、64 MiB |
| 单个流事件 | 4 MiB，图片 32 MiB |
| 同时的 TCP 连接 | 512 |

## 后台任务和断线恢复

只有 ChatGPT 账号支持。其他渠道收到 `background: true` 会返回 400。

```json
{
  "model": "gpt-6.3-astra",
  "background": true,
  "store": true,
  "input": "写一份发布说明。"
}
```

| 想做什么 | 怎么做 |
| --- | --- |
| 创建 | `POST /v1/responses`，马上返回 `id` |
| 查结果 | `GET /v1/responses/{id}`，直到状态是 `completed`、`incomplete`、`failed` 或 `cancelled` |
| 断线后续读 | 创建时加 `stream: true`，再用 `GET /v1/responses/{id}?stream=true&starting_after=最后的序号` |
| 取消、删除 | `POST /v1/responses/{id}/cancel`、`DELETE /v1/responses/{id}` |
| 防止重复创建 | 带请求头 `Idempotency-Key`，用同样的标识和内容重发会返回原任务 |
| 接着聊 | 新请求带上 `previous_response_id` 和新增的 `input` |

- 用 `run` 或 `web` 启动时，任务加密存在数据库里，网关重启后继续。`serve` 只存在内存里。
- 停止网关**不会**取消任务，要停请调用取消接口。
- `store: true` 的结果通常保留 24 小时，否则保留 10 分钟。最多 256 条、共 256 MiB，满了先清理已结束的。
- 查询必须用创建时的那把密钥，密钥撤销后任务也会停止。
- 机器重启等意外导致结果无法确认时，状态是 `failed`，错误码 `upstream_result_unknown`。网关不会自动重发，因为上游可能已经计费。

## 持续推理

让模型长时间推理，写法与 [OpenAI 文档](https://developers.openai.com/api/docs/guides/persistent-reasoning)一致。

```json
{
  "model": "gpt-6.3-astra",
  "input": "请调用时钟，告诉我当前 UTC 时间。",
  "reasoning": {"experimental": {"persistent": {"deadline": "24h"}}},
  "tools": [{"type": "clock"}],
  "store": false,
  "stream": true
}
```

- 不要同时写 `reasoning.effort`、`conversation`、`truncation` 或 `multi_agent`。
- 走 ChatGPT 账号时，时钟由网关回答，你自己的函数仍由客户端执行。
- 截止时间从首次请求算起，等工具的时间也算。到期返回 `reasoning_deadline_exceeded`。
- 每次读时钟都会重新发送上下文，**输入用量会随之增加**。单次最多读 256 次。
- 在 Codex 里直接选 Persistent（持续）即可，时钟由 Codex 自己处理。

## WebSocket

`/v1/responses` 和 `/backend-api/codex/responses` 支持 WebSocket，密钥放法与 HTTP 相同。

- 每次发一条 JSON，首轮用 `response.create`，续接用 `response.append` 或带上 `previous_response_id`。
- 没有存储的上下文只在当前连接里有效，断开后要重发完整输入。需要跨断线继续的任务请用后台任务。
- 最多 32 条连接，每条同时一轮，空闲 5 分钟关闭。
- 取消用 `response.cancel` 或 `response.interrupt`，已经发给上游的部分仍可能计费。

## Codex 压缩上下文

优先使用上游的 `/responses/compact`。上游没有这个接口时，网关会让同一个模型写一份普通摘要，响应头带 `x-kurouter-compaction: model-summary`。这会按实际用量计费，也可能漏掉细节。
