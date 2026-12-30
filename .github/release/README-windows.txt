Kurouter @VERSION@ · Windows x64

打开桌面窗口
  解压整个文件夹，双击 kurouter-desktop.exe。
  没有服务在运行时会自动启动一个，留在后台。关窗后网关继续工作。
  任务栏右下角有图标，点它重新打开窗口，右键可以设开机启动或退出。

用浏览器管理
  1. 在这个文件夹里打开 PowerShell，运行 .\kurouter.exe run
  2. 再开一个 PowerShell，运行 .\kurouter.exe admin-key，得到管理密钥
  3. 打开 http://127.0.0.1:8318/manage/login 登录

接入地址
  OpenAI 兼容客户端填 http://127.0.0.1:8317/v1
  Claude 客户端填     http://127.0.0.1:8317
  密钥在管理页「API Key」里创建

其他文件
  kurouter-linux        给 WSL 里的编程工具用，放在 kurouter.exe 旁边别动，要求 glibc 2.39 以上
  kurouter-adapter.exe  渠道适配程序，平时用不到
  README.md、docs       完整说明
  licenses              许可和第三方声明

程序没有代码签名，Windows 第一次运行可能会提示，请确认下载来源后再放行。
