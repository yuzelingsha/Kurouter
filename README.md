# Kurouter

> A local AI gateway in Rust: one address for many providers, a separate key per app, automatic fallback and usage records. The interface and documentation are in Chinese.

Kurouter 是一个用 Rust 写的本地 AI 网关。把不同供应商的模型接到同一个地址，给每个应用分配独立密钥，在管理页查看请求走了哪条线路、用了多少 Token、为什么失败。

例如，把两家供应商的模型都命名为 `my-chat`，把首选线路的顺序设为 10，备用线路设为 20。客户端只填一次模型名。网关在允许重试的错误下尝试备用线路，开始向客户端输出流式结果后不再换线。

- 支持 OpenAI Chat Completions、Responses、Claude Messages 和 Gemini。优先使用原生接口，转换范围取决于渠道和请求字段。
- 可接入 API 供应商、ChatGPT 和 Antigravity 授权账号，以及用 Python 或 Rust 编写的渠道插件。
- 网页和原生桌面共用管理服务。可独立运行推理服务，也可通过 MCP 管理路由、查看用量。
- 默认只监听本机回环地址。远程 MCP、Tailscale 直连和 Cloudflare 隧道按需启用。

## 第一次使用

想直接用，从[发布页](https://github.com/yuzelingsha/Kurouter/releases/latest)下载安装包，解压后照里面的 `README.txt` 启动。下面是从源码编译的做法。

在仓库根目录运行。服务端需要 Rust 1.88+ 和本机 C 工具链，建议使用稳定版 Rust。仅使用网页管理端无需桌面环境或 Node.js。

```sh
cargo build --locked --release -p kurouter-server
./target/release/kurouter run
```

看到 `Kurouter Web` 后，在同一台机器上另开一个私密终端，进入仓库根目录。

```sh
./target/release/kurouter admin-key
```

打开[本机管理页](http://127.0.0.1:8318/manage/login)，用刚才的**管理密钥**登录。若使用了 `--data-dir`，两个命令需指向同一目录。

也可以用 Docker，不用装 Rust：

```sh
docker compose up -d --build
docker compose exec kurouter kurouter admin-key
```

端口、数据和官方账号登录见[用 Docker 运行](docs/install.md#用-docker-运行)。

### 接入一个 OpenAI 兼容模型

1. 在「渠道管理 → 自定义」添加供应商。填入供应商提供的 Base URL 和上游密钥，勾选 OpenAI。若上游端点是 `https://api.example.com/v1/chat/completions`，Base URL 就填 `https://api.example.com/v1`。
2. 在「模型管理 → 添加模型」把模型名填为 `my-chat`，选择刚添加的渠道，在「渠道内的模型名」填实际模型 ID。也可以在供应商卡片点「从渠道获取」，勾选模型后点「添加所选」，此时使用原模型名。
3. 在「API Key → 创建 API Key」填写应用名称，密钥值留空即可自动生成。可以[指定可用渠道和模型](docs/usage.md#api-key)，例如只让这个应用通过第一家供应商调用 `my-chat`。复制这把**应用密钥**给客户端，保留管理密钥和上游密钥供各自用途。

| 客户端 | 接入地址 | 模型 |
| --- | --- | --- |
| OpenAI Chat / Responses | `http://127.0.0.1:8317/v1` | 管理页中的模型名 |
| Claude Messages | `http://127.0.0.1:8317` | 支持该请求的模型名 |

在 Bash 中输入应用密钥，先列出可用模型，再发一条消息。第二个请求会调用真实上游，可能产生费用。没有上游账号时可先用[本地回显示例](docs/install.md#本地回显示例)。

```bash
read -rsp 'API Key: ' KUROUTER_KEY && echo
curl -fsS http://127.0.0.1:8317/v1/models \
  -H "Authorization: Bearer $KUROUTER_KEY"
curl -fsS http://127.0.0.1:8317/v1/chat/completions \
  -H "Authorization: Bearer $KUROUTER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"my-chat","messages":[{"role":"user","content":"Hello"}]}'
unset KUROUTER_KEY
```

如果 `/v1/models` 里没有 `my-chat`，先核对模型名、渠道启用状态和网关状态。端口被占用时，管理页仍可能打开。详见[启动与排查](docs/install.md#常见问题)。

## 选择运行方式

| 入口 | 适用场景 |
| --- | --- |
| `kurouter run` | 同时启动网关与网页管理端，保存路由后热更新。 |
| `kurouter-desktop` | 原生窗口连接已有管理服务，找不到时自行启动。Windows 上关窗后网关留在后台，从任务栏图标退出，Linux 上跟窗口一起结束。桌面端要求 Rust 1.89+。 |
| `kurouter web` | 先配置管理端，再手动启动网关。 |
| `kurouter serve --config FILE` | 直接用 JSON 配置提供推理，适合只需要 API 的场景。 |
| `kurouter mcp --read-only` | 让本机 AI 客户端通过 stdio 查询正在运行的管理服务。 |

## 文档

| 想做什么 | 看这里 |
| --- | --- |
| 安装、Docker、桌面端、开机自启、更新、排查启动问题 | [安装与运行](docs/install.md) |
| 添加渠道和模型、看用量、查失败、备份 | [使用管理页](docs/usage.md) |
| 接口地址、协议转换、后台任务、各项限制 | [接口与兼容](docs/api.md) |
| MCP、Tailscale、Cloudflare | [远程访问与 MCP](docs/remote.md) |
| 切换 Claude Code 和 Codex | [接入编程工具](docs/coding-tools.md) |
| 写一个插件 | [插件](docs/plugins.md) · [插件协议](docs/plugin-protocol.md) |
| 从 CLIProxyAPI 迁移 | [CPA 迁移](docs/cpa.md) |
| 提交修改、报告安全问题 | [参与开发](docs/CONTRIBUTING.md) · [安全与隐私](docs/SECURITY.md) |

只使用自己有权访问的上游。

## 许可

项目代码采用 [MIT 许可](LICENSE)。随附的字体和品牌图标另见[资源来源与署名](assets/BRANDS.md)和[字体许可](assets/FONT-LICENSE.txt)。

Kurouter 取自 Kuro 与 Router，也谐音日语的“玄人”（行家）。本项目与库洛游戏及其他同名项目无关。
