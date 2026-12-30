# 接入编程工具

用命令把 Claude Code 或 Codex 切到 Kurouter，随时可以还原。只有执行切换或还原时才会改工具的配置。

```sh
kurouter tool-list                                        # 找到的配置文件和备份
kurouter tool-switch --tool claude --model PUBLIC_MODEL
kurouter tool-switch --tool codex --model PUBLIC_MODEL
kurouter tool-restore --backup BACKUP_ID                  # 还原
```

`PUBLIC_MODEL` 是管理页里的模型名，要选支持工具调用的模型。切换或还原后重启编程工具。

- **Claude Code**：修改用户的 `settings.json`，默认连子任务的模型一起换。加 `--no-subtask-model` 保留原来的子任务模型。
- **Codex**：在用户的 `config.toml` 里增加 `model_providers.kurouter`，不动 `auth.json`。设置了默认 profile 时不能切换。
- 加 `--provider PROVIDER_ID` 可以让工具直接连某个供应商，不经过网关，这时 `--model` 填上游模型名。
- 其他设置原样保留。项目里的配置和环境变量仍可能盖过用户配置。
- 切换前自动加密备份。**切换后又手动改过文件时，还原会停下来**，避免盖掉你的修改。
- 配置不在默认位置时加 `--tools-home 绝对路径`，也认 `CLAUDE_CONFIG_DIR` 和 `CODEX_HOME`。

工具配置里会写入密钥，不要分享这些文件。

## 从 Windows 配置 WSL 里的工具

网关装在 Windows、编程工具在 WSL 时用。网关本来就在 Linux 里的，直接用上面的命令。

```powershell
.\kurouter.exe wsl-list
.\kurouter.exe tool-switch --wsl Ubuntu --tool claude --model PUBLIC_MODEL
.\kurouter.exe tool-restore --wsl Ubuntu --backup BACKUP_ID
.\kurouter.exe wsl-run --wsl Ubuntu        # 给正在运行的网关接上 WSL
.\kurouter.exe wsl-disable --wsl Ubuntu    # 以后不再自动连接
```

- WSL 里需要有 Linux 版服务端。可以把它命名为 `kurouter-linux` 放在 Windows 程序旁边，或者放进 WSL 的 PATH。
- 切换后，下次启动网关会自动连接这个发行版。网关已经在运行的，重启它或执行 `wsl-run`。
- WSL 里的地址是 `127.0.0.1:<Windows 网关端口 + 序号>`，第一个发行版的序号是 1。不需要改 WSL 的网络设置和防火墙。
- 端口被占用时会报错，不会抢占。
