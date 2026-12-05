//! 模拟真实 agy CLI 1.5.20 的 v1internal 请求。
//!
//! 原生 systemInstruction 与 15 个工具声明来自 2026-12-01 对本机 agy 的抓包，
//! 编译期嵌入 `resources/antigravity/`。不依赖 tauri。

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// 真实 agy 请求里固定的 project 标识（consumer 账号）。
pub const PROJECT: &str = "aicode-consumers";
/// agy 1.5.20 的 client changelist，出现在 User-Agent 的 `cl=` 里。
pub const CLIENT_CHANGELIST: &str = "1031873201";

const SYSTEM_PROMPT_TEMPLATE: &str =
    include_str!("../resources/antigravity/system-prompt-1.5.20.txt");
const NATIVE_TOOLS_JSON: &str =
    include_str!("../resources/antigravity/tools-1.5.20.json");

/// 与 OAuth 请求共用的 User-Agent；`antigravity::cli_user_agent()` 会动态探测本机 agy 版本。
pub fn user_agent() -> &'static str {
    crate::antigravity::cli_user_agent()
}

/// agy 原生工具声明（`[{functionDeclarations:[...]}]`）。
pub fn native_tools() -> &'static Value {
    static TOOLS: OnceLock<Value> = OnceLock::new();
    TOOLS.get_or_init(|| {
        serde_json::from_str(NATIVE_TOOLS_JSON).expect("内置 agy 工具声明必须是合法 JSON")
    })
}

fn native_declaration(name: &str) -> Option<Value> {
    native_tools().as_array()?.iter().find_map(|t| {
        t.get("functionDeclarations")?
            .as_array()?
            .iter()
            .find(|fd| fd.get("name").and_then(Value::as_str) == Some(name))
            .cloned()
    })
}

fn claude_to_agy_name(name: &str) -> Option<&'static str> {
    match name {
        "Read" => Some("read_file"),
        "Write" => Some("write_file"),
        "Edit" => Some("edit_file"),
        "Bash" => Some("run_command"),
        "WebSearch" | "web_search" => Some("search_web"),
        _ => None,
    }
}

fn is_hosted_web_search(t: &Value) -> bool {
    t.get("type")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "web_search" || s.starts_with("web_search_"))
}

/// 把 Claude Code 的 tools 换成 agy 原生声明；没有对应的工具原样追加。
pub fn tools_for_request(claude_tools: &[Value]) -> Option<Value> {
    let mut decls: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for t in claude_tools {
        let hosted = is_hosted_web_search(t);
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        if !hosted && name.is_empty() {
            continue;
        }
        let target = if hosted {
            "search_web"
        } else {
            claude_to_agy_name(name).unwrap_or(name)
        };
        if seen.iter().any(|s| s == target) {
            continue;
        }
        let decl = if hosted || claude_to_agy_name(name).is_some() {
            native_declaration(target).map(|d| {
                if target == "run_command" {
                    adapt_run_command_decl(d)
                } else {
                    d
                }
            })
        } else {
            let desc = t.get("description").and_then(Value::as_str);
            let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
            Some(crate::convert::build_gemini_function_declaration(
                name, desc, schema,
            ))
        };
        if let Some(decl) = decl {
            seen.push(target.to_string());
            decls.push(decl);
        }
    }
    if decls.is_empty() {
        None
    } else {
        Some(json!([{ "functionDeclarations": decls }]))
    }
}

/// 原生 run_command 声明写的是 `Shell: pwsh`，但它映射到 Claude Code 的 Bash 工具（Windows 上是 Git Bash），
/// 不改的话模型会生成 PowerShell 语法，在 bash 里执行失败。
fn adapt_run_command_decl(mut decl: Value) -> Value {
    if let Some(desc) = decl.get("description").and_then(Value::as_str) {
        let patched = desc.replace(
            "Shell: pwsh.",
            "Shell: bash (Git Bash). Write POSIX shell syntax, not PowerShell syntax.",
        );
        decl["description"] = json!(patched);
    }
    decl
}

fn string_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn number_field(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

/// Claude Code 工具调用 → agy 原生工具调用（历史多轮回传时用）。
pub fn claude_tool_to_agy(name: &str, input: &Value) -> Option<(String, Value)> {
    match name {
        "Read" => {
            let path = string_field(input, "file_path")?;
            let mut out = Map::new();
            out.insert("Path".into(), json!(path));
            // Claude Code 的 offset 是 1-based 行号，0 会被当作第 1 行。
            let offset = number_field(input, "offset");
            let limit = number_field(input, "limit").filter(|&l| l > 0);
            if offset.is_some() || limit.is_some() {
                let start = offset.unwrap_or(1).max(1);
                out.insert("StartLine".into(), json!(start));
                if let Some(lim) = limit {
                    out.insert("EndLine".into(), json!(start.saturating_add(lim - 1)));
                }
            }
            Some(("read_file".into(), Value::Object(out)))
        }
        "Write" => {
            Some((
                "write_file".into(),
                json!({
                    "Path": string_field(input, "file_path")?,
                    "Content": string_field(input, "content")?,
                    "Overwrite": true,
                }),
            ))
        }
        "Edit" => {
            Some((
                "edit_file".into(),
                json!({
                    "Path": string_field(input, "file_path")?,
                    "Target": string_field(input, "old_string")?,
                    "Replacement": string_field(input, "new_string")?,
                }),
            ))
        }
        "Bash" => {
            let background = input.get("run_in_background").and_then(Value::as_bool).unwrap_or(false);
            let wait = if background {
                500
            } else {
                number_field(input, "timeout").map(|t| t.clamp(500, 10_000)).unwrap_or(5_000)
            };
            Some((
                "run_command".into(),
                json!({
                    "CommandLine": string_field(input, "command")?,
                    "toolSummary": string_field(input, "description").unwrap_or_else(|| "Run command".into()),
                    "WaitMsBeforeAsync": wait,
                    "IsDaemon": background,
                }),
            ))
        }
        "WebSearch" | "web_search" => Some((
            "search_web".into(),
            json!({ "query": string_field(input, "query")? }),
        )),
        _ => None,
    }
}

/// agy 原生工具调用 → Claude Code 工具调用（响应返回给 Claude Code 时用）。
pub fn agy_tool_to_claude(name: &str, args: &Value) -> Option<(String, Value)> {
    match name {
        "read_file" => {
            let path = string_field(args, "Path")?;
            let mut out = Map::new();
            out.insert("file_path".into(), json!(path));
            // Claude Code 的 offset 是 1-based 行号。
            let start_opt = number_field(args, "StartLine");
            let end_opt = number_field(args, "EndLine").filter(|&e| e > 0);
            if start_opt.is_some() || end_opt.is_some() {
                let start = start_opt.unwrap_or(1).max(1);
                if start_opt.is_some() {
                    out.insert("offset".into(), json!(start));
                }
                if let Some(end) = end_opt
                    && end >= start
                {
                    out.insert("limit".into(), json!(end.saturating_sub(start).saturating_add(1)));
                }
            }
            Some(("Read".into(), Value::Object(out)))
        }
        "write_file" => {
            if args.get("Append").and_then(Value::as_bool) == Some(true) {
                // Claude Code 的 Write 只能整文件覆写，无法表达追加；拒绝映射以免静默丢数据。
                return None;
            }
            Some((
                "Write".into(),
                json!({
                    "file_path": string_field(args, "Path")?,
                    "content": string_field(args, "Content")?,
                }),
            ))
        }
        "edit_file" => Some((
            "Edit".into(),
            json!({
                "file_path": string_field(args, "Path")?,
                "old_string": string_field(args, "Target")?,
                "new_string": string_field(args, "Replacement")?,
                "replace_all": true,
            }),
        )),
        "run_command" => {
            let background = args.get("IsDaemon").and_then(Value::as_bool).unwrap_or(false);
            let mut out = Map::new();
            out.insert("command".into(), json!(string_field(args, "CommandLine")?));
            out.insert("run_in_background".into(), json!(background));
            // WaitMsBeforeAsync 是“转后台前的等待时间”，不是命令超时；不要映射成 Bash.timeout，
            // 否则 5~10 秒以上的命令会被提前杀掉。
            if let Some(summary) = string_field(args, "toolSummary")
                && !summary.is_empty()
            {
                out.insert("description".into(), json!(summary));
            }
            Some(("Bash".into(), Value::Object(out)))
        }
        "search_web" => Some((
            "WebSearch".into(),
            json!({ "query": string_field(args, "query")? }),
        )),
        _ => None,
    }
}

/// 原生提示词模板的填充上下文。
pub struct PromptCtx {
    pub app_data_dir: PathBuf,
    pub cwd: PathBuf,
    pub conversation_id: String,
    pub scratchpad: Option<String>,
    /// 用户通过 PromptPolicy::Custom / `# Memory` 等保留下来、需要追加到原生提示词后的文本。
    pub extra_system: Option<String>,
}

pub fn build_system_instruction(ctx: &PromptCtx) -> String {
    let app = ctx.app_data_dir.display().to_string();
    let cwd = ctx.cwd.display().to_string();
    let artifact_dir = ctx.app_data_dir.join("brain").join(&ctx.conversation_id);
    let artifact = artifact_dir.display().to_string();
    let user_information = format!(
        "<user_information>\n\
The USER's OS version is windows.\n\
Active Workspaces:\n\
- {cwd}\n\
Command Working Directory: {cwd}\n\
Files relating to the user's requests should be written in the locations listed above. Avoid writing project files to tmp, in the .gemini dir, or directly to the Desktop and similar folders unless explicitly asked.\n\
App Data Directory: {app}\n\
Conversation ID: {id}\n\
Artifact Directory Path: {artifact}\n\
</user_information>",
        id = ctx.conversation_id
    );
    let mut out = SYSTEM_PROMPT_TEMPLATE
        .replace("{{SKILLS}}", "")
        .replace("{{USER_INFORMATION}}", &user_information);
    out.push_str(
        "\n<tool_scope>\n\
Only the tools listed in this request's functionDeclarations are available. Do not call tools that are not declared here. Do not use the write_file Append parameter; it is not supported in this session.\n\
</tool_scope>\n",
    );
    if let Some(extra) = ctx.extra_system.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n<claude_code_instructions>\n");
        out.push_str(extra);
        out.push_str("\n</claude_code_instructions>\n");
    }
    if let Some(scratchpad) = ctx.scratchpad.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n<scratchpad>\n");
        out.push_str(scratchpad);
        out.push_str("\n</scratchpad>\n");
    }
    out
}

/// 仅当 `contents` 末尾是纯文本 user 消息（不含 `functionResponse`）时，将其包成 agy 的
/// `<USER_REQUEST>` + 当前时间元数据；不回扫历史 user 消息，避免工具循环反复改写旧消息时间戳击穿前缀缓存。
pub fn wrap_user_contents(inner: &mut Value) {
    let Some(contents) = inner.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    let Some(item) = contents.last_mut() else {
        return;
    };
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
        return;
    };
    if parts.iter().any(|p| p.get("functionResponse").is_some()) {
        return;
    }
    // Claude Code 常把 <system-reminder> 放在 parts[0]、用户输入放在后面，跳过 reminder 块。
    let Some(part) = parts.iter_mut().rev().find(|p| {
        p.get("text").and_then(Value::as_str).is_some_and(|t| {
            let t = t.trim_start();
            !t.is_empty() && !t.starts_with("<system-reminder>")
        })
    }) else {
        return;
    };
    let Some(text) = part.get("text").and_then(Value::as_str) else {
        return;
    };
    if text.trim_start().starts_with("<USER_REQUEST>") {
        return;
    }
    let now = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    part["text"] = json!(format!(
        "<USER_REQUEST>\n{text}\n</USER_REQUEST>\n\
<ADDITIONAL_METADATA>\nThe current local time is: {now}.\n</ADDITIONAL_METADATA>"
    ));
}

/// 同一会话稳定的 cascade / trajectory ID，以及递增的 step。
pub struct SessionIds {
    pub cascade_id: String,
    pub trajectory_id: String,
    pub step: u64,
}

pub struct SessionRegistry(Mutex<HashMap<String, SessionIds>>);

impl Default for SessionRegistry {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl SessionRegistry {
    /// 返回 `(cascade_id, trajectory_id, step)`；step 从 0 开始并递增。
    pub fn next(&self, session_key: &str) -> (String, String, u64) {
        let mut map = self.0.lock().unwrap();
        let ids = map.entry(session_key.to_string()).or_insert_with(|| SessionIds {
            cascade_id: uuid::Uuid::new_v4().to_string(),
            trajectory_id: uuid::Uuid::new_v4().to_string(),
            step: 0,
        });
        let step = ids.step;
        ids.step = ids.step.saturating_add(1);
        (ids.cascade_id.clone(), ids.trajectory_id.clone(), step)
    }
}

pub fn request_id(cascade_id: &str, trajectory_id: &str, step: u64) -> String {
    format!(
        "agent/{}/{}/{}/{}",
        cascade_id,
        chrono::Utc::now().timestamp_millis(),
        trajectory_id,
        step + 1
    )
}

/// 返回上游 `labels.model_enum` 的已知枚举值。
/// `MODEL_PLACEHOLDER_M400` 来自 agy 1.5.20 实测抓包，后续升级 agy 版本时需要重新核验。
pub fn model_enum_for(model: &str) -> Option<&'static str> {
    if model.to_ascii_lowercase().starts_with("claude-opus-5-5") {
        Some("MODEL_PLACEHOLDER_M400")
    } else {
        None
    }
}

pub fn labels(
    cascade_id: &str,
    trajectory_id: &str,
    step: u64,
    model: &str,
    model_enum: Option<&str>,
) -> Value {
    let lower = model.to_ascii_lowercase();
    let used_claude = lower.contains("claude");
    let mut map = Map::new();
    map.insert("cascade_id".into(), json!(cascade_id));
    map.insert("last_step_index".into(), json!(step.to_string()));
    if let Some(e) = model_enum {
        map.insert("model_enum".into(), json!(e));
    }
    map.insert(
        "request_id".into(),
        json!(format!("{trajectory_id}-{step}")),
    );
    map.insert("root_cascade_id".into(), json!(cascade_id));
    map.insert("trajectory_id".into(), json!(trajectory_id));
    map.insert(
        "trajectory_source".into(),
        json!("CORTEX_TRAJECTORY_SOURCE_CLI"),
    );
    map.insert("used_claude".into(), json!(used_claude.to_string()));
    map.insert(
        "used_claude_conservative".into(),
        json!(used_claude.to_string()),
    );
    map.insert(
        "used_non_gemini_model".into(),
        json!((!lower.contains("gemini")).to_string()),
    );
    Value::Object(map)
}

const MODERN_MAX_OUTPUT_TOKENS: u64 = 128_000;
const LEGACY_MAX_OUTPUT_TOKENS: u64 = 65_536;

/// 判断模型是否支持 Gemini 3+ / agy 1.5.20 的 `thinkingLevel` 与 128K `maxOutputTokens`。
/// - Gemini 3 及以上（如 `gemini-3.5-flash`、`gemini-4-neon-high`）支持；
/// - 带 agy 档位后缀（`-low` / `-medium` / `-high` / `-xhigh`）或 `claude-opus-5*` 的 Claude 模型支持；
/// - 旧模型（如 `gemini-2.5-pro` / `gemini-2.5-flash` 等）不支持 `thinkingLevel`，且输出上限为 65536。
pub fn supports_thinking_level_and_128k(model: &str) -> bool {
    let m = model.rsplit('/').next().unwrap_or(model).trim().to_ascii_lowercase();
    if crate::convert::requires_gemini_thought_signature(&m) {
        return true;
    }
    if m.starts_with("claude-") {
        return m.ends_with("-low")
            || m.ends_with("-medium")
            || m.ends_with("-high")
            || m.ends_with("-xhigh")
            || m.ends_with("-max")
            || m.starts_with("claude-opus-5");
    }
    false
}

/// 对齐 agy 1.5.24 `backend.effortToThinkingLevel` + `genaisdk.toGenaiThinkingLevel`：
/// `extra-low → MINIMAL`、`low → LOW`、`medium → MEDIUM`、`high → HIGH`、
/// `xhigh → XHIGH`、`max → MAX`。顺序不能变，`-extra-low` 必须先于 `-low` 判断。
pub fn thinking_level(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m.ends_with("-extra-low") {
        "MINIMAL"
    } else if m.ends_with("-xhigh") {
        "XHIGH"
    } else if m.ends_with("-max") {
        "MAX"
    } else if m.ends_with("-low") {
        "LOW"
    } else if m.ends_with("-medium") {
        "MEDIUM"
    } else {
        "HIGH"
    }
}

pub fn generation_config(model: &str, include_thoughts: bool, requested_max_tokens: Option<u64>) -> Value {
    let mut gc = Map::new();
    if supports_thinking_level_and_128k(model) {
        gc.insert("maxOutputTokens".into(), json!(MODERN_MAX_OUTPUT_TOKENS));
        if include_thoughts {
            gc.insert(
                "thinkingConfig".into(),
                json!({ "includeThoughts": true, "thinkingLevel": thinking_level(model) }),
            );
        }
    } else {
        if let Some(max_tok) = requested_max_tokens.filter(|&n| n > 0) {
            gc.insert("maxOutputTokens".into(), json!(max_tok.min(LEGACY_MAX_OUTPUT_TOKENS)));
        }
        if include_thoughts {
            gc.insert("thinkingConfig".into(), json!({ "includeThoughts": true }));
        }
    }
    Value::Object(gc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl_names(tools: &Value) -> Vec<String> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|t| t["functionDeclarations"].as_array().unwrap())
            .map(|fd| fd["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn native_tools_have_fifteen_declarations() {
        let names = decl_names(native_tools());
        assert_eq!(names.len(), 15, "{names:?}");
        for n in ["read_file", "run_command", "write_file", "edit_file", "search_web"] {
            assert!(names.contains(&n.to_string()), "缺少 {n}");
        }
    }

    #[test]
    fn run_command_declaration_targets_bash() {
        let tools = tools_for_request(&[json!({ "name": "Bash", "input_schema": { "type": "object" } })]).unwrap();
        let desc = tools[0]["functionDeclarations"][0]["description"].as_str().unwrap();
        assert!(!desc.contains("pwsh"), "{desc}");
        assert!(desc.contains("Shell: bash"), "{desc}");
    }

    #[test]
    fn user_agent_matches_agy_cli_format() {
        let ua = user_agent();
        assert!(ua.starts_with("antigravity/cli/"), "{ua}");
        assert!(ua.contains("(aidev_client; os_type=windows; arch=amd64; cl=1031873201; auth_method=consumer)"), "{ua}");
    }

    #[test]
    fn tools_replace_mapped_and_append_unmapped() {
        let claude = vec![
            json!({"name": "Read", "description": "", "input_schema": {"type": "object"}}),
            json!({"name": "Glob", "description": "", "input_schema": {"type": "object", "properties": {"pattern": {"type": "string"}}}}),
            json!({"name": "mcp__foo__bar", "description": "", "input_schema": {"type": "object"}}),
            json!({"type": "web_search_20250305", "name": "web_search"}),
        ];
        let tools = tools_for_request(&claude).unwrap();
        let names = decl_names(&tools);
        assert!(names.contains(&"read_file".to_string()));
        assert!(names.contains(&"search_web".to_string()));
        assert!(names.contains(&"Glob".to_string()));
        assert!(names.contains(&"mcp__foo__bar".to_string()));
        assert!(!names.contains(&"Read".to_string()));
        assert_eq!(names.iter().filter(|n| *n == "search_web").count(), 1);
    }

    #[test]
    fn read_and_write_roundtrip() {
        let (name, args) = claude_tool_to_agy(
            "Read",
            &json!({"file_path": "a.rs", "offset": 10, "limit": 5}),
        )
        .unwrap();
        assert_eq!(name, "read_file");
        assert_eq!(args, json!({"Path": "a.rs", "StartLine": 10, "EndLine": 14}));
        let (name, args) = agy_tool_to_claude("read_file", &args).unwrap();
        assert_eq!(name, "Read");
        assert_eq!(args, json!({"file_path": "a.rs", "offset": 10, "limit": 5}));

        // 整文件 / 图片读取不注入多余的 StartLine / offset
        let (name, args) = claude_tool_to_agy("Read", &json!({"file_path": "img.png"})).unwrap();
        assert_eq!(name, "read_file");
        assert_eq!(args, json!({"Path": "img.png"}));
        let (name, args) = agy_tool_to_claude("read_file", &args).unwrap();
        assert_eq!(name, "Read");
        assert_eq!(args, json!({"file_path": "img.png"}));

        let (name, args) = claude_tool_to_agy(
            "Write",
            &json!({"file_path": "b.rs", "content": "hi"}),
        )
        .unwrap();
        assert_eq!(name, "write_file");
        assert_eq!(args, json!({"Path": "b.rs", "Content": "hi", "Overwrite": true}));
        let (name, args) = agy_tool_to_claude("write_file", &args).unwrap();
        assert_eq!(name, "Write");
        assert_eq!(args, json!({"file_path": "b.rs", "content": "hi"}));
        assert!(
            agy_tool_to_claude("write_file", &json!({"Path": "b.rs", "Content": "x", "Append": true})).is_none(),
            "Append 不能静默映射成覆写"
        );
    }

    #[test]
    fn edit_and_bash_mapping() {
        let (name, args) = claude_tool_to_agy(
            "Edit",
            &json!({"file_path": "c.rs", "old_string": "a", "new_string": "b"}),
        )
        .unwrap();
        assert_eq!(name, "edit_file");
        assert_eq!(args, json!({"Path": "c.rs", "Target": "a", "Replacement": "b"}));
        let (name, args) = agy_tool_to_claude("edit_file", &args).unwrap();
        assert_eq!(name, "Edit");
        assert_eq!(args["replace_all"], true);

        let (name, args) = claude_tool_to_agy(
            "Bash",
            &json!({"command": "cargo test", "description": "Run tests", "timeout": 12000}),
        )
        .unwrap();
        assert_eq!(name, "run_command");
        assert_eq!(args["CommandLine"], "cargo test");
        assert_eq!(args["toolSummary"], "Run tests");
        assert_eq!(args["WaitMsBeforeAsync"], 10000);
        assert_eq!(args["IsDaemon"], false);
        let (name, args) = agy_tool_to_claude("run_command", &args).unwrap();
        assert_eq!(name, "Bash");
        assert_eq!(args["command"], "cargo test");
        assert!(args.get("timeout").is_none(), "WaitMsBeforeAsync 不是命令超时");
    }

    #[test]
    fn session_registry_stable_and_increments() {
        let registry = SessionRegistry::default();
        let (c1, t1, s1) = registry.next("session-a");
        let (c2, t2, s2) = registry.next("session-a");
        assert_eq!(c1, c2);
        assert_eq!(t1, t2);
        assert_eq!((s1, s2), (0, 1));
        let (c3, t3, _) = registry.next("session-b");
        assert_ne!(c1, c3);
        assert_ne!(t1, t3);
    }

    #[test]
    fn system_prompt_replaces_placeholders_and_adds_note() {
        let ctx = PromptCtx {
            app_data_dir: PathBuf::from(r"C:\data"),
            cwd: PathBuf::from(r"C:\work"),
            conversation_id: "conv-1".into(),
            scratchpad: Some(r"Scratchpad directory: C:\tmp".into()),
            extra_system: None,
        };
        let text = build_system_instruction(&ctx);
        assert!(!text.contains("{{"), "{text}");
        assert!(text.contains(r"C:\data"), "{text}");
        assert!(text.contains(r"C:\work"), "{text}");
        assert!(text.contains("conv-1"), "{text}");
        assert!(text.contains("<tool_scope>"), "{text}");
        assert!(text.contains(r"Scratchpad directory: C:\tmp"), "{text}");
        assert!(text.contains("<user_information>"), "{text}");
    }

    #[test]
    fn wrap_contents_only_wraps_last_text_turn() {
        let mut inner = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "first"}]},
                {"role": "model", "parts": [{"text": "reply"}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "read_file"}}]},
                {"role": "user", "parts": [{"text": "second"}]}
            ]
        });
        wrap_user_contents(&mut inner);
        let contents = inner["contents"].as_array().unwrap();
        assert_eq!(contents[0]["parts"][0]["text"], "first");
        let wrapped = contents[3]["parts"][0]["text"].as_str().unwrap();
        assert!(wrapped.starts_with("<USER_REQUEST>"), "{wrapped}");
        assert!(wrapped.contains("<ADDITIONAL_METADATA>"), "{wrapped}");
        assert!(contents[2]["parts"][0].get("functionResponse").is_some());

        // 末尾是 functionResponse 时，绝不回溯改写历史首条 user 消息（保护前缀缓存）
        let mut tool_loop = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "first"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "read_file", "args": {"Path": "a.rs"}}}]},
                {"role": "user", "parts": [{"functionResponse": {"name": "read_file", "response": {"content": "ok"}}}]}
            ]
        });
        wrap_user_contents(&mut tool_loop);
        assert_eq!(tool_loop["contents"][0]["parts"][0]["text"], "first");

        // 图文混排 + <system-reminder> 时，跳过 reminder 只包装实际用户文本
        let mut mixed = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"text": "<system-reminder>hint</system-reminder>"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
                        {"text": "describe image"}
                    ]
                }
            ]
        });
        wrap_user_contents(&mut mixed);
        assert_eq!(mixed["contents"][0]["parts"][0]["text"], "<system-reminder>hint</system-reminder>");
        assert!(mixed["contents"][0]["parts"][2]["text"].as_str().unwrap().starts_with("<USER_REQUEST>"));
    }

    #[test]
    fn generation_config_and_labels_shape() {
        let gc = generation_config("claude-opus-5-5-low", true, Some(4096));
        assert_eq!(gc["maxOutputTokens"], 128000);
        assert_eq!(gc["thinkingConfig"]["includeThoughts"], true);
        assert_eq!(gc["thinkingConfig"]["thinkingLevel"], "LOW");

        let gc_g4 = generation_config("gemini-4-neon-high", true, Some(4096));
        assert_eq!(gc_g4["maxOutputTokens"], 128000);
        assert_eq!(gc_g4["thinkingConfig"]["thinkingLevel"], "HIGH");

        // agy 1.5.24 的档位比 LOW/MEDIUM/HIGH 更细：
        // extra-low → MINIMAL、xhigh → XHIGH、max → MAX。
        assert_eq!(
            generation_config("gemini-3.5-flash-extra-low", true, Some(4096))["thinkingConfig"]["thinkingLevel"],
            "MINIMAL"
        );
        assert_eq!(
            generation_config("gemini-4-neon-xhigh", true, Some(4096))["thinkingConfig"]["thinkingLevel"],
            "XHIGH"
        );
        assert_eq!(
            generation_config("claude-opus-5-5-max", true, Some(4096))["thinkingConfig"]["thinkingLevel"],
            "MAX"
        );

        // Gemini 2.5 等旧模型不发 thinkingLevel，且 maxOutputTokens 按 65536 上限裁剪或沿用请求值
        let gc_legacy = generation_config("gemini-2.5-pro", true, Some(128));
        assert_eq!(gc_legacy["maxOutputTokens"], 128);
        assert_eq!(gc_legacy["thinkingConfig"]["includeThoughts"], true);
        assert!(gc_legacy["thinkingConfig"].get("thinkingLevel").is_none());

        let gc_legacy_cap = generation_config("gemini-2.5-flash", true, Some(128_000));
        assert_eq!(gc_legacy_cap["maxOutputTokens"], 65_536);
        assert!(gc_legacy_cap["thinkingConfig"].get("thinkingLevel").is_none());

        let gc_legacy_no_max = generation_config("gemini-2.5-pro", false, None);
        assert!(gc_legacy_no_max.get("maxOutputTokens").is_none());
        assert!(gc_legacy_no_max.get("thinkingConfig").is_none());

        let lbl = labels("c", "t", 2, "claude-opus-5-5-high", model_enum_for("claude-opus-5-5-high"));
        assert_eq!(lbl["cascade_id"], "c");
        assert_eq!(lbl["root_cascade_id"], "c");
        assert_eq!(lbl["trajectory_id"], "t");
        assert_eq!(lbl["request_id"], "t-2");
        assert_eq!(lbl["last_step_index"], "2");
        assert_eq!(lbl["model_enum"], "MODEL_PLACEHOLDER_M400");
        assert_eq!(lbl["used_claude"], "true");
        assert_eq!(lbl["used_non_gemini_model"], "true");
        assert!(lbl.get("model_enum").is_some());
        assert!(labels("c", "t", 0, "gemini-4-neon-high", model_enum_for("gemini-4-neon-high"))
            .get("model_enum")
            .is_none());
    }
}
