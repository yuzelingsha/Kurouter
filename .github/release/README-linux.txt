Kurouter @VERSION@ · Linux x64

需要 glibc 2.39 以上，例如 Ubuntu 24.04。桌面窗口还需要 X11 或 Wayland，
X11 下可能要安装 libxkbcommon-x11-0 和 libxcb-xkb1。

启动
  1. ./kurouter run
  2. 另开终端运行 ./kurouter admin-key，得到管理密钥
  3. 打开 http://127.0.0.1:8318/manage/login 登录
  桌面窗口：./kurouter-desktop

接入地址
  OpenAI 兼容客户端填 http://127.0.0.1:8317/v1
  Claude 客户端填     http://127.0.0.1:8317
  密钥在管理页「API Key」里创建

其他文件
  kurouter-adapter  渠道适配程序，平时用不到
  README.md、docs   完整说明，开机自启见 docs/install.md
  licenses          许可和第三方声明
