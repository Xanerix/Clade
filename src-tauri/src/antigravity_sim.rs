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

/// 在字符串中查找下一处 `<tag>` / `<tag ...>` 到 `</tag>` / `</tag ...>` 的字节区间。
/// 若打开标签未闭合，则截断到字符串末尾。
fn find_xml_tag_span(text: &str, tag: &str) -> Option<(usize, usize)> {
    let open_prefix = format!("<{tag}");
    let close_prefix = format!("</{tag}");
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(&open_prefix) {
        let start = search_from + rel;
        let after_name = start + open_prefix.len();
        let next_byte = text.as_bytes().get(after_name).copied();
        if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) {
            search_from = after_name;
            continue;
        }
        let Some(open_end_rel) = text[after_name..].find('>') else {
            return Some((start, text.len()));
        };
        let body_start = after_name + open_end_rel + 1;
        let mut close_search = body_start;
        while let Some(crel) = text[close_search..].find(&close_prefix) {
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
        return Some((start, text.len()));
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
    while let Some((start, end)) = find_xml_tag_span(rest, "system-reminder") {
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

fn strip_xml_tag_blocks(text: &str, tag: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, end)) = find_xml_tag_span(rest, tag) {
        out.push_str(&rest[..start]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn strip_matching_system_reminders(text: &str, pred: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, end)) = find_xml_tag_span(rest, "system-reminder") {
        out.push_str(&rest[..start]);
        let block = &rest[start..end];
        if !pred(block) {
            out.push_str(block);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn is_compact_user_text(text: &str) -> bool {
    let has_prefix = text.trim_start().starts_with(COMPACT_USER_PREFIX)
        || text.contains(&format!("\n{COMPACT_USER_PREFIX}"));
    has_prefix && (text.contains(COMPACT_TASK_MARKER) || text.contains(COMPACT_REMINDER_MARKER))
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
    let Some(last) = v.get("messages").and_then(Value::as_array).and_then(|m| m.last()) else {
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
    let leading = sanitize_claude_artifacts_in_text(&text[..start_pos], upstream_model);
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
    let mut body = text[header_pos + COMPACT_CONTINUATION_HEADER.len()..].to_string();
    body = strip_matching_system_reminders(&body, |b| b.contains("tools-used-before-summary"));
    body = strip_xml_tag_blocks(&body, "tools-used-before-summary");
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

fn sanitize_claude_artifacts_in_text(text: &str, upstream_model: &str) -> String {
    let mut s = if let Some(rewritten) = rewrite_post_compact_continuation(text) {
        rewritten
    } else {
        text.to_string()
    };

    // 剥离包含 Claude Code 明确指纹的 <system-reminder> 块，保留 CLAUDE.md 等正常用户指令。
    s = strip_matching_system_reminders(&s, |block| {
        block.contains("PostCompact [")
            || block.contains("Co-Authored-By: Claude Code")
            || block.contains("Generated with [Claude Code]")
            || block.contains("tools-used-before-summary")
    });

    // 剥离 Claude Code 命令行专属标签（如手动触发 /compact 或 /clear 留下的记录）
    for tag in [
        "local-command-caveat",
        "command-name",
        "command-message",
        "command-args",
        "local-command-stdout",
        "tools-used-before-summary",
    ] {
        if s.contains(&format!("<{tag}")) {
            s = strip_xml_tag_blocks(&s, tag);
        }
    }

    // 替换网关伪造的 cl-claude-* 模型名（避免暴露 clade 路由前缀）
    if s.contains(POWERED_BY_CLAUDE_PREFIX) {
        let mut lines: Vec<String> = Vec::new();
        for line in s.lines() {
            if line.trim_start().starts_with(POWERED_BY_CLAUDE_PREFIX) {
                lines.push(format!("You are powered by the model {upstream_model}."));
            } else {
                lines.push(line.to_string());
            }
        }
        s = lines.join("\n");
    }

    s.trim().to_string()
}

/// 发往 Antigravity 前清洗 `messages` 中的 Claude Code 专属压缩提示词、压缩续接模板与命令行/署名指纹。
pub fn sanitize_antigravity_messages(v: &mut Value, is_compact: bool, upstream_model: &str) {
    let Some(msgs) = v.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let last_idx = msgs.len().saturating_sub(1);
    let mut next_msgs = Vec::with_capacity(msgs.len());

    for (idx, mut msg) in msgs.drain(..).enumerate() {
        let is_last_user =
            is_compact && idx == last_idx && msg.get("role").and_then(Value::as_str) == Some("user");
        let mut keep_msg = true;

        if let Some(content) = msg.get_mut("content") {
            match content {
                Value::String(s) => {
                    let next = if is_last_user
                        && let Some(rewritten) = rewrite_compact_user_text(s, upstream_model)
                    {
                        rewritten
                    } else {
                        sanitize_claude_artifacts_in_text(s, upstream_model)
                    };
                    if next.is_empty() {
                        keep_msg = false;
                    } else {
                        *s = next;
                    }
                }
                Value::Array(blocks) => {
                    let mut new_blocks = Vec::with_capacity(blocks.len());
                    for mut b in blocks.drain(..) {
                        if b.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(t) = b.get("text").and_then(Value::as_str)
                        {
                            let next = if is_last_user
                                && let Some(rewritten) = rewrite_compact_user_text(t, upstream_model)
                            {
                                rewritten
                            } else {
                                sanitize_claude_artifacts_in_text(t, upstream_model)
                            };
                            if next.is_empty() {
                                continue;
                            }
                            b["text"] = Value::String(next);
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
