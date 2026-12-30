# 参与开发

欢迎提交能复现的问题和范围明确的修改。请写清系统、启动方式、客户端协议、预期结果和实际结果。线路问题最好附一组虚构的模型名、优先级和出错顺序。涉及密钥、权限或隐私的问题先看[安全与隐私](SECURITY.md)。

## 代码在哪

| 要改什么 | 位置 |
| --- | --- |
| 推理入口、协议、线路、流式 | `crates/core/src` 的 `gateway.rs`、`protocol.rs`、`routing.rs`、`sse.rs`、`bridge/` |
| 账号、存储、用量、插件宿主 | `crates/core/src` 的 `oauth/`、`storage.rs`、`access.rs`、`plugins/` |
| 命令行、MCP | `apps/server/src` 的 `lib.rs`、`mcp.rs` |
| 管理页，网页和桌面共用 | `apps/server/src/web` 的 `views.rs`、`views/`、`style.css` |
| 桌面窗口的排版和绘制 | `apps/desktop/src/page` |
| 插件 SDK 和示例 | `plugins/sdk` |

用单独的 `--data-dir` 和空闲端口开发，不要和日常实例共用一份授权。没有上游账号时用[回显示例](install.md#本地回显示例)。

```sh
cargo test --workspace
```

SDK 的验证脚本见[插件协议](plugin-protocol.md#复现示例和验证)。

## 几条约定

- 能走原生协议就原样转发。转换不了的要明确报错，并写明字段。
- 流式回答一旦开始输出，不能换上游重发。
- 请求、响应、队列和缓存都要有上限。
- 用量只用上游报告的数字，缺了就是未知。
- 不把凭据、请求、回答或授权头写进日志、示例和问题报告。
- 新渠道通过清单和 SDK 描述自己，不要在通用页面里写某个插件的名字。
- 新增字体、图标等资源时附上来源和许可。
- 改了端口、配置字段、命令或操作步骤，同时更新文档。

提交时说明改了什么、实际跑过什么、还有什么没覆盖到。

## 改管理页和桌面

桌面窗口像浏览器一样登录本机服务，取同一份 HTML 和 `style.css`，自己排版、自己画，不带 WebView。所以**改页面只改 `apps/server/src/web`**，不要给桌面单独加东西。

| 要改什么 | `apps/desktop/src` 里的文件 |
| --- | --- |
| 启动参数、连接或启动服务 | `main.rs` |
| 登录、取页面、下载、选文件 | `page/window.rs` |
| 点击、输入、滚动、弹窗、表单 | `page/mod.rs` |
| 解析 HTML 和样式表 | `page/dom.rs`、`page/css.rs` |
| 每个元素的最终样式 | `page/style.rs` |
| 换行、表格、flex、grid | `page/flow.rs` |
| 背景、边框、文字、输入框 | `page/paint.rs`、`page/form.rs` |
| 图标和图表 | `page/svg.rs` |
| 标题栏颜色和程序图标 | `frame.rs` |
| Windows 后台运行和托盘图标 | `background.rs` |

页面用了新的 CSS 时运行 `cargo test -p kurouter-desktop`。`the_whole_style_sheet_is_understood` 会列出桌面还不认识的属性，在 `page/style.rs` 里补上。新的 SVG 写法看 `every_icon_renders`。

字体 `assets/ui-font.ttf` 和 `assets/ui-bold.otf` 是 Noto Sans CJK SC 的子集，字距表由 `assets/kern.py` 从完整字体生成，让文字宽度和浏览器一致。改程序图标时，`assets/app.svg` 和由它渲染的 `assets/app.ico` 要一起换。

## 发布新版本

1. 改根目录 `Cargo.toml` 的版本号，重写 `.github/release/notes.md`，合并到 `main`。
2. 推送同名标签，例如 `0.3.0` 对应 `v0.3`。GitHub 会编译 Windows 和 Linux 的安装包，生成一份**草稿**。
3. 下载草稿里的 `SHA256SUMS.txt`，核对后用发布私钥签名，把 `SHA256SUMS.txt.sig` 传进草稿，再发布。

```sh
openssl pkeyutl -sign -rawin -inkey release-key.pem -in SHA256SUMS.txt | base64 -w0 > SHA256SUMS.txt.sig
```

私钥不放在仓库和 GitHub 上。对应的公钥在 `apps/server/src/update.rs`，没有签名的版本装不上。想先试编译，在 Actions 页面手动运行 Release，不会生成草稿。
