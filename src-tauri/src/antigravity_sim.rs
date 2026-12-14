//! 模拟真实 agy CLI 1.5.27 的 v1internal 请求。
//!
//! 原生 systemInstruction 与 15 个工具声明来自对本机 agy 1.5.27 的抓包，
//! 编译期嵌入 `resources/antigravity/`。不依赖 tauri。

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 真实 agy 请求里固定的 project 标识（consumer 账号）。
pub const PROJECT: &str = "aicode-consumers";
/// agy 1.5.27 的 client changelist，出现在 User-Agent 的 `cl=` 里。
pub const CLIENT_CHANGELIST: &str = "1039158183";

const SYSTEM_PROMPT_TEMPLATE: &str =
    include_str!("../resources/antigravity/system-prompt-1.5.27.txt");
const NATIVE_TOOLS_JSON: &str =
    include_str!("../resources/antigravity/tools-1.5.27.json");
const COMPACT_PROMPT_TEMPLATE: &str =
    include_str!("../resources/antigravity/compact-prompt.txt");

/// Claude Code `/compact` fallback 路径的固定 system 提示词标记。
pub const COMPACT_SYSTEM_MARKER: &str =
    "You are a helpful AI assistant tasked with summarizing conversations.";
const COMPACT_USER_PREFIX: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.";
const COMPACT_TASK_MARKER: &str = "Your task is to create a detailed summary of";
const COMPACT_REMINDER_MARKER: &str = "REMINDER: Do NOT call any tools.";
const COMPACT_CONTINUATION_HEADER: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.";
const COMPACT_TRANSCRIPT_PREFIX: &str = "If you need specific details from before compaction";
const COMPACT_RESUME_START: &str = "Continue the conversation from where it left off";
const COMPACT_RESUME_END: &str = "Pick up the last task as if the break never happened.";
const COMPACT_TRANSCRIPT_NOTE: &str = " (the full transcript mentioned above still has it)";
const POWERED_BY_CLAUDE_PREFIX: &str = "You are powered by the model cl-claude-";

/// 与 v1internal 请求共用的 User-Agent；`antigravity::cli_user_agent()` 会动态探测本机 agy 版本。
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

/// 兼容 Protobuf Struct 反序列化出的浮点整数（如 `100.0`），避免静默丢失行号与超时。
fn number_field(v: &Value, key: &str) -> Option<u64> {
    let val = v.get(key)?;
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= u64::MAX as f64
    {
        return Some(f as u64);
    }
    None
}

/// Claude Code 工具调用 → agy 原生工具调用（历史多轮回传时用）。
/// 命中已知 Claude 工具名时始终映射为 agy 工具名（缺失字段以空串兜底），避免历史残缺调用泄漏原生 Claude 工具名。
pub fn claude_tool_to_agy(name: &str, input: &Value) -> Option<(String, Value)> {
    match name {
        "Read" => {
            let path = string_field(input, "file_path").unwrap_or_default();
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
        "Write" => Some((
            "write_file".into(),
            json!({
                "Path": string_field(input, "file_path").unwrap_or_default(),
                "Content": string_field(input, "content").unwrap_or_default(),
                "Overwrite": true,
            }),
        )),
        "Edit" => Some((
            "edit_file".into(),
            json!({
                "Path": string_field(input, "file_path").unwrap_or_default(),
                "Target": string_field(input, "old_string").unwrap_or_default(),
                "Replacement": string_field(input, "new_string").unwrap_or_default(),
            }),
        )),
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
                    "CommandLine": string_field(input, "command").unwrap_or_default(),
                    "toolSummary": string_field(input, "description").unwrap_or_else(|| "Run command".into()),
                    "WaitMsBeforeAsync": wait,
                    "IsDaemon": background,
                }),
            ))
        }
        "WebSearch" | "web_search" => Some((
            "search_web".into(),
            json!({ "query": string_field(input, "query").unwrap_or_default() }),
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
                    "content": string_field(args, "Content").unwrap_or_default(),
                }),
            ))
        }
        "edit_file" => {
            let path = string_field(args, "Path")?;
            let (target, replacement) = if let Some(target) = string_field(args, "Target") {
                (target, string_field(args, "Replacement").unwrap_or_default())
            } else if let Some(edits) = args.get("Edits").and_then(Value::as_array) {
                // agy 1.5.27 新增 Edits 批量数组；Claude Code Edit 仅支持单次替换，
                // 仅当只有 1 项时无损映射，多项时拒绝映射避免静默丢弃后续修改。
                if edits.len() != 1 {
                    return None;
                }
                let item = &edits[0];
                (
                    string_field(item, "Target")?,
                    string_field(item, "Replacement").unwrap_or_default(),
                )
            } else {
                return None;
            };
            Some((
                "Edit".into(),
                json!({
                    "file_path": path,
                    "old_string": target,
                    // 模型删除代码时可能省略 Replacement 或传 null，默认空串避免泄漏 edit_file 工具名
                    "new_string": replacement,
                    "replace_all": true,
                }),
            ))
        }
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
Only the tools listed in this request's functionDeclarations are available. Do not call tools that are not declared here. Do not use the write_file Append parameter; it is not supported in this session. Do not use the edit_file Edits parameter; make one Target/Replacement edit per call instead.\n\
</tool_scope>\n",
    );
    if let Some(extra) = ctx.extra_system.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n<additional_instructions>\n");
        out.push_str(extra);
        out.push_str("\n</additional_instructions>\n");
    }
    if let Some(scratchpad) = ctx.scratchpad.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n<scratchpad>\n");
        out.push_str(scratchpad);
        out.push_str("\n</scratchpad>\n");
    }
    out
}

/// 将上游模型 ID 转成 agy `<USER_SETTINGS_CHANGE>` 使用的人类可读展示名。
/// 例如：`gemini-4-hydrogen-low` → `Gemini 4 Hydrogen (Low)`、`claude-opus-5-5-high` → `Claude Opus 5.5 (High)`。
pub fn model_display_name(model: &str) -> String {
    let m = normalize_model_name(model);
    let (base, effort) = if let Some(b) = m.strip_suffix("-extra-low") {
        (b, Some("Extra Low"))
    } else if let Some(b) = m.strip_suffix("-minimal") {
        (b, Some("Minimal"))
    } else if let Some(b) = m.strip_suffix("-xhigh") {
        (b, Some("XHigh"))
    } else if let Some(b) = m.strip_suffix("-medium") {
        (b, Some("Medium"))
    } else if let Some(b) = m.strip_suffix("-high") {
        (b, Some("High"))
    } else if let Some(b) = m.strip_suffix("-low") {
        (b, Some("Low"))
    } else if let Some(b) = m.strip_suffix("-max") {
        (b, Some("Max"))
    } else if let Some(b) = m.strip_suffix("-disabled") {
        (b, None)
    } else {
        (m.as_str(), None)
    };
    let base = base.strip_suffix("-tiered").unwrap_or(base);
    let tokens: Vec<&str> = base.split('-').filter(|t| !t.is_empty()).collect();
    let mut parts: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.len() == 1
            && tok.as_bytes()[0].is_ascii_digit()
            && i + 1 < tokens.len()
            && tokens[i + 1].len() == 1
            && tokens[i + 1].as_bytes()[0].is_ascii_digit()
        {
            parts.push(format!("{}.{}", tok, tokens[i + 1]));
            i += 2;
            continue;
        }
        let mut chars = tok.chars();
        if let Some(first) = chars.next() {
            let mut word = String::with_capacity(tok.len());
            word.push(first.to_ascii_uppercase());
            word.push_str(chars.as_str());
            parts.push(word);
        }
        i += 1;
    }
    let name = if parts.is_empty() {
        model.trim().to_string()
    } else {
        parts.join(" ")
    };
    match effort {
        Some(e) => format!("{name} ({e})"),
        None => name,
    }
}

/// 仅当 `contents` 末尾是纯文本 user 消息（不含 `functionResponse`）时，将其包成 agy 的
/// `<USER_REQUEST>` + 当前时间元数据；不回扫历史 user 消息，避免工具循环反复改写旧消息时间戳击穿前缀缓存。
pub fn wrap_user_contents(inner: &mut Value) {
    wrap_user_contents_with_model_change(inner, None);
}

/// 同 [`wrap_user_contents`]；若提供 `model_change`（`(上次模型, 本次模型)`），在首轮或切模型时
/// 追加 agy 1.5.27 的 `<USER_SETTINGS_CHANGE>` 段。返回是否实际包装了末尾用户文本。
pub fn wrap_user_contents_with_model_change(
    inner: &mut Value,
    model_change: Option<(Option<&str>, &str)>,
) -> bool {
    let Some(contents) = inner.get_mut("contents").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(item) = contents.last_mut() else {
        return false;
    };
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(parts) = item.get_mut("parts").and_then(Value::as_array_mut) else {
        return false;
    };
    if parts.iter().any(|p| p.get("functionResponse").is_some()) {
        return false;
    }
    // Claude Code 常把 <system-reminder>（含带 id 属性的变体）放在 parts[0]、用户输入放在后面，跳过 reminder 与摘要块。
    let Some(part) = parts.iter_mut().rev().find(|p| {
        p.get("text").and_then(Value::as_str).is_some_and(|t| {
            let t = t.trim_start();
            !t.is_empty()
                && !t.starts_with("<system-reminder>")
                && !t.starts_with("<system-reminder ")
                && !t.starts_with("<CONTEXT_SUMMARY>")
        })
    }) else {
        return false;
    };
    let Some(text) = part.get("text").and_then(Value::as_str) else {
        return false;
    };
    if text.trim_start().starts_with("<USER_REQUEST>") {
        return false;
    }
    let now = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let mut wrapped = format!(
        "<USER_REQUEST>\n{text}\n</USER_REQUEST>\n\
<ADDITIONAL_METADATA>\nThe current local time is: {now}.\n</ADDITIONAL_METADATA>"
    );
    if let Some((prev_model, curr_model)) = model_change {
        let from_name = prev_model
            .map(model_display_name)
            .unwrap_or_else(|| "None".to_string());
        let to_name = model_display_name(curr_model);
        wrapped.push_str(&format!(
            "\n<USER_SETTINGS_CHANGE>\n\
The user changed setting `Model Selection` from {from_name} to {to_name}. No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n\
</USER_SETTINGS_CHANGE>"
        ));
    }
    part["text"] = json!(wrapped);
    true
}

/// 在字符串中查找下一处闭合的 `<tag>` / `<tag ...>` 到 `</tag>` / `</tag ...>` 的字节区间。
/// 未闭合的标签（例如代码中讨论的字面量）不截断后续正文，直接跳过。
fn find_xml_tag_span_prefixed(text: &str, open_prefix: &str, close_prefix: &str) -> Option<(usize, usize)> {
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(open_prefix) {
        let start = search_from + rel;
        let after_name = start + open_prefix.len();
        let next_byte = text.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
            search_from = after_name;
            continue;
        }
        let open_end_rel = text[after_name..].find('>')?;
        let body_start = after_name + open_end_rel + 1;
        let mut close_search = body_start;
        while let Some(crel) = text[close_search..].find(close_prefix) {
            let cstart = close_search + crel;
            let cafter = cstart + close_prefix.len();
            let cnext = text.as_bytes().get(cafter).copied();
            if matches!(cnext, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r'))
                && let Some(cend_rel) = text[cafter..].find('>')
            {
                return Some((start, cafter + cend_rel + 1));
            }
            close_search = cafter;
        }
        // 未找到合法闭合标签，跳过此未闭合打开标签继续向后查找，避免截断用户正文。
        search_from = body_start;
    }
    None
}

/// 移除所有 `<system-reminder>` / `<system-reminder id="...">` 块（兼容带 id 的闭合标签）；若无标签返回 None。
pub fn strip_all_system_reminder_tags(text: &str) -> Option<String> {
    if !text.contains("<system-reminder") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some((start, end)) =
        find_xml_tag_span_prefixed(rest, "<system-reminder", "</system-reminder")
    {
        changed = true;
        out.push_str(&rest[..start]);
        rest = &rest[end..];
    }
    if !changed {
        return None;
    }
    out.push_str(rest);
    Some(out.trim().to_string())
}

fn strip_xml_tag_blocks_prefixed(text: &str, open_prefix: &str, close_prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, end)) = find_xml_tag_span_prefixed(rest, open_prefix, close_prefix) {
        out.push_str(&rest[..start]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn strip_matching_system_reminders(text: &str, pred: impl Fn(&str) -> bool) -> Option<String> {
    if !text.contains("<system-reminder") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some((start, end)) =
        find_xml_tag_span_prefixed(rest, "<system-reminder", "</system-reminder")
    {
        out.push_str(&rest[..start]);
        let block = &rest[start..end];
        if pred(block) {
            changed = true;
        } else {
            out.push_str(block);
        }
        rest = &rest[end..];
    }
    if !changed {
        return None;
    }
    out.push_str(rest);
    Some(out)
}

fn is_compact_user_text(text: &str) -> bool {
    let has_prefix = text.trim_start().starts_with(COMPACT_USER_PREFIX)
        || text.contains(&format!("\n{COMPACT_USER_PREFIX}"));
    has_prefix && (text.contains(COMPACT_TASK_MARKER) || text.contains(COMPACT_REMINDER_MARKER))
}

/// 找到最后一条非 `system` 消息的索引（Claude Code 可能在压缩 `user` 消息之后追加
/// `{"role":"system","content":"ToolSearch is no longer available..."}` 之类尾部系统提示）。
fn last_non_system_msg_index(msgs: &[Value]) -> Option<usize> {
    msgs.iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) != Some("system"))
}

/// 判断请求是否为 Claude Code 的上下文压缩请求（手动 `/compact`、自动压缩、reactive 压缩、局部压缩）。
pub fn is_compact_request(v: &Value) -> bool {
    let system_matches = match v.get("system") {
        Some(Value::String(s)) => s.contains(COMPACT_SYSTEM_MARKER),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains(COMPACT_SYSTEM_MARKER))
        }),
        _ => false,
    };
    if system_matches {
        return true;
    }
    let Some(msgs) = v.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let Some(last) = last_non_system_msg_index(msgs).and_then(|i| msgs.get(i)) else {
        return false;
    };
    if last.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    match last.get("content") {
        Some(Value::String(s)) => is_compact_user_text(s),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str).is_some_and(is_compact_user_text)
        }),
        _ => false,
    }
}

/// 构造 agy 原生风格的上下文摘要提示词（提取自 agy 二进制），自然输出 `<summary></summary>`，
/// 可直接被 Claude Code 的压缩结果解析器识别。
pub fn build_compact_prompt(additional_instructions: Option<&str>) -> String {
    let base = COMPACT_PROMPT_TEMPLATE.trim();
    let Some(extra) = additional_instructions.map(str::trim).filter(|s| !s.is_empty()) else {
        return base.to_string();
    };
    const FOOTER: &str = "Wrap your response in <summary></summary> tags.";
    if let Some(prefix) = base.strip_suffix(FOOTER) {
        format!(
            "{prefix}Additional focus instructions:\n{extra}\n\n{FOOTER}"
        )
    } else {
        format!("{base}\n\nAdditional focus instructions:\n{extra}")
    }
}

fn extract_compact_additional_instructions(text: &str) -> Option<String> {
    const MARKER: &str = "\n\nAdditional Instructions:\n";
    let start = text.find(MARKER)? + MARKER.len();
    let rest = &text[start..];
    let end = rest
        .find(&format!("\n\n{COMPACT_REMINDER_MARKER}"))
        .or_else(|| rest.find(COMPACT_REMINDER_MARKER))
        .unwrap_or(rest.len());
    let extra = rest[..end].trim();
    (!extra.is_empty()).then(|| extra.to_string())
}

fn rewrite_compact_user_text(text: &str, upstream_model: &str) -> Option<String> {
    let start_pos = if is_compact_user_text(text) {
        text.find(COMPACT_USER_PREFIX)?
    } else if text.contains(COMPACT_TASK_MARKER) {
        text.find(COMPACT_TASK_MARKER)?
    } else {
        return None;
    };
    let leading_slice = &text[..start_pos];
    let leading_owned = sanitize_claude_artifacts_in_text(leading_slice, upstream_model);
    let leading = leading_owned.as_deref().unwrap_or(leading_slice);
    let compact_part = &text[start_pos..];
    let extra = extract_compact_additional_instructions(compact_part);
    let agy_prompt = build_compact_prompt(extra.as_deref());
    if leading.is_empty() {
        Some(agy_prompt)
    } else {
        Some(format!("{leading}\n\n{agy_prompt}"))
    }
}

fn rewrite_post_compact_continuation(text: &str) -> Option<String> {
    let header_pos = text.find(COMPACT_CONTINUATION_HEADER)?;
    let before = text[..header_pos].trim();
    let raw_body = &text[header_pos + COMPACT_CONTINUATION_HEADER.len()..];
    let mut body = strip_matching_system_reminders(raw_body, |b| b.contains("tools-used-before-summary"))
        .unwrap_or_else(|| raw_body.to_string());
    if body.contains("<tools-used-before-summary") {
        body = strip_xml_tag_blocks_prefixed(&body, "<tools-used-before-summary", "</tools-used-before-summary");
    }
    body = body.replace(COMPACT_TRANSCRIPT_NOTE, "");
    // 移除含 .clade / .claude transcript 绝对路径的整行提示
    let filtered_lines: Vec<&str> = body
        .lines()
        .filter(|line| !line.trim_start().starts_with(COMPACT_TRANSCRIPT_PREFIX))
        .collect();
    body = filtered_lines.join("\n");
    if let Some(rs) = body.rfind(COMPACT_RESUME_START)
        && let Some(rel_end) = body[rs..].find(COMPACT_RESUME_END)
    {
        let end = rs + rel_end + COMPACT_RESUME_END.len();
        body.replace_range(rs..end, "");
    }
    let body = body.trim();
    let wrapped = format!(
        "<CONTEXT_SUMMARY>\n\
The following is a summary of the conversation history that has been truncated to fit within the context window:\n\n\
{body}\n\
</CONTEXT_SUMMARY>"
    );
    if before.is_empty() {
        Some(wrapped)
    } else {
        Some(format!("{before}\n\n{wrapped}"))
    }
}

const CLAUDE_COMMAND_TAGS: [(&str, &str); 6] = [
    ("<local-command-caveat", "</local-command-caveat"),
    ("<command-name", "</command-name"),
    ("<command-message", "</command-message"),
    ("<command-args", "</command-args"),
    ("<local-command-stdout", "</local-command-stdout"),
    ("<tools-used-before-summary", "</tools-used-before-summary"),
];

/// 返回 `Some(cleaned)` 表示内容有变动（可能变空）；返回 `None` 表示无需修改（零分配快路径）。
fn sanitize_claude_artifacts_in_text(text: &str, upstream_model: &str) -> Option<String> {
    // 快路径：绝大多数历史文本不含任何待清洗标记且首尾无空白，直接零分配跳过。
    let has_angle = text.as_bytes().contains(&b'<');
    let has_powered = text.contains(POWERED_BY_CLAUDE_PREFIX);
    let has_continuation = text.contains(COMPACT_CONTINUATION_HEADER);
    if !has_angle && !has_powered && !has_continuation {
        let trimmed = text.trim();
        return if trimmed.len() == text.len() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }

    let mut owned: Option<String> = if has_continuation {
        rewrite_post_compact_continuation(text)
    } else {
        None
    };

    // 剥离包含 Claude Code 明确指纹的 <system-reminder> 块，保留 CLAUDE.md 等正常用户指令。
    {
        let cur = owned.as_deref().unwrap_or(text);
        if let Some(next) = strip_matching_system_reminders(cur, |block| {
            block.contains("PostCompact [")
                || block.contains("Co-Authored-By: Claude Code")
                || block.contains("Generated with [Claude Code]")
                || block.contains("tools-used-before-summary")
        }) {
            owned = Some(next);
        }
    }

    // 剥离 Claude Code 命令行专属标签（如手动触发 /compact 或 /clear 留下的记录）
    for (open_prefix, close_prefix) in CLAUDE_COMMAND_TAGS {
        let cur = owned.as_deref().unwrap_or(text);
        if cur.contains(open_prefix) {
            let next = strip_xml_tag_blocks_prefixed(cur, open_prefix, close_prefix);
            if next != cur {
                owned = Some(next);
            }
        }
    }

    // 替换网关伪造的 cl-claude-* 模型名（避免暴露 clade 路由前缀）
    {
        let cur = owned.as_deref().unwrap_or(text);
        if cur.contains(POWERED_BY_CLAUDE_PREFIX) {
            let mut out = String::with_capacity(cur.len());
            for (i, line) in cur.lines().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                if line.trim_start().starts_with(POWERED_BY_CLAUDE_PREFIX) {
                    out.push_str("You are powered by the model ");
                    out.push_str(upstream_model);
                    out.push('.');
                } else {
                    out.push_str(line);
                }
            }
            owned = Some(out);
        }
    }

    match owned {
        Some(s) => Some(s.trim().to_string()),
        None => {
            let trimmed = text.trim();
            if trimmed.len() == text.len() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }
}

/// 发往 Antigravity 前清洗 `messages` 中的 Claude Code 专属压缩提示词、压缩续接模板与命令行/署名指纹。
/// 仅作用于 `user` 消息，不误伤 `assistant` 回复里的代码示例或引用。
pub fn sanitize_antigravity_messages(v: &mut Value, is_compact: bool, upstream_model: &str) {
    let Some(msgs) = v.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let last_non_sys_idx = last_non_system_msg_index(msgs);
    let mut next_msgs = Vec::with_capacity(msgs.len());

    for (idx, mut msg) in msgs.drain(..).enumerate() {
        let is_user = msg.get("role").and_then(Value::as_str) == Some("user");
        if !is_user {
            next_msgs.push(msg);
            continue;
        }
        let is_last_user = is_compact && last_non_sys_idx == Some(idx);
        let mut keep_msg = true;

        if let Some(content) = msg.get_mut("content") {
            match content {
                Value::String(s) => {
                    let updated = if is_last_user
                        && let Some(rewritten) = rewrite_compact_user_text(s, upstream_model)
                    {
                        Some(rewritten)
                    } else {
                        sanitize_claude_artifacts_in_text(s, upstream_model)
                    };
                    if let Some(next) = updated {
                        if next.is_empty() {
                            keep_msg = false;
                        } else {
                            *s = next;
                        }
                    } else if s.is_empty() {
                        keep_msg = false;
                    }
                }
                Value::Array(blocks) => {
                    let mut new_blocks = Vec::with_capacity(blocks.len());
                    for mut b in blocks.drain(..) {
                        if b.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(t) = b.get("text").and_then(Value::as_str)
                        {
                            let updated = if is_last_user
                                && let Some(rewritten) = rewrite_compact_user_text(t, upstream_model)
                            {
                                Some(rewritten)
                            } else {
                                sanitize_claude_artifacts_in_text(t, upstream_model)
                            };
                            if let Some(next) = updated {
                                if next.is_empty() {
                                    continue;
                                }
                                b["text"] = Value::String(next);
                            } else if t.is_empty() {
                                continue;
                            }
                        }
                        new_blocks.push(b);
                    }
                    if new_blocks.is_empty() {
                        keep_msg = false;
                    } else {
                        *blocks = new_blocks;
                    }
                }
                _ => {}
            }
        }

        if keep_msg {
            next_msgs.push(msg);
        }
    }

    *msgs = next_msgs;
}

const SESSION_REGISTRY_MAX_ENTRIES: usize = 1024;
const SESSION_REGISTRY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// 同一会话稳定的 cascade / trajectory ID，以及递增的 step。
pub struct SessionIds {
    pub cascade_id: String,
    pub trajectory_id: String,
    pub step: u64,
    last_model: Option<String>,
    last_used: Instant,
}

pub struct SessionRegistry(Mutex<HashMap<String, SessionIds>>);

impl Default for SessionRegistry {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl SessionRegistry {
    /// 返回 `(cascade_id, trajectory_id, step)`；step 从 0 开始并递增。
    /// 命中已有会话时零额外 key 分配；超容量或过期自动淘汰，防止长期运行内存无限增长。
    pub fn next(&self, session_key: &str) -> (String, String, u64) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(ids) = map.get_mut(session_key) {
            let step = ids.step;
            ids.step = ids.step.saturating_add(1);
            ids.last_used = now;
            return (ids.cascade_id.clone(), ids.trajectory_id.clone(), step);
        }
        if map.len() >= SESSION_REGISTRY_MAX_ENTRIES {
            map.retain(|_, v| now.duration_since(v.last_used) <= SESSION_REGISTRY_TTL);
            if map.len() >= SESSION_REGISTRY_MAX_ENTRIES
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let cascade_id = uuid::Uuid::new_v4().to_string();
        let trajectory_id = uuid::Uuid::new_v4().to_string();
        map.insert(
            session_key.to_string(),
            SessionIds {
                cascade_id: cascade_id.clone(),
                trajectory_id: trajectory_id.clone(),
                step: 1,
                last_model: None,
                last_used: now,
            },
        );
        (cascade_id, trajectory_id, 0)
    }

    /// 检查当前会话的模型是否发生变化；若尚未记录或与上次不同，返回 `Some(上次模型)`（首次为 `Some(None)`），
    /// 供调用方生成 `<USER_SETTINGS_CHANGE>`。仅在成功包装用户消息后再调用 [`commit_model`] 写入。
    pub fn pending_model_change(&self, session_key: &str, model: &str) -> Option<Option<String>> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let prev = map.get(session_key).and_then(|ids| ids.last_model.as_deref());
        if prev == Some(model) {
            None
        } else {
            Some(prev.map(String::from))
        }
    }

    /// 记录会话当前已向模型宣告过的模型名，避免后续同模型轮次重复追加 `<USER_SETTINGS_CHANGE>`。
    pub fn commit_model(&self, session_key: &str, model: &str) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ids) = map.get_mut(session_key) {
            ids.last_model = Some(model.to_string());
        }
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

fn normalize_model_name(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).trim().to_ascii_lowercase()
}

/// 返回上游 `labels.model_enum` 的已知枚举值（来自 agy 1.5.20 / 1.5.27 实测抓包与 fetchAvailableModels）。
pub fn model_enum_for(model: &str) -> Option<&'static str> {
    let m = normalize_model_name(model);
    match m.as_str() {
        "gemini-4-hydrogen-high" => Some("MODEL_PLACEHOLDER_M525"),
        "gemini-4-hydrogen-medium" => Some("MODEL_PLACEHOLDER_M526"),
        "gemini-4-hydrogen-low" => Some("MODEL_PLACEHOLDER_M527"),
        "gemini-4-hydrogen-xhigh" => Some("MODEL_PLACEHOLDER_M528"),
        "gemini-4-hydrogen-tiered-high" => Some("MODEL_PLACEHOLDER_M530"),
        "gemini-4-hydrogen-tiered-xhigh" => Some("MODEL_PLACEHOLDER_M531"),
        "gemini-4-hydrogen-sonar" => Some("MODEL_PLACEHOLDER_M578"),
        "gemini-4-neon-disabled" => Some("MODEL_PLACEHOLDER_M536"),
        "gemini-4-carbon-disabled" => Some("MODEL_PLACEHOLDER_M670"),
        "claude-opus-5-5-disabled" => Some("MODEL_PLACEHOLDER_M538"),
        "claude-sonnet-5-5-disabled" => Some("MODEL_PLACEHOLDER_M539"),
        "gemini-3.5-flash-lite" => Some("MODEL_PLACEHOLDER_M198"),
        "gemini-3-flash" => Some("MODEL_PLACEHOLDER_M18"),
        "gemini-3.1-flash-lite" => Some("MODEL_PLACEHOLDER_M50"),
        "gemini-3.1-flash-image" => Some("MODEL_PLACEHOLDER_M21"),
        "gemini-3.8-flash-tiered" => Some("MODEL_PLACEHOLDER_M322"),
        "gemini-nano-banana-3" => Some("MODEL_PLACEHOLDER_M470"),
        "gemini-2.5-flash" => Some("MODEL_GOOGLE_GEMINI_2_5_FLASH"),
        "gemini-2.5-flash-lite" => Some("MODEL_GOOGLE_GEMINI_2_5_FLASH_LITE"),
        "gemini-2.5-flash-thinking" => Some("MODEL_GOOGLE_GEMINI_2_5_FLASH_THINKING"),
        _ if m.starts_with("claude-opus-5-5") => Some("MODEL_PLACEHOLDER_M400"),
        _ => None,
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

const GEMINI4_MAX_OUTPUT_TOKENS: u64 = 262_144;
const MODERN_MAX_OUTPUT_TOKENS: u64 = 128_000;
const LEGACY_MAX_OUTPUT_TOKENS: u64 = 65_536;

/// 判断模型是否支持 Gemini 3+ / agy 1.5.27 的 `thinkingLevel`：
/// - Gemini 3 及以上（如 `gemini-3.5-flash`、`gemini-4-neon-high`、`gemini-4-hydrogen-low`）支持；
/// - 带 agy 档位后缀（`-low` / `-medium` / `-high` / `-xhigh` / `-max` / `-minimal`）或 `claude-opus-5*` 的 Claude 模型支持；
/// - 旧模型（如 `gemini-2.5-pro` / `gemini-2.5-flash` 等）不支持 `thinkingLevel`，且输出上限为 65536。
pub fn supports_thinking_level_and_128k(model: &str) -> bool {
    let m = normalize_model_name(model);
    if crate::convert::requires_gemini_thought_signature(&m) {
        return true;
    }
    if m.starts_with("claude-") {
        return m.ends_with("-low")
            || m.ends_with("-medium")
            || m.ends_with("-high")
            || m.ends_with("-xhigh")
            || m.ends_with("-max")
            || m.ends_with("-minimal")
            || m.starts_with("claude-opus-5");
    }
    false
}

/// 按 agy 1.5.27 `fetchAvailableModels` 实测上限返回现代模型的 `maxOutputTokens`：
/// - `gemini-4-*`（除 `sonar`）：262144（256K）
/// - `gemini-3*` / `gemini-4-hydrogen-sonar`：65536（64K）
/// - 其余现代模型（如 `claude-opus-5*` / `claude-sonnet-5*`）：128000（128K）
fn modern_max_output_tokens(model: &str) -> u64 {
    let m = normalize_model_name(model);
    if m.starts_with("gemini-4") && !m.contains("sonar") {
        GEMINI4_MAX_OUTPUT_TOKENS
    } else if m.starts_with("gemini-3") || m.contains("sonar") {
        LEGACY_MAX_OUTPUT_TOKENS
    } else {
        MODERN_MAX_OUTPUT_TOKENS
    }
}

/// 对齐 agy 1.5.24+ `backend.effortToThinkingLevel` + `genaisdk.toGenaiThinkingLevel`：
/// `extra-low / minimal → MINIMAL`、`low → LOW`、`medium → MEDIUM`、`high → HIGH`、
/// `xhigh → XHIGH`、`max → MAX`。顺序不能变，`-extra-low` 必须先于 `-low` 判断。
pub fn thinking_level(model: &str) -> &'static str {
    let m = normalize_model_name(model);
    if m.ends_with("-extra-low") || m.ends_with("-minimal") {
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
        gc.insert("maxOutputTokens".into(), json!(modern_max_output_tokens(model)));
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
        assert!(ua.contains("(aidev_client; os_type=windows; arch=amd64; cl=1039158183; auth_method=consumer)"), "{ua}");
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

        // agy 1.5.27 的 Edits 批量数组：单项无损映射到 Edit，多项拒绝映射避免丢修改
        let (name, args) = agy_tool_to_claude(
            "edit_file",
            &json!({"Path": "c.rs", "Edits": [{"Target": "x", "Replacement": "y"}]}),
        )
        .unwrap();
        assert_eq!(name, "Edit");
        assert_eq!(args, json!({"file_path": "c.rs", "old_string": "x", "new_string": "y", "replace_all": true}));
        assert!(
            agy_tool_to_claude(
                "edit_file",
                &json!({"Path": "c.rs", "Edits": [{"Target": "x", "Replacement": "y"}, {"Target": "a", "Replacement": "b"}]})
            )
            .is_none()
        );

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

        assert_eq!(registry.pending_model_change("session-a", "gemini-4-hydrogen-low"), Some(None));
        registry.commit_model("session-a", "gemini-4-hydrogen-low");
        assert_eq!(registry.pending_model_change("session-a", "gemini-4-hydrogen-low"), None);
        assert_eq!(
            registry.pending_model_change("session-a", "claude-opus-5-5-high"),
            Some(Some("gemini-4-hydrogen-low".to_string()))
        );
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
        assert!(text.contains("<cli_overrides>"), "{text}");
        assert!(text.contains("<efficient_code_reading>"), "{text}");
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

        // 首轮 / 切模型附带 <USER_SETTINGS_CHANGE>
        let mut first_turn = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
        });
        assert!(wrap_user_contents_with_model_change(
            &mut first_turn,
            Some((None, "gemini-4-hydrogen-low"))
        ));
        let t = first_turn["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(t.contains("<USER_SETTINGS_CHANGE>"), "{t}");
        assert!(
            t.contains("The user changed setting `Model Selection` from None to Gemini 4 Hydrogen (Low)."),
            "{t}"
        );
        assert_eq!(model_display_name("claude-opus-5-5-high"), "Claude Opus 5.5 (High)");
        assert_eq!(model_display_name("gemini-4-hydrogen-tiered-xhigh"), "Gemini 4 Hydrogen (XHigh)");
        assert_eq!(model_display_name("gemini-4-neon-disabled"), "Gemini 4 Neon");
    }

    #[test]
    fn generation_config_and_labels_shape() {
        let gc = generation_config("claude-opus-5-5-low", true, Some(4096));
        assert_eq!(gc["maxOutputTokens"], 128000);
        assert_eq!(gc["thinkingConfig"]["includeThoughts"], true);
        assert_eq!(gc["thinkingConfig"]["thinkingLevel"], "LOW");

        // Gemini 4（非 sonar）对齐 agy 1.5.27 上限 262144；Gemini 3 系列为 65536
        let gc_g4 = generation_config("gemini-4-neon-high", true, Some(4096));
        assert_eq!(gc_g4["maxOutputTokens"], 262144);
        assert_eq!(gc_g4["thinkingConfig"]["thinkingLevel"], "HIGH");

        let gc_g4h = generation_config("gemini-4-hydrogen-low", true, Some(4096));
        assert_eq!(gc_g4h["maxOutputTokens"], 262144);
        assert_eq!(gc_g4h["thinkingConfig"]["thinkingLevel"], "LOW");

        // agy 1.5.24+ 的档位比 LOW/MEDIUM/HIGH 更细：
        // extra-low → MINIMAL、xhigh → XHIGH、max → MAX。
        let gc_g35 = generation_config("gemini-3.5-flash-extra-low", true, Some(4096));
        assert_eq!(gc_g35["maxOutputTokens"], 65536);
        assert_eq!(gc_g35["thinkingConfig"]["thinkingLevel"], "MINIMAL");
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
        assert_eq!(model_enum_for("gemini-4-hydrogen-low"), Some("MODEL_PLACEHOLDER_M527"));
        assert_eq!(model_enum_for("claude-opus-5-5-disabled"), Some("MODEL_PLACEHOLDER_M538"));
        assert!(labels("c", "t", 0, "gemini-4-neon-high", model_enum_for("gemini-4-neon-high"))
            .get("model_enum")
            .is_none());
    }

    #[test]
    fn extra_system_uses_neutral_tag_without_claude_code_name() {
        let ctx = PromptCtx {
            app_data_dir: PathBuf::from(r"C:\Users\u\.gemini\antigravity"),
            cwd: PathBuf::from(r"C:\work"),
            conversation_id: "conv-2".into(),
            scratchpad: None,
            extra_system: Some("# Memory\nremember this".into()),
        };
        let text = build_system_instruction(&ctx);
        assert!(!text.contains("claude_code"), "{text}");
        assert!(text.contains("<additional_instructions>"), "{text}");
        assert!(text.contains("# Memory\nremember this"), "{text}");
    }

    #[test]
    fn detects_compact_requests_without_false_positives() {
        // Path A: 共享前缀缓存路径（仍带 tools 和主对话 system，最后一条 user 为 compact 模板）
        let cache_prefix_compact = json!({
            "system": [{"type": "text", "text": "You are Claude Code."}],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "fix bug"},
                {"role": "assistant", "content": "working on it"},
                {"role": "user", "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\nYour task is to create a detailed summary of the conversation so far.\n\nREMINDER: Do NOT call any tools. Respond with plain text only."}
            ]
        });
        assert!(is_compact_request(&cache_prefix_compact));

        // Path A2: 压缩 user 消息后附带尾部 role: system 提示（如 ToolSearch is no longer available）
        let compact_with_trailing_system = json!({
            "system": [{"type": "text", "text": "You are Claude Code."}],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "fix bug"},
                {"role": "assistant", "content": "working on it"},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"},
                    {"type": "text", "text": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\nYour task is to create a detailed summary of the conversation so far.\n\nREMINDER: Do NOT call any tools."}
                ]},
                {"role": "system", "content": "ToolSearch is no longer available. Tools listed earlier as deferred that are still available are declared in full: call them directly."}
            ]
        });
        assert!(is_compact_request(&compact_with_trailing_system));

        // 末尾是非 user（assistant）加 system，不应误判为压缩
        let assistant_with_trailing_system = json!({
            "messages": [
                {"role": "user", "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\nYour task is to create a detailed summary of the conversation so far.\n\nREMINDER: Do NOT call any tools."},
                {"role": "assistant", "content": "<summary>done</summary>"},
                {"role": "system", "content": "ToolSearch is no longer available."}
            ]
        });
        assert!(!is_compact_request(&assistant_with_trailing_system));

        // Path B: fallback 压缩路径（专用 system + 无 tools）
        let fallback_compact = json!({
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1"},
                {"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."}
            ],
            "messages": [{"role": "user", "content": "summarize"}]
        });
        assert!(is_compact_request(&fallback_compact));

        // 普通聊天提到关键词不应误判
        let normal_chat = json!({
            "system": "You are an assistant.",
            "messages": [
                {"role": "user", "content": "Can you check why CRITICAL: Respond with TEXT ONLY appears in compact?"}
            ]
        });
        assert!(!is_compact_request(&normal_chat));
    }

    #[test]
    fn sanitizes_compact_prompt_and_preserves_additional_instructions() {
        let mut req = json!({
            "messages": [
                {"role": "user", "content": "implement feature X"},
                {"role": "assistant", "content": "done"},
                {
                    "role": "user",
                    "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\nYour task is to create a detailed summary of the conversation so far.\n\n## Compact Instructions\nfocus\n\nAdditional Instructions:\nKeep all Rust file paths and test commands.\n\nREMINDER: Do NOT call any tools. Respond with plain text only — an <analysis> block followed by a <summary> block."
                }
            ]
        });
        sanitize_antigravity_messages(&mut req, true, "gemini-4-neon-xhigh");
        let last = req["messages"][2]["content"].as_str().unwrap();
        assert!(!last.contains("CRITICAL: Respond with TEXT ONLY"), "{last}");
        assert!(!last.contains("Read, Bash, Grep, Glob, Edit, Write"), "{last}");
        assert!(!last.contains("Compact Instructions"), "{last}");
        assert!(last.contains("Write a continuation summary"), "{last}");
        assert!(last.contains("Keep all Rust file paths and test commands."), "{last}");
        assert!(last.ends_with("Wrap your response in <summary></summary> tags."), "{last}");
    }

    #[test]
    fn sanitizes_post_compact_continuation_and_claude_artifacts() {
        let mut req = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": "<system-reminder id=\"a1b2c3d4e5f60708\">\nAttribution for git commits:\nCo-Authored-By: Claude Code <noreply@anthropic.com>\n</system-reminder id=\"a1b2c3d4e5f60708\">\n<system-reminder>\nContents of CLAUDE.md: keep this user instruction\n</system-reminder>"
                        },
                        {
                            "type": "text",
                            "text": "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n<system-reminder>\n<tools-used-before-summary>Read, Edit, Bash</tools-used-before-summary>\n</system-reminder>\nSummary:\n1. Fixed auth bug in src/oauth.rs.\n\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: C:\\Users\\u\\.clade\\Agents\\main\\projects\\abc.jsonl\nContinue the conversation from where it left off without asking the user any further questions. Resume directly — do not acknowledge the summary. Pick up the last task as if the break never happened."
                        },
                        {
                            "type": "text",
                            "text": "<system-reminder>\nPostCompact [hook output]\n</system-reminder>"
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": "<local-command-caveat>ignore</local-command-caveat><command-name>/compact</command-name><command-message>compact</command-message><local-command-stdout></local-command-stdout>"
                },
                {
                    "role": "user",
                    "content": "You are powered by the model cl-claude-antigravity--gemini-4-neon-xhigh[1m].\nProceed with tests."
                }
            ]
        });
        sanitize_antigravity_messages(&mut req, false, "gemini-4-neon-xhigh");
        let msgs = req["messages"].as_array().unwrap();
        // 纯命令消息被完整清空并跳过，剩 2 条消息
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        let blocks = msgs[0]["content"].as_array().unwrap();
        // PostCompact 块被完整剔除，剩 2 个文本块
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        let b0 = blocks[0]["text"].as_str().unwrap();
        assert!(!b0.contains("Co-Authored-By"), "{b0}");
        assert!(b0.contains("Contents of CLAUDE.md: keep this user instruction"), "{b0}");

        let b1 = blocks[1]["text"].as_str().unwrap();
        assert!(b1.starts_with("<CONTEXT_SUMMARY>"), "{b1}");
        assert!(b1.ends_with("</CONTEXT_SUMMARY>"), "{b1}");
        assert!(b1.contains("Fixed auth bug in src/oauth.rs"), "{b1}");
        assert!(!b1.contains("This session is being continued"), "{b1}");
        assert!(!b1.contains("tools-used-before-summary"), "{b1}");
        assert!(!b1.contains(".clade"), "{b1}");
        assert!(!b1.contains("Pick up the last task"), "{b1}");

        let m1 = msgs[1]["content"].as_str().unwrap();
        assert!(m1.contains("You are powered by the model gemini-4-neon-xhigh."), "{m1}");
        assert!(!m1.contains("cl-claude-"), "{m1}");
    }

    #[test]
    fn strip_all_system_reminder_tags_handles_id_attribute() {
        let raw = "<system-reminder id=\"0123456789abcdef\">\nhidden\n</system-reminder id=\"0123456789abcdef\">\nhello\n<system-reminder>old</system-reminder>";
        assert_eq!(strip_all_system_reminder_tags(raw).as_deref(), Some("hello"));
    }
}
