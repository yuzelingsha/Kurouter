这一版主要解决内存、Windows 后台运行和更新。

## 下载

| 系统 | 文件 | 打开方式 |
| --- | --- | --- |
| Windows x64 | `Kurouter-v0.2-windows-x64.zip` | 解压后双击 `kurouter-desktop.exe` |
| Linux x64 | `Kurouter-v0.2-linux-x64.tar.gz` | 解压后运行 `./kurouter run`，或 `./kurouter-desktop` |

**从 v0.1 升级**：先关掉 Kurouter，再把新包里的文件覆盖到原来的文件夹。账号、密钥和设置都会保留。以后可以直接在软件里更新。

Linux 版需要 glibc 2.39 以上，例如 Ubuntu 24.04。程序没有代码签名，Windows 第一次运行可能会提示。

## 新增

- **Windows 后台运行**：关掉窗口后网关继续工作，任务栏右下角有图标，右键可以设「开机启动」或「退出」。
- **软件内更新**：在网关状态菜单点「检查更新」，有新版时点一下就能覆盖安装并重启。平时不会自动检查。新版启动不了时会自动换回旧版。
- **Docker**：可以用 `docker compose up -d --build` 运行。

## 改进

- 本地估算 Token 时，Windows 上的网关内存从约 36 MB 降到约 4 MB，结果不变。
- Windows 版不再需要另外安装 VC++ 运行库。

## 已知问题

- 内置的 SQLite 有一个已公开的漏洞（CVE-2026-119375），只有能改写你数据目录的人才能利用，后续版本升级。
- 没有逐一验证各编程工具的兼容性。
