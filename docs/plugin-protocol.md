# 插件协议

写插件先看[插件](plugins.md)，大多数情况用不到这一篇。这里是清单字段、SDK 函数、管道协议和各项限制的完整说明。

## 清单、发布和回退

```json
{
  "id": "hello",
  "label": "Hello",
  "kind": "process",
  "version": "1",
  "path": "plugin.py",
  "idle_seconds": 60,
  "icon": "icon.svg",
  "config": {"prefix": "Hello"}
}
```

[JSON Schema](../plugins/sdk/channel.schema.json) 可以放进编辑器。顶层拒绝未知字段。Rust 还会按 UTF-8 字节数、文件属性、目录内其他清单和供应商配置复核。标准 Schema 的字符串长度按字符计，无法核对两个字段的值是否相同。

| 字段 | 规则 |
| --- | --- |
| `id`、`label`、`kind` | 必填。id 为 1–96 个 ASCII 字母、数字、点、下划线或连字符。label 为 1–128 字节。kind 取上表六种值之一 |
| `version`、`idle_seconds` | 版本为至多 64 字节的字符串，默认空。空闲秒数为 5–3600 的整数，默认 60 |
| `path` | 完整插件、官方账号适配器必填。源清单可用相对于清单目录的路径。发布后的清单须用绝对路径，末端是常规文件。Linux 的 process 程序需要执行权限 |
| `icon` | SVG 文件，最大 32 KiB，相对路径从清单所在目录算起。作为图片显示，里面的脚本和链接不起作用 |
| `config` | 对象或 null。只放非敏感配置。进程插件从 `{"enabled":true}` 开始，按键合并清单值，宿主再填入 `data_dir`，指向该插件自己的私有目录。停用由宿主另行管理 |
| `provider_id`、`exclude` | 仅 api 可绑定非空 provider_id，最多 256 字节。仅未绑定的默认 api 可列出要排除的来源 ID |
| `provider`、`models` | 仅 supplier 允许。provider.id 必须等于清单 id，密钥用 `env:变量名`，不绑定 OAuth。models 是非空的公开名到上游名的映射。协议及 URL 还要通过网关配置校验 |

每份清单最大 128 KiB。每个目录最多 64 份 `.json`，id 唯一，native 与 process **合计最多 16 个**。每种官方账号各一份，同一 provider_id 或默认 api 只能有一份。

- `plugin new proxy|python|rust 标识 [目录]` 用内嵌模板创建项目，proxy 是反代模板，默认目录名为标识，已有目录须为空。Python SDK [单文件](../plugins/sdk/python/kurouter_plugin.py) 可以直接拷走。
- `plugin check 清单.json [--call 模型名] [--account 账号.json [--refresh] [--action 按钮]] [--online] [--trace]` 在当前目录建私有临时目录。完整插件使用临时加密库，实际注册、查标识、取模型。适配器会试一次 `adapt`，直接转发渠道检查配置。结束清理临时目录。不会加载正式账号或解析供应商环境密钥。不带 `--account`、`--login`、`--online` 时不联网。模型只能登录后取得的插件，离线检查到握手为止。
- `--call` 仅供完整插件使用。宿主按首个可用协议发固定的 `ping`，非流式、流式各一次，检查格式和流结束。普通结果只显示通过，聊天内容恰好匹配时显示固定的回显提示。检查不输出任意响应体。每次插件 RPC 限时 8 秒，每次试调用还有限时 9 秒、总响应 16 MiB 的限制。
- `--account` 用文件里的账号真实联网，显示模型和账号状态，配合 `--call` 发出真实请求，每步最多等 90 秒。账号已过期会直接说明，不会自行续期。加 `--refresh` 才续期一次，先确认账号文件能写，拿到新授权马上写回，再做别的。续期要返回 `StorageJSON`，只返回 `Metadata` 的不能这样检查。插件自己用 `host.auth.save` 保存的新授权也会写回，免得丢失。加 `--action` 执行一个声明过的按钮。
- `--online` 给不需要账号的插件用，配合 `--call` 真实请求一次它的服务。
- `--login [--site 站点] --account 新文件.json` 走一遍插件的登录，打印地址，每 2 秒查一次，最多等五分钟，账号存进新文件。检查时登录地址允许是本机的 `http://127.0.0.1`，正式使用仍须 HTTPS。
- 插件的 stderr 只在检查时读取。平时只转述 SDK 的提示、未捕获异常的类型和位置，不显示原文，也就不会带出内容。`--trace` 改为原样输出，SDK 会多打印上游的拒绝原因并遮住账号里的值。正常运行丢弃 stderr。
- `plugin install 清单.json --channel-dir 目录 [--program-dir 目录]` 先执行离线检查。默认在渠道目录的同级 `programs/<id>/<版本>/` 保存程序和 `.manifest`，空版本目录名为 `@default`。安装用的 id 和非空版本只接受字母、数字、点、下划线和连字符，禁止单独的 `.` 和 `..`。目标目录不接受符号链接和 `..` 分量。Python 的 `.py` 入口旁有 `kurouter_plugin.py` 时会一起复制，其他依赖请自行打包。安装和网关应由同一服务用户运行。
- 清单写完后原子改名生效。相同 id 和版本可重复安装相同内容。改过程序、配套 SDK 或清单，请提高版本。更换版本保留旧程序。回退可重新安装旧源清单和对应文件，或用旧版本目录的 `.manifest` 执行 install，并沿用原程序目录参数。
- `plugin list --channel-dir 目录` 只读清单。`plugin remove 标识 --channel-dir 目录` 把清单移到同级 `removed/`，保留程序、账号和按 id 保存的停用状态。重新使用 id 前确认它仍属于同一可信渠道。

## 清单示例

已有官方账号和 API 供应商分别对应 chatgpt、antigravity、api。官方登录类型各一张清单。可分别指定独立程序，不指定 path 时由宿主自己转换。随服务端提供的 kurouter-adapter 也可用于这三类。api 不指定 path 时直接转发。官方登录、授权续期和目标地址由宿主管理，渠道程序负责请求适配。目录开关作用于服务端，不影响单独运行的 CLI 或桌面版。

```json
{"id":"chatgpt","label":"ChatGPT","kind":"chatgpt","version":"1","path":"/opt/kurouter/v1/kurouter-adapter","idle_seconds":20}
```

已有 API 供应商可以各自使用独立的 api 清单，填入 MCP routes 的 saved_suppliers 中对应的 provider_id（取 id 的值），沿用加密保存的密钥和已有模型。没有指定 provider_id 的 api 清单接管未绑定的供应商。已绑定的独立渠道停用后不会回落至默认渠道。希望移除独立清单时也不回落，可在默认清单的 exclude 数组里列出该来源 ID。

```json
{"id":"custom","label":"Custom","kind":"api","provider_id":"existing-provider-id","path":"/opt/kurouter/custom/v2/adapter","idle_seconds":20}
```

增加一个兼容现有 API 协议的独立上游，只需清单和服务环境中已有的密钥引用。provider.id 和清单 id 必须相同，且与库内来源不重复。models 从下游名映射至上游名。可选 path 指向自己的适配程序。随附适配程序支持 config.defaults 为缺少的字段设置默认值。

```json
{"id":"example","label":"Example","kind":"supplier","version":"1","provider":{"id":"example","name":"Example","protocols":["openai","responses"],"protocol":"openai","base_url":"https://example.invalid/v1","api_key":"env:EXAMPLE_API_KEY"},"models":{"example/chat":"chat"}}
```

需要独立认证、执行器、模型发现或流处理时，可以用 process。path 指向常规可执行文件或 `.py` 脚本，宿主直接启动，用标准输入输出传递二进制帧。脚本没有执行权限也能运行，首行写了解释器完整路径就用它，否则用 PATH 里的 Python 3。写法见[插件](plugins.md)。管理接口将它标为 role=plugin、runtime=process。

```json
{"id":"python-echo","label":"Python Echo","kind":"process","version":"1","path":"/opt/kurouter/programs/python-echo/1/echo.py","idle_seconds":20}
```

已有 CPA ABI 1 动态库继续用 native，由内部工作进程加载。这两类插件的 id 都必须与 executor.identifier 相同。config 是插件的非敏感配置，不要在清单里填入凭据。

```json
{"id":"example","label":"Example","kind":"native","version":"0.1.0","path":"/opt/kurouter/v1/example-v0.1.0.so","idle_seconds":20}
```

## SDK 函数

完整示例有 [Python 回显](../plugins/sdk/examples/echo.py)、[Rust 回显](../plugins/sdk/examples/echo.rs) 和 [Python 账号与 HTTP](../plugins/sdk/examples/account.py)。两套 SDK 都用一个读循环接收请求和回调结果，按 ID 匹配回复。处理函数可以并发执行，写共享状态时自行同步。

| 操作 | Python | Rust |
| --- | --- | --- |
| 启动 | `Plugin(id, models, execute, stream, ...).run()` | 实现 [Plugin](../plugins/sdk/rust/src/lib.rs)，调用 `run(plugin)`，`id()` 返回标识 |
| 列模型 | `models(ctx)` 返回名称列表或协议结果对象 | `models(&self, ctx)` 返回 `Result<Vec<String>>` |
| 执行 | `execute(ctx)` 返回响应对象 | `execute` 返回 `Result<Value>` |
| 流式 | `stream(ctx)` 逐个 yield 字典或 SSE 字节 | `stream` 内用 `ctx.emit(&value)?` 或 `ctx.emit_bytes(bytes)?`，结束返回 `Ok(())` |
| 账号 | 提供 `parse=` 开启，可选 `models_for_auth=`、`refresh=`、`login_start=`、`login_poll=`、`status=`、`action=` | 覆盖 `account_scope()` 返回 `Some("static")`、`Some("account")` 或 `Some("both")`，实现同名方法 |
| 声明 | `features=` 为字典，合并到 capabilities | 覆盖 `features()` 返回 JSON 对象 |
| 格式和关闭 | `formats=` 为格式序列，`close=` 为无参函数 | 覆盖 `formats()` 和 `close(&self)` |

上下文的 `config` 是合并配置，`fields` 是原始 RPC 对象，`auth` 是解码后的账号存储，`payload` 是解码后的请求。没有对应数据时为 Python 的 None 或 Rust 的 Null。执行时，Python 用 `ctx.model`、`ctx.original`，Rust 用 `ctx.model()`、`ctx.original()?`。原始请求和授权字段都可能含敏感信息。

Python 仅提供 parse 时复用静态模型。还提供 models_for_auth 时，两份模型函数都存在对应 `both`，将 models 设为 None 对应 `account`。Rust 的 models_for_auth 默认把 models 包装为协议对象。账号、刷新和登录函数直接返回下面所列的 result 对象。Python 用 `auth(storage, identity)`，Rust 用 `auth(&storage, identity)` 生成带 ID 和 StorageJSON 的账号对象。

## 手写管道协议

从 stdin 读，向 stdout 写。每帧依次为大端 `u64 id`、`u16 方法字节数`、`u32 数据字节数`、方法名和数据。头长 14 字节。方法名用 UTF-8，最长 256 字节。数据最多 96 MiB，包含可能存在的状态字节。完整写入并 flush，读取时按长度读满。stdout 不能输出日志。

| 方向 | 方法长度 | 数据 |
| --- | --- | --- |
| 宿主调用插件，或插件请求 `host.*` | 非零 | UTF-8 JSON 对象 |
| 插件回复宿主 | 0 | **一个二进制状态字节**，成功 `0x00`、失败 `0x01`，紧接 UTF-8 JSON |
| 宿主回复插件回调 | 0 | 直接是 UTF-8 JSON，无状态字节 |

响应复用请求 ID。双方独立发号，允许交错、乱序和双向使用相同数字。成功封装是 `{"ok":true,"result":{...}}`。失败封装是 `{"ok":false,"error":{"code":"rate_limit","http_status":429,"retry_after_seconds":2}}`。宿主拒绝回调时返回 `ok:false`、`error.code="unavailable"`。下文表格省去封装。所有二进制字段使用标准带填充的 Base64。适配器的 `adapt` 另用[适配器协议](#http-适配程序接口-v1)。

### 握手和模型

1. `plugin.register` 收到 `protocol_version:1`、`schema_version:10`、`multi_auth_providers:true`、`config_yaml`。process 的 config_yaml 是 Base64 编码的 UTF-8 JSON 对象，可直接用标准库解析。native 仍接收原 YAML 和原注册字段。process 必须返回管道版本 1、整数 schema_version 1–10。两个 SDK 都使用 schema_version 10。
2. `executor.identifier` 收到 `{}`，返回 `{"identifier":"hello"}`，必须和清单 id 一致。
3. `model.static` 收到 `Plugin`（注册结果的 metadata）、`Host` 和 `multi_provider_models:true`。返回 `{"Models":[{"ID":"hello/chat"}]}`。宿主也识别 `models` 和 `id`，可从 `registrations` 中选择 provider 等于渠道 id 的条目。非空 Provider 须与 id 相同。每份最多 256 行，模型名不能全为空白、含控制字符或超过 256 字节，宿主排序去重。仅声明 model_registrar 时改调 `model.register`。
4. `__close` 携带 `{}`，请结束工作并退出。stdin EOF 也应退出。SDK 会调用 close。宿主最多等约 2 秒后强制结束。

最小注册结果示例

```json
{
  "protocol_version": 1,
  "schema_version": 10,
  "metadata": {},
  "capabilities": {
    "executor": true,
    "model_provider": true,
    "auth_provider": false,
    "executor_input_formats": ["openai"],
    "executor_output_formats": ["openai"]
  }
}
```

必须声明 executor 和至少一种模型接口。支持的格式名为 `openai` 或 `chat-completions`（聊天）、`anthropic` 或 `claude`、`openai-response`、`gemini`。输入输出均须支持同一格式名，空数组或省略时按支持 `openai` 处理。不要声明未实现的格式。

`Host` 含 `ProxyURL`、`ForceModelPrefix`、空字符串 `AuthDir`、空对象 `OAuthModelAlias` 和 `ExcludedModels`。不要记录代理配置。无账号插件直接发布静态模型。有账号插件的 `executor_model_scope` 为 `static` 时，各账号用同一静态表。为 `both` 时加载静态表并按账号发现。其他值走账号发现。只有已启用且可用的账号才会贡献路由。

### 执行和流式

`executor.execute` 与 `executor.execute_stream` 使用同样的执行字段。

| 字段 | 内容 |
| --- | --- |
| `Model`、`Format`、`SourceFormat`、`Stream` | 本次模型名、所选格式、相同的来源格式、流式布尔值 |
| `Payload`、`OriginalRequest` | 两份 Base64 JSON。前者是执行请求，Gemini 去除顶层 model 和 stream。后者来自宿主传入的原始请求 |
| `AuthProvider`、`AuthID`、`StorageJSON` | 渠道 id、账号身份、Base64 账号 JSON。无账号时后两项分别为 `static` 和空字符串 |
| `AuthMetadata`、`AuthAttributes` | 账号元数据和属性，无账号时为空对象。元数据未设置时可能包含全部存储内容 |
| `Metadata`、`Query`、`Headers` | 前两者为空对象。Headers 为空或仅有 `X-Session-Id` 字符串数组 |
| `host_callback_id`、`stream_id` | 前者用于宿主 HTTP 回调。流式时另有 stream_id，两者相同 |

非流式返回 `{"Payload":"..."}`，内容是所声明协议的完整响应 JSON 经 Base64 编码后的字符串。SDK 负责外层编码。流式执行可依次调用

- `host.stream.emit` 传 `stream_id` 和 `payload`（也接受 `Payload`）。编码前可以是独立 JSON 对象或任意切分的 SSE 字节。每次等待回调成功再发下一块。回调失败就停止读取和发送。
- `host.stream.close` 传 `stream_id`，成功时宿主处理最后一段并关闭流。聊天流至少要出现一次非空 choices 数组。宿主会生成一个 `[DONE]`，上游已有的标记会被消费。Claude 发送 `message_stop`，Responses 发送 `response.completed` 或 `response.incomplete`，Gemini 最后一组 candidates 要有有效的 finishReason。
- 正常关闭后执行器返回 `{}`。SDK 自动处理 emit 和 close。手写插件也可一次性返回非空 `chunks` 数组，各元素采用 emit 的分块格式，由宿主依次处理并关闭。不要混用两种方式。
- 发生错误可直接返回失败封装，或在关闭时携带 `error_detail` 错误对象。客户端中断会释放宿主流和相关 HTTP 操作。没有额外的取消 RPC，插件应传播下一次回调失败，并为自有 I/O 设置超时。

### 错误与重试

错误对象的 `http_status` 取 400–599，缺失或越界按 502。`retry_after_seconds` 使用非负整数，宿主限制在 1–3600 秒。用固定分类码，不把授权头或请求体放进错误对象。请求本身被上游拒绝时（400、404、413、422），可用 `upstream_message` 带上上游说的原因，例如“上下文太长”，最多 1000 字。网关去掉像密钥的内容后只告诉发请求的客户端，不写日志和调用记录。Python SDK 的 `ok()` 会自动带上。

| 情况 | Python / Rust | 宿主行为 |
| --- | --- | --- |
| 限流 | `raise PluginError.rate_limit(2)` / `Err(Error::rate_limit(2))` | 上游 429。秒数只在上游说了等多久时才填：到时间前这条线路不再发请求，没有别的线路就返回 503、`overloaded_error` 和剩余等待秒数。不填时网关先换别的线路，没有可换的就照常再问上游。Python SDK 的 `ok()` 会自己读 Retry-After，自己处理状态码时用 `retry_after(值)`。同一账号的其他模型只是排到后面，不会停 |
| 额度用完 | `raise PluginError.quota(60)` / `Err(Error::quota(60))` | 429 加 `insufficient_quota`。也识别 `usage_limit_reached`、`credential_quota`。调度按 429 处理，诊断保留原状态。聊天接口返回 429、`insufficient_quota`，Claude 返回 `rate_limit_error` |
| 授权失效 | `raise PluginError.unauthorized()` / `Err(Error::unauthorized())` | 401。可续期账号在允许重放时尝试刷新，成功后同一候选再试一次。未能恢复时可冷却并试其他候选，最终凭据拒绝通常对外为 502 |
| 已提交或执行结果不确定 | `raise PluginError("request_scoped", 502)` / `Err(Error::new("request_scoped", 502))` | `request_scoped` 和 `stream_truncated` 阻止重放，避免重复提交 |

普通推理在输出前可能按候选和尝试次数切换上游。可重试状态为 401、403、404、408、429、500、502、503、504，具体还受操作、是否已有输出和计量约束。**SSE 已提交后始终保留 HTTP 200**，失败通过流内错误事件结束，不重新请求其他上游。回调断开或执行结果不明确时，SDK 默认按 request_scoped 处理。

### 账号、刷新和登录

在管理页的对应插件下添加账号。每份最多 128 KiB，每插件最多 128 个账号。示例 [account.json](../plugins/sdk/examples/account.json) 的 `config.url` 是完整聊天端点。做本机联调时将它换成受信任的假上游地址，再安装并导入虚构账号，如 `{"type":"account-echo","sub":"demo","access_token":"demo-only"}`。不要把真实密钥放入清单。

| 调用 | 输入 | 插件 result |
| --- | --- | --- |
| `auth.parse` | `Provider`、`FileName`、`Path`、`RawJSON`、`Host`。RawJSON 为 Base64，文件名是宿主给的账号句柄 | `{"Handled":true,"Auth":{"ID":"demo"}}`。也可用只含一个对象的 `Auths` |
| `model.for_auth` | `Plugin`、`Host`、`AuthID`、`AuthProvider`、`StorageJSON`、`Metadata`、`Attributes`、`host_callback_id` | 同静态模型，可附 `AuthUpdate` |
| `auth.refresh` | 同 model.for_auth | 返回 `Auth`，至少包含非空 `StorageJSON` 或对象 `Metadata`，可在顶层返回 `NextRefreshAfter` |

`Auth` 可含 `Provider`、`ID`、`StorageJSON`、`Metadata`、`Attributes`、`Prefix`、`Disabled` 和 `NextRefreshAfter`。非空 Provider 必须匹配。ID 应稳定，最多 512 字节且无控制字符，更新时不能改变。StorageJSON 是**完整**账号对象的 Base64，更新时保留仍有效的刷新凭据。宿主按账号序列化刷新，按版本核对后加密保存。观察模式会去掉刷新字段并限制续期。

`NextRefreshAfter` 是绝对时间。支持 Unix 秒、超过 100000000000 的毫秒时间戳、数字字符串或 RFC 3339。宿主取 `expires_at`、`expired`、`timestamp + expires_in` 里最早的有效到期时间。到刷新时刻，或离过期不超过 60 秒且有非空 refresh_token 时可触发刷新。新导入但尚未提交的授权不会提前轮换。刷新失败有 30 秒退避，实际 401 可在普通预刷新失败后再触发一次强制刷新。

### 声明登录、站点、输入框和按钮

注册结果的 `capabilities` 里可以加下面这些。`Proxy` 会按你写的方法自动填，其他写法自己放进 `features`。

| 字段 | 作用 |
| --- | --- |
| `auth_login: true` | 有网页登录。Python 提供 `login_start=` 时自动加上 |
| `auth_sites: [{"id":"cn","label":"国内版"}]` | 几个独立的站点，最多 8 个。授权 JSON 的 `site` 字段写明属于哪个，渠道标识是 `插件标识:站点` |
| `account_fields: [{"id":"token","label":"令牌","secret":true}]` | 手动添加账号时的输入框，填好后组成授权 JSON。不声明时让用户粘贴整份 JSON |
| `account_status: true` | 能查询账号状态，卡片上出现「查询」按钮 |
| `account_actions: [{"id":"checkin","label":"签到"}]` | 卡片上的其他按钮。`status` 是保留的 |
| `model_refresh: true` | 定期重新取账号的模型 |

- `account.status` 和 `account.action` 收到与 `model.for_auth` 相同的字段，另有 `Action`，返回 `{"Fields":[…]}`，最多 6 项。每项有 `label`、`value`，可选 `unit`、`notes`（字符串数组，每条一行）、`tone`（`plain`、`good`、`warn`）、`ratio`（0 到 1，画进度条）和 `hint`（鼠标停留时显示）。结果加密保存，打开页面不会重新查询。授权快到期时先续期再调用。
- 登录、续期和账号操作失败时，错误码 `message` 加 `message` 文字会显示给管理员，最多 200 字。其他错误码只显示固定的话。
- `auth.login.start` 收到 `Provider`（渠道 id）、`Metadata`（site 为同一 id，is_webui 为 true）、`host_callback_id`。有站点时 `Metadata.site` 是站点 id。返回相同 Provider、Metadata.site、16–512 位可见 ASCII 字符的 `State` 和 `URL`。State 只留在本机。URL 至多 8192 字节，须为带主机名的 HTTPS 地址，不带用户信息或非默认端口。
- `auth.login.poll` 另带 State。等待时返回 `{"Status":"pending"}`。成功时返回 Status 为 `success`、Auth.StorageJSON 为完整授权，Auth.Provider 省略或为渠道 id。登录最多保留 300 秒并固定到同一个进程。成功后先保存授权，再在后台取模型。重新登录已有账号时，授权 JSON 的 `type` 和 `sub` 要与原来一致。

账号回调用 `ctx.call`。下列 name、path 都是宿主句柄，原样传回即可。

| 方法 | 字段与结果 |
| --- | --- |
| `host.auth.list` | `{}` 返回 files，含 name、id、auth_index、provider、disabled、status |
| `host.auth.get` | 传 auth_index，返回 auth_index、name、path、json，json 为对象 |
| `host.auth.get_runtime` | 传 auth_index，返回 auth 对象，含 id、auth_index、provider、disabled |
| `host.auth.models` | 可传 auth_index，返回 credentials，含 id、auth_index、provider、models，每个模型有 id |
| `host.auth.save` | 传当前版本的 name 和完整 json 对象，成功返回 name、path。可从 Attributes.path 或 AuthAttributes.path 取得保存句柄。旧版本、停用、观察中或不可用的账号会被拒绝 |
| `host.log` | 返回空对象，进程插件不能用它输出调试日志 |

### 宿主 HTTP 回调

使用 `ctx.http` 或 `ctx.http_stream`。Python 参见[账号示例](../plugins/sdk/examples/account.py)。Rust 可以在处理函数中使用

```rust
let url = ctx.config["url"].as_str().ok_or(Error::new("invalid_config", 400))?;
let headers = json!({"Content-Type":["application/json"]});
let body = ctx.payload.to_string();
let response = ctx.http_stream("POST", url, headers, body.as_bytes())?;
if response.status == 429 {
    // 上游说了等多久才填秒数，如 Error::rate_limit(30)
    return Err(Error::rate_limit(None));
}
if response.status != 200 {
    return Err(Error::new("request_scoped", 502));
}
for part in response {
    ctx.emit_bytes(&part?)?;
}
Ok(())
```

只在带有效 `host_callback_id` 的操作内发起请求。注册、静态模型和 auth.parse 没有这个作用域。SDK 自动附加 ID。插件自行选择上游凭据，不要转发下游授权头。回调支持 HTTP 和 HTTPS，URL 禁止用户名和密码，宿主不跟随重定向。

| 方法 | 请求和返回字段 |
| --- | --- |
| `host.http.operation_open` | 用 host_callback_id 预留一次操作，返回 operation_id。通常可省略，do 会自动创建 |
| `host.http.do` | 传 host_callback_id、可选 operation_id 和 request。返回 StatusCode、Headers、Body，Body 为 Base64 |
| `host.http.do_stream` | 同上，返回 status_code、headers、stream_id。此 ID 用于读上游，与执行器的下游 stream_id 分开 |
| `host.http.stream_read` | 传上游 stream_id，返回 Base64 的 payload，每次最多 32768 字节。done 为 true 表示读完，伴有 error 表示中断 |
| `host.http.stream_close` | 传上游 stream_id 关闭读取。Python 用 with，Rust 的读取器离开作用域自动关闭 |
| `host.http.cancel` | 传原 host_callback_id 和 operation_id，取消操作 |

request 里的 `URL` 必填，`Method` 缺省 GET，`Headers` 为名称到字符串数组的映射，`Body` 为 Base64 字节。也接受对应的小写键。可用 `wire_profile.http1_only=true` 指定 HTTP/1.1。宿主忽略 Host、Content-Length、Transfer-Encoding、Connection 和 Proxy-Authorization。SDK 的便捷函数显式指定方法，Python 默认 POST。HTTP 错误状态也会作为正常回调结果返回，插件要检查状态再解析响应。

## HTTP 适配程序接口 v1

通过 stdin/stdout 传二进制帧，头部依次为大端 u64 请求 ID、u16 方法名长度、u32 数据长度。随后是方法名和 UTF-8 JSON。响应沿用同一 ID，方法长度为 0。允许多个请求并发，禁止往 stdout 写日志。单帧上限 96 MiB，转换限时 15 秒。接到 __close 或文件结束时退出。

adapt 收到 version、channel、config、protocol、operation、upstream_model、stream、account、codex、project、session、request_id、payload。account 是 chatgpt、antigravity 或 null。operation 是 inference 或目标操作路径后缀。返回 {"payload":{...}} 或 {"error":"invalid_request"}。网关不通过此接口传递 HTTP 鉴权头或上游密钥，仍需信任能看到请求正文的程序。处理新协议或使用超出现有接口的授权机制时需要扩展宿主。

## 限制和安全边界

- 程序文件指纹使用 SHA-256，入口文件上限 512 MiB。新进程启动前复核指纹，重放注册、标识和已加载的静态模型调用。请让这些调用可重复执行。大于 4 MiB 的登记缓存不会写库。
- 每插件 16 个执行槽。管道每侧最多 128 个待回复请求和 128 个正在处理的入站调用。两份请求 Base64 的共享预算为 192 MiB，单帧上限仍是 96 MiB。流式通道缓冲 4 块，单次 emit 解码后最多 16 MiB，规范化事件最多 4 MiB 减 16 字节。
- 常规运行时注册、标识、静态模型调用各限 40 秒，其他非执行器调用 90 秒，执行器和 SDK 等回调响应最长 3610 秒。客户端离开后最多再等执行器 30 秒就收回名额。同一进程里有 8 个调用一直不回应时，下一个请求会启动新进程，老进程做完手上正常的请求后退出。管道写入有独立看门狗，写阶段限时至多 20 秒。网关自己的请求和空闲超时仍可能更早结束请求。
- 每插件最多 64 个在途 HTTP 操作。连接超时 10 秒，普通 HTTP 总超时 120 秒、响应最多 16 MiB，流式 HTTP 总超时 1200 秒。
- 网关约每 3 秒重扫和回收。首次识别可短暂启动后退出，查看已缓存的模型无需唤醒。活跃调用、回调、流和登录会阻止正常空闲回收。空闲退出、崩溃和升级都会终止进程内定时器。不要把续期或唯一状态寄托在后台线程上。进程崩溃后新请求可重新启动，已提交请求不会自动续接。
- 进程与网关同权限，进程隔离用于故障和资源管理。子进程环境先清空，仅保留已有的 HOME、USER、LANG、PATH、TMPDIR、TMP、TEMP、SystemRoot、USERPROFILE、LOCALAPPDATA、APPDATA、SSL_CERT_FILE、SSL_CERT_DIR、XDG_CONFIG_HOME、XDG_DATA_HOME。检查时还会把工作目录、用户目录和临时数据位置指向临时目录。插件仍可自行操作文件或联网。仅允许管理员写入渠道和程序目录。
- 不记录凭据、请求体、响应体或授权头。清单、程序和 SDK 以普通文件安装。网页只接受插件 ZIP，放到渠道目录下以标识命名的文件夹，不能指定服务器路径。MCP 不提供导入。

## 复现示例和验证

```bash
cargo build --locked -p kurouter-server
server="$PWD/target/debug/kurouter"
cargo build --locked -p kurouter-plugin --example rust-echo
"$server" plugin check plugins/sdk/examples/python.json --call python-echo
"$server" plugin check plugins/sdk/examples/rust.json --call rust-echo
"$server" plugin check plugins/sdk/examples/account.json --call account-echo
"$server" plugin check plugins/sdk/examples/proxy.json --call proxy-echo
python3 plugins/sdk/verify/run.py --pipes
python3 plugins/sdk/verify/run.py
python3 plugins/sdk/verify/proxy.py
python3 plugins/sdk/verify/author.py
```

需要账号且没有静态模型，或对账号插件执行 `--call` 时，检查用临时账号，type 为渠道 id，sub 为 `plugin-check`，access_token 为 `offline-check`。正式账号不参与检查。离线宿主 HTTP 仅为带 Authorization 的固定示例 POST `https://echo.invalid/v1/chat/completions` 返回内存回显，其他网络请求被宿主回调拒绝。这条示例地址只用于检查。需要在线发现的插件可提供静态目录供安装检查。

[验证脚本](../plugins/sdk/verify/run.py) 使用 Python 标准库。在 Linux 上用支持 pidfd 的 Python 3.9+ 运行，需要可读的 /proc。请提前构建服务端和 Rust 示例的 debug 程序。`--pipes` 只检查示例和离线回调。完整模式还需要本机回环套接字权限，使用当前目录下的临时数据、随机端口、本机假上游和虚构账号，验证网关模型、双模式调用、崩溃恢复、空闲唤醒、限流冷却及中途断开后的资源释放。失败以非零状态退出。[proxy.py](../plugins/sdk/verify/proxy.py) 用同样的办法跑完一个反代插件的登录、续期、两个站点、额度和按钮，[author.py](../plugins/sdk/verify/author.py) 逐个核对写对、写错时 `plugin check` 说的话。这两个只需要服务端程序。
