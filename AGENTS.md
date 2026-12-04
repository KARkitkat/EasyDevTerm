# AGENTS.md — DevTerm agent 速查

DevTerm:面向路由器/嵌入式开发的多会话终端(Tauri 2 + Rust 后端,原生 JS 前端,xterm.js 渲染),支持串口/Telnet 多标签、TFTP、设备发现、自动登录、内置 MCP 服务器。Windows 便携运行。

改代码前先读 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)(架构、模块、数据流、设计取舍,维护必读)。本文件只管"怎么动手":命令、硬坑、落点。

## 构建

环境:Ubuntu 16.04、无 sudo,全部工具链在项目 `toolchain/` 内(git 忽略,`./toolchain/bootstrap.sh` 一次性安装)。

```bash
# 每次构建前,在仓库根目录:
source env.sh
export PATH="$PWD/toolchain/bin:$PATH" RC="$PWD/toolchain/bin/devterm-rc"

cd src-tauri
cargo zigbuild --profile fast --target x86_64-pc-windows-gnu   # 日常迭代,增量 ~20s
cargo zigbuild --release     --target x86_64-pc-windows-gnu    # 正式包,~90s、~8MB
```

产物(发布用 release;fast 版未 strip,仅日常验证):

```
src-tauri/target/x86_64-pc-windows-gnu/<profile>/easydevterm-app.exe
src-tauri/target/x86_64-pc-windows-gnu/<profile>/WebView2Loader.dll   # 构建脚本自动拷到 exe 旁
```

两文件放同一目录即可分发。

## 测试

```bash
cd tools/hosttest && cargo test --lib   # 纯逻辑单测 42 项,宿主跑(IAC/base64/ls/TFTP/MCP 等)
cd tools/ptytest  && cargo run          # pty 回环集成演示
```

## 硬坑清单(踩过的,勿再踩)

- **前端无构建步骤,但改动后必须重跑 cargo build**:`tauri.conf.json` 的 `frontendDist` 指向 `../src`,资源是编译期嵌入的
- **exe 名是 `easydevterm-app`**:target 目录里遗留的旧 `devterm-app.exe` 不会被删也不会再更新,推错它就是"改了没生效";验证新鲜度看 exe 的 mtime
- **WebView2Loader.dll 必须 x64 版**:arm64/x86 版会报 0xc000007b
- **windres 用项目内包装器**:`toolchain/bin/devterm-rc`(llvm-rc → zig rc),经 `RC` 环境变量注入;漏设则资源编译失败
- **宿主裸 `cargo check`/`cargo test` 不可行**:check 因 libdbus 失败,一律带 `--target x86_64-pc-windows-gnu` 交叉检查;windows-gnu 目标跑不了 cargo test(缺 dlltool),纯逻辑测试一律放 `tools/hosttest`
- **Windows 上 Tauri IPC 同步命令体在 WebView2 UI 线程执行,不能阻塞**:共享实现包在 `spawn_blocking` 里(参考 `telnet_open_impl` 的用法);`SessionManager` 因此是 `Arc` manage
- **`Channel<String>` 载荷是双层 JSON 字符串**(event JSON 被 blanket Serialize 再包一层引号):镜像/解析侧要剥两层,漏剥则事件内容读不出来
- **发送命令只走传输通道,不做本地 `term.write`**:设备回显会自然上屏,本地再写一遍会双显并顶乱提示符行
- **自动登录是提示符触发,不要改成连接后盲发**:串口打开拉 DTR+RTS 会复位多数开发板,盲发会打进 U-Boot 被吞
- **rsh 标记法 exec 的标记必须按行首锚定匹配**:telnetd 会回显整条命令,回显行内本身就含 `__DTS__`/`__DTE__` 字样
- **落盘文件名必须过 `tftp.rs` 的 `safe_filename`**:拒绝路径穿越/绝对路径/控制字符

## 约束与取舍(新代码遵守)

- **倾向零新依赖**:纯 Rust 网络栈、无 OpenSSL、无 node 工具链;Win32 API 直接用 windows-sys
- **纯逻辑与 IO 粘合分层**:参考 `mcp_core.rs`(纯逻辑,无 tauri 依赖,hosttest 以 `#[path]` 直含测真代码)/ `mcp.rs`(HTTP 与工具实现粘合)
- **传输无关的会话抽象**:GUI 与 MCP 共享 `serial_open_impl`/`telnet_open_impl` 与 `EventSink` trait;IO 循环对下游一无所知
- **便携约定**:`config.json`/`cmds.json` 存 exe 同目录;密码明文是开发工具的明确取舍
- **响应/输出为 AI 上下文利用率设计**:MCP 工具结果纯文本直出,元信息只在必要时以一行脚注出现

## 高频修改落点

| 想改什么 | 落点 |
|---|---|
| 新增 IPC 命令 | 对应模块 `#[tauri::command]` → `lib.rs` `generate_handler` → 前端 `invoke` |
| 新增面板/面板功能 | `src/panels.js` + `initPanels` 按钮绑定 + `index.html` 侧边栏 |
| MCP 工具增删/参数 | `src-tauri/src/mcp_core.rs`(`ToolBackend` + `tools_schema`)+ `mcp.rs` `ToolDispatch` + `panels.js mcpPrompt` 提示词 |
| 默认配置值 | `src-tauri/src/settings.rs` `Default for Settings` |
| TFTP/扫描/登录行为 | `tftp.rs` 常量区 / `discover.rs scan_subnet` / `autologin.js` 状态机 |

完整落点表见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §10。
