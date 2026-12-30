# 从 CLIProxyAPI 迁移到 Kurouter

先在 CPA 所在主机开一个独立数据目录和两个空闲回环端口。迁移程序在本机读取源文件，预览不联网、不加载插件、不写目标库。让服务账号只读源配置和授权目录，单独拥有目标目录。不要将包含密钥的配置、授权文件、数据库或管理密钥放进对话、命令行参数或源码目录。

## 预览和合并

以下示例在已有 Kurouter 二进制的主机执行。把路径改成当前主机的实际路径。模型目录是原服务 `GET /v1/models` 返回的 JSON，至少需要 `data[].id`。保留 `owned_by` 可以帮助还原官方账号的模型列表。没有目录时可去掉 `--catalog`，但不能精确核对模型差异。

```bash
AR=/path/to/kurouter
CPA=/var/lib/cliproxyapi
DEST="$HOME/.local/share/kurouter-staging"
CATALOG="$HOME/cpa-models.json"
opts=(--config "$CPA/config.yaml" --auth-dir "$CPA/auths"
      --catalog "$CATALOG" --gateway-port 18317 --data-dir "$DEST")

"$AR" cpa-preview "${opts[@]}"
"$AR" cpa-import  "${opts[@]}"
```

- Codex 客户端会请求 `/v1/models?client_version=版本号`。如果要保留它的模型选择页，把原 CPA 对该请求返回的可信 JSON 单独保存，在两条命令里都加 `--codex-catalog /path/to/codex-models.json`。该文件应为 `models` 数组封装的完整公开模型资料，最多 16 MiB、1024 条。内容可能含模型指令，确认允许所有网关客户端读取后再导入。网关按完整 `slug` 匹配已启用的 Responses 路由。源目录标成 `hide` 的专用图片条目在有可用图片路由时保留隐藏状态。未匹配的条目不发布。保留目录中的输出上限、工具和审阅设置，关闭 `prefer_websockets` 和 `use_responses_lite`，客户端使用 HTTP Responses。没有这份文件时，Codex 专用列表为空，仍可显式指定模型调用 HTTP Responses。普通 `--catalog` 不包含这些指令。
- `--auth-dir` 可省略。优先使用 CPA v8 的 `oauth.auth-dir`，也识别旧版 `auth-dir`，相对路径按配置文件目录解释。授权文件需为普通 JSON 文件。
- 预览和导入都列出新增、更新、重复、停用、跳过的数量和原因。遇到不支持的条目默认停止。明确接受遗漏时才用 `--allow-partial`。导入时目标管理服务必须停止，源 CPA 可以继续运行。停用同目录的其他写入和刷新进程。
- 首次导入时，尚无供应商、账号及路由且只有端口不同于默认配置的目录，也按新目录接收 CPA 代理、重试次数和请求体上限。保留已有端口、管理登录及 MCP 授权。原 CPA 未设请求大小限制时，网关采用 32 MiB。配置了限制时向上取整到 MiB，最多 64 MiB。压缩前后都要满足上限。预览报告给出实际限制和最多尝试的上游数。普通 JSON 回复上限 16 MiB，图片回复 64 MiB。单个流式事件分别限制为 4 MiB 和 32 MiB。本地容量超限后不会自动换号重发。
- API Key 取自 `access.api-keys` 或旧版顶层字符串列表。同步和离线导入只保存摘要。使用文件同步时，管理员可在 API Key 列表按条查看和复制，程序从当前来源读取并核对摘要，不另存原值。仅有离线快照时无法从摘要还原。Kurouter 分配本机编号和「API Key 01」一类默认名，旧版自动生成的「CPA 01」等名称沿用序号，重名时另取空号。来源在 API Key 页以「导入」标记，名称和备注在本机编辑，同步不会覆盖。可用 `--skip-clients` 跳过。上游凭据和插件授权单独加密保存。管理密钥、原监听地址、TLS、旧请求和统计均不迁移。
- 支持声明了模型的 OpenAI 兼容、Claude、Codex 和 xAI 密钥供应商。按账号处理模型排除、别名、前缀、启停和优先级。同一供应商会补充缺失的路由。同一个地址和密钥可分属不同名称的组，各自保留启停状态。地址取自组配置，单个密钥指定冲突地址时会报告跳过。含独立代理或额外请求头等无法保真处理的条目会报告跳过。额外权重按同优先级轮询处理。模型的 `image: true` 额外开放生成和编辑图片的接口，普通模型仍可走原有的聊天路由。GPT Image 和 Grok Imagine 的专用图片模型只接受图片请求。
- 官方账号支持可识别身份与授权方式的 Codex 和 Antigravity。没有稳定 Google 身份的最小凭据需走原有凭据导入或重新登录。导入的官方目录独立管理。官方授权导入会识别秒、毫秒或 RFC3339 格式的时间，并保留来源给出的最早续期时间。更新相同续期凭据的状态时，已有的续期限制仍有效。预览不验证远端权限。
- 重复导入默认保留已有授权和本地启停状态。需要从原 CPA 接收已轮换的授权时，先带 `--update-existing` 预览，再用相同选项导入。此选项明确以来源为准，不比较两边令牌新旧。身份或工作区冲突时不会覆盖。不要用过期副本回写正在使用的授权。
- 配置、官方账号、插件授权、客户端和代理设置在同一 SQLite 事务中合并。再次导入不会自动删除旧账号和旧路由。要获得完全相同的快照，最终接管时使用新的独立目录。`restore` 只回滚路由配置，不回滚客户端、授权或代理。

## 并行观察

```bash
PLUGINS="$CPA/plugins/linux/amd64"
plugins=(--plugin "$PLUGINS/example-v0.1.0.so")

"$AR" run --data-dir "$DEST" --web-port 18318 --no-refresh \
  --sync-cpa-keys "$CPA/config.yaml" "${plugins[@]}"
```

需要长期试用时，可照[用户服务安装步骤](install.md#linux-常驻服务)建一个单元，把 `ExecStart` 换成上面的完整命令，单元名和端口与正式实例分开。

也可用[渠道目录](plugins.md#安装升级和移除)代替所有 --plugin 参数，在线安装、移除和启停。首次识别完成后各库在子进程中按需启动、空闲释放。只指定本机存在、架构匹配且信任的库，保留发行文件名，启动参数可重复。动态库有当前进程的权限。插件程序不会由导入器复制或自动加载。运行目录应与 CPA 分开。无插件时去掉插件参数。

- `--no-refresh` 禁止宿主主动刷新，隐藏传给插件的常见刷新字段并拒绝回写。访问令牌过期或已被原服务轮换后，试用实例可能暂时没有可用模型。若 `recent` 显示上游 401，先确认原服务是否仍能调用，再停止试用实例，按前述 `--update-existing` 方式核对并导入最新快照。API Key 同步不包含 OAuth 授权。第三方原生代码有自己的文件和网络权限，此选项不能提供进程隔离。
- `--sync-cpa-keys` 只同步 API Key 列表。导入的 API Key 每次鉴权都会检查文件版本，另有约 5 秒一次的完整重读。并发检查排队等待同一次变更完成。等待超过 2 秒或来源不可用时返回 503，已经撤销的密钥在正常同步后返回 401。独立签发的客户端直接按本机策略鉴权。来源缺失或格式错误会暂停镜像客户端，修复后自动恢复。管理端、默认网关和独立发放的客户端继续使用本地权限。管理端主动撤销的密钥不会被后续同步恢复。来源列表若包含独立签发的本机密钥会报告冲突，需剔除重复项。省略该参数时使用导入时的快照。

普通 `GET /v1/models` 保留导入目录中的公开 `owned_by`。带 `anthropic-version` 的请求使用 Claude 格式，返回真实公开名。导入过 CPA 时，Claude 客户端缓存的旧 `claude-fable-5-dd-…` 名称也能用于查详情、计数和发消息。已配置的同名路由优先。Gemini 可查 `/v1beta/models`。可在上述路径后加完整模型名查询详情，带斜杠的前缀也要保留。不同客户端的目录只展示对应协议可走的路由。模型详情需与推理相同的客户端鉴权。

用 [Web 管理端](http://127.0.0.1:18318/manage/access) 查看目录差异、缺失插件、账号启停和同步状态。MCP 连接相同实例的命令如下。

```bash
"$AR" mcp --data-dir "$DEST" --web-port 18318 --read-only
```

需要对照运行中的 CPA 时，在 Kurouter 服务环境中设置 `KUROUTER_CPA_CATALOG_URL=http://127.0.0.1:8320/api/models`。示例适用于提供公开目录的 cpa-keys，地址换成实际回环、内网或 Tailscale IP。也支持无需认证的 `/v1/models`。只读 HTTP，不使用代理、密钥或重定向。不要为此取消 CPA 原有认证。正式切换 cpa-keys 上游前移除此变量，避免与自身对照。

[渠道管理 → 模型对比](http://127.0.0.1:18318/manage/access?mode=compare#compare) 与 MCP `status.cpa` 按公开名比较。设置来源后普通查询最多复用 3 秒的结果，点击「重新对比」会重新读取，`source=live`，`checked_at` 为本次查询时间。超时、空列表或无效响应时 `available=false`，不计算差异。未配置来源时仅对照导入目录，`source=import`。两种模式的 `imported` 都表示导入时的数量。配置不会根据差异自动改写。

先读 `status` 的 `cpa`、`observation`、`plugins` 和 `client_source_available`，再查 `accounts`、`routes`、`recent`、`usage`。目录比较只统计当前公布的模型，每类差异最多展示 40 个。目录一致仍需实际推理。访问管理端的方法和工具权限见[远程访问与 MCP](remote.md)。

## Linux 主机只读跟随

需要原 CPA 保留续期权时，可用下面两个 systemd 单元代替直接读取源文件。先完成离线导入，核对目标库中要跟随的 ChatGPT 身份。用目标库所有者运行 `"$AR" cpa-observer-scope "$DEST"`，把标准输出经私有管道安装为单元中的 `scope.json`。只输出身份摘要。文件和观察服务的二进制由 root 持有，前者设为源服务组可读的 0640，后者设为 0755。观察服务不能改写授权范围。更换了绑定身份需重新核准范围、安装并重启观察服务。

`/etc/systemd/system/kurouter-observer.socket`

```ini
[Unit]
Description=Private Kurouter observer socket

[Socket]
ListenStream=/run/kurouter-observer.sock
SocketUser=kurouter
SocketMode=0600
RemoveOnStop=yes

[Install]
WantedBy=sockets.target
```

`/etc/systemd/system/kurouter-observer.service`

```ini
[Unit]
Description=Kurouter read-only CPA projection
After=local-fs.target

[Service]
ExecStart=/usr/local/lib/kurouter/observer cpa-observer /var/lib/cliproxyapi/config.yaml /var/lib/cliproxyapi/auths /usr/local/lib/kurouter/scope.json
User=cliproxyapi
Group=cliproxyapi
UMask=0077
ProtectSystem=strict
ProtectHome=true
PrivateDevices=true
PrivateTmp=true
PrivateNetwork=true
NoNewPrivileges=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
ProtectProc=invisible
RestrictAddressFamilies=AF_UNIX
ReadOnlyPaths=/var/lib/cliproxyapi
CapabilityBoundingSet=
LimitCORE=0
StandardOutput=null
Restart=on-failure
RestartSec=3
```

按实际情况修改两个单元中的路径、用户和组。观察服务用有权读源配置的账号运行，禁止对外联网，源目录只读。socket 属于 Kurouter 运行用户，权限 0600。启动 socket 后，把试用命令中的 `--no-refresh --sync-cpa-keys …` 换成 `--follow-cpa /run/kurouter-observer.sock`。两种来源不能同时指定。

- 观察服务默认只提供下游密钥摘要。如需在管理页查看和复制导入的 API Key，在观察服务的 systemd 单元中设置 `Environment=KUROUTER_ALLOW_CLIENT_COPY=1`，重载单元后重启观察服务。启用后，私有 socket 所属用户可按摘要请求当前列表中的单个下游密钥。请求不能指定文件路径或读取上游、管理密钥。不在观察服务上启用时，导入项仍可鉴权，但无法取回原值。
- 每次镜像客户端鉴权重新获取摘要，后台约每 5 秒同步一次。短期访问授权只保留在内存，按 Codex 身份和工作区匹配。观察服务识别以 codex 开头的 JSON 文件。缺失、过期、停用和来源失败均暂停相关授权，源恢复后按原本地启停状态恢复。观察范围外的独立授权及本机管理入口不依赖此 socket。
- MCP `status.grant_sync` 提供上次核对时间、匹配数量和变化数量。核对失败显示 `unavailable`。模型发现失败由后台退避重试，换授权后重新计算等待。独立运行时，官方账号轮换后若暂时无法核实身份，先保留加密待验记录并暂停调用，后台重验后恢复。
- 本机管理端提供有限的只读兼容接口。以独立管理密钥访问 `/v8/management/` 下的 `config`、`config/oauth/excluded-models`、`config/oauth/model-alias`、`plugins`、`credentials`、`credentials/models?name=…`、`routing/model-definitions/:channel` 和 `observability/usage/api-keys`。返回脱敏视图，使用新账号编号。禁止在公网转发这些路径。原管理密钥、浏览器会话和推理密钥不能用于这些请求。

`observability/usage/api-keys` 和 MCP `usage.supplier_usage` 仅统计实际发出的上游 API 供应商请求，重试分别计数。按供应商名和本机编号给出网关启动后的成功、失败次数及最近 20 个十分钟区间（北京时间）。不含官方 OAuth 和原生插件账号。为保护上游密钥，不沿用原接口的地址与密钥组合索引。原仪表盘若按密钥匹配，需要改用本机编号。客户端的长期用量仍在 API 管理和每日用量中单独记录。

## 逐个交接账号

Linux 下支持已导入、已启用的 ChatGPT（Codex）账号。每次只交接一个账号，每个账号独占一个交接目录。先在原 CPA 排空该账号的请求和刷新，把这一个原文件按原名移出所有授权监控目录，放入仅 Kurouter 服务用户可访问的独立目录（目录 0700、文件 0600）。不要复制授权保留双份运行。确认原服务已经卸载该账号及其模型。仅禁用账号仍可能被原服务刷新。原入口将失去只由该账号提供的模型。

```sh
OP=chatgpt-handoff
"$AR" "$OP" inspect "$DEST" "$PRIVATE"
# 停止目标 Kurouter，先离线核对能否交还
"$AR" "$OP" take "$DEST" "$PRIVATE"
"$AR" "$OP" return "$DEST" "$PRIVATE"
"$AR" "$OP" inspect "$DEST" "$PRIVATE"
# 确认 owned=false，授权字段一致，再执行
"$AR" "$OP" take "$DEST" "$PRIVATE"
```

交接时校验唯一的已导入账号、OAuth 客户端和工作区，首次接管同时绑定原文件名摘要，保留允许续期的最早时间。保留目标账号编号、路由与已有用量。观察服务和管理服务须同步升级，用新版 `cpa-observer-scope` 更新原有白名单并保留文件标记摘要。使用原来的 `--follow-cpa` 启动，首次同步确认来源已移除后，仅由 Kurouter 管理该账号。未交接的账号继续跟随。即使跟随数为零，也要保留观察服务，用于确认原服务不再管理这些账号、同步客户端和读取模型规则。已交接的身份换名重新出现、观察器失联或有授权文件无法读取时，暂停已交接账号，确认来源已移除后自动恢复。用本机 MCP `accounts` 核对 `managed_here` 和 `following`。`inspect` 只报告状态，不显示授权。不要把交接目录中保留的旧文件直接移回。

回退前确认没有待保存授权和在途请求，停止 Kurouter。执行 `"$AR" "$OP" return "$DEST" "$PRIVATE"`，它先将当前加密库中的最新授权原子写回交接文件，再放弃续期权。有续期租约、待核验身份或需要重新登录时不交还。只有复核 `inspect` 显示 owned=false、refresh_changed=false、access_changed=false、id_changed=false、pending=false、busy=false 后，才将这一个文件恢复原属主和原路径，核对原服务重新加载账号和模型，再启动跟随服务。任一步失败时，保持文件在交接目录内，不启动第二个续期方。不得回滚授权库到旧快照。

## 切换和回退

1. 保留旧配置、服务定义和原入口。核对原目录、常用模型、账号级限流、工具调用、流式终止、客户端计量。对真实调用使用已有授权并控制用量。失败时先排除目录缺失、过期授权和插件未加载。
2. 有 `cpa-keys` 时保留它的代理和统计入口。确认其父密钥也已同步，管理端自测所用模型仍存在。将 `cpa-keys` 的 `cpa_unit` 设为空字符串，避免它写配置后重启旧 CPA。`upstream` 指向实际推理地址，`cpa_config` 和网关的 `--sync-cpa-keys` 指向同一个文件。新发密钥访问模型列表应成功，撤销后应返回 401。确认代理的用量账本仍能收到流式 Token。
3. 只有决定接管后才停止原 CPA 的授权刷新并排空在途请求。先备份目标目录。在准备保留的 Kurouter 库停服并用 `--update-existing` 预览及导入最终授权，核对启停设置和密钥移除，保留管理登录、MCP 和用量。不要只移除跟随参数就使用旧快照。接管后去掉 `--follow-cpa` 和 `--no-refresh`，如需继续沿用原发钥程序，用独立可写配置提供 `--sync-cpa-keys`。两个实例不能同时轮换同一份授权。再将前置代理的上游改为 Kurouter 回环地址。原有 Tailscale 调用可配置[推理直连](remote.md#tailscale-直连)，其他局域网入口仍需受控转发。如需同域访问管理页，按[同域 HTTPS 管理](remote.md#同域-https-管理)限制路径。
4. 原服务无须修改即可退出观察。正式接管后若需回退，先停止新实例，核对接管以来有无轮换授权。已轮换的旧副本可能失效，需要在原服务重新授权。再恢复原入口、发钥设置和服务，复查客户端访问及用量。保留新旧数据目录，避免覆盖可恢复的状态。

Responses 的 WebSocket 入口和限制见[接口与兼容](api.md#websocket)。上游仍走已有的推理通道。当前只提供部分管理 API 和插件专属操作。未提供插件商店或全部扩展协议。判断是否适合切换时按实际使用路径逐项核对。

## 加载原有的插件动态库

启动时用 `--plugin /absolute/path/to/plugin.so` 指定**可信**动态库的绝对路径，可以重复，最多 16 个。动态库在单独的子进程里按需运行。

支持 [CPA 原生插件接口](https://help.router-for.me/cn/plugin/development) 的一个子集。
使用 ABI 1、最高 RPC schema 10。插件需要提供执行器和模型接口。宿主识别 OpenAI Chat、Responses、Claude / Anthropic 和 Gemini 的双向格式声明，优先使用原生格式。
静态执行器读取 `model.static` 或 `model.register`。需要登录的静态执行器只给已启用、有授权的账号创建路由。动态模型由 `auth.parse` 和 `model.for_auth` 发现。
「渠道管理」可向同一个插件追加多个账号，每次一个。也可以指定账号替换、停用、启用或刷新模型。MCP 用 `accounts` 查询本机编号，用 `plugin_account` 操作已有账号。模型在运行时注册，重启时仍要指定插件路径。

宿主处理批量分片、增量流式回调、按请求限定的 HTTP 回调、授权刷新和版本匹配的保存。断开后会取消由宿主代发的请求，插件自己的网络请求可能仍会完成。不同插件账号可以独立刷新，同一账号刷新失败后退避 30 秒。提前刷新失败时，明确的 401 仍允许尝试一次恢复。

## 谁负责续期

跟随 CPA 时，原服务保留的账号仍由原服务续期，[已交接的账号](#逐个交接账号)由 Kurouter 续期。加了 `--no-refresh` 就都不续期。

由本机续期的 ChatGPT 账号会在到期前两分钟自动续期，空闲时也一样，并遵守官方允许的最早时间。网络失败后隔一分钟再试。已停用、待登录或归属没有确认的账号不续期。换发结果不明时不会重复提交旧授权，避免授权失效，这时请在原账号上重新登录，线路和用量都保留。

本机可写 stdio MCP 的 `renew_account` 接受 `kind`（`chatgpt` 或插件标识）和 `accounts` 返回的本机 `id`。它会真实轮换指定独立账号的授权并从存储核对结果，跟随模式仅允许已正式接管且确认原服务已卸载的账号，纯观察模式下禁止使用。`plugin_status` 让插件查询指定账号的额度或状态。两个操作均不向远程 MCP 开放。独立运行请使用空白私有数据目录，用 `init --gateway-port PORT` 指定未占用的回环端口，勿复制其他正在续期的实例数据。
