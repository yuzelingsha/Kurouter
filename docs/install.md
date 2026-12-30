# 安装与运行

以下命令从仓库根目录执行。推荐使用稳定版 Rust 和本机 C 工具链。首次构建需要下载 Cargo 依赖，已缓存全部依赖时可加 `--offline`。SQLite 随 Rust 依赖编译。

| 目标 | Rust 版本 | 额外条件 |
| --- | --- | --- |
| 服务端和网页管理端 | 1.88+ | 无需桌面环境、Node.js 或外部数据库 |
| 原生桌面端或整个工作区 | 1.89+ | Linux 需要图形会话，Windows 需要本机编译工具链 |
| Python 渠道 | 同服务端 | 运行插件的机器需有 Python 3 |

## 网页管理端

```sh
cargo build --locked --release -p kurouter-server
./target/release/kurouter run
```

第一次启动会创建数据目录。另开终端执行 `./target/release/kurouter admin-key`，打开[登录页](http://127.0.0.1:8318/manage/login)。按[首次接入说明](../README.md#接入一个-openai-兼容模型)添加供应商、模型和应用密钥。`Ctrl+C` 停止前台服务。

`run` 同时启动推理和管理服务。只想先配置可用 `web`，再从管理端启动网关。运行中保存路由会尝试热更新，失败时页面会提示仍在使用上一版。已有请求继续使用原线路。

### 数据目录与端口

`--data-dir PATH` 优先于环境变量 `KUROUTER_DATA_DIR`。Linux 默认使用 `$XDG_DATA_HOME/kurouter`，未设置时使用 `~/.local/share/kurouter`。Windows 默认使用 `%LOCALAPPDATA%\Kurouter`。建议使用用户私有的独立目录，Linux 已有目录的权限应为 `700`。

| 用途 | 默认地址 | 如何修改 |
| --- | --- | --- |
| 推理 | `127.0.0.1:8317` | 新目录可用 `init --gateway-port PORT`，已有配置在「API Key → 网关参数」修改并重启网关 |
| 网页管理 | `127.0.0.1:8318` | `run`、`web` 和连接该实例的 `mcp` 使用相同的 `--web-port PORT` |

多开实例时分别指定数据目录、推理端口和管理端口。已有 CPA 授权的实例请先看[续期归属和切换步骤](cpa.md)。

## 用 Docker 运行

在仓库根目录构建并启动。镜像里只有服务端和网页管理端，没有桌面窗口。第一次构建要编译全部依赖，需要几分钟。

```sh
docker compose up -d --build
docker compose exec kurouter kurouter admin-key
```

用得到的密钥打开[登录页](http://127.0.0.1:8318/manage/login)。更新代码后重新执行第一行，配置和账号会保留。

| 事项 | 做法 |
| --- | --- |
| 数据 | 保存在名为 `data` 的卷里。`docker compose down` 会保留，**加 `-v` 会连账号和密钥一起删掉** |
| 端口 | 默认只有本机能访问。映射两边的端口要一致，否则管理页返回 403。换管理端口时在 `compose.yaml` 加 `command: ["run", "--web-port", "9318"]`，并把映射改成 `127.0.0.1:9318:9318` |
| 登录官方账号 | 先在 `compose.yaml` 打开 1455（ChatGPT）或 1456（Antigravity）的映射，再执行 `docker compose up -d` |
| 上游就在这台电脑上 | Base URL 填 `http://host.docker.internal:端口`。容器里的 `127.0.0.1` 是容器自己，上游也要允许容器访问 |
| 渠道插件 | 把渠道目录挂载进容器，例如 `./my-channels:/channels`，再加 `command: ["run", "--channel-dir", "/channels"]`。这样**只发布目录里的渠道**，还要用自定义供应商和官方账号的话，照[清单示例](plugin-protocol.md#清单示例)各放一张清单。镜像里有 Python 3 |
| 换成自己的数据目录 | 目录要属于运行容器的用户，权限为 `700`。默认用户的编号是 1000，不同时加上 `user: "编号:组"` |

不用 Compose 时：

```sh
docker build -t kurouter .
docker run -d --name kurouter --restart unless-stopped \
  -p 127.0.0.1:8317:8317 -p 127.0.0.1:8318:8318 -v kurouter:/data kurouter
docker exec kurouter kurouter admin-key
```

镜像设置了 `KUROUTER_LISTEN=0.0.0.0`，让容器外能连进来。这个变量只接受 `127.0.0.1`（默认）和 `0.0.0.0`。直接在电脑上运行时不需要设置，设成 `0.0.0.0` 会让局域网都能连到推理接口和管理页。切换编程工具、桌面窗口和 WSL 接入请用直接安装的版本。

## 本地回显示例

没有模型账号也能走完一次请求。随附的 [Python 插件](../plugins/sdk/examples/echo.py)直接返回最后一条消息的文本，不调用上游。以下操作使用独立的 `demo/echo` 目录和两个空闲端口，需装好 Python 3 和 curl。

在第一个终端中，首次运行下面四行。`plugin new` 只接受新目录或空目录。

```sh
server="$PWD/target/release/kurouter"
"$server" plugin new python echo "$PWD/demo/echo/channels/echo"
"$server" init --data-dir "$PWD/demo/echo/data" --gateway-port 18317
"$server" run --data-dir "$PWD/demo/echo/data" --web-port 18318 --channel-dir "$PWD/demo/echo/channels"
```

看到管理端启动后，在第二个终端进入同一仓库目录。这里仅为独立示例取默认网关密钥，日常使用请为各个应用单独发放密钥。

```sh
server="$PWD/target/release/kurouter"
key=$("$server" key --data-dir "$PWD/demo/echo/data")
curl -fsS http://127.0.0.1:18317/v1/chat/completions \
  -H "Authorization: Bearer $key" -H 'Content-Type: application/json' \
  -d '{"model":"echo","messages":[{"role":"user","content":"hello"}]}'
unset key
```

预期响应中的 `choices[0].message.content` 为 `hello`。在第一个终端按 `Ctrl+C` 结束。下次只需重新设置 `server` 并执行 `run` 那一行。`--channel-dir` 只发布指定目录中的渠道，请勿把示例目录用在日常实例上。

## 原生桌面端

```sh
cargo build --locked --release -p kurouter-desktop
./target/release/kurouter-desktop
```

Linux 需要 X11 或 Wayland 显示环境。Ubuntu 的 X11 会话可能还需安装 `libxkbcommon-x11-0` 和 `libxcb-xkb1`。在支持图形程序的 WSLg 中，可直接从 Linux 终端启动。

窗口连接同一数据目录里正在运行的服务，关窗不影响它。管理端口被占用会另选空闲端口。没有服务时窗口自己启动一个：

- **Windows**：服务在后台运行，任务栏右下角有图标。关窗后网关继续工作，窗口占的内存全部释放。点图标重新打开窗口，右键菜单里可以打开「开机启动」或「退出」。看不到图标时，点任务栏的 `^` 展开。
- **Linux**：服务跟窗口一起结束。需要长期运行请用 [systemd](#linux-常驻服务)。

```sh
kurouter-desktop                      # 默认数据目录
kurouter-desktop --data-dir PATH      # 另一套数据
kurouter-desktop --managed 18318      # 连接指定管理端口上的服务
```

能打开这个窗口的人就能改设置和复制密钥，没有另外的密码。`F5` 刷新，`Alt+←` 返回。切换编程工具、连接 WSL 和导入导出凭据用命令行。

Windows 原生构建可在已经配置好 Rust MSVC 工具链和 C++ 生成工具的 PowerShell 中运行以下命令。整套构建包括服务端、桌面端和 Rust 插件 SDK。

```powershell
cargo build --locked --workspace --release
.\target\release\kurouter-desktop.exe
```

## 更新

在管理页打开网关状态菜单，点「检查更新」。有新版时可以先看改了什么，再点「更新并重启」。平时不会自动检查，也不会自动安装。

- 更新会核对发布签名和校验值，然后覆盖程序所在文件夹里的同名文件，你自己放进去的其他文件不动。
- 重启时**正在进行的请求会中断**。账号、密钥、设置和插件都会保留。
- 旧程序留在程序旁边的 `previous` 文件夹，更新前的数据库留在数据目录的 `before-update`，下次更新时会被替换。
- 新版启动不了时会自动换回旧程序和旧数据，更新页会写明原因。

只有从[发布页](https://github.com/yuzelingsha/Kurouter/releases)下载的安装包能这样更新。自己编译的程序请重新编译，Docker 请更新代码后重新执行 `docker compose up -d --build`。

手动更新时先停掉 Kurouter，再把新的安装包解压到原来的文件夹覆盖。换了文件夹的话，「开机启动」要重新勾选一次。

## 独立推理与 JSON 配置

只需推理接口时可使用 `serve`。它在启动时加载配置，修改后需重启。它不提供管理页或管理服务的多客户端策略。

1. 在仓库根目录新建 `config.local.json`，填入下面的内容，替换上游地址和真实模型 ID。要加备用线路，就再写一个供应商和一条 `public_model` 相同、`priority` 更大的路由。

   ```json
   {
     "gateway_key": "env:KUROUTER_KEY",
     "settings": { "port": 8317 },
     "providers": [
       {
         "id": "primary",
         "name": "Primary",
         "protocol": "openai",
         "base_url": "https://api.example.com/v1",
         "api_key": "env:PRIMARY_API_KEY",
         "enabled": true
       }
     ],
     "routes": [
       { "id": "chat", "public_model": "my-chat", "provider_id": "primary", "upstream_model": "REAL-MODEL-ID", "priority": 10 }
     ]
   }
   ```

2. 在进程环境中设置 `KUROUTER_KEY` 和 `PRIMARY_API_KEY`。网关密钥使用至少 24 个字符的随机值。`env:变量名` 从进程环境解析，程序不会自动读取 `.env`。
3. 执行下面的命令，然后用[客户端示例](api.md#接入地址)连接。

```sh
./target/release/kurouter check --config config.local.json
./target/release/kurouter models --config config.local.json
./target/release/kurouter serve --config config.local.json
```

`--config` 不会把这份 JSON 写入保存的路由配置。`serve` 仍会打开本地数据目录。要与已有安装隔离，另加 `--data-dir PATH`。显式使用 `import --config FILE` 会保存加密配置并保留上一版，`restore` 可恢复上一版。环境引用会保留到启动时再解析。

## Linux 常驻服务

先停止占用同一端口的前台实例。以下示例把服务端安装在用户自己的 `~/.local/bin`，仅在首次安装时执行。若已有同名文件，先核对路径和版本。

```sh
install -Dm755 target/release/kurouter "$HOME/.local/bin/kurouter"
mkdir -p "$HOME/.config/systemd/user"
cat > "$HOME/.config/systemd/user/kurouter.service" <<'UNIT'
[Unit]
Description=Kurouter gateway and management
After=network.target
StartLimitIntervalSec=0

[Service]
Type=simple
ExecStart=%h/.local/bin/kurouter run
Restart=always
RestartSec=1
# 程序会定时自检并向 systemd 报告，两分钟没有报告就重启
WatchdogSec=120
UMask=0077

[Install]
WantedBy=default.target
UNIT
systemctl --user daemon-reload
systemctl --user enable --now kurouter.service
```

`WatchdogSec=120` 让 systemd 在服务卡住两分钟后重启它。进程被强制结束时，最后约 5 秒的调用记录可能丢失，配置和账号不受影响。

从同一系统用户的私密终端运行 `~/.local/bin/kurouter admin-key`。服务使用该用户的默认数据目录。WSL 需要已启用 systemd，发行版关闭后服务也会停止。

## 常见问题

| 现象 | 先检查 |
| --- | --- |
| 管理页能打开，推理连不上 | 查看总览是否显示重试中。管理端口和推理端口独立，修改 `--web-port` 不会移动推理端口。 |
| 管理密钥无法登录 | 确认终端和服务使用同一系统用户与数据目录。`key` 用于推理，`admin-key` 用于登录。 |
| `/v1/models` 为空 | 新安装没有预设模型。核对渠道、模型开关、客户端权限和所请求的协议。 |
| 上游返回 404 | 检查供应商 Base URL 是否缺少或重复了 `/v1`，以及渠道内的模型 ID。 |
| 桌面窗口无法独立启动 | 核对显示环境及数据目录。跟随 CPA 的账号需要先启动对应的跟随服务。 |
