# 插件

插件把一个新渠道接进网关，用 Python 或 Rust 写。多数插件是反代：给一个已有的服务写上地址、请求头和登录，其余由 SDK 处理。自己生成回答的插件从[回显示例](#从回显示例开始)开始。

**插件拥有和网关一样的权限，只安装你信任的代码。** 字段、协议和限制的完整说明见[插件协议](plugin-protocol.md)。

## 写一个反代插件

需要 Python 3 和服务端程序 `kurouter`，不用装别的包。Windows、Linux 都直接运行 `plugin.py`，不用打包成程序。

```bash
kurouter plugin new proxy acme
```

生成的 `acme/plugin.py` 改成这样就能用：

```python
from kurouter_plugin import Proxy

class Service(Proxy):
    id = "acme"
    url = "https://api.acme.example/v1/chat/completions"
    models = ["acme-large", "acme-mini"]
    fields = {"access_token": "访问令牌"}

    def headers(self, account):
        return {"Authorization": "Bearer " + account["access_token"]}

if __name__ == "__main__":
    Service().run()
```

网关负责其余的事：客户端用 Chat、Claude 还是 Responses 接口都会转换好，流式原样转发，
401、429 这类状态会换账号重试或冷却，账号加密保存，网页上有添加账号的输入框。

需要验证真实账号时，在仓库与插件目录之外准备仅自己可读的 JSON 文件，结构为 `{"access_token":"…"}`。不要把真实值写进命令历史或插件压缩包。下面用 `$HOME/.config/kurouter-demo` 表示你准备的私有目录。

```bash
private="$HOME/.config/kurouter-demo"
kurouter plugin check acme/channel.json --account "$private/account.json" --call acme-mini --trace
```

会真的发两次 `ping`，一次普通、一次流式。写错了会用一行“提示”说明，例如
`Service.chunk() 应返回字典、字典列表或 None，实际返回 str（plugin.py 第 21 行）`。
还看不出原因就加 `--trace`，它显示上游拒绝时的原话和完整的报错位置。账号里的令牌会遮住，其他内容照原样，别贴到公开的地方。

写了登录、续期或按钮，也在这里试，不用先装到网页上：

```bash
kurouter plugin check acme/channel.json --login --site cn --account "$private/me.json"  # 登录后写入新文件
kurouter plugin check acme/channel.json --account "$private/me.json" --refresh         # 续期并写回新令牌
kurouter plugin check acme/channel.json --account "$private/me.json" --action checkin  # 按一次按钮
```

不写 `--refresh` 就不会续期，账号文件可以反复用。最后一行会列出还没检查过的功能。试通后把 `acme` 文件夹压缩成 ZIP，在网页「插件管理」导入，
或者整个放进渠道目录。打包时用 `plugin new` 生成的独立插件文件夹。仓库的 `plugins/sdk/examples` 包含指向 SDK 源码的符号链接，网页导入会拒绝带符号链接的 ZIP。

### 按需要再加

下面每个方法都是可选的。写了，网页上才会出现对应的按钮和内容。`http` 用来发请求，见[下一节](#发请求)。

| 想要 | 写什么 |
| --- | --- |
| 网页登录 | `login(http, site)` 返回登录地址和一个你自己要用的值，`finish(http, state, site)` 返回账号，没登录完返回 None |
| 自动续期 | `refresh(http, account)` 返回令牌接口的结果。结果里要有 `expires_in` 或 `expires_at`，网关才知道什么时候续 |
| 模型跟着账号走 | `list_models(http, account)` 返回模型名列表，网关会定期重新取 |
| 显示额度 | `status(http, account)` 返回 `[balance(剩余, 总数)]`，或用 `field(名称, 值, 单位)` 写别的 |
| 自己的按钮 | `actions = {"checkin": "签到"}`，再写 `act(http, account, action)`，返回值和 `status` 一样 |
| 国内版、国际版 | `sites = {"cn": "国内版", "intl": "国际版"}`，账号和用量分开，代码里看 `account["site"]` |
| 手动添加账号要填什么 | `fields = {"cookie": "Cookie", "email": ("邮箱", False)}`，写 False 的输入时可见 |
| 不需要账号 | `accounts = False` |
| 地址要拼 | `endpoint(account, model, stream)` 返回地址 |
| 请求要签名 | `sign(request, account)`，这时 `request.body` 是最后要发的字节，把签名写进 `request.headers` |
| 请求要改 | `body(payload, account)`，模型名已经填好 |
| 上游只有流式 | `stream_only = True`，普通请求由 SDK 拼好再返回，适用于 openai 和 openai-response |
| 上游说 Claude 等协议 | `format = "claude"`，可选 `openai`、`claude`、`openai-response`、`gemini` |
| 上游有自己的格式 | `chunk(event)` 把一条流事件换成标准格式，`reply(data)` 换普通回答 |
| 流是一行一个 JSON | `stream_format = "jsonl"`，每行交给 `chunk`。更特别的分法改写 `events(chunks)` |
| 上游用自己的方式报错 | 见下面的[认出错误](#认出错误) |
| 图标 | 在 `channel.json` 加 `"icon": "icon.svg"`，32 KiB 以内 |

### 认出错误

401、402、429、5xx 不用管，SDK 会换成网关认识的错误。400、404、413、422 还会把上游说的原因带给客户端。上游另有一套说法时，在这两处认：

- `inspect(response)` 看每一份不是流的回答，不管状态码是多少，包括 HTTP 200 里装着错误、要流却回了一份 JSON 的情况。
- `chunk(event)` 看流里的每一条。`stream_format = "jsonl"` 时，上游改回一份 JSON 错误也会当作一行交到这里。

```python
def inspect(self, response):
    if '"code":1005' in response.text:
        raise PluginError.quota(3600)          # 这个账号额度用完，一小时后再试

def chunk(self, event):
    if event.get("error") == "slow":
        raise PluginError.rate_limit(event["wait"])
    …
```

`PluginError.unauthorized()` 让网关续期或停用这个账号。回答已经开始后再出错，网关不会换账号重发，免得重复扣费。

流要有头有尾：最后一块带 `finish_reason`，或者上游发了 `[DONE]`。两样都没有就当作中途断开，不会把半截回答当成功。

账号就是一个字典，`login`、`refresh` 返回什么就存什么。注意三点：

- **认人**。续期和重新登录时要确认还是同一个人，依次看 `sub`、`uid`、`user_id`、`id`、`account_id`、`email`。
  续期拿回来的若是另一个人，SDK 会拒绝保存。都没有时用令牌本身，重新登录会被当成新账号，这时请改写 `identity(account)`。
- **有效期**。`expires_in` 会换算成 `expires_at` 保存，0 表示已经过期。账号里有非空的 `refresh_token` 才会自动续期。
- **要长期保留的东西**，比如设备编号，写到 `self.config["data_dir"]` 指的目录里。那个目录只属于这个插件。

登录或按钮失败时，`raise PluginError.tell("验证码已过期")` 会把这句话显示在网页上，不要放令牌。
其他错误网页上只有一句笼统的话，具体原因用 `plugin check` 看。
`fields` 只是网页上的输入框，值以同样的名字放进账号，代码里的名字要和它一致。

一个用到上面大部分功能的插件见 [plugins/sdk/verify/service.py](../plugins/sdk/verify/service.py)，共 60 多行。

### 发请求

```python
r = http.get(url, headers={"X-Key": "…"}, params={"page": 1})
r = http.post(url, json={"a": 1})          # 也可以 form={…} 或 data=字节
r.status, r.header("Retry-After"), r.text, r.json()
r.ok()                                      # 不是 2xx 就抛出对应的错误，否则返回 r 自己
```

请求由网关代发，走网关的代理设置，客户端断开时一起取消。不会跟随重定向。
自己用 `requests` 等库也可以，但这几点要自己处理，依赖也要自己打包。

## 从回显示例开始

以下命令在仓库根目录的 Linux 终端执行。**检查会执行程序，只检查和安装你信任的代码。**

```bash
cargo build --locked -p kurouter-server
server="$PWD/target/debug/kurouter"
"$server" plugin new python hello demo/hello
```

打开 `demo/hello/plugin.py`。生成的回显插件有三个函数。把 `models` 改成下面这样，保留 `Plugin("hello", ...)` 里的渠道标识。模型名与渠道标识可以不同。

```python
def models(ctx):
    return ["hello/chat"]
```

`execute` 返回一份完整的聊天响应。`stream` 逐个 yield 聊天增量。两者都能从 `ctx.payload["messages"]` 取消息，从 `ctx.model` 取本次使用的模型名。保存后执行

```bash
"$server" plugin check demo/hello/channel.json --call hello/chat
"$server" plugin install demo/hello/channel.json --channel-dir "$PWD/demo/channels"
"$server" plugin list --channel-dir "$PWD/demo/channels"
```

检查应逐项显示 PASS，最后两行都显示“回显 ping”。若启动失败，看“提示”那一行，还不清楚就加 `--trace`。已经管理这个目录的网关会自动重扫。

也可以不用 install。检查通过后把整个 `hello` 文件夹放进渠道目录，或压缩成 ZIP 在网页「插件管理」导入，效果相同，还能带上多个源文件。限制见[渠道目录](#安装升级和移除)。

要单独试用，选择两个空闲端口和一个全新的临时数据目录。首次设置端口用 `init`。运行后用该实例的本地网关密钥访问 `GET /v1/models` 和 `POST /v1/chat/completions`，在终端按 Ctrl+C 停止。

```bash
"$server" init --data-dir "$PWD/demo/data" --gateway-port 18317
"$server" run --data-dir "$PWD/demo/data" --web-port 18318 --channel-dir "$PWD/demo/channels"
```

传入 `--channel-dir` 会让服务端只发布这个目录启用的渠道。请勿直接把已有服务切到只含示例的目录。

### 用 Rust 写同一个插件

```bash
"$server" plugin new rust hello-rs demo/hello-rs
cargo build --manifest-path demo/hello-rs/Cargo.toml
"$server" plugin check demo/hello-rs/channel.json --call hello-rs
"$server" plugin install demo/hello-rs/channel.json --channel-dir "$PWD/demo/channels"
```

编辑 `demo/hello-rs/src/main.rs` 中的 `impl Plugin`，每次修改后重新构建。模板内带本地 SDK，只依赖 `serde_json` 和 `base64`，离线构建要求本机已缓存依赖。模板的清单指向默认 debug 输出目录。自定义构建目录时请同步修改 `path`。

## 安装、升级和移除

先用 `kurouter run --channel-dir /绝对路径/channels` 指定渠道目录。指定后**只发布这个目录里的渠道**，不能同时用 `--plugin`。

最省事的是一个插件一个文件夹，里面放 `channel.json` 和程序，`path` 写相对路径。

- **安装**：把文件夹放进渠道目录，几秒后自动加载。或者压缩成 ZIP，在网页「插件管理」导入。
- **升级**：换掉文件夹里的文件，或导入同名插件的新 ZIP。检查没通过就保持原样，旧版移到同级的 `removed` 目录。
- **移除**：删掉文件夹，或在「插件管理」移除。账号保留。
- **停用**：在「插件管理」关掉，随时可以恢复。

在源码仓库里开发时，把自己的插件放在根目录的 `plugins/`，一个插件一个文件夹，再用 `--channel-dir "$PWD/plugins"` 启动。除了 `plugins/sdk`，里面的内容都不会被 Git 提交。

ZIP 最大 64 MiB，解压后最大 256 MiB、2000 个文件，不能有符号链接。文件夹有问题时只影响它自己，原因显示在「插件管理」。

需要保留多个版本，或安装不带程序的渠道时，用命令：

```sh
kurouter plugin check 清单.json
kurouter plugin install 清单.json --channel-dir /绝对路径/channels
kurouter plugin list --channel-dir /绝对路径/channels
kurouter plugin remove 标识 --channel-dir /绝对路径/channels
```

插件有请求时才启动，空闲 60 秒后退出，可用 `idle_seconds` 改为 5 到 3600 秒。不要把定时任务或唯一的状态放在插件的后台线程里。渠道目录只允许管理员写入。

## 选哪一种

| 需求 | 清单和程序 | 由谁处理上游 |
| --- | --- | --- |
| 现成协议，只需接入供应商、绑定来源或映射模型 | `supplier` 或 `api`，省略 path | 宿主转发 |
| 只改变请求体 | `api`、`supplier` 可加 path，`chatgpt`、`antigravity` 必填 path | 程序实现 `adapt`，宿主管鉴权、HTTP 和响应 |
| 自己处理账号、模型、推理或流 | `process` 指向可执行文件，已有 CPA ABI 1 动态库用 `native` | 插件实现执行器，可调用宿主 HTTP |

前两种的完整示例见[清单示例](plugin-protocol.md#清单示例)。`process` 直接执行 path，不经 shell，不接收自定义命令行参数，不加载动态库。管理接口显示 `role=plugin`、`runtime=process`。已有 `--plugin` 参数仍用于原生库。
