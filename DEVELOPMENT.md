# 开发指南

本文档记录 `clade` 的本地开发、构建与测试方式。项目功能介绍与日常用法见 [README.md](README.md)。

## 开发环境要求

- **操作系统**：Windows 10 / 11
- **Rust 工具链**：[rustup](https://rustup.rs/)（2024 edition）
- **Go 工具链**：[Go](https://go.dev/) 1.27（用于构建 `sidecar/agy-proxy`）
- **包管理与前端构建**：[Bun](https://bun.sh/)
- **PowerShell 7 (`pwsh`)**：用于运行开发脚本与拉起会话终端
- **Claude Code CLI**：已安装 `claude` 并可在 `PATH` 中调用

## 构建与运行

```powershell
# 安装前端依赖
bun install

# 开发运行（标准 Tauri dev 模式，自动构建 sidecar，支持前端 HMR 与 Rust 热重载）
bun run tauri dev

# 仅前端类型检查与打包
bun run build

# 仅构建 Go sidecar（产出 src-tauri/resources/agy-proxy.exe）
bun run build:sidecar

# 本地快速打 NSIS 安装包（仅产出 NSIS，附带 clade.exe 与 agy-proxy.exe）
bun run build:nsis

# 完整 Release 安装包构建（单次 Cargo --bins 同步构建 clade-gui.exe 与 clade.exe，产出 NSIS + MSI）
bun run build:release

# 仅构建 release 可执行文件（不打安装包，产出 target/release/clade-gui.exe、clade.exe 与 resources/agy-proxy.exe）
bun run tauri build --no-bundle
```

> 请使用 `bun run build:nsis` 或 `bun run build:release` 打安装包，不要直接执行 `bun run tauri build`：附带 `clade.exe` 与 `agy-proxy.exe` 的 `bundle.resources` 定义在 `src-tauri/tauri.bundle.conf.json` 中，直接运行默认配置会导致安装包缺少这两个文件。
>
> `clade-gui.exe`（GUI，Windows 子系统）与 `clade.exe`（控制台启动器）**必须位于同一目录**（使用 Antigravity 转发时同目录或 `resources/` 下还需 `agy-proxy.exe`）。通过 `bun run build:release` 产出的安装包会自动处理；直接分发或使用便携版时请保持同目录存放。

## 测试

```powershell
cd src-tauri

# 后端单元测试（协议转换、OAuth、Antigravity 等，不碰本机数据）
cargo test --lib

# 聚合网关集成测试（本机假上游，不碰真实数据）
cargo test --test gateway

# 端到端 smoke 测试（会读写真实 ~/.clade 与凭据管理器，仅使用 zz- 前缀并自动还原/清理；
# 其中 usage_global 用例要求 ~/.claude 已登录官方订阅账号）
cargo test --test smoke -- --include-ignored --test-threads=1
```
