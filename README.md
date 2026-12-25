# clade

Windows 专用的 [Claude Code](https://docs.anthropic.com/en/docs/claude-code) 多环境（profile）管理器，基于 **Tauri 2 + React 19 + Rust** 构建。

核心隔离方式：**每个环境对应一个独立的 `CLAUDE_CONFIG_DIR`**（`~/.clade/Agents/<name>`），避免反复改写全局 `~/.claude/settings.json`，支持多账号 / 多协议模型并行运行，并内置本地聚合网关与可视化管理界面。

## 功能特性

- **多类型模型卡（多环境共用）**
  - **第三方 API 卡**：支持 Anthropic、OpenAI Chat Completions、OpenAI Responses、Google Gemini Native 四种协议；支持按协议自动拉取模型清单或手填，按模型配置上下文窗口（默认 200K，≥ 1M 自动标记 `[1m]`）。
    - 在「基础与认证 → 客户端头」按卡选择保持现状（默认）、Claude Code、Codex CLI、Gemini CLI 或精简（移除客户端标识）。四种协议都可独立选择，拉取模型使用当前表单值，聚合会话重启后生效。仅调整 `User-Agent` 等标识，不改变协议、认证或直连行为。
  - **Claude 官方卡**：每个官方卡对应独立凭据目录（`~/.clade/Cards/<id>`），一次 `claude auth login --claudeai` 即可供多个环境共用，也支持不选卡直接沿用全局 `~/.claude` 登录。
  - **OpenAI 登录卡（Codex OAuth）**：支持浏览器 PKCE 登录与设备码登录、模型拉取与额度查询。在「模型」页点「从上游拉取」可查看 Fast 档位及上游标注的倍率（如 1.5×、2×）。点击清单中模型旁的 Fast 按钮，保存后重新启动会话即可启用，再次点击可关闭。默认不开启，所有使用该卡同一模型的配置共用此设置。Fast 可能消耗更多额度，实际速度由上游决定。实时监控的请求预览会分别显示 Fast 请求和上游返回的 `service_tier`。ChatGPT 登录时，单凭 `default` 无法判断是否提速。
  - **ChatGPT (SIWC) 登录卡**：遵循 OpenAI 官方 Sign in with ChatGPT（开源客户端）协议，动态注册独立 `client_id`（`127.0.0.1` loopback 回调 + RS256 JWKS `id_token` 验签），经公有 `https://api.openai.com/v1/models` 与 `https://api.openai.com/v1/responses` 使用 ChatGPT Plus/Pro 套餐额度，退出时调用官方撤销端点并支持一键跳转 ChatGPT 设置管理应用限额；只能用于聚合模式。
  - **Antigravity 登录卡（Cloud Code Assist）**：Google Antigravity 账号，支持浏览器 PKCE 登录、模型拉取、额度查询与退出撤销；流式长思考期间支持抢先开启 `thinking` 块与 SSE `ping` 保活。
  - **AI Studio 网页账户卡**：Google AI Studio 网页账号，通过本机油猴脚本（Tampermonkey / Violentmonkey）桥接真实浏览器会话与官网 WAA，零第三方可执行文件、无需导入 Cookie。支持多账号绑定、模型拉取与套餐识别，只能用于聚合模式。
  - **额度与过期提示**：官方账号与 OAuth 登录卡可在界面查看额度进度条与登录到期时间（到期前 7 天标红）；AI Studio 没有额度查询接口，用尽时由上游返回 429。
- **直连与本地聚合网关**
  - **直连模式**：绑定单张 Anthropic 协议第三方卡、官方卡或全局 `~/.claude` 登录。
  - **OpenAI 流式输出**：聚合网关将 Chat 兼容服务返回的 `reasoning_content` 或 `reasoning`、Responses 和 Codex 返回的推理摘要分别显示在思考块中。正文和工具参数按增量转发。收到上游响应头后，连续 8 秒没有可转发事件时发送一次 SSE 心跳。思考内容是否可见取决于客户端设置和上游支持。
  - **Gemini 流式输出**：Gemini Native 和 AI Studio 在普通对话中逐段转发正文，每静默 8 秒发送一次心跳。只有实际启用 `googleSearch` 时才等待搜索来源，以便先显示搜索结果再显示正文。客户端隐藏思考摘要时，网关仍保留后续工具调用所需的签名。
  - **聚合模式**：组合多张非官方卡（第三方 4 协议 / OpenAI OAuth / Antigravity OAuth / AI Studio），由 `clade.exe` 在本机随机端口启动临时 HTTP 网关（随会话退出自动关闭），实现跨卡分配 5 个模型位与 `/model` 实时切换；支持 OpenAI Responses / Codex OAuth 与 Gemini 协议的原生 Web Search 映射；Claude 进程只持有一次性随机 token，真实密钥与 OAuth 凭据均不出网关。
  - **完整响应后转发（失败自动重试）**：在模型卡的基础设置中按卡开启，默认关闭，保存后重启会话生效。聚合网关等待流式响应完整后才转发，不再逐字输出，等待期间发送 SSE `ping` 保活。短暂失败时最多尝试 3 次（含首次），重试可能额外计费。开始交付内容后不再重试，主动取消即停止。非流式请求仍返回完整 JSON，不影响直连模式。
  - **网关提示词改写**（聚合模式，优先级：`环境 > 模型卡 > 全局 > 卡类型默认`）：支持替换 auto 模式分类器提示词（附精简模板）、控制主对话顶层 `system`（保留 / 剥离 / 自定义，自动保留 scratchpad 并可选保留 `# Memory`）以及 `messages` 中的 `<system-reminder>` / `role: "system"` 块。
- **本地 Token 用量记录与统计分析**
  - **混合采集与去重**：聚合网关实时写入明细，同时支持增量扫描 `~/.claude/projects` 与各环境 `projects/` 下的 Claude Code 会话 JSONL 日志（补齐官方账号、第三方直连与历史记录）并自动去重；数据存放在 `~/.clade/usage.db`（SQLite WAL 模式，支持多会话并发写入）。
  - **多维统计与费用估算**：按今日 / 7 天 / 30 天 / 全部及环境、模型卡、模型、来源、分类器、失败状态与关键词筛选；提供总览指标、时间趋势图（Token 构成 / 缓存命中率 / 费用 / 请求数）、按模型/模型卡/环境/项目分组排行、请求明细分页、自定义模型单价管理与 CSV 导出。
  - **估算口径**：内置单价按每百万文本 Token 的美元价估算，默认取标准服务、短上下文和短时缓存写入价，DeepSeek 取高峰价。不区分长上下文、加速、分时折扣或订阅套餐。内置单价更新后，首次打开用量数据库会按新表重算历史估算费用，保留自定义单价；未公开或已下架的型号可能沿用旧估值。
- **配置继承、素材库与共享目录**
  - **设置继承与写回**：默认每次启动从 `~/.claude/settings.json` 剔除服务商键后叠上 `<profile>/clade-settings.json` 生成环境配置，并同步 `~/.claude.json` 界面偏好；可选「退出时将改动增量写回 `~/.claude`」，或切为全新模式独立维护。
  - **全局 `CLAUDE.md` 控制**：支持全局默认 + 单环境三态覆写，且始终自动排除原路径 `~/.claude/CLAUDE.md` 防止重复加载。
  - **统一素材库**（`_library/`）：管理 `skills`（junction 同步）、`plugins`（`--plugin-dir`）与 `mcp`（`--mcp-config`），支持全局默认 + 单环境追加/排除，以及从 `~/.claude` 一键导入。
  - **按需共享目录**：`projects`、`sessions`（实验性跨环境共享会话池）、`file-history`、`plugins`、`mods` 可通过 NTFS junction 与 `~/.claude` 互通，切换时自动备份旧目录，永不删除非空目录。
- **启动保护与日常体验**
  - 自动清除继承来的冲突环境变量（`ANTHROPIC_*`、OAuth token、Bedrock/Vertex 开关等），GUI 与终端均会提示。
  - 全局三态代理策略（跟随默认 / 走 / 不走）：通过 Windows WinHTTP 探测系统代理（支持静态代理 / PAC / WPAD），也支持指定自定义 `http(s)://` 代理地址，统一作用于会话、网关、拉取模型、OAuth 与额度查询。
  - 第三方环境自动补齐 scratchpad 目录与读写权限；启动前检测父目录 `CLAUDE.md` 并支持按环境永久排除。
  - 全部 API Key 与 OAuth 凭据保存在 Windows 凭据管理器（服务名 `clade`），不落明文文件；OAuth 刷新带跨进程文件锁防并发失效。
  - 桌面端提供启动台（最近目录一键直达）、环境、模型卡、用量记录与全局设置管理，支持明暗主题切换与 `Ctrl+K` 全局搜索。

## 运行环境要求

- **操作系统**：Windows 10 / 11
- **Claude Code CLI**：建议使用 **`2.1.330` 至 `2.1.348`**，可运行 `claude --version` 查看当前版本。需能在 `PATH` 中调用 `claude`（未安装时界面会引导通过官方脚本或 `winget` 一键安装）。
  - 已在 Windows 上使用本地模拟上游对照测试 `2.1.330` 和 `2.1.348`，覆盖第三方直连、聚合网关、模型选择、工具调用、auto 模式分类器和会话恢复。中间版本未逐一测试。
  - 使用聚合网关时建议跳过 `2.1.347`，直接选用 `2.1.348`。该版本[修复了部分网关请求失败和重复重试问题](https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md#21348)。
- **PowerShell 7 (`pwsh`)**：GUI 启动会话仅支持 PowerShell 7（未安装时会在界面引导通过 `winget` 安装或前往下载）

## 安装与命令行用法

可从 Releases 下载安装版（NSIS / MSI）或便携版 zip。`clade-gui.exe`（GUI）与 `clade.exe`（控制台启动器）**必须位于同一目录**（安装包会自动处理，便携版解压后保持同目录即可）。

在 GUI 的「设置 → 环境工具」里点击「添加到 PATH」，新开终端后即可直接使用：

```powershell
clade                            # 打开 GUI
clade <profile> [claude 参数...]  # 在当前工作目录启动指定环境
```

## 数据目录结构

```text
~/.clade/
├─ clade.json                 全局设置、模型卡、环境清单（第二版格式）
├─ usage.db                   本地 Token 用量数据库（SQLite WAL 模式）
├─ Cards/<卡 id>/             官方卡的登录凭据目录
├─ _library/
│  ├─ skills/<name>/          通过 junction 同步到各环境的 skills/
│  ├─ plugins/<name>/         启动时通过 --plugin-dir 加载
│  └─ mcp/<name>.json         单个 MCP server 配置，如 {"command":"npx","args":[...]}
└─ Agents/
   └─ <profile>/              独立的 CLAUDE_CONFIG_DIR
      ├─ clade-settings.json  继承模式下叠在全局设置上的手写覆盖项（可选）
      ├─ clade-recent.json    最近使用过的工作目录（最多 8 条）
      ├─ clade-gateway.log    聚合模式网关日志（多会话并行时依次写 -2、-3……）
      └─ _projects/ 等        切为共享前原非空目录的自动备份（切回隔离时恢复）
```

密钥与 OAuth 凭据全部存于 Windows 凭据管理器（服务名 `clade`）：

- 第三方 API Key：`card:<卡 id>`
- OpenAI / ChatGPT (SIWC) / Antigravity OAuth 凭据与 AI Studio 账号绑定：`oauth:<卡 id>`（超长自动分片为 `oauth:<卡 id>:<idx>`），SIWC 本机 Host ID：`siwc:host_id`，AI Studio 油猴桥接令牌：`aistudio:bridge_token`

## 注意事项与免责声明

- 本项目部分能力依赖 Claude Code 的**未公开内部环境变量或本地缓存结构**（例如 `CLAUDE_SECURESTORAGE_CONFIG_DIR`、`CLAUDE_CODE_REMOTE_MEMORY_DIR`、`.claude.json` 中的 `cachedUsageUtilization`、`sessions/` 跨会话池等），随 Claude Code 升级可能发生变更或失效。上述兼容性测试未覆盖真实账号登录、额度查询和跨环境共享会话池。
- OpenAI 登录卡与 Antigravity 登录卡通过对应客户端的公开 OAuth 流程与接口工作，请遵守各服务商的使用条款，自行承担使用风险。
- 安装包未做代码签名，Windows SmartScreen 首次运行可能弹窗提醒；也可参考 [DEVELOPMENT.md](DEVELOPMENT.md) 从源码自行构建。
