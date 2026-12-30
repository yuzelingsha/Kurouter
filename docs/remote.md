# 远程访问与 MCP

默认只有本机能访问。下面的功能都要手动打开。用 Docker 时还要[映射端口](install.md#用-docker-运行)，远程 MCP 是 8319。

| 入口 | 默认端口 | 用什么登录 |
| --- | --- | --- |
| 推理接口 | 8317 | 应用密钥 |
| 管理页 | 8318 | 管理密钥 |
| 远程 MCP | 8319 | 浏览器授权 |

**不要把管理端口直接暴露到公网。** 对外发布推理接口时，只转发 8317。

## 本机 MCP

让本机的 AI 客户端查看或管理网关。先启动 `kurouter run`，再在客户端里加入：

```json
{
  "mcpServers": {
    "kurouter": {
      "command": "/absolute/path/to/kurouter",
      "args": ["mcp", "--read-only"]
    }
  }
}
```

Windows 客户端连接 WSL 里的服务时，把 `command` 改成 `wsl.exe`，`args` 改成 `["-d", "Ubuntu", "--", "/absolute/path/to/kurouter", "mcp", "--read-only"]`。用了自定义的数据目录或管理端口，要在这里加上同样的 `--data-dir` 和 `--web-port`。

| 工具 | 用途 | 只读模式 |
| --- | --- | --- |
| `status`、`routes`、`accounts`、`recent`、`usage` | 查状态、线路、账号、最近请求和用量 | 可用 |
| `quota` | 刷新官方账号额度 | |
| `set_account`、`set_supplier`、`set_route` | 启停账号、供应商、线路，调整优先级 | |
| `plugin_account`、`plugin_status`、`renew_account` | 管理插件账号、续期 | |
| `gateway` | 启动、停止、重载网关 | |

去掉 `--read-only` 才能修改，只交给信任的客户端。修改线路前先读 `routes`，带上返回的 `revision`。MCP 不能读取密钥、导出凭据或执行命令。

## Tailscale 直连

设置环境变量 `KUROUTER_TAILSCALE_IP` 为本机 `tailscale ip -4` 的地址，再重启 `run` 或 `web`。内网设备就能访问 `http://<Tailscale 地址>:8317`，端口和密钥与本机相同。管理页和 MCP 仍然只在本机。删掉变量并重启即可关闭。

## Cloudflare 隧道

在「远程访问 → Cloudflare 隧道」设置。

| 类型 | 适合 |
| --- | --- |
| 固定域名（Named） | 长期使用，支持流式。需要自己的域名 |
| 临时隧道（Quick） | 只测普通请求，**不支持流式**，编程工具用不了 |

固定域名的步骤：

1. 在 Cloudflare 创建隧道，把域名指向 `http://127.0.0.1:8317`。
2. 在管理页填入域名和 Token，保存后点启动。Token 加密保存。
3. 用自己的客户端跑一次完整的流式请求。页面显示“已连接”只说明隧道通了，不代表域名和转发都正确。

没装 `cloudflared` 时可以在页面上确认安装，程序会从官方发布页下载并核对校验值。停止网关或退出服务时，隧道一起停。意外断开会自动重连，最多 5 次。

已经用系统服务运行 `cloudflared` 的，设置 `KUROUTER_CLOUDFLARED_CONFIG` 为它的 YAML 绝对路径，管理页就能显示连接状态。配置里要有本机的 `metrics` 地址。

命令行用法：

```sh
kurouter tunnel-info
kurouter tunnel-install --yes
kurouter tunnel-config --tunnel named --public-url https://YOUR_DOMAIN --tunnel-token-env MY_TUNNEL_TOKEN
kurouter tunnel-run        # 给正在运行的网关接上隧道，Ctrl+C 停止
kurouter tunnel-restore    # 恢复上一版隧道设置
```

`--tunnel-token-env` 从环境变量读 Token，不会出现在命令历史里。`--clear-tunnel-token` 删除保存的 Token。

## 远程 MCP 与 OAuth

让别的机器上的 AI 客户端连接 MCP，需要一个 HTTPS 域名。

1. 在「远程访问 → 远程 MCP」启用，填写域名，例如 `https://mcp.example.com`。只在本机用就留空，地址是 `http://127.0.0.1:8319/mcp`。
2. 让 HTTPS 代理把 `/mcp`、`/oauth/`、`/.well-known/` 和 `/style.css` 转到 8319，保留 Host，把 `X-Forwarded-Proto` 设为 `https`。代理不要记录请求体、鉴权头和授权地址。
3. 在客户端添加 `https://mcp.example.com/mcp`，它会自动打开浏览器。不用填任何密钥。
4. 把授权页上的 12 位配对码填进管理页，**核对回调地址**，只批准自己发起的连接，再回到授权页点「完成授权」。配对码 5 分钟有效。

默认只能查询。要让客户端修改配置，需要先在页面上勾选「允许客户端申请读写权限」，批准时仍可以只给只读。授权最长 30 天，可以随时在同一页撤销。客户端须支持 Streamable HTTP、OAuth 和动态注册。

## 同域 HTTPS 管理

需要从公网打开管理页时，设置 `KUROUTER_MANAGEMENT_ORIGIN=https://mcp.example.com`，与 MCP 用同一个域名。没有设置时，经代理转发的管理请求会被拒绝。`cloudflared` 按下面的顺序分流：

```yaml
ingress:
  - hostname: mcp.example.com
    path: '^/$|^/manage(/.*)?$'
    service: http://127.0.0.1:8318
  # 需要同域推理才保留这一段
  - hostname: mcp.example.com
    path: '^/(v1|v1beta|backend-api/codex)(/.*)?$'
    service: http://127.0.0.1:8317
  - hostname: mcp.example.com
    service: http://127.0.0.1:8319
  - service: http_status:404
```

代理要保留 Host 和 WebSocket 升级头，覆盖 `X-Forwarded-Proto`，不缓存管理页，不记录 Cookie 和表单。设置 `KUROUTER_INFERENCE_ORIGIN` 可以让总览显示对外的接入地址，它只影响显示。

新浏览器可以用管理密钥登录，也可以点「配对此浏览器」，在已登录的设备上批准。公网登录有效 14 天，拥有**完整管理权限**，在「远程访问 → 浏览器登录」里可以逐个退出。
