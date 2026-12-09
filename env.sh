# source this file to enable the project-local toolchain (no root, nothing outside the project)
export DEVTERM_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
export RUSTUP_HOME="$DEVTERM_ROOT/toolchain/rustup"
export CARGO_HOME="$DEVTERM_ROOT/toolchain/cargo"
export PATH="$DEVTERM_ROOT/toolchain/zig:$CARGO_HOME/bin:$PATH"
# 项目级链接器(zig cc 全量翻译 + WebView2Loader 静态链接 -> 单文件 exe)。
# cargo-zigbuild 尊重此变量(add_env_if_missing), 不再注入它自己的 wrapper。
# cargo-zigbuild 会把它的 dlltool wrapper 目录加进 PATH, raw-dylib 依旧可用。
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="$DEVTERM_ROOT/toolchain/bin/devterm-cc"
# windres 包装器(tauri 资源编译需要, 见 AGENTS.md 硬坑清单)
export RC="$DEVTERM_ROOT/toolchain/bin/devterm-rc"
