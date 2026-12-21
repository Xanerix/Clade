//! Anthropic Messages ↔ OpenAI Chat Completions / OpenAI Responses / Gemini Native 协议转换模块。
//!
//! 只负责结构与流式状态机转换，不涉及网络与认证。

use anyhow::{bail, Result};
use bytes::{Bytes, BytesMut};
use futures::stream::{Stream, StreamExt};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// 判断是否为 Anthropic 托管的 WebSearch 服务端工具（如 `web_search_20250305`）。
pub fn is_anthropic_web_search_tool(tool: &Value) -> bool {
    tool.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t == "web_search" || t.starts_with("web_search_"))
}

/// 从 Anthropic 请求体中提取托管 WebSearch 工具的名称（优先匹配被 `tool_choice` 指定的名称）。
pub fn anthropic_web_search_tool_name(body: &Value) -> Option<&str> {
    let tools = body.get("tools").and_then(Value::as_array)?;
    let forced = body
        .get("tool_choice")
        .and_then(Value::as_object)
        .filter(|tc| tc.get("type").and_then(Value::as_str) == Some("tool"))
        .and_then(|tc| tc.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(name) = forced
        && tools
            .iter()
            .any(|t| is_anthropic_web_search_tool(t) && t.get("name").and_then(Value::as_str) == Some(name))
    {
        return Some(name);
    }
    tools
        .iter()
        .find(|t| is_anthropic_web_search_tool(t))
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(crate) fn make_web_search_result(url: &str, title: Option<&str>, page_age: Option<&Value>) -> Value {
    let title = title.filter(|t| !t.is_empty()).unwrap_or(url);
    let page_age = page_age.filter(|v| v.is_string()).cloned().unwrap_or(Value::Null);
    json!({
        "type": "web_search_result",
        "url": url,
        "title": title,
        "encrypted_content": "",
        "page_age": page_age,
    })
}

pub(crate) fn merge_web_search_results(target: &mut Vec<Value>, incoming: Vec<Value>) {
    for item in incoming {
        let Some(url) = item.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(existing) = target
            .iter_mut()
            .find(|r| r.get("url").and_then(Value::as_str) == Some(url))
        {
            let cur_title = existing.get("title").and_then(Value::as_str).unwrap_or("");
            if (cur_title.is_empty() || cur_title == url)
                && let Some(new_title) = item.get("title").and_then(Value::as_str).filter(|t| !t.is_empty() && *t != url)
            {
                existing["title"] = json!(new_title);
            }
            if existing.get("page_age").is_none_or(Value::is_null)
                && let Some(age) = item.get("page_age").filter(|v| v.is_string())
            {
                existing["page_age"] = age.clone();
            }
        } else {
            target.push(item);
        }
    }
}

pub(crate) fn attach_web_search_usage(usage: &mut Value, web_search_requests: u64) {
    if web_search_requests > 0
        && let Some(obj) = usage.as_object_mut()
    {
        obj.insert(
            "server_tool_use".into(),
            json!({ "web_search_requests": web_search_requests }),
        );
    }
}

/// 将历史消息中的 `web_search_tool_result` 块转成简洁文本，供不支持原生回放的上游协议使用。
fn summarize_web_search_result_block(block: &Value) -> String {
    match block.get("content") {
        Some(Value::Array(items)) => {
            let lines: Vec<String> = items
                .iter()
                .filter_map(|it| {
                    let url = it.get("url").and_then(Value::as_str)?;
                    let title = it.get("title").and_then(Value::as_str).unwrap_or(url);
                    Some(format!("- {title}: {url}"))
                })
                .collect();
            if lines.is_empty() {
                String::new()
            } else {
                format!("[Web search results]\n{}", lines.join("\n"))
            }
        }
        Some(Value::Object(err)) => {
            let code = err.get("error_code").and_then(Value::as_str).unwrap_or("error");
            format!("[Web search error: {code}]")
        }
        _ => String::new(),
    }
}

/// 零分配 ASCII 忽略大小写前缀匹配。
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// 零分配 ASCII 忽略大小写子串包含匹配。
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack.as_bytes().windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// 剥离模型路径前缀并去掉首尾空白（零分配）。
fn bare_model_name(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model).trim()
}

/// 判断模型名是否属于 OpenAI o1/o3/o4 推理系列（需使用 max_completion_tokens）。
fn is_o_series(model: &str) -> bool {
    let name = bare_model_name(model);
    ["o1", "o3", "o4"].iter().any(|p| {
        name.eq_ignore_ascii_case(p)
            || (starts_with_ignore_ascii_case(name, p)
                && matches!(name.as_bytes().get(p.len()), Some(b'-' | b'.')))
    })
}

/// 规范化 Anthropic 消息 ID，确保以 msg_ 开头。
fn ensure_msg_id(raw: &str) -> String {
    if raw.is_empty() {
        format!("msg_{}", uuid::Uuid::new_v4().simple())
    } else if raw.starts_with("msg_") {
        raw.to_string()
    } else {
        format!("msg_{raw}")
    }
}

/// 映射 OpenAI finish_reason → Anthropic stop_reason。
pub fn map_stop_reason(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("stop") => "end_turn",
        Some("length") => "max_tokens",
        Some("tool_calls" | "function_call") => "tool_use",
        Some("content_filter") => "refusal",
        _ => "end_turn",
    }
}

/// 带 has_tool_use 兜底的 OpenAI Chat stop_reason 映射：
/// 兼容部分后端在返回 tool_calls 时给 finish_reason="stop" 或缺失，避免客户端提前终止工具循环。
fn map_chat_stop_reason(finish_reason: Option<&str>, has_tool_use: bool) -> &'static str {
    match finish_reason {
        Some("length") => "max_tokens",
        Some("content_filter") => "refusal",
        Some("tool_calls" | "function_call") => "tool_use",
        _ if has_tool_use => "tool_use",
        _ => "end_turn",
    }
}

/// 判断 tool_result 块是否显式标记 `is_error: true`。
fn is_tool_result_error(block: &Value) -> bool {
    block.get("is_error").and_then(Value::as_bool) == Some(true)
}

/// 为标记了 `is_error: true` 的工具返回文本补上错误前缀，防止跨协议转发丢失失败语义。
fn annotate_tool_error_text(text: String, is_error: bool) -> String {
    if !is_error {
        return text;
    }
    if text.trim().is_empty() {
        return "[Tool Error]".to_string();
    }
    if text.starts_with("[Tool Error]") || text.starts_with("Error:") || text.starts_with("error:") {
        return text;
    }
    let mut out = String::with_capacity(13 + text.len());
    out.push_str("[Tool Error]\n");
    out.push_str(&text);
    out
}

/// 按字段增量合并 Anthropic usage 对象，避免上游尾帧发空对象 `{}` 把前序真实用量覆盖为 0。
fn merge_anthropic_usage(slot: &mut Option<Value>, incoming: Value) {
    let Some(inc_obj) = incoming.as_object() else {
        return;
    };
    let Some(cur_obj) = slot.as_mut().and_then(Value::as_object_mut) else {
        *slot = Some(incoming);
        return;
    };
    for key in ["input_tokens", "output_tokens", "cache_read_input_tokens"] {
        let new_val = inc_obj.get(key).and_then(Value::as_u64).unwrap_or(0);
        if new_val > 0 {
            cur_obj.insert(key.to_string(), json!(new_val));
        }
    }
}

/// 构造 data URL 时一次性精准预分配容量，避免大体积 Base64 图片多次扩容搬移。
fn build_data_url(media_type: &str, data: &str) -> String {
    let mut url = String::with_capacity(5 + media_type.len() + 8 + data.len());
    url.push_str("data:");
    url.push_str(media_type);
    url.push_str(";base64,");
    url.push_str(data);
    url
}

/// 映射 OpenAI usage 对象 → Anthropic usage 对象。
/// OpenAI 的 `prompt_tokens` 包含 `cached_tokens`，而 Anthropic 的 `input_tokens` 不含 `cache_read_input_tokens`。
fn map_usage(usage: Option<&Value>) -> Value {
    let prompt_tokens = usage.and_then(|u| u.get("prompt_tokens")).and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = usage.and_then(|u| u.get("completion_tokens")).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = usage
        .and_then(|u| u.pointer("/prompt_tokens_details/cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "input_tokens": prompt_tokens.saturating_sub(cache_read),
        "output_tokens": output_tokens,
        "cache_read_input_tokens": cache_read,
    })
}

/// 从 Anthropic 请求体提取 Claude Code 内置的 effort 档位（`output_config.effort` 或 `thinking.budget_tokens`）。
/// `thinking.type == "disabled"` 时返回 None。
pub fn anthropic_effort(body: &Value) -> Option<&'static str> {
    if body.pointer("/thinking/type").and_then(Value::as_str) == Some("disabled") {
        return None;
    }
    if let Some(e) = body.pointer("/output_config/effort").and_then(Value::as_str) {
        return match e.trim().to_ascii_lowercase().as_str() {
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            _ => None,
        };
    }
    if body.pointer("/thinking/type").and_then(Value::as_str) == Some("enabled")
        && let Some(budget) = body.pointer("/thinking/budget_tokens").and_then(Value::as_u64)
    {
        return Some(if budget <= 2048 {
            "low"
        } else if budget <= 8192 {
            "medium"
        } else {
            "high"
        });
    }
    None
}

fn supports_openai_reasoning_effort(model: &str) -> bool {
    let m = bare_model_name(model);
    is_o_series(m)
        || starts_with_ignore_ascii_case(m, "gpt-5")
        || starts_with_ignore_ascii_case(m, "gpt-6")
        || contains_ignore_ascii_case(m, "codex")
}

/// OpenAI Chat Completions 用的 reasoning_effort（标准三档 low / medium / high）
fn openai_chat_effort(effort: &str) -> &'static str {
    match effort {
        "low" => "low",
        "medium" => "medium",
        _ => "high",
    }
}

/// OpenAI Responses / Codex OAuth 用的 reasoning.effort（GPT-5+/6+ 支持 xhigh）
fn openai_responses_effort(model: &str, effort: &str) -> &'static str {
    let m = bare_model_name(model);
    let supports_xhigh = starts_with_ignore_ascii_case(m, "gpt-5")
        || starts_with_ignore_ascii_case(m, "gpt-6")
        || contains_ignore_ascii_case(m, "codex");
    match effort {
        "low" => "low",
        "medium" => "medium",
        "xhigh" | "max" if supports_xhigh => "xhigh",
        _ => "high",
    }
}

/// 就地清理工具参数的 JSON Schema：根上补 "type": "object"，去掉 $schema，递归去掉 cache_control。
fn clean_schema_in_place(schema: &mut Value, is_root: bool) {
    match schema {
        Value::Object(obj) => {
            obj.remove("$schema");
            obj.remove("cache_control");
            if is_root && !obj.contains_key("type") {
                obj.insert("type".into(), json!("object"));
            }
            for v in obj.values_mut() {
                clean_schema_in_place(v, false);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                clean_schema_in_place(v, false);
            }
        }
        _ => {}
    }
}

fn clean_schema(mut schema: Value, is_root: bool) -> Value {
    clean_schema_in_place(&mut schema, is_root);
    schema
}

/// 转换 Anthropic image 内容块 → OpenAI image_url 内容块。
fn convert_image_block(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let source_type = source.get("type").and_then(Value::as_str)?;
    let url = match source_type {
        "base64" => {
            let media_type = source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            build_data_url(media_type, data)
        }
        "url" => source.get("url").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(json!({
        "type": "image_url",
        "image_url": { "url": url }
    }))
}

/// 将 tool_result 的 content 字段转为文本或 JSON 字符串。
fn tool_result_content_to_string(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            if !arr.is_empty() && arr.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("text")) {
                arr.iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                serde_json::to_string(arr).unwrap_or_default()
            }
        }
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 拆分 tool_result 的 content：遇到 Anthropic image 块时提取出来由调用方转成对应协议的图片结构，
/// 避免整段 base64 被当成纯文本 JSON 序列化撑爆上下文。无图片时返回原文本和空图片列表。
fn split_tool_result_images<F>(content: Option<&Value>, mut convert_img: F) -> (String, Vec<Value>)
where
    F: FnMut(&Value) -> Option<Value>,
{
    let Some(Value::Array(arr)) = content else {
        return (tool_result_content_to_string(content), Vec::new());
    };
    if !arr.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("image")) {
        return (tool_result_content_to_string(content), Vec::new());
    }

    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in arr {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                }
            }
            Some("image") => {
                if let Some(img) = convert_img(block) {
                    images.push(img);
                }
            }
            _ => {
                if let Ok(s) = serde_json::to_string(block) {
                    texts.push(s);
                }
            }
        }
    }
    if images.is_empty() {
        return (tool_result_content_to_string(content), Vec::new());
    }
    let text = if texts.is_empty() {
        "[tool result image attached]".to_string()
    } else {
        texts.join("\n")
    };
    (text, images)
}

/// 转换单条 Anthropic 消息为一条或多条 OpenAI Chat 消息。
fn convert_message(msg: &Value) -> Vec<Value> {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
    let Some(content) = msg.get("content") else {
        return vec![json!({"role": role, "content": ""})];
    };

    if let Some(text) = content.as_str() {
        return vec![json!({"role": role, "content": text})];
    }

    let Some(blocks) = content.as_array() else {
        return vec![json!({"role": role, "content": content})];
    };

    let mut out = Vec::new();
    let mut parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_media_parts = Vec::new();

    for block in blocks {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(json!({"type": "text", "text": text}));
                }
            }
            "image" => {
                if let Some(img) = convert_image_block(block) {
                    parts.push(img);
                }
            }
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = block
                    .get("input")
                    .and_then(|v| serde_json::to_string(v).ok())
                    .unwrap_or_else(|| "{}".into());
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments,
                    }
                }));
            }
            "tool_result" => {
                let tool_call_id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                let (content_str, images) = split_tool_result_images(block.get("content"), convert_image_block);
                let content_str = annotate_tool_error_text(content_str, is_tool_result_error(block));
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content_str,
                }));
                if !images.is_empty() {
                    tool_media_parts.push(json!({
                        "type": "text",
                        "text": format!("[media output of tool call {tool_call_id}]"),
                    }));
                    tool_media_parts.extend(images);
                }
            }
            // thinking / redacted_thinking 在请求里直接丢弃；历史 web_search 结果保留为简洁文本
            "thinking" | "redacted_thinking" | "server_tool_use" => {}
            "web_search_tool_result" => {
                let summary = summarize_web_search_result_block(block);
                if !summary.is_empty() {
                    parts.push(json!({"type": "text", "text": summary}));
                }
            }
            _ => {}
        }
    }

    // OpenAI Chat 的 role: tool 不能携带图片；若本条本身就是 user 消息且含其他块，合并到同一条 user 消息避免连续 user turn。
    if !tool_media_parts.is_empty() {
        if role == "user" && !parts.is_empty() {
            tool_media_parts.extend(parts);
            parts = tool_media_parts;
        } else {
            out.push(json!({
                "role": "user",
                "content": tool_media_parts,
            }));
        }
    }

    if !parts.is_empty() || !tool_calls.is_empty() {
        let mut m = Map::new();
        m.insert("role".into(), json!(role));
        if parts.is_empty() {
            m.insert("content".into(), Value::Null);
        } else if parts.len() == 1 && parts[0].get("type").and_then(Value::as_str) == Some("text") {
            let text_val = parts
                .pop()
                .and_then(|mut p| p.as_object_mut().and_then(|o| o.remove("text")))
                .unwrap_or_else(|| json!(""));
            m.insert("content".into(), text_val);
        } else {
            m.insert("content".into(), Value::Array(parts));
        }
        if !tool_calls.is_empty() {
            m.insert("tool_calls".into(), Value::Array(tool_calls));
        }
        out.push(Value::Object(m));
    }

    out
}

/// 映射 Anthropic tool_choice → OpenAI Chat tool_choice。
fn map_tool_choice(tc: &Value) -> Option<Value> {
    match tc {
        Value::String(s) => match s.as_str() {
            "auto" => Some(json!("auto")),
            "any" => Some(json!("required")),
            "none" => Some(json!("none")),
            _ => None,
        },
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
            Some("auto") => Some(json!("auto")),
            Some("any") => Some(json!("required")),
            Some("none") => Some(json!("none")),
            Some("tool") => {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                Some(json!({
                    "type": "function",
                    "function": { "name": name }
                }))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Anthropic Messages 请求体 → OpenAI Chat Completions 请求体。
///
/// 只输出 Chat Completions 认识的字段，不透传 metadata、thinking、cache_control 等 Anthropic 专有字段。
pub fn anthropic_to_openai_chat(body: &Value) -> Result<Value> {
    let mut result = Map::new();

    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if !model.is_empty() {
        result.insert("model".into(), json!(model));
    }

    let mut messages = Vec::new();

    // system：字符串或 text 块数组，合成一条 system 消息；空内容不发
    if let Some(system) = body.get("system") {
        if let Some(text) = system.as_str() {
            if !text.is_empty() {
                messages.push(json!({"role": "system", "content": text}));
            }
        } else if let Some(arr) = system.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect();
            if !parts.is_empty() {
                messages.push(json!({"role": "system", "content": parts.join("\n")}));
            }
        }
    }

    // messages
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            messages.extend(convert_message(msg));
        }
    }
    result.insert("messages".into(), Value::Array(messages));

    let is_reasoning_family = supports_openai_reasoning_effort(model);
    let reasoning_effort = if is_reasoning_family {
        anthropic_effort(body)
    } else {
        None
    };
    let omit_sampling = is_o_series(model) || reasoning_effort.is_some();

    // max_tokens：o1/o3/o4 与 gpt-5/6/codex 推理系列均使用 max_completion_tokens
    if let Some(v) = body.get("max_tokens").filter(|v| !v.is_null()) {
        if is_reasoning_family {
            result.insert("max_completion_tokens".into(), v.clone());
        } else {
            result.insert("max_tokens".into(), v.clone());
        }
    }

    if !omit_sampling {
        if let Some(v) = body.get("temperature").filter(|v| !v.is_null()) {
            result.insert("temperature".into(), v.clone());
        }
        if let Some(v) = body.get("top_p").filter(|v| !v.is_null()) {
            result.insert("top_p".into(), v.clone());
        }
    }
    if !is_o_series(model)
        && let Some(v) = body.get("stop_sequences").filter(|v| !v.is_null())
    {
        if let Some(arr) = v.as_array() {
            if !arr.is_empty() {
                let capped: Vec<Value> = arr.iter().take(4).cloned().collect();
                result.insert("stop".into(), Value::Array(capped));
            }
        } else {
            result.insert("stop".into(), v.clone());
        }
    }
    if let Some(v) = body.get("stream").filter(|v| !v.is_null()) {
        result.insert("stream".into(), v.clone());
        if v.as_bool() == Some(true) {
            result.insert("stream_options".into(), json!({"include_usage": true}));
        }
    }

    // tools（Chat Completions 不支持 Anthropic 托管 web_search，直接过滤避免生成空函数）
    let mut dropped_web_search_names: Vec<&str> = Vec::new();
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let openai_tools: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str)?;
                if is_anthropic_web_search_tool(t) {
                    dropped_web_search_names.push(name);
                    return None;
                }
                let mut func = Map::new();
                func.insert("name".into(), json!(name));
                if let Some(desc) = t.get("description").and_then(Value::as_str)
                    && !desc.is_empty()
                {
                    func.insert("description".into(), json!(desc));
                }
                let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
                func.insert("parameters".into(), clean_schema(schema, true));
                Some(json!({
                    "type": "function",
                    "function": Value::Object(func)
                }))
            })
            .collect();
        if !openai_tools.is_empty() {
            result.insert("tools".into(), Value::Array(openai_tools));
        }
    }

    // tool_choice（若请求携带的 tools 全部被 web_search 过滤掉或指向被过滤的 web_search，则不发送）
    let all_tools_dropped = !dropped_web_search_names.is_empty() && !result.contains_key("tools");
    let tc_points_to_dropped = body
        .get("tool_choice")
        .and_then(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("tool"))
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|n| dropped_web_search_names.contains(&n));
    if !all_tools_dropped && !tc_points_to_dropped {
        if let Some(tc) = body.get("tool_choice").and_then(map_tool_choice) {
            result.insert("tool_choice".into(), tc);
        }
        if body.pointer("/tool_choice/disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
            result.insert("parallel_tool_calls".into(), json!(false));
        }
    }

    if let Some(effort) = reasoning_effort {
        result.insert("reasoning_effort".into(), json!(openai_chat_effort(effort)));
    }

    Ok(Value::Object(result))
}

/// OpenAI Chat Completions 非流式响应 → Anthropic Messages 响应。
pub fn openai_chat_to_anthropic(body: &Value) -> Result<Value> {
    let choices = body
        .get("choices")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty());
    let Some(choice) = choices.and_then(|c| c.first()) else {
        bail!("OpenAI 响应里没有 choices");
    };
    let Some(message) = choice.get("message") else {
        bail!("OpenAI 响应里没有 message");
    };

    let mut content = Vec::new();

    // reasoning_content 直接丢弃；提取 message.content 文本及 refusal
    if let Some(msg_content) = message.get("content") {
        if let Some(text) = msg_content.as_str() {
            if !text.is_empty() {
                content.push(json!({"type": "text", "text": text}));
            }
        } else if let Some(parts) = msg_content.as_array() {
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text" | "output_text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            content.push(json!({"type": "text", "text": text}));
                        }
                    }
                    Some("refusal") => {
                        if let Some(text) = part.get("refusal").or_else(|| part.get("text")).and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            content.push(json!({"type": "text", "text": text}));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(refusal) = message.get("refusal").and_then(Value::as_str)
        && !refusal.is_empty()
    {
        content.push(json!({"type": "text", "text": refusal}));
    }

    // tool_calls → tool_use 块
    let mut has_tool_use = false;
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (idx, tc) in tool_calls.iter().enumerate() {
            has_tool_use = true;
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("call_{idx}"));
            let func = tc.get("function");
            let name = func.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
            let input = match func.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                    Ok(v @ Value::Object(_)) => v,
                    _ => json!({}),
                },
                Some(v @ Value::Object(_)) => v.clone(),
                _ => json!({}),
            };
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }

    let id = ensure_msg_id(body.get("id").and_then(Value::as_str).unwrap_or(""));
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let stop_reason = map_chat_stop_reason(choice.get("finish_reason").and_then(Value::as_str), has_tool_use);
    let usage = map_usage(body.get("usage"));

    Ok(json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    }))
}

/// 将上游 HTTP 错误响应体转为 Anthropic 错误格式。
pub fn openai_error_to_anthropic(status: u16, body: &[u8]) -> Value {
    let default_type = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    };

    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        if let Some(err) = v.get("error") {
            if let Some(obj) = err.as_object() {
                let err_type = obj.get("type").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(default_type);
                let msg = obj
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| serde_json::to_string(err).unwrap_or_default());
                let mut out = json!({ "type": err_type, "message": msg });
                if let Some(code) = obj.get("code").filter(|c| !c.is_null()) {
                    out["code"] = code.clone();
                }
                return json!({
                    "type": "error",
                    "error": out
                });
            }
            if let Some(s) = err.as_str() {
                return json!({
                    "type": "error",
                    "error": { "type": default_type, "message": s }
                });
            }
        }
        if let Some(msg) = v
            .get("message")
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return json!({
                "type": "error",
                "error": { "type": default_type, "message": msg }
            });
        }
    }

    let raw = String::from_utf8_lossy(body).trim().to_string();
    let msg = if raw.is_empty() { format!("上游返回 HTTP {status}") } else { raw };
    json!({
        "type": "error",
        "error": { "type": default_type, "message": msg }
    })
}

// ---------- 流式响应转换（OpenAI SSE → Anthropic SSE） ----------

fn format_sse(event_type: &str, payload: &Value) -> String {
    let mut out = String::with_capacity(event_type.len() + 64);
    out.push_str("event: ");
    out.push_str(event_type);
    out.push_str("\ndata: ");
    if let Ok(s) = serde_json::to_string(payload) {
        out.push_str(&s);
    }
    out.push_str("\n\n");
    out
}

/// 零 DOM 构造的泛型 SSE 事件格式化器：直接将借用结构体序列化进单块预分配 String。
fn format_sse_typed<T: Serialize>(event_type: &str, payload: &T, est_extra: usize) -> String {
    let mut buf = Vec::with_capacity(event_type.len() + 48 + est_extra);
    buf.extend_from_slice(b"event: ");
    buf.extend_from_slice(event_type.as_bytes());
    buf.extend_from_slice(b"\ndata: ");
    let _ = serde_json::to_writer(&mut buf, payload);
    buf.extend_from_slice(b"\n\n");
    // serde_json 输出必然是合法 UTF-8
    String::from_utf8(buf).unwrap_or_default()
}

/// 将单次 `push_bytes` / `finish` 产出的多条 SSE 帧合并为单个 `Bytes`，减少 HTTP chunk 封装与 async poll。
fn concat_events_bytes(events: Vec<String>) -> Option<Bytes> {
    if events.is_empty() {
        return None;
    }
    if events.len() == 1 {
        return Some(Bytes::from(events.into_iter().next().unwrap()));
    }
    let total: usize = events.iter().map(String::len).sum();
    let mut buf = BytesMut::with_capacity(total);
    for ev in events {
        buf.extend_from_slice(ev.as_bytes());
    }
    Some(buf.freeze())
}

const SSE_PING: &str = "event: ping\ndata: {\"type\":\"ping\"}\n\n";
pub(crate) const SSE_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(8);
pub(crate) const SSE_STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// 单个 SSE 行缓冲最大上限（32 MiB），防止异常/无换行上游流撑爆内存。
const SSE_MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
/// 缓冲排空后若容量超过此阈值则自动收缩，避免单次大帧永久占用峰值内存。
const SSE_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

/// 高性能、符合 WHATWG SSE 规范的增量行缓冲与多行 `data:` 组装器：
/// - 使用游标扫描 + 结尾单次 `clear()`/`drain(..cursor)`，消除每行 `Vec::drain` O(N²) 搬移与堆分配；
/// - 剥离流首 UTF-8 BOM；兼容 `\r\n` 与 `\n`；
/// - 单行合法 JSON（或 `[DONE]`）零延迟立即分发，多行拆分的 `data:` 缓冲并在空行或 EOF 拼接分发；
/// - 若整个流无任何 SSE `data:` 帧但有原始 JSON 错误体，EOF 时可提取用于兜底报错。
#[derive(Default)]
pub(crate) struct SseLineBuffer {
    buf: Vec<u8>,
    bom_checked: bool,
    current_event: String,
    pending_data: String,
    seen_any_data: bool,
    raw_fallback: String,
}

impl SseLineBuffer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn clear_all(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > SSE_BUF_SHRINK_THRESHOLD {
            self.buf.shrink_to(8192);
        }
        self.current_event.clear();
        self.pending_data.clear();
        self.raw_fallback.clear();
        self.bom_checked = false;
        self.seen_any_data = false;
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.pending_data.is_empty()
    }

    /// 喂入新字节，逐帧回调 `on_data(event_name, data)`；若超过最大行长限制返回 `Err(msg)`。
    pub(crate) fn push<F>(&mut self, bytes: &[u8], mut on_data: F) -> Result<(), String>
    where
        F: FnMut(&str, &str) -> bool, // 返回 true 表示转换器已完成，立即停止处理
    {
        if bytes.is_empty() {
            return Ok(());
        }
        let slice = if !self.bom_checked {
            self.bom_checked = true;
            bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
        } else {
            bytes
        };
        if self.buf.len().saturating_add(slice.len()) > SSE_MAX_LINE_BYTES {
            self.buf.clear();
            return Err("上游 SSE 单行响应超过 32 MiB 限制".to_string());
        }
        self.buf.extend_from_slice(slice);

        // 先临时取出 buf 所有权以零拷贝切片遍历，循环结束归还，零每行 Vec 分配。
        let mut buf = std::mem::take(&mut self.buf);
        let mut cursor = 0usize;
        let mut stopped = false;

        while let Some(rel) = buf[cursor..].iter().position(|&b| b == b'\n') {
            let end = cursor + rel;
            let mut line_slice = &buf[cursor..end];
            if line_slice.last() == Some(&b'\r') {
                line_slice = &line_slice[..line_slice.len() - 1];
            }
            cursor = end + 1;

            let line = String::from_utf8_lossy(line_slice);
            if self.feed_line(&line, &mut on_data) {
                stopped = true;
                break;
            }
        }

        if stopped || cursor >= buf.len() {
            buf.clear();
        } else if cursor > 0 {
            buf.drain(..cursor);
        }
        if buf.is_empty() && buf.capacity() > SSE_BUF_SHRINK_THRESHOLD {
            buf.shrink_to(8192);
        }
        self.buf = buf;
        Ok(())
    }

    /// 刷新残留行缓冲及未闭合的多行 `data:`。
    pub(crate) fn flush<F>(&mut self, mut on_data: F)
    where
        F: FnMut(&str, &str) -> bool,
    {
        if !self.buf.is_empty() {
            let mut line_bytes = std::mem::take(&mut self.buf);
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            let stopped = self.feed_line(&line, &mut on_data);
            if stopped {
                self.pending_data.clear();
                self.current_event.clear();
                return;
            }
        }
        if !self.pending_data.is_empty() {
            let data = std::mem::take(&mut self.pending_data);
            let ev = std::mem::take(&mut self.current_event);
            let _ = on_data(&ev, data.trim());
        }
    }

    /// 如果流结束时从未收到过任何 `data:` 帧，但收集到非空原始文本（如 HTTP 200 返回纯 JSON 错误），返回该文本。
    pub(crate) fn take_non_sse_fallback(&mut self) -> Option<String> {
        if self.seen_any_data {
            return None;
        }
        let raw = std::mem::take(&mut self.raw_fallback);
        let trimmed = raw.trim();
        if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
    }

    fn feed_line<F>(&mut self, line: &str, on_data: &mut F) -> bool
    where
        F: FnMut(&str, &str) -> bool,
    {
        if line.is_empty() {
            let stopped = if !self.pending_data.is_empty() {
                let data = std::mem::take(&mut self.pending_data);
                let ev = std::mem::take(&mut self.current_event);
                on_data(&ev, data.trim())
            } else {
                self.current_event.clear();
                false
            };
            return stopped;
        }
        if line.starts_with(':') {
            return false;
        }
        if let Some(ev) = line.strip_prefix("event:") {
            self.current_event.clear();
            self.current_event.push_str(ev.trim());
            return false;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            self.seen_any_data = true;
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            let trimmed = data.trim();
            if self.pending_data.is_empty() {
                if trimmed.is_empty() {
                    return false;
                }
                // 快速路径：单行 `[DONE]` 或括号/引号完整闭合的 JSON 对象/数组零延迟立即分发；
                // 不完整片段则暂存至 pending_data，等待后续 `data:` 行与空行拼接。
                if trimmed == "[DONE]" || is_complete_json_container(trimmed) {
                    let ev = std::mem::take(&mut self.current_event);
                    return on_data(&ev, trimmed);
                }
                self.pending_data.push_str(data);
            } else {
                self.pending_data.push('\n');
                self.pending_data.push_str(data);
            }
            return false;
        }
        if !self.seen_any_data && self.raw_fallback.len() < 4096 {
            if !self.raw_fallback.is_empty() {
                self.raw_fallback.push('\n');
            }
            let remain = 4096 - self.raw_fallback.len();
            if line.len() <= remain {
                self.raw_fallback.push_str(line);
            } else {
                let mut end = remain;
                while end > 0 && !line.is_char_boundary(end) {
                    end -= 1;
                }
                self.raw_fallback.push_str(&line[..end]);
            }
        }
        false
    }
}

/// 判断去空白后的单行是否为括号与引号完整闭合的单个 JSON 对象或数组。
/// 防止多行拆分的 SSE JSON（如 `{"meta": {}`）仅因首尾字符匹配就被提前误拆分发。
fn is_complete_json_container(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let (open, close) = match (bytes[0], bytes[bytes.len() - 1]) {
        (b'{', b'}') => (b'{', b'}'),
        (b'[', b']') => (b'[', b']'),
        _ => return false,
    };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                if depth == 0 {
                    return i + 1 == bytes.len() && b == close && bytes[0] == open;
                }
            }
            _ => {}
        }
    }
    false
}

/// 只有传输失败和缺少终态才由转换器标为可重试，不能把所有 api_error 都视为断流。
fn stream_failure_event(msg: &str, strict: bool) -> String {
    let mut error = json!({"type": "api_error", "message": msg});
    if strict {
        error["code"] = json!("upstream_failed");
    }
    format_sse("error", &json!({"type": "error", "error": error}))
}

/// 严格模式下保留上游的错误分类（包括 Responses 扁平 error 和嵌套 response.error）。
fn strict_sse_error(event: &str, data: &Value) -> Option<String> {
    let response = data.get("response").unwrap_or(data);
    let error = response.get("error").filter(|e| !e.is_null())
        .or_else(|| data.get("error").filter(|e| !e.is_null()));
    let failed = |name: &str| matches!(name, "error" | "response.failed" | "response.cancelled" | "response.canceled");
    if error.is_none() && !failed(event) && !data["type"].as_str().is_some_and(failed) {
        return None;
    }
    Some(upstream_sse_error(error.unwrap_or(response)))
}

fn upstream_sse_error(err: &Value) -> String {
    let kind = err["type"].as_str().or_else(|| err["status"].as_str()).unwrap_or("api_error");
    let message = err["message"].as_str().or_else(|| err.as_str()).unwrap_or("上游返回错误");
    let mut out = json!({"type": kind, "message": message});
    if let Some(code) = err.get("code").filter(|c| !c.is_null()) {
        out["code"] = code.clone();
    }
    format_sse("error", &json!({"type": "error", "error": out}))
}

/// 默认模式仍跳过无法解析的帧；严格模式不能在丢失正文后仅凭尾帧宣告成功。
fn parse_sse_data(event: &str, data: &str, strict: bool) -> Result<Option<Value>, String> {
    match serde_json::from_str(data) {
        Ok(v) => {
            if strict && let Some(error) = strict_sse_error(event, &v) {
                return Err(error);
            }
            Ok(Some(v))
        }
        Err(_) if !strict => Ok(None),
        Err(_) if event == "error" => Err(stream_failure_event(data, false)),
        Err(e) => Err(stream_failure_event("上游 SSE 数据帧不完整或格式错误", e.is_eof())),
    }
}

/// 若流中完全没有 SSE `data:` 帧，尝试从原始 HTTP 200 body 中提取上游 JSON 错误信息。
fn extract_non_sse_error_event(raw: &str, strict: bool) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if strict {
        return strict_sse_error("", &v);
    }
    let err = v.get("error").filter(|e| !e.is_null())?;
    let (err_type, err_msg) = if let Some(obj) = err.as_object() {
        (
            obj.get("type")
                .or_else(|| obj.get("status"))
                .or_else(|| obj.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("api_error"),
            obj.get("message")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| serde_json::to_string(err).unwrap_or_default()),
        )
    } else if let Some(s) = err.as_str() {
        ("api_error", s.to_string())
    } else {
        ("api_error", serde_json::to_string(err).unwrap_or_default())
    };
    Some(format_sse(
        "error",
        &json!({ "type": "error", "error": { "type": err_type, "message": err_msg } }),
    ))
}

// 按下游可见事件计时，上游的注释、空帧和进度事件不能重置心跳；
// 当配置了 `idle_timeout` 时，超过上限仍未收到可见事件会输出 Anthropic SSE `error` 事件并结束流，
// 防止上游半开断连或静默卡死后无限发送 `ping` 导致客户端看门狗失效与限速并发槽位锁死。
pub(crate) fn with_sse_keepalive(
    events: impl Stream<Item = std::io::Result<Bytes>> + Send,
    interval: Option<std::time::Duration>,
    idle_timeout: Option<std::time::Duration>,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    sse_keepalive_inner(events, interval, idle_timeout, true)
}

fn sse_keepalive_inner(
    events: impl Stream<Item = std::io::Result<Bytes>> + Send,
    interval: Option<std::time::Duration>,
    idle_timeout: Option<std::time::Duration>,
    strict: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    async_stream::stream! {
        let timeout_event = |limit: std::time::Duration| Bytes::from(stream_failure_event(
            &format!("clade 网关读取上游流空闲超时（{} 秒无响应）", limit.as_secs()), strict,
        ));
        tokio::pin!(events);
        let mut last_event_at = std::time::Instant::now();
        loop {
            let wait = match (interval, idle_timeout) {
                (Some(iv), Some(limit)) => {
                    let rem = limit.saturating_sub(last_event_at.elapsed());
                    if rem.is_zero() {
                        yield Ok(timeout_event(limit));
                        break;
                    }
                    Some(iv.min(rem))
                }
                (Some(iv), None) => Some(iv),
                (None, Some(limit)) => {
                    let rem = limit.saturating_sub(last_event_at.elapsed());
                    if rem.is_zero() {
                        yield Ok(timeout_event(limit));
                        break;
                    }
                    Some(rem)
                }
                (None, None) => None,
            };
            let next = match wait {
                Some(dur) => tokio::time::timeout(dur, events.next()).await,
                None => Ok(events.next().await),
            };
            match next {
                Ok(Some(event)) => {
                    last_event_at = std::time::Instant::now();
                    yield event;
                }
                Ok(None) => break,
                Err(_) => {
                    if let Some(limit) = idle_timeout
                        && last_event_at.elapsed() >= limit
                    {
                        yield Ok(timeout_event(limit));
                        break;
                    }
                    yield Ok(Bytes::from_static(SSE_PING.as_bytes()));
                }
            }
        }
    }
}

pub(crate) fn show_thinking(body: &Value) -> bool {
    body.pointer("/thinking/type").and_then(Value::as_str) != Some("disabled")
        && body.pointer("/thinking/display").and_then(Value::as_str) != Some("omitted")
}

fn request_thinking_summary(body: &Value) -> bool {
    body.get("stream").and_then(Value::as_bool) == Some(true)
        && show_thinking(body)
        && (anthropic_effort(body).is_some()
            || matches!(body.pointer("/thinking/type").and_then(Value::as_str), Some("enabled" | "adaptive")))
}

// ---------- 高频 SSE 帧零 DOM 借用结构体 ----------

#[derive(Serialize)]
struct SseBlockStartText {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
    content_block: SseEmptyTextBlock,
}

#[derive(Serialize)]
struct SseEmptyTextBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'static str,
}

#[derive(Serialize)]
struct SseBlockStartThinking {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
    content_block: SseEmptyThinkingBlock,
}

#[derive(Serialize)]
struct SseEmptyThinkingBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    thinking: &'static str,
}

#[derive(Serialize)]
struct SseBlockStop {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
}

#[derive(Serialize)]
struct SseTextDeltaEvent<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
    delta: SseTextDeltaBody<'a>,
}

#[derive(Serialize)]
struct SseTextDeltaBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

#[derive(Serialize)]
struct SseThinkingDeltaEvent<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
    delta: SseThinkingDeltaBody<'a>,
}

#[derive(Serialize)]
struct SseThinkingDeltaBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    thinking: &'a str,
}

#[derive(Serialize)]
struct SseInputJsonDeltaEvent<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: u32,
    delta: SseInputJsonDeltaBody<'a>,
}

#[derive(Serialize)]
struct SseInputJsonDeltaBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    partial_json: &'a str,
}

fn text_block_start(index: u32) -> String {
    format_sse_typed(
        "content_block_start",
        &SseBlockStartText {
            kind: "content_block_start",
            index,
            content_block: SseEmptyTextBlock { kind: "text", text: "" },
        },
        48,
    )
}

fn text_delta(index: u32, text: &str) -> String {
    format_sse_typed(
        "content_block_delta",
        &SseTextDeltaEvent {
            kind: "content_block_delta",
            index,
            delta: SseTextDeltaBody { kind: "text_delta", text },
        },
        48 + text.len(),
    )
}

fn input_json_delta(index: u32, partial_json: &str) -> String {
    format_sse_typed(
        "content_block_delta",
        &SseInputJsonDeltaEvent {
            kind: "content_block_delta",
            index,
            delta: SseInputJsonDeltaBody { kind: "input_json_delta", partial_json },
        },
        64 + partial_json.len(),
    )
}

fn block_stop(index: u32) -> String {
    format_sse_typed("content_block_stop", &SseBlockStop { kind: "content_block_stop", index }, 32)
}

fn thinking_start(index: u32) -> String {
    format_sse_typed(
        "content_block_start",
        &SseBlockStartThinking {
            kind: "content_block_start",
            index,
            content_block: SseEmptyThinkingBlock { kind: "thinking", thinking: "" },
        },
        56,
    )
}

fn thinking_delta(index: u32, text: &str) -> String {
    format_sse_typed(
        "content_block_delta",
        &SseThinkingDeltaEvent {
            kind: "content_block_delta",
            index,
            delta: SseThinkingDeltaBody { kind: "thinking_delta", thinking: text },
        },
        56 + text.len(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveBlock {
    Thinking(u32),
    Text(u32),
    Tool { slot: usize, anthropic_index: u32 },
}

/// 轻量 JSON 对象括号平衡追踪器（零分配），用于判断工具 arguments 是否已完整闭合。
#[derive(Default)]
struct JsonBalance {
    depth: i32,
    in_string: bool,
    escape: bool,
    seen_open: bool,
}

impl JsonBalance {
    fn feed(&mut self, s: &str) {
        for b in s.bytes() {
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
            } else {
                match b {
                    b'"' => self.in_string = true,
                    b'{' => {
                        self.seen_open = true;
                        self.depth += 1;
                    }
                    b'}' => {
                        self.depth -= 1;
                    }
                    _ => {}
                }
            }
        }
    }

    fn is_complete(&self) -> bool {
        self.seen_open && self.depth <= 0 && !self.in_string
    }
}

#[derive(Default)]
struct ToolState {
    anthropic_index: Option<u32>,
    id: String,
    name: String,
    started: bool,
    closed: bool,
    pending_args: String,
    args_balance: JsonBalance,
}

/// 增量 OpenAI SSE → Anthropic SSE 状态机，支持任意 TCP 字节分块。
pub struct SseConverter {
    lines: SseLineBuffer,
    strict: bool,
    show_thinking: bool,
    message_id: String,
    model: String,
    sent_message_start: bool,
    next_block_index: u32,
    active_block: Option<ActiveBlock>,
    tools: Vec<ToolState>,
    slot_by_upstream: HashMap<usize, usize>,
    has_tool_use: bool,
    stop_reason: Option<&'static str>,
    latest_usage: Option<Value>,
    finished: bool,
    ended_with_error: bool,
}

impl Default for SseConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl SseConverter {
    pub fn new() -> Self {
        Self {
            lines: SseLineBuffer::new(),
            strict: false,
            show_thinking: true,
            message_id: String::new(),
            model: String::new(),
            sent_message_start: false,
            next_block_index: 0,
            active_block: None,
            tools: Vec::new(),
            slot_by_upstream: HashMap::new(),
            has_tool_use: false,
            stop_reason: None,
            latest_usage: None,
            finished: false,
            ended_with_error: false,
        }
    }

    /// 喂入上游字节块，返回可立即发送给下游的 Anthropic SSE 事件文本列表。
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut lines = std::mem::take(&mut self.lines);
        let res = lines.push(bytes, |ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        if self.finished {
            lines.clear_all();
        }
        self.lines = lines;
        if let Err(msg) = res {
            out.push(self.error_event(msg));
        }
        out
    }

    /// 上游流结束时调用：处理缓冲里残留的最后一行，并在未收到 [DONE] 时补发结束事件。
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let mut lines = std::mem::take(&mut self.lines);
        lines.flush(|ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        if !self.finished && !self.ended_with_error {
            if let Some(raw) = lines.take_non_sse_fallback()
                && let Some(err_ev) = extract_non_sse_error_event(&raw, self.strict)
            {
                self.ended_with_error = true;
                self.finished = true;
                out.push(err_ev);
                self.lines = lines;
                return out;
            }
            self.emit_final(&mut out);
        }
        self.lines = lines;
        out
    }

    /// 底层网络流出错时生成 Anthropic error 事件并终止状态机。
    pub fn error_event(&mut self, msg: String) -> String {
        self.finished = true;
        self.ended_with_error = true;
        stream_failure_event(&msg, false)
    }

    fn process_data(&mut self, current_event: &str, data: &str, out: &mut Vec<String>) {
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.emit_final(out);
            return;
        }
        let chunk = match parse_sse_data(current_event, data, self.strict) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return,
            Err(error) => {
                self.finished = true;
                self.ended_with_error = true;
                out.push(error);
                return;
            }
        };

        // 上游在 SSE 内返回错误对象
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            self.ended_with_error = true;
            self.finished = true;
            let (err_type, err_msg) = if let Some(obj) = err.as_object() {
                (
                    obj.get("type").and_then(Value::as_str).unwrap_or("api_error").to_string(),
                    obj.get("message")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| serde_json::to_string(err).unwrap_or_default()),
                )
            } else if let Some(s) = err.as_str() {
                ("api_error".to_string(), s.to_string())
            } else {
                ("api_error".to_string(), serde_json::to_string(err).unwrap_or_default())
            };
            out.push(format_sse(
                "error",
                &json!({
                    "type": "error",
                    "error": { "type": err_type, "message": err_msg }
                }),
            ));
            return;
        }

        if self.message_id.is_empty()
            && let Some(id) = chunk.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            self.message_id = ensure_msg_id(id);
        }
        if self.model.is_empty()
            && let Some(m) = chunk.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            self.model = m.to_string();
        }

        // 记录 usage（按字段合并，避免尾帧空对象 {} 把前序真实用量清零）
        if let Some(u) = chunk.get("usage").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
            merge_anthropic_usage(&mut self.latest_usage, map_usage(Some(u)));
        }

        // 只在第一个有效 chunk 发 message_start
        if !self.sent_message_start {
            self.emit_message_start(chunk.get("usage").filter(|u| u.is_object()), out);
        }

        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
            return;
        };

        if let Some(delta) = choice.get("delta") {
            // 兼容服务商可能在同一帧返回思考结尾和正文开头。
            if self.show_thinking
                && let Some(text) = ["reasoning_content", "reasoning"].iter()
                    .find_map(|key| delta.get(*key)?.as_str().filter(|s| !s.is_empty()))
            {
                let index = match self.active_block {
                    Some(ActiveBlock::Thinking(i)) => i,
                    _ => {
                        self.close_active_block(out);
                        let i = self.next_block_index;
                        self.next_block_index += 1;
                        self.active_block = Some(ActiveBlock::Thinking(i));
                        out.push(thinking_start(i));
                        i
                    }
                };
                out.push(thinking_delta(index, text));
            }
            if let Some(text) = ["content", "refusal"].iter()
                .find_map(|key| delta.get(*key)?.as_str().filter(|s| !s.is_empty()))
            {
                self.emit_text_delta(text, out);
            }

            // 工具调用增量
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tool_calls {
                    self.emit_tool_delta(tc, out);
                }
            }
        }

        // finish_reason 到达时只记 stop_reason，等 [DONE] 拿到最后 usage 再发 message_delta
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str).filter(|s| !s.is_empty())
            && self.stop_reason.is_none()
        {
            if self.strict && !matches!(fr, "stop" | "length" | "tool_calls" | "function_call" | "content_filter") {
                out.push(self.error_event(format!("上游 Chat 返回无效的 finish_reason：{fr}")));
                return;
            }
            self.stop_reason = Some(map_stop_reason(Some(fr)));
        }
    }

    fn emit_message_start(&mut self, first_usage: Option<&Value>, out: &mut Vec<String>) {
        if self.sent_message_start {
            return;
        }
        self.sent_message_start = true;
        if self.message_id.is_empty() {
            self.message_id = ensure_msg_id("");
        }
        let u = map_usage(first_usage);
        out.push(format_sse(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": u["input_tokens"],
                        "output_tokens": 0,
                        "cache_read_input_tokens": u["cache_read_input_tokens"],
                    }
                }
            }),
        ));
    }

    fn close_active_block(&mut self, out: &mut Vec<String>) {
        if let Some(active) = self.active_block.take() {
            let index = match active {
                ActiveBlock::Thinking(i) | ActiveBlock::Text(i) => i,
                ActiveBlock::Tool { slot, anthropic_index } => {
                    if let Some(st) = self.tools.get_mut(slot) {
                        st.closed = true;
                    }
                    anthropic_index
                }
            };
            out.push(block_stop(index));
        }
    }

    fn emit_text_delta(&mut self, text: &str, out: &mut Vec<String>) {
        let index = match self.active_block {
            Some(ActiveBlock::Text(i)) => i,
            _ => {
                self.close_active_block(out);
                let i = self.next_block_index;
                self.next_block_index += 1;
                out.push(text_block_start(i));
                self.active_block = Some(ActiveBlock::Text(i));
                i
            }
        };
        out.push(text_delta(index, text));
    }

    fn emit_tool_delta(&mut self, tc: &Value, out: &mut Vec<String>) {
        let upstream_index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let id_delta = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let name_delta = tc.pointer("/function/name").and_then(Value::as_str).filter(|s| !s.is_empty());
        let args_delta = tc.pointer("/function/arguments").and_then(Value::as_str).filter(|s| !s.is_empty());

        self.has_tool_use = true;

        // 定位逻辑工具槽位：若上游省略 index 或复用 index=0 但给出了不同的新 id，则分配独立新槽位避免参数粘连。
        let slot = match self.slot_by_upstream.get(&upstream_index).copied() {
            Some(existing) => {
                let st = &self.tools[existing];
                let starts_new_call = id_delta.is_some_and(|id| !st.id.is_empty() && st.id != id)
                    || (st.closed && (id_delta.is_some() || name_delta.is_some() || st.args_balance.is_complete()))
                    || (id_delta.is_some() && st.started && st.args_balance.is_complete());
                if starts_new_call {
                    let new_slot = self.tools.len();
                    self.tools.push(ToolState::default());
                    self.slot_by_upstream.insert(upstream_index, new_slot);
                    new_slot
                } else {
                    existing
                }
            }
            None => {
                let new_slot = self.tools.len();
                self.tools.push(ToolState::default());
                self.slot_by_upstream.insert(upstream_index, new_slot);
                new_slot
            }
        };

        if self.tools[slot].closed {
            // 该槽位此前已关闭（例如传输中途被文本/思考块打断），跳过续传分片，
            // 避免违背 Anthropic 协议向已关闭块发 delta 或拆出无名残缺 unknown_tool。
            return;
        }

        {
            let state = &mut self.tools[slot];
            if let Some(id) = id_delta
                && state.id.is_empty()
            {
                state.id = id.to_string();
            }
            if let Some(name) = name_delta
                && state.name.is_empty()
            {
                state.name = name.to_string();
            }
        }

        // 决定当前是否允许把 active_block 切到此 slot：
        // - 若当前是 Thinking/Text：直接关闭并切换；
        // - 若当前是另一个 Tool：仅当该 Tool 参数已完整闭合（常规顺序多工具）才关闭切换，
        //   否则说明上游正在交错推送多个工具参数，先暂存到 pending_args，绝不对已关闭块继续发 delta。
        let can_activate = match self.active_block {
            None => true,
            Some(ActiveBlock::Thinking(_) | ActiveBlock::Text(_)) => {
                self.close_active_block(out);
                true
            }
            Some(ActiveBlock::Tool { slot: cur_slot, .. }) if cur_slot == slot => true,
            Some(ActiveBlock::Tool { slot: cur_slot, .. }) => {
                if self.tools[cur_slot].args_balance.is_complete() {
                    self.close_active_block(out);
                    true
                } else {
                    false
                }
            }
        };

        if !can_activate {
            if let Some(args) = args_delta {
                let state = &mut self.tools[slot];
                state.pending_args.push_str(args);
                state.args_balance.feed(args);
            }
            return;
        }

        let state = &mut self.tools[slot];
        if !state.started && !state.name.is_empty() {
            let anthropic_index = self.next_block_index;
            self.next_block_index += 1;
            if state.id.is_empty() {
                state.id = format!("call_{slot}");
            }
            state.anthropic_index = Some(anthropic_index);
            state.started = true;
            out.push(format_sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": anthropic_index,
                    "content_block": {
                        "type": "tool_use",
                        "id": state.id,
                        "name": state.name,
                        "input": {}
                    }
                }),
            ));
            self.active_block = Some(ActiveBlock::Tool { slot, anthropic_index });

            if !state.pending_args.is_empty() {
                let pending = std::mem::take(&mut state.pending_args);
                out.push(input_json_delta(anthropic_index, &pending));
            }
        }

        if let Some(args) = args_delta {
            state.args_balance.feed(args);
            if state.started && matches!(self.active_block, Some(ActiveBlock::Tool { slot: cur, .. }) if cur == slot) {
                let anthropic_index = state.anthropic_index.unwrap();
                out.push(input_json_delta(anthropic_index, args));
            } else {
                state.pending_args.push_str(args);
            }
        }
    }

    fn emit_final(&mut self, out: &mut Vec<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.strict && self.stop_reason.is_none() {
            self.ended_with_error = true;
            out.push(stream_failure_event("上游 Chat 流提前结束，未收到 finish_reason", true));
            return;
        }

        // 一直没内容的流也要发 message_start / message_delta / message_stop
        if !self.sent_message_start {
            self.emit_message_start(None, out);
        }

        self.close_active_block(out);

        // 按到达顺序补发所有尚未启动的工具块（含交错推送暂存或一直缺 name 的工具块）
        for slot in 0..self.tools.len() {
            let should_emit = {
                let s = &self.tools[slot];
                !s.started && (!s.name.is_empty() || !s.pending_args.is_empty() || !s.id.is_empty())
            };
            if !should_emit {
                continue;
            }
            let (id, name, pending) = {
                let s = &mut self.tools[slot];
                s.started = true;
                s.closed = true;
                let id = if s.id.is_empty() { format!("call_{slot}") } else { s.id.clone() };
                let name = if s.name.is_empty() { "unknown_tool".to_string() } else { s.name.clone() };
                (id, name, std::mem::take(&mut s.pending_args))
            };
            let idx = self.next_block_index;
            self.next_block_index += 1;
            out.push(format_sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
                }),
            ));
            if !pending.is_empty() {
                out.push(input_json_delta(idx, &pending));
            }
            out.push(block_stop(idx));
        }

        let usage = self.latest_usage.clone().unwrap_or_else(|| map_usage(None));
        let stop_reason = match self.stop_reason {
            Some("max_tokens") => "max_tokens",
            Some("refusal") => "refusal",
            Some("tool_use") => "tool_use",
            _ if self.has_tool_use => "tool_use",
            Some(other) => other,
            None => "end_turn",
        };
        out.push(format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": usage
            }),
        ));
        out.push(format_sse("message_stop", &json!({"type": "message_stop"})));
    }
}

/// 将上游 OpenAI SSE 字节流实时转为 Anthropic SSE 字节流（边收边发）。
pub fn openai_sse_to_anthropic_sse<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    openai_sse_to_anthropic_sse_with_options(upstream, true)
}

pub fn openai_sse_to_anthropic_sse_with_options<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    show_thinking: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    openai_chat_sse_bufferable(upstream, show_thinking, false)
}

pub(crate) fn openai_chat_sse_bufferable<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    show_thinking: bool,
    strict: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    let events = async_stream::stream! {
        let mut conv = SseConverter::new();
        conv.strict = strict;
        conv.show_thinking = show_thinking;
        tokio::pin!(upstream);

        while let Some(item) = upstream.next().await {
            match item {
                Ok(bytes) => {
                    if let Some(chunk) = concat_events_bytes(conv.push_bytes(&bytes)) {
                        yield Ok(chunk);
                    }
                    if conv.finished {
                        return;
                    }
                }
                Err(e) => {
                    yield Ok(Bytes::from(stream_failure_event(&format!("上游流读取失败：{e}"), strict)));
                    return;
                }
            }
        }

        if let Some(chunk) = concat_events_bytes(conv.finish()) {
            yield Ok(chunk);
        }
    };
    sse_keepalive_inner(events, Some(SSE_KEEPALIVE), Some(SSE_STREAM_IDLE_TIMEOUT), strict)
}

// ---------- OpenAI Responses API 转换 ----------

/// OpenAI Responses API 拒绝小于 16 的 max_output_tokens；小预算探测请求抬到 16。
const RESPONSES_MIN_MAX_OUTPUT_TOKENS: u64 = 16;

fn convert_image_block_responses(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let source_type = source.get("type").and_then(Value::as_str)?;
    let url = match source_type {
        "base64" => {
            let media_type = source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            build_data_url(media_type, data)
        }
        "url" => source.get("url").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(json!({ "type": "input_image", "image_url": url }))
}

/// 将 tool_result 的 content 转为 Responses API 的 function_call_output.output：
/// 含图片时返回 input_text / input_image 数组，无图片时沿用纯字符串。
fn tool_result_to_responses_output(content: Option<&Value>) -> Value {
    let Some(Value::Array(arr)) = content else {
        return json!(tool_result_content_to_string(content));
    };
    if !arr.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("image")) {
        return json!(tool_result_content_to_string(content));
    }
    let mut items = Vec::new();
    let mut has_image = false;
    for block in arr {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    items.push(json!({ "type": "input_text", "text": t }));
                }
            }
            Some("image") => {
                if let Some(img) = convert_image_block_responses(block) {
                    has_image = true;
                    items.push(img);
                }
            }
            _ => {
                if let Ok(s) = serde_json::to_string(block) {
                    items.push(json!({ "type": "input_text", "text": s }));
                }
            }
        }
    }
    if has_image {
        Value::Array(items)
    } else {
        json!(tool_result_content_to_string(content))
    }
}

fn map_tool_choice_responses(tc: &Value, web_search_names: &[&str], is_codex_oauth: bool) -> Option<Value> {
    match tc {
        Value::String(s) => match s.as_str() {
            "auto" => Some(json!("auto")),
            "any" => Some(json!("required")),
            "none" => Some(json!("none")),
            _ => None,
        },
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
            Some("auto") => Some(json!("auto")),
            Some("any") => Some(json!("required")),
            Some("none") => Some(json!("none")),
            Some("tool") => {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                if web_search_names.contains(&name) {
                    if is_codex_oauth {
                        Some(json!("required"))
                    } else {
                        Some(json!({ "type": "web_search" }))
                    }
                } else {
                    Some(json!({ "type": "function", "name": name }))
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn build_responses_web_search_tool(tool: &Value, is_codex_oauth: bool) -> Value {
    let mut obj = Map::new();
    obj.insert("type".into(), json!("web_search"));
    if is_codex_oauth {
        obj.insert("external_web_access".into(), json!(true));
    }
    let mut filters = Map::new();
    if let Some(allowed) = tool
        .get("allowed_domains")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        filters.insert("allowed_domains".into(), Value::Array(allowed.clone()));
    }
    if !is_codex_oauth
        && let Some(blocked) = tool
            .get("blocked_domains")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
    {
        filters.insert("blocked_domains".into(), Value::Array(blocked.clone()));
    }
    if !filters.is_empty() {
        obj.insert("filters".into(), Value::Object(filters));
    }
    if let Some(loc) = tool.get("user_location").filter(|v| v.is_object()) {
        obj.insert("user_location".into(), loc.clone());
    }
    Value::Object(obj)
}

fn responses_web_search_action_input(item: &Value) -> Value {
    if let Some(query) = item.pointer("/action/query").and_then(Value::as_str) {
        return json!({ "query": query });
    }
    if let Some(queries) = item.pointer("/action/queries").and_then(Value::as_array)
        && let Some(first) = queries.iter().find_map(Value::as_str)
    {
        return json!({ "query": first });
    }
    if let Some(url) = item.pointer("/action/url").and_then(Value::as_str) {
        return json!({ "query": url });
    }
    json!({})
}

fn responses_web_search_results_from_action(item: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(sources) = item.pointer("/action/sources").and_then(Value::as_array) else {
        return out;
    };
    for s in sources {
        if let Some(url) = s.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
            let title = s.get("title").and_then(Value::as_str);
            merge_web_search_results(&mut out, vec![make_web_search_result(url, title, s.get("page_age"))]);
        }
    }
    out
}

fn responses_web_search_results_from_annotations(annotations: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for ann in annotations {
        if ann.get("type").and_then(Value::as_str) != Some("url_citation") {
            continue;
        }
        if let Some(url) = ann.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
            let title = ann.get("title").and_then(Value::as_str);
            merge_web_search_results(&mut out, vec![make_web_search_result(url, title, None)]);
        }
    }
    out
}

fn responses_web_search_error(item: &Value) -> Option<Value> {
    let failed = item.get("status").and_then(Value::as_str) == Some("failed")
        || item.get("error").is_some_and(|e| !e.is_null());
    if !failed {
        return None;
    }
    let code = item
        .pointer("/error/code")
        .or_else(|| item.pointer("/error/type"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unavailable");
    Some(json!({
        "type": "web_search_tool_result_error",
        "error_code": code,
    }))
}

fn map_responses_usage(usage: Option<&Value>) -> Value {
    let raw_input = usage
        .and_then(|u| u.get("input_tokens").or_else(|| u.get("prompt_tokens")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("output_tokens").or_else(|| u.get("completion_tokens")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // OpenAI Responses 的 input_tokens/prompt_tokens 包含 cached_tokens；若上游已经直接给 Anthropic 风格的 cache_read_input_tokens 则不扣减。
    let cached_in_total = usage
        .and_then(|u| {
            u.pointer("/input_tokens_details/cached_tokens")
                .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens"))
        })
        .and_then(Value::as_u64);
    let (input_tokens, cache_read) = match cached_in_total {
        Some(cached) => (raw_input.saturating_sub(cached), cached),
        None => {
            let direct = usage
                .and_then(|u| u.get("cache_read_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (raw_input, direct)
        }
    };
    json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cache_read_input_tokens": cache_read,
    })
}

fn map_responses_stop_reason(status: Option<&str>, has_tool_use: bool, incomplete_reason: Option<&str>) -> &'static str {
    match status {
        Some("completed") if has_tool_use => "tool_use",
        Some("incomplete") if incomplete_reason == Some("content_filter") => "refusal",
        Some("incomplete")
            if matches!(incomplete_reason, Some("max_output_tokens" | "max_tokens") | None) =>
        {
            "max_tokens"
        }
        _ if has_tool_use => "tool_use",
        _ => "end_turn",
    }
}

/// Anthropic Messages 请求体 → OpenAI Responses 请求体。
pub fn anthropic_to_openai_responses(body: &Value) -> Result<Value> {
    anthropic_to_openai_responses_inner(body, false)
}

fn anthropic_to_openai_responses_inner(body: &Value, is_codex_oauth: bool) -> Result<Value> {
    let mut result = Map::new();

    if let Some(model) = body.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        result.insert("model".into(), json!(model));
    }

    // system → instructions
    if let Some(system) = body.get("system") {
        let instructions = if let Some(text) = system.as_str() {
            text.to_string()
        } else if let Some(arr) = system.as_array() {
            arr.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            String::new()
        };
        if !instructions.is_empty() {
            result.insert("instructions".into(), json!(instructions));
        }
    }

    // messages → input（tool_use/tool_result 提升为独立顶层 item）
    let mut input = Vec::new();
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            let text_type = if role == "assistant" { "output_text" } else { "input_text" };
            match msg.get("content") {
                Some(Value::String(text)) => {
                    input.push(json!({
                        "role": role,
                        "content": [{ "type": text_type, "text": text }]
                    }));
                }
                Some(Value::Array(blocks)) => {
                    let mut parts = Vec::new();
                    let mut tool_media_parts = Vec::new();
                    let flush_user_media_and_parts =
                        |input: &mut Vec<Value>, tool_media_parts: &mut Vec<Value>, parts: &mut Vec<Value>, role: &str| {
                            if !tool_media_parts.is_empty() && !parts.is_empty() && role == "user" {
                                let mut combined = std::mem::take(tool_media_parts);
                                combined.append(parts);
                                input.push(json!({ "role": "user", "content": combined }));
                            } else {
                                if !tool_media_parts.is_empty() {
                                    input.push(json!({ "role": "user", "content": std::mem::take(tool_media_parts) }));
                                }
                                if !parts.is_empty() {
                                    input.push(json!({ "role": role, "content": std::mem::take(parts) }));
                                }
                            }
                        };
                    for block in blocks {
                        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                        match block_type {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    parts.push(json!({ "type": text_type, "text": text }));
                                }
                            }
                            "image" => {
                                if let Some(img) = convert_image_block_responses(block) {
                                    parts.push(img);
                                }
                            }
                            "tool_use" => {
                                flush_user_media_and_parts(&mut input, &mut tool_media_parts, &mut parts, role);
                                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                                let arguments = block
                                    .get("input")
                                    .and_then(|v| serde_json::to_string(v).ok())
                                    .unwrap_or_else(|| "{}".into());
                                input.push(json!({
                                    "type": "function_call",
                                    "call_id": id,
                                    "name": name,
                                    "arguments": arguments,
                                }));
                            }
                            "tool_result" => {
                                if !parts.is_empty() {
                                    flush_user_media_and_parts(&mut input, &mut tool_media_parts, &mut parts, role);
                                }
                                let call_id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let is_err = is_tool_result_error(block);
                                let output = if is_codex_oauth {
                                    let mut out = tool_result_to_responses_output(block.get("content"));
                                    if is_err {
                                        match out {
                                            Value::String(s) => {
                                                out = Value::String(annotate_tool_error_text(s, true));
                                            }
                                            Value::Array(mut arr) => {
                                                arr.insert(0, json!({ "type": "input_text", "text": "[Tool Error]" }));
                                                out = Value::Array(arr);
                                            }
                                            _ => {}
                                        }
                                    }
                                    out
                                } else {
                                    // 通用 OpenAI Responses 上游（如 SubQ 等）可能拒绝 function_call_output.output 为数组，
                                    // 仅留纯字符串，提取出的图片集中放到全部并列 tool_result 之后的 user 消息里。
                                    let (content_str, images) =
                                        split_tool_result_images(block.get("content"), convert_image_block_responses);
                                    if !images.is_empty() {
                                        tool_media_parts.push(json!({
                                            "type": "input_text",
                                            "text": format!("[media output of tool call {call_id}]"),
                                        }));
                                        tool_media_parts.extend(images);
                                    }
                                    Value::String(annotate_tool_error_text(content_str, is_err))
                                };
                                input.push(json!({
                                    "type": "function_call_output",
                                    "call_id": call_id,
                                    "output": output,
                                }));
                            }
                            "thinking" | "redacted_thinking" | "server_tool_use" => {}
                            "web_search_tool_result" => {
                                let summary = summarize_web_search_result_block(block);
                                if !summary.is_empty() {
                                    parts.push(json!({ "type": text_type, "text": summary }));
                                }
                            }
                            _ => {}
                        }
                    }
                    flush_user_media_and_parts(&mut input, &mut tool_media_parts, &mut parts, role);
                }
                _ => {}
            }
        }
    }
    result.insert("input".into(), Value::Array(input));

    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let effort = anthropic_effort(body);
    let omit_sampling = is_o_series(model) || (supports_openai_reasoning_effort(model) && effort.is_some());

    // max_tokens → max_output_tokens（低于 16 的正整数抬到 16）
    if let Some(v) = body.get("max_tokens").filter(|v| !v.is_null()) {
        let mapped = match v.as_u64() {
            Some(n) if (1..RESPONSES_MIN_MAX_OUTPUT_TOKENS).contains(&n) => json!(RESPONSES_MIN_MAX_OUTPUT_TOKENS),
            _ => v.clone(),
        };
        result.insert("max_output_tokens".into(), mapped);
    }

    if !omit_sampling {
        if let Some(v) = body.get("temperature").filter(|v| !v.is_null()) {
            result.insert("temperature".into(), v.clone());
        }
        if let Some(v) = body.get("top_p").filter(|v| !v.is_null()) {
            result.insert("top_p".into(), v.clone());
        }
    }
    if let Some(v) = body.get("stream").filter(|v| !v.is_null()) {
        result.insert("stream".into(), v.clone());
    }

    // tools（普通函数扁平结构 + Anthropic 托管 web_search → Responses web_search）
    let mut web_search_names: Vec<&str> = Vec::new();
    let mut has_web_search = false;
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut resp_tools: Vec<Value> = Vec::new();
        for t in tools {
            if is_anthropic_web_search_tool(t) {
                if let Some(name) = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    web_search_names.push(name);
                }
                if !has_web_search {
                    has_web_search = true;
                    resp_tools.push(build_responses_web_search_tool(t, is_codex_oauth));
                }
                continue;
            }
            let Some(name) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            let mut tool = Map::new();
            tool.insert("type".into(), json!("function"));
            tool.insert("name".into(), json!(name));
            tool.insert("strict".into(), json!(false));
            if let Some(desc) = t.get("description").and_then(Value::as_str)
                && !desc.is_empty()
            {
                tool.insert("description".into(), json!(desc));
            }
            let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
            tool.insert("parameters".into(), clean_schema(schema, true));
            resp_tools.push(Value::Object(tool));
        }
        // Codex OAuth 强制指定 web_search 时，tool_choice 需降级为 "required"，同时过滤无关工具避免误调
        let forced_ws = is_codex_oauth
            && body
                .get("tool_choice")
                .and_then(Value::as_object)
                .filter(|o| o.get("type").and_then(Value::as_str) == Some("tool"))
                .and_then(|o| o.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|n| web_search_names.contains(&n));
        if forced_ws {
            resp_tools.retain(|t| t.get("type").and_then(Value::as_str) == Some("web_search"));
        }
        if !resp_tools.is_empty() {
            result.insert("tools".into(), Value::Array(resp_tools));
        }
    }

    if has_web_search {
        let mut includes: Vec<Value> = body
            .get("include")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !includes.iter().any(|v| v.as_str() == Some("web_search_call.action.sources")) {
            includes.push(json!("web_search_call.action.sources"));
        }
        result.insert("include".into(), Value::Array(includes));
    }

    let tools_explicitly_empty = body.get("tools").and_then(Value::as_array).is_some() && !result.contains_key("tools");
    if !tools_explicitly_empty {
        if let Some(tc) = body
            .get("tool_choice")
            .and_then(|tc| map_tool_choice_responses(tc, &web_search_names, is_codex_oauth))
        {
            result.insert("tool_choice".into(), tc);
        }
        if body.pointer("/tool_choice/disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
            result.insert("parallel_tool_calls".into(), json!(false));
        }
    }

    if is_codex_oauth || supports_openai_reasoning_effort(model) {
        let mut reasoning = Map::new();
        if let Some(effort) = effort {
            reasoning.insert("effort".into(), json!(openai_responses_effort(model, effort)));
        }
        // 只为客户端启用思考的流式请求订阅摘要。Codex 非流式请求在上游也会强制走 SSE。
        if request_thinking_summary(body) {
            reasoning.insert("summary".into(), json!("auto"));
        }
        if !reasoning.is_empty() {
            result.insert("reasoning".into(), Value::Object(reasoning));
        }
    }

    Ok(Value::Object(result))
}

/// Anthropic Messages 请求体 → ChatGPT Codex OAuth (`chatgpt.com/backend-api/codex/responses`) 请求体。
/// 遵循 ChatGPT 消费级后端约束（参考 cc-switch 与 sub2api）：
/// - `store: false`、`stream: true`、`include` 含 `reasoning.encrypted_content`
/// - 删除上游拒绝的参数（`max_output_tokens` / `temperature` / `top_p` 等）
/// - 兜底必填字段 `instructions` / `tools` / `parallel_tool_calls`
pub fn anthropic_to_codex_oauth_responses(body: &Value) -> Result<Value> {
    let mut req = anthropic_to_openai_responses_inner(body, true)?;
    if let Some(obj) = req.as_object_mut() {
        obj.insert("store".into(), json!(false));
        obj.insert("stream".into(), json!(true));

        let mut includes: Vec<Value> = obj
            .get("include")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| body.get("include").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        if !includes.iter().any(|v| v.as_str() == Some("reasoning.encrypted_content")) {
            includes.push(json!("reasoning.encrypted_content"));
        }
        obj.insert("include".into(), Value::Array(includes));

        for unsupported in [
            "max_output_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "frequency_penalty",
            "presence_penalty",
            "stream_options",
            "truncation",
            "stop_sequences",
            "metadata",
            "user",
        ] {
            obj.remove(unsupported);
        }

        obj.entry("instructions".to_string()).or_insert_with(|| json!(""));
        obj.entry("tools".to_string()).or_insert_with(|| json!([]));
        obj.entry("parallel_tool_calls".to_string()).or_insert_with(|| json!(true));
    }
    Ok(req)
}

/// Anthropic Messages 请求体 → OpenAI SIWC (`https://api.openai.com/v1/responses`) 请求体。
/// 遵循官方 Sign in with ChatGPT Preview 限制（https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations）：
/// - 强制 `store: false` 与 `stream: true`
/// - `input` 中不允许显式 `role: "system"` 项，统一转为 `developer`
/// - 移除所有 Preview 不支持的顶层参数（`max_output_tokens`、`temperature`、`top_p`、`truncation`、`metadata`、`user` 等）
pub fn anthropic_to_siwc_responses(body: &Value) -> Result<Value> {
    let mut req = anthropic_to_openai_responses_inner(body, false)?;
    if let Some(obj) = req.as_object_mut() {
        obj.insert("store".into(), json!(false));
        obj.insert("stream".into(), json!(true));

        if let Some(input) = obj.get_mut("input").and_then(Value::as_array_mut) {
            for item in input {
                if item.get("role").and_then(Value::as_str) == Some("system") {
                    item["role"] = json!("developer");
                }
            }
        }

        for unsupported in [
            "background",
            "conversation",
            "max_output_tokens",
            "max_completion_tokens",
            "max_tool_calls",
            "metadata",
            "moderation",
            "multi_agent",
            "previous_response_id",
            "prompt",
            "prompt_cache_retention",
            "safety_identifier",
            "service_tier",
            "temperature",
            "top_logprobs",
            "top_p",
            "truncation",
            "user",
            "frequency_penalty",
            "presence_penalty",
            "stream_options",
            "stop_sequences",
        ] {
            obj.remove(unsupported);
        }
    }
    Ok(req)
}

/// 将 Responses SSE 字节流收集为单个 Anthropic Messages 非流式 JSON 响应。
/// 用于 ChatGPT Codex OAuth 上游强制流式，但客户端（如分类器 / 标题生成）请求非流式的场景。
pub fn collect_responses_sse_to_anthropic(bytes: &[u8]) -> Result<Value> {
    collect_responses_sse_to_anthropic_with_web_search(bytes, None)
}

/// 从 Responses SSE 事件提取 function_call item 的追踪键（优先 item_id / item.id，次之 output_index）。
fn responses_event_item_key(v: &Value, item: Option<&Value>) -> Option<String> {
    if let Some(id) = item
        .and_then(|i| i.get("id"))
        .or_else(|| v.get("item_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }
    v.get("output_index").and_then(Value::as_u64).map(|idx| format!("idx:{idx}"))
}

pub fn collect_responses_sse_to_anthropic_with_web_search(bytes: &[u8], web_search_name: Option<&str>) -> Result<Value> {
    let mut completed: Option<Value> = None;
    let mut id = String::new();
    let mut model = String::new();
    let mut collected_text = String::new();
    let mut emitted_text_parts: HashSet<(String, u64)> = HashSet::new();
    // 按 item_key 追踪并行 function_call，避免并行参数串写或无 added 直接 done 时丢失
    struct CollectedTool {
        call_id: String,
        name: String,
        args: String,
    }
    let mut tool_order: Vec<String> = Vec::new();
    let mut tools_by_key: HashMap<String, CollectedTool> = HashMap::new();
    let mut web_searches: Vec<Value> = Vec::new();
    let mut annotations: Vec<Value> = Vec::new();
    let mut usage: Option<Value> = None;
    let mut status: Option<String> = None;
    let mut incomplete_reason: Option<String> = None;
    let mut sse_error: Option<String> = None;

    let mut lines = SseLineBuffer::new();
    let mut handle = |current_event: &str, data: &str| -> bool {
        if data.is_empty() || data == "[DONE]" {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return false;
        };
        let ev = v
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(current_event);
        match ev {
            "response.created" => {
                let r = v.get("response").unwrap_or(&v);
                if id.is_empty()
                    && let Some(s) = r.get("id").and_then(Value::as_str)
                {
                    id = s.to_string();
                }
                if model.is_empty()
                    && let Some(s) = r.get("model").and_then(Value::as_str)
                {
                    model = s.to_string();
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str)
                    && !d.is_empty()
                {
                    let pk = (
                        v.get("item_id").and_then(Value::as_str).unwrap_or("").to_string(),
                        v.get("content_index").and_then(Value::as_u64).unwrap_or(0),
                    );
                    emitted_text_parts.insert(pk);
                    collected_text.push_str(d);
                }
            }
            "response.output_text.done" | "response.refusal.done" => {
                if let Some(t) = v.get("text").or_else(|| v.get("refusal")).and_then(Value::as_str)
                    && !t.is_empty()
                {
                    let pk = (
                        v.get("item_id").and_then(Value::as_str).unwrap_or("").to_string(),
                        v.get("content_index").and_then(Value::as_u64).unwrap_or(0),
                    );
                    if emitted_text_parts.insert(pk) {
                        collected_text.push_str(t);
                    }
                }
            }
            "response.output_text.annotation.added" => {
                if let Some(ann) = v.get("annotation") {
                    annotations.push(ann.clone());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let key = responses_event_item_key(&v, Some(item))
                        .unwrap_or_else(|| format!("seq:{}", tool_order.len()));
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    if !tools_by_key.contains_key(&key) {
                        tool_order.push(key.clone());
                    }
                    tools_by_key.insert(key, CollectedTool { call_id, name, args: String::new() });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("web_search_call") => web_searches.push(item.clone()),
                        Some("function_call") => {
                            let key = responses_event_item_key(&v, Some(item))
                                .unwrap_or_else(|| format!("seq:{}", tool_order.len()));
                            let entry = tools_by_key.entry(key.clone()).or_insert_with(|| {
                                tool_order.push(key);
                                CollectedTool {
                                    call_id: String::new(),
                                    name: String::new(),
                                    args: String::new(),
                                }
                            });
                            if entry.call_id.is_empty()
                                && let Some(cid) = item
                                    .get("call_id")
                                    .or_else(|| item.get("id"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            {
                                entry.call_id = cid.to_string();
                            }
                            if entry.name.is_empty()
                                && let Some(n) = item.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                            {
                                entry.name = n.to_string();
                            }
                            if entry.args.is_empty()
                                && let Some(a) = item.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty())
                            {
                                entry.args.push_str(a);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str) {
                    let key = responses_event_item_key(&v, None)
                        .filter(|k| tools_by_key.contains_key(k))
                        .or_else(|| tool_order.last().cloned());
                    if let Some(k) = key
                        && let Some(t) = tools_by_key.get_mut(&k)
                    {
                        t.args.push_str(d);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(args) = v.get("arguments").and_then(Value::as_str) {
                    let key = responses_event_item_key(&v, None)
                        .filter(|k| tools_by_key.contains_key(k))
                        .or_else(|| tool_order.last().cloned());
                    if let Some(k) = key
                        && let Some(t) = tools_by_key.get_mut(&k)
                        && t.args.is_empty()
                    {
                        t.args.push_str(args);
                    }
                }
            }
            "response.completed" | "response.done" | "response.incomplete" | "response.failed"
            | "response.cancelled" => {
                let r = v.get("response").cloned().unwrap_or_else(|| v.clone());
                if let Some(s) = r.get("status").and_then(Value::as_str) {
                    status = Some(s.to_string());
                } else if ev == "response.incomplete" {
                    status = Some("incomplete".to_string());
                } else if ev == "response.cancelled" {
                    status = Some("cancelled".to_string());
                }
                if let Some(reason) = r.pointer("/incomplete_details/reason").and_then(Value::as_str) {
                    incomplete_reason = Some(reason.to_string());
                }
                if let Some(u) = r.get("usage").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
                    usage = Some(u.clone());
                }
                completed = Some(r);
            }
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .unwrap_or("上游 SSE 返回错误");
                sse_error = Some(msg.to_string());
                return true;
            }
            _ => {}
        }
        false
    };
    if let Err(msg) = lines.push(bytes, &mut handle) {
        bail!("{msg}");
    }
    lines.flush(&mut handle);
    if let Some(msg) = sse_error {
        bail!("{msg}");
    }

    let has_collected = !collected_text.is_empty() || !tool_order.is_empty() || !web_searches.is_empty();
    if let Some(resp) = completed {
        let is_err_status = matches!(resp.get("status").and_then(Value::as_str), Some("failed" | "cancelled"))
            || resp.get("error").is_some_and(|e| !e.is_null());
        let has_non_empty_output = resp.get("output").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let has_any_output = resp.get("output").and_then(Value::as_array).is_some();
        if is_err_status || has_non_empty_output || (has_any_output && !has_collected) {
            return openai_responses_to_anthropic_with_web_search(&resp, web_search_name);
        }
    }

    let ws_name = web_search_name.filter(|s| !s.is_empty()).unwrap_or("web_search");
    let ann_results = responses_web_search_results_from_annotations(&annotations);
    let mut content = Vec::new();
    let ws_count = web_searches.len() as u64;
    let last_ok_ws_idx = web_searches
        .iter()
        .enumerate()
        .rev()
        .find(|(_, item)| responses_web_search_error(item).is_none())
        .map(|(i, _)| i);
    for (idx, item) in web_searches.iter().enumerate() {
        let sid = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("srvtoolu_{idx}"));
        let input = responses_web_search_action_input(item);
        let result_content = if let Some(err) = responses_web_search_error(item) {
            err
        } else {
            let mut results = responses_web_search_results_from_action(item);
            if last_ok_ws_idx == Some(idx) {
                merge_web_search_results(&mut results, ann_results.clone());
            }
            Value::Array(results)
        };
        content.push(json!({
            "type": "server_tool_use",
            "id": sid,
            "name": ws_name,
            "input": input,
        }));
        content.push(json!({
            "type": "web_search_tool_result",
            "tool_use_id": sid,
            "content": result_content,
        }));
    }
    if !collected_text.is_empty() {
        content.push(json!({ "type": "text", "text": collected_text }));
    }
    let has_tool_use = !tool_order.is_empty();
    for (idx, key) in tool_order.into_iter().enumerate() {
        let Some(t) = tools_by_key.remove(&key) else { continue };
        let cid = if t.call_id.is_empty() { format!("call_{idx}") } else { t.call_id };
        let input = serde_json::from_str::<Value>(&t.args)
            .ok()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        content.push(json!({
            "type": "tool_use",
            "id": cid,
            "name": t.name,
            "input": input,
        }));
    }
    let stop_reason = map_responses_stop_reason(status.as_deref(), has_tool_use, incomplete_reason.as_deref());
    let mut out_usage = map_responses_usage(usage.as_ref());
    attach_web_search_usage(&mut out_usage, ws_count);
    Ok(json!({
        "id": ensure_msg_id(&id),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": out_usage,
    }))
}

/// OpenAI Responses 非流式响应 → Anthropic Messages 响应。
pub fn openai_responses_to_anthropic(body: &Value) -> Result<Value> {
    openai_responses_to_anthropic_with_web_search(body, None)
}

pub fn openai_responses_to_anthropic_with_web_search(body: &Value, web_search_name: Option<&str>) -> Result<Value> {
    let status = body.get("status").and_then(Value::as_str);
    if matches!(status, Some("failed" | "cancelled")) || body.get("error").is_some_and(|e| !e.is_null()) {
        let msg = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| body.get("error").and_then(Value::as_str))
            .unwrap_or("Responses 上游返回失败状态");
        bail!("{msg}");
    }

    let Some(output) = body.get("output").and_then(Value::as_array) else {
        bail!("OpenAI Responses 响应里没有 output");
    };

    // 先收集 message 里的 url_citation 注解，补全 web_search_call 缺失的标题或回退来源
    let mut citation_results: Vec<Value> = Vec::new();
    let mut last_ok_ws_idx: Option<usize> = None;
    for (idx, item) in output.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("web_search_call") if responses_web_search_error(item).is_none() => {
                last_ok_ws_idx = Some(idx);
            }
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(anns) = part.get("annotations").and_then(Value::as_array) {
                            merge_web_search_results(
                                &mut citation_results,
                                responses_web_search_results_from_annotations(anns),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let ws_name = web_search_name.filter(|s| !s.is_empty()).unwrap_or("web_search");
    let mut content = Vec::new();
    let mut has_tool_use = false;
    let mut web_search_requests: u64 = 0;

    for (idx, item) in output.iter().enumerate() {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        match item_type {
            "web_search_call" => {
                web_search_requests += 1;
                let sid = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("srvtoolu_{idx}"));
                let input = responses_web_search_action_input(item);
                let result_content = if let Some(err) = responses_web_search_error(item) {
                    err
                } else {
                    let mut results = responses_web_search_results_from_action(item);
                    if last_ok_ws_idx == Some(idx) {
                        merge_web_search_results(&mut results, citation_results.clone());
                    }
                    Value::Array(results)
                };
                content.push(json!({
                    "type": "server_tool_use",
                    "id": sid,
                    "name": ws_name,
                    "input": input,
                }));
                content.push(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": sid,
                    "content": result_content,
                }));
            }
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text" | "text") => {
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    content.push(json!({"type": "text", "text": text}));
                                }
                            }
                            Some("refusal") => {
                                if let Some(refusal) = part.get("refusal").and_then(Value::as_str)
                                    && !refusal.is_empty()
                                {
                                    content.push(json!({"type": "text", "text": refusal}));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "function_call" => {
                has_tool_use = true;
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let input = match item.get("arguments") {
                    Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                        Ok(v @ Value::Object(_)) => v,
                        _ => json!({}),
                    },
                    Some(v @ Value::Object(_)) => v.clone(),
                    _ => json!({}),
                };
                content.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": input,
                }));
            }
            // reasoning 丢弃
            _ => {}
        }
    }

    let id = ensure_msg_id(body.get("id").and_then(Value::as_str).unwrap_or(""));
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let incomplete_reason = body.pointer("/incomplete_details/reason").and_then(Value::as_str);
    let stop_reason = map_responses_stop_reason(status, has_tool_use, incomplete_reason);
    let mut usage = map_responses_usage(body.get("usage"));
    attach_web_search_usage(&mut usage, web_search_requests);

    Ok(json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RespActiveBlock {
    Thinking(u32),
    Text { index: u32, had_delta: bool },
    Tool { index: u32, had_delta: bool, item_key: String },
}

#[derive(Default)]
struct RespToolBuf {
    call_id: String,
    name: String,
    args: String,
    started: bool,
    closed: bool,
}

/// 增量 OpenAI Responses SSE → Anthropic SSE 状态机，支持任意 TCP 字节分块。
pub struct ResponsesSseConverter {
    lines: SseLineBuffer,
    strict: bool,
    show_thinking: bool,
    // 当前 reasoning 项中已发送的各段摘要，用于去重多级 done 快照。
    summary_parts: HashMap<u64, String>,
    // 记录已经通过 delta 输出过文本的 (item_id, content_index)，防止 done 重复吐字。
    emitted_text_parts: HashSet<(String, u64)>,
    has_emitted_content: bool,
    // 按 item_key 追踪并行 function_call，活跃工具直出，其余缓冲后按序吐出。
    tool_order: Vec<String>,
    pending_tools: HashMap<String, RespToolBuf>,
    message_id: String,
    model: String,
    web_search_name: String,
    sent_message_start: bool,
    next_block_index: u32,
    active_block: Option<RespActiveBlock>,
    has_tool_use: bool,
    web_search_count: u64,
    emitted_web_search_ids: HashSet<String>,
    pending_web_search_annotations: Vec<Value>,
    stop_reason: Option<&'static str>,
    latest_usage: Option<Value>,
    finished: bool,
    ended_with_error: bool,
}

impl Default for ResponsesSseConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl ResponsesSseConverter {
    pub fn new() -> Self {
        Self::with_web_search_name(None)
    }

    pub fn with_web_search_name(web_search_name: Option<String>) -> Self {
        Self {
            lines: SseLineBuffer::new(),
            strict: false,
            show_thinking: true,
            summary_parts: HashMap::new(),
            emitted_text_parts: HashSet::new(),
            has_emitted_content: false,
            tool_order: Vec::new(),
            pending_tools: HashMap::new(),
            message_id: String::new(),
            model: String::new(),
            web_search_name: web_search_name
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "web_search".to_string()),
            sent_message_start: false,
            next_block_index: 0,
            active_block: None,
            has_tool_use: false,
            web_search_count: 0,
            emitted_web_search_ids: HashSet::new(),
            pending_web_search_annotations: Vec::new(),
            stop_reason: None,
            latest_usage: None,
            finished: false,
            ended_with_error: false,
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut lines = std::mem::take(&mut self.lines);
        let res = lines.push(bytes, |ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        if self.finished {
            lines.clear_all();
        }
        self.lines = lines;
        if let Err(msg) = res {
            out.push(self.error_event(msg));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let mut lines = std::mem::take(&mut self.lines);
        lines.flush(|ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        if !self.finished && !self.ended_with_error {
            if let Some(raw) = lines.take_non_sse_fallback()
                && let Some(err_ev) = extract_non_sse_error_event(&raw, self.strict)
            {
                self.ended_with_error = true;
                self.finished = true;
                out.push(err_ev);
                self.lines = lines;
                return out;
            }
            self.emit_final(&mut out);
        }
        self.lines = lines;
        out
    }

    pub fn error_event(&mut self, msg: String) -> String {
        self.finished = true;
        self.ended_with_error = true;
        stream_failure_event(&msg, false)
    }

    fn process_data(&mut self, current_event: &str, data: &str, out: &mut Vec<String>) {
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.emit_final(out);
            return;
        }
        let v = match parse_sse_data(current_event, data, self.strict) {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(error) => {
                self.finished = true;
                self.ended_with_error = true;
                out.push(error);
                return;
            }
        };
        let event_name = v
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(current_event);
        self.handle_event(event_name, &v, out);
    }

    fn flush_buffered_tools(&mut self, out: &mut Vec<String>) {
        let keys = std::mem::take(&mut self.tool_order);
        let mut remaining = Vec::new();
        for key in keys {
            let should_emit = self
                .pending_tools
                .get(&key)
                .is_some_and(|t| !t.started && (!t.name.is_empty() || !t.args.is_empty() || !t.call_id.is_empty()));
            if !should_emit {
                if self.pending_tools.get(&key).is_some_and(|t| !t.closed) {
                    remaining.push(key);
                }
                continue;
            }
            let extracted = if let Some(t) = self.pending_tools.get_mut(&key) {
                t.started = true;
                t.closed = true;
                let call_id = t.call_id.clone();
                let name = if t.name.is_empty() { "unknown_tool".to_string() } else { t.name.clone() };
                let args = std::mem::take(&mut t.args);
                Some((call_id, name, args))
            } else {
                None
            };
            if let Some((call_id, name, args)) = extracted {
                let idx = self.next_block_index;
                self.next_block_index += 1;
                let call_id = if call_id.is_empty() { format!("call_{idx}") } else { call_id };
                self.has_tool_use = true;
                self.has_emitted_content = true;
                self.emit_message_start(None, out);
                out.push(format_sse(
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": {
                            "type": "tool_use",
                            "id": call_id,
                            "name": name,
                            "input": {}
                        }
                    }),
                ));
                if !args.is_empty() {
                    out.push(input_json_delta(idx, &args));
                }
                out.push(block_stop(idx));
            }
        }
        self.tool_order = remaining;
    }

    fn handle_event(&mut self, event_name: &str, data: &Value, out: &mut Vec<String>) {
        match event_name {
            "response.created" => {
                let resp = data.get("response").unwrap_or(data);
                if self.message_id.is_empty()
                    && let Some(id) = resp.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    self.message_id = ensure_msg_id(id);
                }
                if self.model.is_empty()
                    && let Some(m) = resp.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    self.model = m.to_string();
                }
                self.emit_message_start(resp.get("usage").filter(|u| u.is_object()), out);
            }

            "response.reasoning_summary_text.delta" | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.done" => {
                let part = data["summary_index"].as_u64().unwrap_or(0);
                let is_delta = event_name == "response.reasoning_summary_text.delta";
                let text = if is_delta {
                    data["delta"].as_str()
                } else {
                    data["text"].as_str().or_else(|| data["part"]["text"].as_str())
                };
                if let Some(text) = text {
                    self.emit_summary(part, text, is_delta, out);
                }
            }

            "response.content_part.added" => {
                // 延迟到首个非空 delta 或 done 再开 text 块，避免输出空 text 块
                let part_type = data.pointer("/part/type").and_then(Value::as_str);
                if matches!(part_type, Some("output_text" | "refusal")) {
                    self.emit_message_start(None, out);
                }
            }

            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    let part_key = (
                        data.get("item_id").and_then(Value::as_str).unwrap_or("").to_string(),
                        data.get("content_index").and_then(Value::as_u64).unwrap_or(0),
                    );
                    self.emitted_text_parts.insert(part_key);
                    self.has_emitted_content = true;
                    self.emit_message_start(None, out);
                    let index = match &mut self.active_block {
                        Some(RespActiveBlock::Text { index, had_delta }) => {
                            *had_delta = true;
                            *index
                        }
                        _ => {
                            let i = self.open_text_block(out);
                            if let Some(RespActiveBlock::Text { had_delta, .. }) = &mut self.active_block {
                                *had_delta = true;
                            }
                            i
                        }
                    };
                    out.push(text_delta(index, delta));
                }
            }

            "response.output_text.done" | "response.refusal.done" => {
                let text = data
                    .get("text")
                    .or_else(|| data.get("refusal"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !text.is_empty() {
                    let part_key = (
                        data.get("item_id").and_then(Value::as_str).unwrap_or("").to_string(),
                        data.get("content_index").and_then(Value::as_u64).unwrap_or(0),
                    );
                    let already_sent = self.emitted_text_parts.contains(&part_key)
                        || matches!(&self.active_block, Some(RespActiveBlock::Text { had_delta: true, .. }));
                    if !already_sent {
                        self.emitted_text_parts.insert(part_key);
                        self.has_emitted_content = true;
                        self.emit_message_start(None, out);
                        let index = match &mut self.active_block {
                            Some(RespActiveBlock::Text { index, had_delta }) => {
                                *had_delta = true;
                                *index
                            }
                            _ => {
                                let i = self.open_text_block(out);
                                if let Some(RespActiveBlock::Text { had_delta, .. }) = &mut self.active_block {
                                    *had_delta = true;
                                }
                                i
                            }
                        };
                        out.push(text_delta(index, text));
                    }
                }
            }

            "response.output_text.annotation.added" => {
                if let Some(ann) = data.get("annotation") {
                    merge_web_search_results(
                        &mut self.pending_web_search_annotations,
                        responses_web_search_results_from_annotations(std::slice::from_ref(ann)),
                    );
                }
            }

            "response.content_part.done" => {
                if let Some(anns) = data.pointer("/part/annotations").and_then(Value::as_array) {
                    merge_web_search_results(
                        &mut self.pending_web_search_annotations,
                        responses_web_search_results_from_annotations(anns),
                    );
                }
                if matches!(self.active_block, Some(RespActiveBlock::Text { .. })) {
                    self.close_active_block(out);
                }
            }

            "response.output_item.added" => {
                let Some(item) = data.get("item") else {
                    return;
                };
                if item["type"] == "reasoning" {
                    self.summary_parts.clear();
                } else if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    self.has_tool_use = true;
                    self.has_emitted_content = true;
                    let key = responses_event_item_key(data, Some(item))
                        .unwrap_or_else(|| format!("seq:{}", self.tool_order.len()));
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| format!("call_{}", self.next_block_index));
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();

                    if !self.pending_tools.contains_key(&key) {
                        self.tool_order.push(key.clone());
                    }

                    // 若当前没有活跃的另一个 Tool，立即开启直出；否则缓冲等待
                    if !matches!(self.active_block, Some(RespActiveBlock::Tool { .. })) {
                        self.emit_message_start(None, out);
                        self.close_active_block(out);
                        let idx = self.next_block_index;
                        self.next_block_index += 1;
                        out.push(format_sse(
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": name,
                                    "input": {}
                                }
                            }),
                        ));
                        self.pending_tools.insert(
                            key.clone(),
                            RespToolBuf { call_id, name, args: String::new(), started: true, closed: false },
                        );
                        self.active_block = Some(RespActiveBlock::Tool {
                            index: idx,
                            had_delta: false,
                            item_key: key,
                        });
                    } else {
                        self.pending_tools.insert(
                            key,
                            RespToolBuf { call_id, name, args: String::new(), started: false, closed: false },
                        );
                    }
                }
            }

            "response.function_call_arguments.delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    let key_opt = responses_event_item_key(data, None);
                    let matches_active = match (&self.active_block, key_opt.as_deref()) {
                        (Some(RespActiveBlock::Tool { item_key, .. }), Some(k)) => item_key == k,
                        (Some(RespActiveBlock::Tool { .. }), None) => true,
                        _ => false,
                    };
                    if matches_active {
                        if let Some(RespActiveBlock::Tool { index, had_delta, .. }) = &mut self.active_block {
                            *had_delta = true;
                            let idx = *index;
                            out.push(input_json_delta(idx, delta));
                        }
                    } else if let Some(k) = key_opt {
                        let entry = self.pending_tools.entry(k.clone()).or_insert_with(|| {
                            self.tool_order.push(k);
                            RespToolBuf::default()
                        });
                        if !entry.closed {
                            entry.args.push_str(delta);
                        }
                    }
                }
            }

            "response.function_call_arguments.done" => {
                let key_opt = responses_event_item_key(data, None);
                let matches_active = match (&self.active_block, key_opt.as_deref()) {
                    (Some(RespActiveBlock::Tool { item_key, .. }), Some(k)) => item_key == k,
                    (Some(RespActiveBlock::Tool { .. }), None) => true,
                    _ => false,
                };
                if matches_active {
                    if let Some(RespActiveBlock::Tool { index, had_delta, item_key }) = &mut self.active_block {
                        let idx = *index;
                        let k = item_key.clone();
                        if !*had_delta
                            && let Some(args) = data.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty())
                        {
                            *had_delta = true;
                            out.push(input_json_delta(idx, args));
                        }
                        if let Some(t) = self.pending_tools.get_mut(&k) {
                            t.closed = true;
                        }
                        self.close_active_block(out);
                    }
                } else if let Some(k) = key_opt
                    && let Some(args) = data.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty())
                    && let Some(t) = self.pending_tools.get_mut(&k)
                    && t.args.is_empty()
                {
                    t.args.push_str(args);
                }
            }

            "response.output_item.done" => {
                let item = data.get("item");
                let item_type = item.and_then(|i| i.get("type")).and_then(Value::as_str);
                if item_type == Some("reasoning") {
                    if let Some(parts) = data["item"]["summary"].as_array() {
                        for (i, part) in parts.iter().enumerate() {
                            if let Some(text) = part["text"].as_str() {
                                self.emit_summary(i as u64, text, false, out);
                            }
                        }
                    }
                    self.summary_parts.clear();
                    if matches!(self.active_block, Some(RespActiveBlock::Thinking(_))) {
                        self.close_active_block(out);
                    }
                } else if item_type == Some("function_call") {
                    let key_opt = responses_event_item_key(data, item);
                    let matches_active = match (&self.active_block, key_opt.as_deref()) {
                        (Some(RespActiveBlock::Tool { item_key, .. }), Some(k)) => item_key == k,
                        (Some(RespActiveBlock::Tool { .. }), None) => true,
                        _ => false,
                    };
                    if matches_active {
                        if let Some(RespActiveBlock::Tool { index, had_delta, item_key }) = &mut self.active_block {
                            let idx = *index;
                            let k = item_key.clone();
                            if !*had_delta
                                && let Some(args) = item
                                    .and_then(|i| i.get("arguments"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            {
                                *had_delta = true;
                                out.push(input_json_delta(idx, args));
                            }
                            if let Some(t) = self.pending_tools.get_mut(&k) {
                                t.closed = true;
                            }
                            self.close_active_block(out);
                        }
                    } else if let Some(item) = item {
                        // 兼容无 added 直接发 output_item.done 或并行缓冲中的 function_call
                        let key = key_opt.unwrap_or_else(|| format!("seq:{}", self.tool_order.len()));
                        let entry = self.pending_tools.entry(key.clone()).or_insert_with(|| {
                            self.tool_order.push(key.clone());
                            RespToolBuf::default()
                        });
                        if entry.call_id.is_empty()
                            && let Some(cid) = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                        {
                            entry.call_id = cid.to_string();
                        }
                        if entry.name.is_empty()
                            && let Some(n) = item.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                        {
                            entry.name = n.to_string();
                        }
                        if entry.args.is_empty()
                            && let Some(a) = item.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty())
                        {
                            entry.args.push_str(a);
                        }
                        self.has_tool_use = true;
                        self.has_emitted_content = true;
                        if !entry.started && !matches!(self.active_block, Some(RespActiveBlock::Tool { .. })) {
                            entry.started = true;
                            entry.closed = true;
                            let call_id = if entry.call_id.is_empty() {
                                format!("call_{}", self.next_block_index)
                            } else {
                                entry.call_id.clone()
                            };
                            let name = if entry.name.is_empty() {
                                "unknown_tool".to_string()
                            } else {
                                entry.name.clone()
                            };
                            let args = std::mem::take(&mut entry.args);
                            self.emit_message_start(None, out);
                            self.close_active_block(out);
                            let idx = self.next_block_index;
                            self.next_block_index += 1;
                            out.push(format_sse(
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": idx,
                                    "content_block": {
                                        "type": "tool_use",
                                        "id": call_id,
                                        "name": name,
                                        "input": {}
                                    }
                                }),
                            ));
                            if !args.is_empty() {
                                out.push(input_json_delta(idx, &args));
                            }
                            out.push(block_stop(idx));
                        }
                    }
                } else if item_type == Some("web_search_call") {
                    if let Some(item) = item {
                        self.emit_web_search_item(item, None, out);
                    }
                } else if item_type == Some("message") && matches!(self.active_block, Some(RespActiveBlock::Text { .. })) {
                    self.close_active_block(out);
                }
            }

            "response.completed" | "response.done" | "response.incomplete" => {
                let resp = data.get("response").unwrap_or(data);
                let incomplete = event_name == "response.incomplete";
                let default_status = if incomplete { "incomplete" } else { "completed" };
                let status = resp.get("status").and_then(Value::as_str).unwrap_or(default_status);
                let mut reason = resp.pointer("/incomplete_details/reason").and_then(Value::as_str);
                if self.strict {
                    // 兼容省略 status 的具名终帧；显式失败、未知状态和不明原因的 incomplete 不能兜底成成功。
                    let valid = resp.is_object() && resp.get("status").is_none_or(Value::is_string)
                        && match status {
                            "completed" => !incomplete,
                            "incomplete" => matches!(reason, Some("max_output_tokens" | "max_tokens" | "content_filter" | "refusal")),
                            _ => false,
                        };
                    if !valid {
                        self.finished = true;
                        self.ended_with_error = true;
                        out.push(upstream_sse_error(resp));
                        return;
                    }
                    if reason == Some("refusal") {
                        reason = Some("content_filter");
                    }
                }
                if let Some(output) = resp.get("output").and_then(Value::as_array) {
                    // 收集终态 output 中可能补齐的 url_citation，以及未在 item.done 出现的 web_search_call
                    let mut final_citations = std::mem::take(&mut self.pending_web_search_annotations);
                    for item in output {
                        if item.get("type").and_then(Value::as_str) == Some("message")
                            && let Some(parts) = item.get("content").and_then(Value::as_array)
                        {
                            for part in parts {
                                if let Some(anns) = part.get("annotations").and_then(Value::as_array) {
                                    merge_web_search_results(
                                        &mut final_citations,
                                        responses_web_search_results_from_annotations(anns),
                                    );
                                }
                            }
                        }
                    }
                    let unemitted: Vec<&Value> = output
                        .iter()
                        .filter(|it| it.get("type").and_then(Value::as_str) == Some("web_search_call"))
                        .filter(|it| {
                            it.get("id")
                                .and_then(Value::as_str)
                                .is_none_or(|id| !self.emitted_web_search_ids.contains(id))
                        })
                        .collect();
                    for (i, item) in unemitted.iter().enumerate() {
                        let extra = if i + 1 == unemitted.len() {
                            Some(final_citations.as_slice())
                        } else {
                            None
                        };
                        self.emit_web_search_item(item, extra, out);
                    }

                    // 兜底：若代理跳过 delta 直接发 response.completed，消费 output 中的文本与 function_call
                    if !self.has_emitted_content {
                        for item in output {
                            match item.get("type").and_then(Value::as_str) {
                                Some("message") => {
                                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                                        for part in parts {
                                            let text = match part.get("type").and_then(Value::as_str) {
                                                Some("output_text" | "text") => part.get("text").and_then(Value::as_str),
                                                Some("refusal") => {
                                                    part.get("refusal").or_else(|| part.get("text")).and_then(Value::as_str)
                                                }
                                                _ => None,
                                            };
                                            if let Some(t) = text.filter(|s| !s.is_empty()) {
                                                self.has_emitted_content = true;
                                                self.emit_message_start(None, out);
                                                let idx = match &self.active_block {
                                                    Some(RespActiveBlock::Text { index, .. }) => *index,
                                                    _ => self.open_text_block(out),
                                                };
                                                out.push(text_delta(idx, t));
                                            }
                                        }
                                    }
                                }
                                Some("function_call") => {
                                    self.has_tool_use = true;
                                    self.has_emitted_content = true;
                                    self.emit_message_start(None, out);
                                    self.close_active_block(out);
                                    let idx = self.next_block_index;
                                    self.next_block_index += 1;
                                    let cid = item
                                        .get("call_id")
                                        .or_else(|| item.get("id"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(String::from)
                                        .unwrap_or_else(|| format!("call_{idx}"));
                                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                                    let args = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                                    out.push(format_sse(
                                        "content_block_start",
                                        &json!({
                                            "type": "content_block_start",
                                            "index": idx,
                                            "content_block": {
                                                "type": "tool_use",
                                                "id": cid,
                                                "name": name,
                                                "input": {}
                                            }
                                        }),
                                    ));
                                    if !args.is_empty() {
                                        out.push(input_json_delta(idx, args));
                                    }
                                    out.push(block_stop(idx));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if let Some(u) = resp.get("usage").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
                    merge_anthropic_usage(&mut self.latest_usage, map_responses_usage(Some(u)));
                }
                self.stop_reason = Some(map_responses_stop_reason(Some(status), self.has_tool_use, reason));
                self.emit_final(out);
            }

            "response.failed" | "response.cancelled" | "error" => {
                self.ended_with_error = true;
                self.finished = true;
                let resp = data.get("response").unwrap_or(data);
                let err = resp.get("error").filter(|e| !e.is_null()).unwrap_or(resp);
                let err_type = err
                    .get("type")
                    .or_else(|| err.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or(if event_name == "response.cancelled" { "cancelled" } else { "api_error" });
                let err_msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| err.as_str())
                    .unwrap_or(if event_name == "response.cancelled" {
                        "上游 Responses 请求已取消"
                    } else {
                        "上游 Responses 请求失败"
                    });
                out.push(format_sse(
                    "error",
                    &json!({
                        "type": "error",
                        "error": { "type": err_type, "message": err_msg }
                    }),
                ));
            }

            _ => {}
        }
    }

    fn emit_message_start(&mut self, first_usage: Option<&Value>, out: &mut Vec<String>) {
        if self.sent_message_start {
            return;
        }
        self.sent_message_start = true;
        if self.message_id.is_empty() {
            self.message_id = ensure_msg_id("");
        }
        let u = map_responses_usage(first_usage);
        out.push(format_sse(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": u["input_tokens"],
                        "output_tokens": 0,
                        "cache_read_input_tokens": u["cache_read_input_tokens"],
                    }
                }
            }),
        ));
    }

    fn emit_summary(&mut self, part: u64, text: &str, is_delta: bool, out: &mut Vec<String>) {
        if !self.show_thinking || text.is_empty() {
            return;
        }
        let sent = self.summary_parts.entry(part).or_default();
        let delta = if is_delta { text } else { text.strip_prefix(sent.as_str()).unwrap_or("") };
        if delta.is_empty() {
            return;
        }
        let new_part = sent.is_empty();
        sent.push_str(delta);
        self.emit_message_start(None, out);
        let index = match self.active_block {
            Some(RespActiveBlock::Thinking(i)) => {
                if new_part {
                    out.push(thinking_delta(i, "\n\n"));
                }
                i
            }
            _ => {
                self.close_active_block(out);
                let i = self.next_block_index;
                self.next_block_index += 1;
                self.active_block = Some(RespActiveBlock::Thinking(i));
                out.push(thinking_start(i));
                i
            }
        };
        out.push(thinking_delta(index, delta));
    }

    fn open_text_block(&mut self, out: &mut Vec<String>) -> u32 {
        self.close_active_block(out);
        let idx = self.next_block_index;
        self.next_block_index += 1;
        out.push(text_block_start(idx));
        self.active_block = Some(RespActiveBlock::Text { index: idx, had_delta: false });
        idx
    }

    fn close_active_block(&mut self, out: &mut Vec<String>) {
        if let Some(active) = self.active_block.take() {
            let idx = match active {
                RespActiveBlock::Thinking(index)
                | RespActiveBlock::Text { index, .. }
                | RespActiveBlock::Tool { index, .. } => index,
            };
            out.push(block_stop(idx));
        }
    }

    fn emit_web_search_item(&mut self, item: &Value, extra_results: Option<&[Value]>, out: &mut Vec<String>) {
        let sid = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("srvtoolu_{}", self.web_search_count));
        if !self.emitted_web_search_ids.insert(sid.clone()) {
            return;
        }
        self.web_search_count += 1;
        self.has_emitted_content = true;

        self.emit_message_start(None, out);
        self.close_active_block(out);

        let input = responses_web_search_action_input(item);
        let use_idx = self.next_block_index;
        self.next_block_index += 1;
        out.push(format_sse(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": use_idx,
                "content_block": {
                    "type": "server_tool_use",
                    "id": sid,
                    "name": self.web_search_name,
                    "input": {}
                }
            }),
        ));
        let partial = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
        if partial != "{}" {
            out.push(input_json_delta(use_idx, &partial));
        }
        out.push(block_stop(use_idx));

        let result_content = if let Some(err) = responses_web_search_error(item) {
            err
        } else {
            let mut results = responses_web_search_results_from_action(item);
            if let Some(extra) = extra_results {
                merge_web_search_results(&mut results, extra.to_vec());
            }
            Value::Array(results)
        };
        let res_idx = self.next_block_index;
        self.next_block_index += 1;
        out.push(format_sse(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": res_idx,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": sid,
                    "content": result_content
                }
            }),
        ));
        out.push(block_stop(res_idx));
    }

    fn emit_final(&mut self, out: &mut Vec<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.strict && self.stop_reason.is_none() {
            self.ended_with_error = true;
            out.push(stream_failure_event("上游 Responses 流提前结束，未收到有效终态事件", true));
            return;
        }
        if !self.sent_message_start {
            self.emit_message_start(None, out);
        }
        self.close_active_block(out);
        self.flush_buffered_tools(out);
        let mut usage = self.latest_usage.clone().unwrap_or_else(|| map_responses_usage(None));
        attach_web_search_usage(&mut usage, self.web_search_count);
        let stop_reason = self.stop_reason.unwrap_or(if self.has_tool_use { "tool_use" } else { "end_turn" });
        out.push(format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": usage
            }),
        ));
        out.push(format_sse("message_stop", &json!({"type": "message_stop"})));
    }
}

/// 将上游 OpenAI Responses SSE 字节流实时转为 Anthropic SSE 字节流（边收边发）。
pub fn openai_responses_sse_to_anthropic_sse<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    openai_responses_sse_to_anthropic_sse_with_web_search(upstream, None)
}

pub fn openai_responses_sse_to_anthropic_sse_with_web_search<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    web_search_name: Option<String>,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    openai_responses_sse_to_anthropic_sse_with_options(upstream, web_search_name, true)
}

pub fn openai_responses_sse_to_anthropic_sse_with_options<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    web_search_name: Option<String>,
    show_thinking: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    openai_responses_sse_bufferable(upstream, web_search_name, show_thinking, false)
}

pub(crate) fn openai_responses_sse_bufferable<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    web_search_name: Option<String>,
    show_thinking: bool,
    strict: bool,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    let events = async_stream::stream! {
        let mut conv = ResponsesSseConverter::with_web_search_name(web_search_name);
        conv.strict = strict;
        conv.show_thinking = show_thinking;
        tokio::pin!(upstream);

        while let Some(item) = upstream.next().await {
            match item {
                Ok(bytes) => {
                    if let Some(chunk) = concat_events_bytes(conv.push_bytes(&bytes)) {
                        yield Ok(chunk);
                    }
                    if conv.finished {
                        return;
                    }
                }
                Err(e) => {
                    yield Ok(Bytes::from(stream_failure_event(&format!("上游流读取失败：{e}"), strict)));
                    return;
                }
            }
        }

        if let Some(chunk) = concat_events_bytes(conv.finish()) {
            yield Ok(chunk);
        }
    };
    sse_keepalive_inner(events, Some(SSE_KEEPALIVE), Some(SSE_STREAM_IDLE_TIMEOUT), strict)
}

// ---------- Google Gemini Native API 转换 ----------

const GEMINI_SYNTH_ID_PREFIX: &str = "gemini_synth_";
const GEMINI_SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
/// 仅对 Gemini / Antigravity 响应产出的 thoughtSignature 加专属前缀封装后写入 Anthropic `thinking.signature`，
/// 回传时仅识别并剥离该前缀还原，防止跨卡切换（Claude ↔ Gemini）把 Anthropic 原生签名错发给 Gemini 触发 400。
const GEMINI_THOUGHT_SIG_PREFIX: &str = "clade_gemini_sig:";

fn encode_gemini_thought_signature(raw: &str) -> String {
    if raw.starts_with(GEMINI_THOUGHT_SIG_PREFIX) {
        raw.to_string()
    } else {
        format!("{GEMINI_THOUGHT_SIG_PREFIX}{raw}")
    }
}

fn decode_gemini_thought_signature(sig: &str) -> Option<&str> {
    sig.strip_prefix(GEMINI_THOUGHT_SIG_PREFIX).filter(|s| !s.is_empty())
}

/// 从单个 Gemini part 中提取非空 `thoughtSignature` / `thought_signature`。
fn extract_gemini_part_thought_signature(part: &Value) -> Option<&str> {
    part.get("thoughtSignature")
        .or_else(|| part.get("thought_signature"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// 从一组 Gemini parts 中提取本轮有效 `thoughtSignature`：
/// 优先取首个带签名的 `functionCall` part（符合 Gemini 3/4 并行工具调用规范），
/// 否则取最后一个带签名的 part（`thought: true` 或普通 `text` 等 part）。
/// 返回 `(是否来自 functionCall, 原始签名)`。
fn extract_gemini_parts_thought_signature(parts: &[Value]) -> Option<(bool, &str)> {
    if let Some(sig) = parts
        .iter()
        .filter(|p| p.get("functionCall").is_some())
        .find_map(extract_gemini_part_thought_signature)
    {
        return Some((true, sig));
    }
    parts
        .iter()
        .rev()
        .find_map(extract_gemini_part_thought_signature)
        .map(|sig| (false, sig))
}

fn synth_gemini_tool_id() -> String {
    format!("{GEMINI_SYNTH_ID_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

fn is_synth_gemini_tool_id(id: &str) -> bool {
    id.starts_with(GEMINI_SYNTH_ID_PREFIX)
}

/// 判断模型名是否归属 Gemini 系列（零分配）。
fn is_gemini_model(model: &str) -> bool {
    starts_with_ignore_ascii_case(bare_model_name(model), "gemini-")
}

/// 判断模型名是否属于 Gemini 3 及以上（多轮无签名 tool call 需补 skip_thought_signature_validator）。
pub(crate) fn requires_gemini_thought_signature(model: &str) -> bool {
    let name = bare_model_name(model);
    if !starts_with_ignore_ascii_case(name, "gemini-") {
        return false;
    }
    let rest = &name["gemini-".len()..];
    let ver = rest.split('-').next().unwrap_or(rest);
    let major = ver.split('.').next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    major >= 3
}

/// 判断 schema 是否包含 Gemini `parameters`（受限 OpenAPI 子集）不支持的关键字，需要走 `parametersJsonSchema`。
fn needs_gemini_json_schema(schema: &Value) -> bool {
    match schema {
        Value::Object(obj) => {
            if obj.get("type").and_then(Value::as_str) == Some("object") && !obj.contains_key("properties") {
                return true;
            }
            obj.iter().any(|(k, v)| match k.as_str() {
                "type" => v.is_array() || v.as_str() == Some("null"),
                "format" => !matches!(
                    v.as_str(),
                    Some("enum" | "date-time" | "float" | "double" | "int32" | "int64")
                ),
                "enum" => v.as_array().is_none_or(|a| !a.iter().all(Value::is_string)),
                "title" | "description" | "nullable" | "maxItems" | "minItems"
                | "required" | "minProperties" | "maxProperties" | "minLength" | "maxLength"
                | "pattern" | "example" | "propertyOrdering" | "default" | "minimum" | "maximum" => false,
                "properties" => v.as_object().is_none_or(|m| m.values().any(needs_gemini_json_schema)),
                "items" => !v.is_object() || needs_gemini_json_schema(v),
                "anyOf" => v.as_array().is_none_or(|a| a.iter().any(needs_gemini_json_schema)),
                _ => true,
            })
        }
        Value::Array(arr) => arr.iter().any(needs_gemini_json_schema),
        _ => false,
    }
}

pub(crate) fn build_gemini_function_declaration(name: &str, description: Option<&str>, input_schema: Value) -> Value {
    let mut schema = clean_schema(input_schema, true);
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$id");
        if obj.get("type").and_then(Value::as_str) == Some("object") && !obj.contains_key("properties") {
            obj.insert("properties".into(), json!({}));
        }
    }
    let mut decl = Map::new();
    decl.insert("name".into(), json!(name));
    decl.insert("description".into(), json!(description.unwrap_or("")));
    if needs_gemini_json_schema(&schema) {
        decl.insert("parametersJsonSchema".into(), schema);
    } else {
        decl.insert("parameters".into(), schema);
    }
    Value::Object(decl)
}

fn map_gemini_tool_choice(tc: &Value) -> Option<Value> {
    let cfg = match tc {
        Value::String(s) => match s.as_str() {
            "auto" => json!({"mode": "AUTO"}),
            "any" => json!({"mode": "ANY"}),
            "none" => json!({"mode": "NONE"}),
            _ => return None,
        },
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str)? {
            "auto" => json!({"mode": "AUTO"}),
            "any" => json!({"mode": "ANY"}),
            "none" => json!({"mode": "NONE"}),
            "tool" => {
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                json!({"mode": "ANY", "allowedFunctionNames": [name]})
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(json!({"functionCallingConfig": cfg}))
}

/// 同轮各帧可能只报告部分累计计数，先合并原始字段，再扣除缓存、计入思考。
fn merge_gemini_usage(slot: &mut Option<Value>, incoming: &Value) {
    let usage = slot.get_or_insert_with(|| json!({}));
    // 尾帧只更新总数时，不能让早期候选计数挡住 total - prompt 的回退计算。
    if incoming.get("candidatesTokenCount").and_then(Value::as_u64).is_none()
        && let Some(total) = incoming.get("totalTokenCount").and_then(Value::as_u64)
        && total > usage["totalTokenCount"].as_u64().unwrap_or(0)
    {
        usage.as_object_mut().unwrap().remove("candidatesTokenCount");
    }
    for key in [
        "promptTokenCount",
        "cachedContentTokenCount",
        "candidatesTokenCount",
        "thoughtsTokenCount",
        "totalTokenCount",
    ] {
        if let Some(n) = incoming.get(key).and_then(Value::as_u64)
            && (n > 0 || usage.get(key).is_none())
        {
            usage[key] = json!(n);
        }
    }
}

fn map_gemini_usage(usage: Option<&Value>) -> Value {
    let prompt = usage.and_then(|u| u.get("promptTokenCount")).and_then(Value::as_u64).unwrap_or(0);
    let thoughts = usage.and_then(|u| u.get("thoughtsTokenCount")).and_then(Value::as_u64).unwrap_or(0);
    // Gemini 2.5/3/4 的 candidatesTokenCount 不包含思考 token，而 Anthropic output_tokens 包含 thinking tokens。
    let output = usage
        .and_then(|u| u.get("candidatesTokenCount"))
        .and_then(Value::as_u64)
        .map(|c| c.saturating_add(thoughts))
        .unwrap_or_else(|| {
            usage
                .and_then(|u| u.get("totalTokenCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_sub(prompt)
        });
    let output = output.max(thoughts);
    let cached = usage.and_then(|u| u.get("cachedContentTokenCount")).and_then(Value::as_u64).unwrap_or(0);
    // Gemini 的 promptTokenCount 包含 cachedContentTokenCount，Anthropic 的 input_tokens 仅计未命中缓存部分。
    json!({
        "input_tokens": prompt.saturating_sub(cached),
        "output_tokens": output,
        "cache_read_input_tokens": cached,
    })
}

fn map_gemini_stop_reason(reason: Option<&str>, has_tool_use: bool, blocked: bool) -> &'static str {
    if blocked {
        return "refusal";
    }
    match reason {
        Some("MAX_TOKENS") => "max_tokens",
        Some("SAFETY" | "RECITATION" | "SPII" | "BLOCKLIST" | "PROHIBITED_CONTENT") => "refusal",
        _ if has_tool_use => "tool_use",
        _ => "end_turn",
    }
}

/// 合并连续多条均带 tool_result 的 user 消息，满足 Gemini「functionCall 后紧跟单条含全部 functionResponse 的 user turn」约束。
/// 绝大多数无需合并的请求零拷贝直接借用原切片。
fn coalesce_gemini_tool_result_messages<'a>(messages: &'a [Value]) -> Cow<'a, [Value]> {
    let is_user = |m: &Value| matches!(m.get("role").and_then(Value::as_str), None | Some("user"));
    let has_tr = |m: &Value| {
        m.get("content")
            .and_then(Value::as_array)
            .is_some_and(|bs| bs.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")))
    };

    // 先做 O(N) 只读快路径探测：没有需要合并的区间时零拷贝返回 Borrowed。
    let mut needs_merge = false;
    let mut scan = 0;
    while scan < messages.len() {
        let mut end = scan;
        while end < messages.len() && is_user(&messages[end]) {
            end += 1;
        }
        if end == scan {
            scan += 1;
            continue;
        }
        if messages[scan..end].iter().filter(|m| has_tr(m)).count() > 1 {
            needs_merge = true;
            break;
        }
        scan = end;
    }
    if !needs_merge {
        return Cow::Borrowed(messages);
    }

    let mut out = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let mut end = i;
        while end < messages.len() && is_user(&messages[end]) {
            end += 1;
        }
        if end == i {
            out.push(messages[i].clone());
            i += 1;
            continue;
        }
        let run = &messages[i..end];
        if run.iter().filter(|m| has_tr(m)).count() > 1 {
            let mut merged = Vec::new();
            for m in run {
                match m.get("content") {
                    Some(Value::String(s)) => merged.push(json!({"type": "text", "text": s})),
                    Some(Value::Array(bs)) => merged.extend(bs.iter().cloned()),
                    _ => {}
                }
            }
            out.push(json!({"role": "user", "content": merged}));
        } else {
            out.extend_from_slice(run);
        }
        i = end;
    }
    Cow::Owned(out)
}

/// 为所有无签名的 model 轮次补上 Gemini 3+ 的 skip_thought_signature_validator 占位符。
/// 含 `functionCall` 时挂在首个 `functionCall` part 上（满足 Gemini 3+ 工具调用签名校验），
/// 否则挂在 `parts[0]`。不能只补最后一轮：会话中途从非 Gemini 模型切到 Gemini 时，早先轮次同样缺签名。
fn fill_gemini_skip_thought_signatures(contents: &mut [Value]) {
    for content in contents.iter_mut() {
        if content.get("role").and_then(Value::as_str) != Some("model") {
            continue;
        }
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        if parts.is_empty()
            || parts
                .iter()
                .any(|p| extract_gemini_part_thought_signature(p).is_some())
        {
            continue;
        }
        if let Some(first_call) = parts.iter_mut().find(|p| p.get("functionCall").is_some()) {
            first_call["thoughtSignature"] = json!(GEMINI_SKIP_THOUGHT_SIGNATURE);
        } else {
            parts[0]["thoughtSignature"] = json!(GEMINI_SKIP_THOUGHT_SIGNATURE);
        }
    }
}

/// 将本网关透传的 Gemini `thoughtSignature` 挂到 model turn 的目标 part 上。
/// 含 `functionCall` 时挂在首个无签名的 `functionCall` part（满足 Gemini 3/4 工具调用签名校验，且兼顾并行工具调用）；
/// 无 `functionCall` 时对齐原版 agy（`ccpa.attachMasterMessageThoughtSignature`）：
/// 1) 首个非 `thought` 的普通 part；2) 否则 `parts[0]`（若尚未带签名）。
fn attach_gemini_thought_signature(parts: &mut [Value], sig: &str) {
    if sig.is_empty() || parts.is_empty() {
        return;
    }
    if let Some(first_call) = parts.iter_mut().find(|p| p.get("functionCall").is_some()) {
        if extract_gemini_part_thought_signature(first_call).is_none() {
            first_call["thoughtSignature"] = json!(sig);
        }
        return;
    }
    if let Some(first_non_thought) = parts
        .iter_mut()
        .find(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
    {
        if extract_gemini_part_thought_signature(first_non_thought).is_none() {
            first_non_thought["thoughtSignature"] = json!(sig);
        }
        return;
    }
    if extract_gemini_part_thought_signature(&parts[0]).is_none() {
        parts[0]["thoughtSignature"] = json!(sig);
    }
}

/// 向 Gemini contents 追加 turn：自动合并相邻同角色 turn（保持 functionResponse turn 与普通文本 user turn 分离）。
fn push_gemini_content_turn(contents: &mut Vec<Value>, role: &str, mut parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    let incoming_has_fr = parts.iter().any(|p| p.get("functionResponse").is_some());
    if let Some(last) = contents.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(last_parts) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        let last_has_fr = last_parts.iter().any(|p| p.get("functionResponse").is_some());
        if role == "model" || last_has_fr == incoming_has_fr {
            last_parts.append(&mut parts);
            return;
        }
    }
    contents.push(json!({ "role": role, "parts": parts }));
}

/// 转换 Anthropic image 内容块 → Gemini inlineData part。
fn convert_image_block_gemini(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return None;
    }
    let mime = source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
    let data = source.get("data").and_then(Value::as_str).filter(|d| !d.is_empty())?;
    Some(json!({ "inlineData": { "mimeType": mime, "data": data } }))
}

/// Anthropic Messages 请求体 → Google Gemini Native `generateContent` 请求体。
/// 工具名/参数映射（Antigravity 用）：输入 `(name, input)`，命中时返回 `(新名字, 新参数)`。
pub type ToolMap = fn(&str, &Value) -> Option<(String, Value)>;

pub fn anthropic_to_gemini(body: &Value) -> Result<Value> {
    let mut req = anthropic_to_gemini_mapped(body, None, None)?;
    let model = body["model"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("");
    if request_thinking_summary(body)
        && (model.to_ascii_lowercase().starts_with("gemini-2.5-") || requires_gemini_thought_signature(model))
    {
        req["generationConfig"]["thinkingConfig"]["includeThoughts"] = json!(true);
    }
    Ok(req)
}

pub fn anthropic_to_gemini_mapped(
    body: &Value,
    tools_override: Option<&Value>,
    map_use: Option<ToolMap>,
) -> Result<Value> {
    let mut result = Map::new();
    let model_str = body.get("model").and_then(Value::as_str).unwrap_or("");
    let supports_multimodal_fr = requires_gemini_thought_signature(model_str);
    // 只有当前模型是 Gemini 系列（含 2.5 / 3 / 4）时才处理 thoughtSignature，
    // 切到 Claude 等非 Gemini 模型时忽略历史里的 Gemini 签名，避免把旧签名发给别的模型。
    let is_gemini_target = is_gemini_model(model_str);

    // system → systemInstruction
    if let Some(system) = body.get("system") {
        let text = if let Some(s) = system.as_str() {
            s.to_string()
        } else if let Some(arr) = system.as_array() {
            arr.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        } else {
            String::new()
        };
        if !text.is_empty() {
            result.insert("systemInstruction".into(), json!({ "parts": [{ "text": text }] }));
        }
    }

    // messages → contents
    let mut contents: Vec<Value> = Vec::new();
    if let Some(raw_msgs) = body.get("messages").and_then(Value::as_array) {
        let msgs = coalesce_gemini_tool_result_messages(raw_msgs);
        let empty_obj = Value::Object(Map::new());

        // 预扫描所有 assistant tool_use，建立 tool_use_id -> name 映射（零深拷贝历史 input）
        let mut tool_name_by_id: HashMap<String, String> = HashMap::new();
        for m in msgs.iter() {
            if m.get("role").and_then(Value::as_str) == Some("assistant")
                && let Some(blocks) = m.get("content").and_then(Value::as_array)
            {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        if !id.is_empty() && !name.is_empty() {
                            let mapped = match map_use {
                                Some(f) => {
                                    let input_ref = b.get("input").unwrap_or(&empty_obj);
                                    f(name, input_ref).map(|(n, _)| n).unwrap_or_else(|| name.to_string())
                                }
                                None => name.to_string(),
                            };
                            tool_name_by_id.insert(id.to_string(), mapped);
                        }
                    }
                }
            }
        }

        for msg in msgs.iter() {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            let gemini_role = if role == "assistant" { "model" } else { "user" };
            let mut parts = Vec::new();
            let mut gemini_thought_sig: Option<String> = None;
            let mut gemini_thought_texts: Vec<String> = Vec::new();

            match msg.get("content") {
                Some(Value::String(text)) => {
                    if !text.is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                }
                Some(Value::Array(blocks)) => {
                    for block in blocks {
                        match block.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    parts.push(json!({ "text": text }));
                                }
                            }
                            "image" => {
                                if let Some(img) = convert_image_block_gemini(block) {
                                    parts.push(img);
                                }
                            }
                            "tool_use" => {
                                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                                let input_ref = block.get("input").filter(|v| v.is_object()).unwrap_or(&empty_obj);
                                let (name, args) = match map_use.and_then(|f| f(name, input_ref)) {
                                    Some((n, a)) => (n, a),
                                    None => (name.to_string(), input_ref.clone()),
                                };
                                let mut fc = json!({ "name": name, "args": args });
                                if !id.is_empty() && !is_synth_gemini_tool_id(id) {
                                    fc["id"] = json!(id);
                                }
                                parts.push(json!({ "functionCall": fc }));
                            }
                            "tool_result" => {
                                let tool_use_id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let name = tool_name_by_id
                                    .get(tool_use_id)
                                    .cloned()
                                    .unwrap_or_else(|| "unknown_tool".to_string());
                                let (content_str, media_parts) =
                                    split_tool_result_images(block.get("content"), convert_image_block_gemini);
                                let response_obj = if is_tool_result_error(block) {
                                    json!({ "error": content_str })
                                } else {
                                    json!({ "content": content_str })
                                };
                                let mut fr = json!({
                                    "name": name,
                                    "response": response_obj
                                });
                                if !tool_use_id.is_empty() && !is_synth_gemini_tool_id(tool_use_id) {
                                    fr["id"] = json!(tool_use_id);
                                }
                                if supports_multimodal_fr && !media_parts.is_empty() {
                                    fr["parts"] = Value::Array(media_parts);
                                    parts.push(json!({ "functionResponse": fr }));
                                } else {
                                    parts.push(json!({ "functionResponse": fr }));
                                    if !media_parts.is_empty() {
                                        parts.push(json!({
                                            "text": format!("[media output of tool call {tool_use_id}]")
                                        }));
                                        parts.extend(media_parts);
                                    }
                                }
                            }
                            "thinking" => {
                                if gemini_role == "model" {
                                    if let Some(raw_sig) = block
                                        .get("signature")
                                        .and_then(Value::as_str)
                                        .and_then(decode_gemini_thought_signature)
                                    {
                                        gemini_thought_sig = Some(raw_sig.to_string());
                                    }
                                    if let Some(text) = block.get("thinking").and_then(Value::as_str)
                                        && !text.trim().is_empty()
                                    {
                                        gemini_thought_texts.push(text.to_string());
                                    }
                                }
                            }
                            "redacted_thinking" | "server_tool_use" => {}
                            "web_search_tool_result" => {
                                let summary = summarize_web_search_result_block(block);
                                if !summary.is_empty() {
                                    parts.push(json!({ "text": summary }));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }

            // 对齐原版 agy（`ccpa.BuildRequest`）：仅当本条 model 消息携带真实 Gemini thoughtSignature 时，
            // 将非空 thinking 摘要还原为 `{ "text": ..., "thought": true }` 置于 parts 头部，再挂载签名。
            if gemini_role == "model"
                && is_gemini_target
                && let Some(sig) = gemini_thought_sig
            {
                if !gemini_thought_texts.is_empty() {
                    let thought_text = gemini_thought_texts.join("\n");
                    parts.insert(0, json!({ "text": thought_text, "thought": true }));
                }
                attach_gemini_thought_signature(&mut parts, &sig);
            }

            if parts.is_empty() {
                continue;
            }

            // Gemini 不允许同一 user turn 混排 functionResponse 和文本，拆分发出
            if gemini_role == "user"
                && parts.iter().any(|p| p.get("functionResponse").is_some())
                && parts.iter().any(|p| p.get("functionResponse").is_none())
            {
                let (frs, rest): (Vec<Value>, Vec<Value>) =
                    parts.into_iter().partition(|p| p.get("functionResponse").is_some());
                push_gemini_content_turn(&mut contents, "user", frs);
                push_gemini_content_turn(&mut contents, "user", rest);
            } else {
                push_gemini_content_turn(&mut contents, gemini_role, parts);
            }
        }
    }

    if supports_multimodal_fr {
        fill_gemini_skip_thought_signatures(&mut contents);
    }
    result.insert("contents".into(), Value::Array(contents));

    // generationConfig
    let mut gen_cfg = Map::new();
    if let Some(v) = body.get("max_tokens").filter(|v| !v.is_null()) {
        gen_cfg.insert("maxOutputTokens".into(), v.clone());
    }
    if let Some(v) = body.get("temperature").filter(|v| !v.is_null()) {
        gen_cfg.insert("temperature".into(), v.clone());
    }
    if let Some(v) = body.get("top_p").filter(|v| !v.is_null()) {
        gen_cfg.insert("topP".into(), v.clone());
    }
    if let Some(k) = body.get("top_k").and_then(Value::as_u64).filter(|&k| k > 0) {
        gen_cfg.insert("topK".into(), json!(k));
    }
    if let Some(v) = body.get("stop_sequences").filter(|v| !v.is_null()) {
        gen_cfg.insert("stopSequences".into(), v.clone());
    }
    if !gen_cfg.is_empty() {
        result.insert("generationConfig".into(), Value::Object(gen_cfg));
    }

    // tools：区分普通函数工具与 Anthropic 托管 web_search 工具。
    // Google Gemini / Cloud Code Assist v1internal 不允许 googleSearch 与 functionDeclarations 混用，
    // 仅在请求里只有 web_search 工具（如 Claude Code 内置 WebSearch 专用请求）时启用 googleSearch。
    let mut web_search_names: Vec<&str> = Vec::new();
    let mut has_function_decls = false;
    if let Some(tools_val) = tools_override {
        if tools_val.as_array().is_some_and(|a| !a.is_empty()) {
            has_function_decls = true;
            result.insert("tools".into(), tools_val.clone());
        }
    } else if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut decls: Vec<Value> = Vec::new();
        for t in tools {
            if is_anthropic_web_search_tool(t) {
                if let Some(name) = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    web_search_names.push(name);
                }
                continue;
            }
            let Some(name) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            let desc = t.get("description").and_then(Value::as_str);
            let schema = t.get("input_schema").cloned().unwrap_or_else(|| json!({}));
            decls.push(build_gemini_function_declaration(name, desc, schema));
        }
        if !decls.is_empty() {
            has_function_decls = true;
            result.insert("tools".into(), json!([{ "functionDeclarations": decls }]));
        } else if !web_search_names.is_empty() {
            result.insert("tools".into(), json!([{ "googleSearch": {} }]));
        }
    }

    // toolConfig（仅在存在 functionDeclarations 且 tool_choice 不指向 web_search 时下发）
    let tc_points_to_ws = body
        .get("tool_choice")
        .and_then(Value::as_object)
        .filter(|o| o.get("type").and_then(Value::as_str) == Some("tool"))
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|n| web_search_names.contains(&n));
    if has_function_decls
        && !tc_points_to_ws
        && let Some(tc) = body.get("tool_choice").and_then(map_gemini_tool_choice)
    {
        result.insert("toolConfig".into(), tc);
    }

    Ok(Value::Object(result))
}

/// 从 Gemini candidate 的 `groundingMetadata` 中提取搜索词与结果链接列表。
fn extract_gemini_grounding(candidate: &Value, queries: &mut Vec<String>, results: &mut Vec<Value>) {
    let Some(gm) = candidate.get("groundingMetadata").and_then(Value::as_object) else {
        return;
    };
    if let Some(qs) = gm.get("webSearchQueries").and_then(Value::as_array) {
        for q in qs {
            if let Some(s) = q.as_str().map(str::trim).filter(|s| !s.is_empty())
                && !queries.iter().any(|e| e == s)
            {
                queries.push(s.to_string());
            }
        }
    }
    if let Some(chunks) = gm.get("groundingChunks").and_then(Value::as_array) {
        for ch in chunks {
            if let Some(web) = ch.get("web").and_then(Value::as_object)
                && let Some(uri) = web.get("uri").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                let title = web.get("title").and_then(Value::as_str);
                merge_web_search_results(results, vec![make_web_search_result(uri, title, None)]);
            }
        }
    }
}

/// 按单次托管搜索的 query 与结果内容（数组或错误对象）构造 Anthropic 的 `server_tool_use` + `web_search_tool_result` 块对。
pub(crate) fn build_hosted_web_search_blocks(tool_name: &str, query: &str, result_content: Value) -> (Value, Value) {
    let sid = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
    let input = if query.is_empty() { json!({}) } else { json!({ "query": query }) };
    let use_blk = json!({
        "type": "server_tool_use",
        "id": sid,
        "name": tool_name,
        "input": input,
    });
    let res_blk = json!({
        "type": "web_search_tool_result",
        "tool_use_id": sid,
        "content": result_content,
    });
    (use_blk, res_blk)
}

/// 按 Gemini `groundingMetadata` 构造 Anthropic 的 `server_tool_use` + `web_search_tool_result` 块对。
fn build_gemini_grounding_blocks(
    web_search_name: &str,
    queries: &[String],
    results: &[Value],
) -> Option<(Value, Value)> {
    if queries.is_empty() && results.is_empty() {
        return None;
    }
    let query = queries.join("; ");
    Some(build_hosted_web_search_blocks(
        web_search_name,
        &query,
        Value::Array(results.to_vec()),
    ))
}

/// Google Gemini Native 非流式响应 → Anthropic Messages 响应。
pub fn gemini_to_anthropic(body: &Value) -> Result<Value> {
    gemini_to_anthropic_with_web_search(body, None)
}

pub fn gemini_to_anthropic_with_web_search(body: &Value, web_search_name: Option<&str>) -> Result<Value> {
    gemini_to_anthropic_mapped(body, web_search_name, None)
}

pub fn gemini_to_anthropic_mapped(
    body: &Value,
    web_search_name: Option<&str>,
    map_call: Option<ToolMap>,
) -> Result<Value> {
    // Cloud Code Assist (v1internal) 把真实 Gemini 响应包在 {"response": {...}} 里
    let body = body.get("response").filter(|r| r.is_object()).unwrap_or(body);
    let id = ensure_msg_id(body.get("responseId").and_then(Value::as_str).unwrap_or(""));
    let model = body.get("modelVersion").and_then(Value::as_str).unwrap_or("");
    let mut usage = map_gemini_usage(body.get("usageMetadata"));

    if let Some(reason) = body.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
        return Ok(json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": format!("请求被 Gemini 安全策略拦截：{reason}")}],
            "stop_reason": "refusal",
            "stop_sequence": null,
            "usage": usage,
        }));
    }

    let Some(candidate) = body.get("candidates").and_then(Value::as_array).and_then(|c| c.first()) else {
        bail!("Gemini 响应里没有 candidates");
    };

    let mut content = Vec::new();
    let mut has_tool_use = false;

    let mut grounding_queries = Vec::new();
    let mut grounding_results = Vec::new();
    extract_gemini_grounding(candidate, &mut grounding_queries, &mut grounding_results);
    let ws_name = web_search_name.filter(|s| !s.is_empty()).unwrap_or("web_search");
    let mut ws_count = 0u64;
    if let Some((use_blk, res_blk)) = build_gemini_grounding_blocks(ws_name, &grounding_queries, &grounding_results) {
        content.push(use_blk);
        content.push(res_blk);
        ws_count = 1;
    }

    if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
        let mut thinking_indices: Vec<usize> = Vec::new();
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                if let Some(text) = part.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    let mut blk = json!({"type": "thinking", "thinking": text});
                    if let Some(sig) = extract_gemini_part_thought_signature(part) {
                        blk["signature"] = json!(encode_gemini_thought_signature(sig));
                    }
                    thinking_indices.push(content.len());
                    content.push(blk);
                }
                continue;
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                continue;
            }
            if let Some(fc) = part.get("functionCall") {
                has_tool_use = true;
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(synth_gemini_tool_id);
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                let args = match fc.get("args") {
                    Some(v @ Value::Object(_)) => v.clone(),
                    _ => json!({}),
                };
                let (name, args) = match map_call.and_then(|f| f(name, &args)) {
                    Some((n, a)) => (n, a),
                    None => (name.to_string(), args),
                };
                content.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": args,
                }));
            }
        }
        if let Some((_, turn_sig)) = extract_gemini_parts_thought_signature(parts) {
            let encoded = encode_gemini_thought_signature(turn_sig);
            if let Some(&last_thinking_idx) = thinking_indices.last() {
                content[last_thinking_idx]["signature"] = json!(encoded);
            } else {
                content.insert(0, json!({"type": "thinking", "thinking": "", "signature": encoded}));
            }
        }
    }

    let stop_reason = map_gemini_stop_reason(candidate.get("finishReason").and_then(Value::as_str), has_tool_use, false);
    attach_web_search_usage(&mut usage, ws_count);

    Ok(json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    }))
}

/// 将 Gemini / Cloud Code Assist SSE 字节流收集为单个 Anthropic Messages 非流式 JSON 响应。
/// 用于 Antigravity 上游统一走 `v1internal:streamGenerateContent?alt=sse`（与原版 agy CLI 一致），
/// 同时兼容客户端请求 `stream: false` 的场景。
pub fn collect_gemini_sse_to_anthropic(bytes: &[u8]) -> Result<Value> {
    collect_gemini_sse_to_anthropic_with_web_search(bytes, None)
}

pub fn collect_gemini_sse_to_anthropic_with_web_search(bytes: &[u8], web_search_name: Option<&str>) -> Result<Value> {
    collect_gemini_sse_to_anthropic_mapped(bytes, web_search_name, None)
}

pub fn collect_gemini_sse_to_anthropic_mapped(
    bytes: &[u8],
    web_search_name: Option<&str>,
    map_call: Option<ToolMap>,
) -> Result<Value> {
    let mut id = String::new();
    let mut model = String::new();
    let mut acc_thinking = String::new();
    let mut thinking_sig = String::new();
    let mut captured_fc_sig = false;
    let mut acc_text = String::new();
    let mut tools: Vec<Value> = Vec::new();
    let mut grounding_queries: Vec<String> = Vec::new();
    let mut grounding_results: Vec<Value> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut blocked_reason: Option<String> = None;
    let mut latest_usage: Option<Value> = None;
    let mut sse_error: Option<String> = None;

    let mut lines = SseLineBuffer::new();
    let mut handle = |_ev: &str, data: &str| -> bool {
        if data.is_empty() || data == "[DONE]" {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return false;
        };
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let msg = err.get("message").and_then(Value::as_str).unwrap_or("Gemini 上游返回错误");
            sse_error = Some(msg.to_string());
            return true;
        }
        let chunk = v.get("response").filter(|r| r.is_object()).unwrap_or(&v);
        if id.is_empty()
            && let Some(s) = chunk.get("responseId").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            id = s.to_string();
        }
        if model.is_empty()
            && let Some(s) = chunk.get("modelVersion").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            model = s.to_string();
        }
        if let Some(u) = chunk.get("usageMetadata").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
            merge_gemini_usage(&mut latest_usage, u);
        }
        if let Some(reason) = chunk.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
            blocked_reason = Some(reason.to_string());
        }
        if let Some(cand) = chunk.get("candidates").and_then(Value::as_array).and_then(|c| c.first()) {
            extract_gemini_grounding(cand, &mut grounding_queries, &mut grounding_results);
            if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
                if let Some((from_fc, sig)) = extract_gemini_parts_thought_signature(parts)
                    && !captured_fc_sig
                {
                    thinking_sig = sig.to_string();
                    if from_fc {
                        captured_fc_sig = true;
                    }
                }
                let mut skip_thought = gemini_snapshot_prefix(parts, true, &acc_thinking);
                let mut skip_text = gemini_snapshot_prefix(parts, false, &acc_text);
                for p in parts {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        let thought = p.get("thought").and_then(Value::as_bool) == Some(true);
                        let skip = if thought { &mut skip_thought } else { &mut skip_text };
                        if *skip >= t.len() {
                            *skip -= t.len();
                            continue;
                        }
                        let delta = &t[std::mem::take(skip)..];
                        if !delta.is_empty() {
                            if thought {
                                acc_thinking.push_str(delta);
                            } else {
                                acc_text.push_str(delta);
                            }
                        }
                    } else if let Some(fc) = p.get("functionCall").and_then(Value::as_object) {
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let call_id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .unwrap_or_else(synth_gemini_tool_id);
                        let args = fc.get("args").cloned().filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
                        let (name, args) = match map_call.and_then(|f| f(&name, &args)) {
                            Some((n, a)) => (n, a),
                            None => (name, args),
                        };
                        tools.push(json!({ "type": "tool_use", "id": call_id, "name": name, "input": args }));
                    }
                }
            }
            if let Some(fr) = cand.get("finishReason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                finish_reason = Some(fr.to_string());
            }
        }
        false
    };
    if let Err(msg) = lines.push(bytes, &mut handle) {
        bail!("{msg}");
    }
    lines.flush(&mut handle);
    if let Some(msg) = sse_error {
        bail!("{msg}");
    }

    let mut content = Vec::new();
    if !acc_thinking.is_empty() || !thinking_sig.is_empty() {
        let mut blk = json!({ "type": "thinking", "thinking": acc_thinking });
        if !thinking_sig.is_empty() {
            blk["signature"] = json!(encode_gemini_thought_signature(&thinking_sig));
        }
        content.push(blk);
    }
    let ws_name = web_search_name.filter(|s| !s.is_empty()).unwrap_or("web_search");
    let mut ws_count = 0u64;
    if let Some((use_blk, res_blk)) = build_gemini_grounding_blocks(ws_name, &grounding_queries, &grounding_results) {
        content.push(use_blk);
        content.push(res_blk);
        ws_count = 1;
    }
    if !acc_text.is_empty() {
        content.push(json!({ "type": "text", "text": acc_text }));
    } else if let Some(ref reason) = blocked_reason {
        content.push(json!({ "type": "text", "text": format!("请求被 Gemini 安全策略拦截：{reason}") }));
    }
    let has_tool_use = !tools.is_empty();
    content.extend(tools);
    let stop_reason = map_gemini_stop_reason(finish_reason.as_deref(), has_tool_use, blocked_reason.is_some());
    let mut usage = map_gemini_usage(latest_usage.as_ref());
    attach_web_search_usage(&mut usage, ws_count);
    Ok(json!({
        "id": ensure_msg_id(&id),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    }))
}

#[derive(Clone)]
struct GeminiToolSnap {
    id: String,
    name: String,
    args: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeminiActiveBlock {
    Thinking(u32),
    Text(u32),
}

/// 兼容累积快照：仅在同一类文本的完整前缀与历史一致时跳过。前缀可能横跨多个 part。
/// 历史不足 2 个字符（如单个 `#`/`\n`/` `）时不当作累积快照，避免正常增量流首包重复标点被误吞。
fn gemini_snapshot_prefix(parts: &[Value], thought: bool, history: &str) -> usize {
    if history.is_empty() || history.chars().take(2).count() < 2 {
        return 0;
    }
    let mut remaining = history;
    for part in parts {
        if (part["thought"] == true) != thought {
            continue;
        }
        let Some(text) = part["text"].as_str() else { continue };
        if text.starts_with(remaining) {
            return history.len();
        }
        let Some(rest) = remaining.strip_prefix(text) else { return 0 };
        remaining = rest;
    }
    0
}

/// 增量 Google Gemini SSE → Anthropic SSE 状态机，支持任意字节分块、思考块、grounding 联网搜索与增量/累积文本。
pub struct GeminiSseConverter {
    lines: SseLineBuffer,
    strict: bool,
    show_thinking: bool,
    message_id: String,
    model: String,
    /// 请求携带了托管 web_search 时非空；开启时会缓冲可见文本，待终包 groundingMetadata 到达后按
    /// `server_tool_use` → `web_search_tool_result` → `text` 的 Anthropic 标准顺序输出。
    hosted_web_search_name: Option<String>,
    sent_message_start: bool,
    next_block_index: u32,
    active_block: Option<GeminiActiveBlock>,
    accumulated_thinking: String,
    accumulated_text: String,
    /// 待写入 `thinking` 块的原始 Gemini `thoughtSignature`（关闭 thinking 块或收尾时发一次 `signature_delta`）。
    pending_thought_sig: Option<String>,
    /// 最近已发送的原始 `thoughtSignature`，防止跨 chunk 重复发相同签名。
    emitted_thought_sig: Option<String>,
    /// 已从 `functionCall` part 捕获到首个签名后，不再被后续并行调用或非 tool part 覆盖。
    captured_fc_thought_sig: bool,
    tool_calls: Vec<GeminiToolSnap>,
    /// Antigravity 用：把 agy 原生 functionCall 映射回 Claude Code 的 tool_use。
    tool_mapper: Option<ToolMap>,
    grounding_queries: Vec<String>,
    grounding_results: Vec<Value>,
    /// 已通过 `emit_hosted_web_search` 显式发出的托管搜索次数（用于统计 `web_search_requests`）。
    emitted_web_search_count: u64,
    /// 多轮内部搜索续接时，前序隐藏轮次累计的 `output_tokens`。
    prior_output_tokens: u64,
    /// 当前轮原始 Gemini usageMetadata，跨帧合并，内部搜索续接时重置。
    latest_usage: Option<Value>,
    finish_reason: Option<String>,
    blocked_text: Option<String>,
    finished: bool,
    ended_with_error: bool,
}

impl Default for GeminiSseConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl GeminiSseConverter {
    pub fn new() -> Self {
        Self::with_web_search_name(None)
    }

    /// 只有实际向 Gemini 发送了 googleSearch 才等终包的搜索结果。混合工具请求
    /// 在转换后只剩 functionDeclarations，正文应立即转发。
    pub(crate) fn for_request(body: &Value, gemini_req: &Value) -> Self {
        let search = gemini_req["tools"].as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool.get("googleSearch").is_some()));
        let name = anthropic_web_search_tool_name(body).filter(|_| search).map(String::from);
        Self::with_web_search_name(name).with_thinking_display(show_thinking(body))
    }

    pub(crate) fn strict_completion(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    pub(crate) fn with_thinking_display(mut self, show: bool) -> Self {
        self.show_thinking = show;
        self
    }

    pub fn with_web_search_name(web_search_name: Option<String>) -> Self {
        Self {
            lines: SseLineBuffer::new(),
            strict: false,
            show_thinking: true,
            message_id: String::new(),
            model: String::new(),
            hosted_web_search_name: web_search_name.filter(|s| !s.is_empty()),
            sent_message_start: false,
            next_block_index: 0,
            active_block: None,
            accumulated_thinking: String::new(),
            accumulated_text: String::new(),
            pending_thought_sig: None,
            emitted_thought_sig: None,
            captured_fc_thought_sig: false,
            tool_calls: Vec::new(),
            tool_mapper: None,
            grounding_queries: Vec::new(),
            grounding_results: Vec::new(),
            emitted_web_search_count: 0,
            prior_output_tokens: 0,
            latest_usage: None,
            finish_reason: None,
            blocked_text: None,
            finished: false,
            ended_with_error: false,
        }
    }

    /// 构造时启用工具名/参数映射（Antigravity 用）。
    pub fn with_tool_mapping(mapper: ToolMap) -> Self {
        let mut conv = Self::with_web_search_name(None);
        conv.tool_mapper = Some(mapper);
        conv
    }

    /// 取出并移除本轮所有 `search_web` 调用参数。只在 `has_only_search_web_calls()` 为真时调用，
    /// 否则其他工具会随后被 `end_round()` 清空。
    pub fn take_search_web_queries(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        self.tool_calls.retain(|tc| {
            if tc.name == "search_web" {
                out.push(tc.args.clone());
                false
            } else {
                true
            }
        });
        out
    }

    /// 本轮工具调用是否全是 `search_web`（才能由网关内部执行并续接）。
    /// 混有其他工具时整轮原样交给客户端，`search_web` 映射成 WebSearch，避免其他调用丢失。
    pub fn has_only_search_web_calls(&self) -> bool {
        !self.tool_calls.is_empty() && self.tool_calls.iter().all(|tc| tc.name == "search_web")
    }

    /// 刷新行缓冲中尾部未换行的残留数据（不结束消息）。
    /// 用于在判断 `has_only_search_web_calls()` 前消费完本轮上游流的最后一行。
    pub fn flush_buf(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished || self.lines.is_empty() {
            return out;
        }
        let mut lines = std::mem::take(&mut self.lines);
        lines.flush(|ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        self.lines = lines;
        out
    }

    /// 结束当前轮次但不结束消息：丢弃隐藏轮的待发签名、关闭活动块、累加本轮 output_tokens 并清空本轮状态。
    /// 用于 Antigravity 内部 `search_web` 搜索后续接下一轮；`tool_calls` 一并清空，
    /// 避免残留工具被下一轮无 id 的 functionCall 按位置覆盖。
    pub fn end_round(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        // 先丢弃隐藏 search_web 轮次的 thoughtSignature，再关闭活动块，避免把隐藏轮签名泄漏到客户端 thinking 块
        // 导致下一轮回传签名与内容块错配触发 400 Invalid thought signature。
        self.pending_thought_sig = None;
        self.close_active_block(&mut out);
        if let Some(u) = self.latest_usage.take() {
            let round_out = map_gemini_usage(Some(&u))["output_tokens"].as_u64().unwrap_or(0);
            self.prior_output_tokens = self.prior_output_tokens.saturating_add(round_out);
        }
        self.tool_calls.clear();
        self.finish_reason = None;
        self.lines.clear_all();
        self.accumulated_text.clear();
        self.accumulated_thinking.clear();
        self.blocked_text = None;
        self.emitted_thought_sig = None;
        self.captured_fc_thought_sig = false;
        out
    }

    /// 向流中直接写入一对托管搜索块（`server_tool_use` + `web_search_tool_result`），
    /// 供 Antigravity 内部 `search_web` 循环响应托管 `web_search_*` 请求时使用。
    pub fn emit_hosted_web_search(&mut self, tool_name: &str, query: &str, result_content: Value) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        self.emit_message_start(None, &mut out);
        self.close_active_block(&mut out);
        self.emitted_web_search_count = self.emitted_web_search_count.saturating_add(1);

        let (use_blk, res_blk) = build_hosted_web_search_blocks(tool_name, query, result_content);
        let use_idx = self.next_block_index;
        self.next_block_index += 1;
        let sid = use_blk["id"].as_str().unwrap_or("");
        let input_json = serde_json::to_string(&use_blk["input"]).unwrap_or_else(|_| "{}".into());
        out.push(format_sse(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": use_idx,
                "content_block": {
                    "type": "server_tool_use",
                    "id": sid,
                    "name": tool_name,
                    "input": {}
                }
            }),
        ));
        if input_json != "{}" {
            out.push(format_sse(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": use_idx,
                    "delta": { "type": "input_json_delta", "partial_json": input_json }
                }),
            ));
        }
        out.push(format_sse(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": use_idx }),
        ));

        let res_idx = self.next_block_index;
        self.next_block_index += 1;
        out.push(format_sse(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": res_idx,
                "content_block": res_blk
            }),
        ));
        out.push(format_sse(
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": res_idx }),
        ));
        out
    }

    /// 抢先发出 `message_start` 和一个空的 `thinking` 内容块，让客户端尽早切入 thinking 态，
    /// 避免上游首包思考静默期间被 Claude Code 判定为卡死；后续上游到达的 thought 会直接续写该块。
    pub fn start_early_thinking(&mut self, model: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.model.is_empty() && !model.is_empty() {
            self.model = model.to_string();
        }
        if !self.sent_message_start {
            self.emit_message_start(None, &mut out);
        }
        self.ensure_thinking_block(&mut out);
        out
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// 网关自行驱动多轮流时，仅连接、读取和超时错误使用这个入口。
    pub(crate) fn upstream_error_event(&mut self, msg: String) -> String {
        self.finished = true;
        self.ended_with_error = true;
        stream_failure_event(&msg, self.strict)
    }

    /// 供已抢先开启 SSE 流后上报上游错误使用（保留 Anthropic 错误结构）。
    pub fn error_event_from_payload(&mut self, payload: &Value) -> String {
        self.finished = true;
        self.ended_with_error = true;
        format_sse("error", payload)
    }

    /// 标准 Anthropic SSE 心跳事件：用于上游长时间静默思考时保持连接活跃，防止客户端看门狗误报断流。
    pub fn ping_event() -> &'static str {
        SSE_PING
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut lines = std::mem::take(&mut self.lines);
        let res = lines.push(bytes, |ev, data| {
            self.process_data(ev, data, &mut out);
            self.finished
        });
        if self.finished {
            lines.clear_all();
        }
        self.lines = lines;
        if let Err(msg) = res {
            out.push(self.error_event(msg));
        }
        out
    }

    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        out.extend(self.flush_buf());
        if !self.finished && !self.ended_with_error {
            if let Some(raw) = self.lines.take_non_sse_fallback()
                && let Some(err_ev) = extract_non_sse_error_event(&raw, self.strict)
            {
                self.ended_with_error = true;
                self.finished = true;
                out.push(err_ev);
                return out;
            }
            self.emit_final(&mut out);
        }
        out
    }

    pub fn error_event(&mut self, msg: String) -> String {
        self.finished = true;
        self.ended_with_error = true;
        stream_failure_event(&msg, false)
    }

    fn process_data(&mut self, current_event: &str, data: &str, out: &mut Vec<String>) {
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            // Antigravity 的 tool_mapper 模式要先检查 search_web，由网关决定是否续接下一轮。
            if self.tool_mapper.is_none() {
                self.emit_final(out);
            }
            return;
        }
        let chunk = match parse_sse_data(current_event, data, self.strict) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return,
            Err(error) => {
                self.finished = true;
                self.ended_with_error = true;
                out.push(error);
                return;
            }
        };

        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            self.ended_with_error = true;
            self.finished = true;
            let err_type = err.get("status").or_else(|| err.get("type")).and_then(Value::as_str).unwrap_or("api_error");
            let err_msg = err.get("message").and_then(Value::as_str).unwrap_or("Gemini 上游返回错误");
            out.push(format_sse(
                "error",
                &json!({ "type": "error", "error": { "type": err_type, "message": err_msg } }),
            ));
            return;
        }

        // Cloud Code Assist (v1internal) 的 SSE chunk 包在 {"response": {...}} 里
        let chunk = chunk.get("response").filter(|r| r.is_object()).unwrap_or(&chunk);

        if self.message_id.is_empty()
            && let Some(id) = chunk.get("responseId").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            self.message_id = ensure_msg_id(id);
        }
        if self.model.is_empty()
            && let Some(m) = chunk.get("modelVersion").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            self.model = m.to_string();
        }
        if let Some(u) = chunk.get("usageMetadata").filter(|u| u.as_object().is_some_and(|o| !o.is_empty())) {
            merge_gemini_usage(&mut self.latest_usage, u);
        }

        if !self.sent_message_start {
            self.emit_message_start(chunk.get("usageMetadata").filter(|u| u.is_object()), out);
        }

        if let Some(reason) = chunk.pointer("/promptFeedback/blockReason").and_then(Value::as_str)
            && (!self.strict || (!reason.trim().is_empty() && !reason.ends_with("UNSPECIFIED")))
        {
            self.blocked_text = Some(format!("请求被 Gemini 安全策略拦截：{reason}"));
        }

        let Some(candidate) = chunk.get("candidates").and_then(Value::as_array).and_then(|c| c.first()) else {
            return;
        };
        extract_gemini_grounding(candidate, &mut self.grounding_queries, &mut self.grounding_results);
        if let Some(fr) = candidate.get("finishReason").and_then(Value::as_str).filter(|s| !s.is_empty())
            && (!self.strict || (!fr.trim().is_empty() && !fr.ends_with("UNSPECIFIED")))
        {
            self.finish_reason = Some(fr.to_string());
        }
        let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) else {
            return;
        };

        if let Some((from_fc, sig)) = extract_gemini_parts_thought_signature(parts) {
            self.record_thought_signature(sig, from_fc);
        }

        // 按原顺序转发交错的思考与正文。分别去掉上游快照已发送的前缀，
        // 不把同一帧内相邻的重复片段误判为快照。
        let mut skip_thought = gemini_snapshot_prefix(parts, true, &self.accumulated_thinking);
        let mut skip_text = gemini_snapshot_prefix(parts, false, &self.accumulated_text);
        for part in parts {
            let Some(text) = part["text"].as_str() else { continue };
            let thought = part["thought"] == true;
            if thought && !self.show_thinking {
                continue;
            }
            let skip = if thought { &mut skip_thought } else { &mut skip_text };
            if *skip >= text.len() {
                *skip -= text.len();
                continue;
            }
            let delta = &text[std::mem::take(skip)..];
            if thought {
                self.accumulated_thinking.push_str(delta);
                let idx = self.ensure_thinking_block(out);
                out.push(thinking_delta(idx, delta));
            } else {
                self.accumulated_text.push_str(delta);
                if self.hosted_web_search_name.is_none() {
                    let idx = self.ensure_text_block(out);
                    out.push(text_delta(idx, delta));
                }
            }
        }

        // 收集 functionCall：有 id 按 id 去重更新；无 id 时区分「全量累积快照」与「分多帧的增量并行调用」，
        // 避免第二帧无 id 的新工具调用按 pos=0 覆盖第一帧工具。
        let incoming: Vec<(Option<String>, String, Value)> = parts
            .iter()
            .filter_map(|p| {
                let fc = p.get("functionCall")?;
                let id = fc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let args = match fc.get("args") {
                    Some(v @ Value::Object(_)) => v.clone(),
                    _ => json!({}),
                };
                Some((id, name, args))
            })
            .collect();
        if !incoming.is_empty() {
            // 判定是否为全量快照重发（长度 >= 已有且前部同名且均无真实 id，或完全同参重发）
            let is_cumulative_snapshot = !self.tool_calls.is_empty()
                && incoming.len() >= self.tool_calls.len()
                && self.tool_calls.iter().enumerate().all(|(i, prev)| {
                    let (inc_id, inc_name, inc_args) = &incoming[i];
                    inc_id.is_none()
                        && is_synth_gemini_tool_id(&prev.id)
                        && prev.name == *inc_name
                        && (incoming.len() > self.tool_calls.len() || prev.args == *inc_args)
                });
            for (pos, (id, name, args)) in incoming.into_iter().enumerate() {
                let existing = match id.as_deref() {
                    Some(inc_id) => self.tool_calls.iter().position(|t| t.id == inc_id),
                    None if is_cumulative_snapshot && pos < self.tool_calls.len() => Some(pos),
                    None => None,
                };
                if let Some(i) = existing {
                    self.tool_calls[i].name = name;
                    self.tool_calls[i].args = args;
                    if let Some(real_id) = id {
                        self.tool_calls[i].id = real_id;
                    }
                } else {
                    self.tool_calls.push(GeminiToolSnap {
                        id: id.unwrap_or_else(synth_gemini_tool_id),
                        name,
                        args,
                    });
                }
            }
        }
    }

    fn emit_message_start(&mut self, first_usage: Option<&Value>, out: &mut Vec<String>) {
        if self.sent_message_start {
            return;
        }
        self.sent_message_start = true;
        if self.message_id.is_empty() {
            self.message_id = ensure_msg_id("");
        }
        let u = map_gemini_usage(first_usage);
        out.push(format_sse(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": u["input_tokens"],
                        "output_tokens": 0,
                        "cache_read_input_tokens": u["cache_read_input_tokens"],
                    }
                }
            }),
        ));
    }

    fn record_thought_signature(&mut self, sig: &str, from_fc: bool) {
        if sig.is_empty() || self.captured_fc_thought_sig {
            return;
        }
        if from_fc {
            self.captured_fc_thought_sig = true;
        }
        if self.emitted_thought_sig.as_deref() == Some(sig) {
            return;
        }
        self.pending_thought_sig = Some(sig.to_string());
    }

    fn flush_pending_thought_sig(&mut self, out: &mut Vec<String>) {
        if self.pending_thought_sig.is_none() {
            return;
        }
        self.ensure_thinking_block(out);
        self.close_active_block(out);
    }

    fn close_active_block(&mut self, out: &mut Vec<String>) {
        if let Some(active) = self.active_block.take() {
            let idx = match active {
                GeminiActiveBlock::Thinking(i) => {
                    if let Some(sig) = self.pending_thought_sig.take() {
                        let encoded = encode_gemini_thought_signature(&sig);
                        out.push(format_sse(
                            "content_block_delta",
                            &json!({
                                "type": "content_block_delta",
                                "index": i,
                                "delta": { "type": "signature_delta", "signature": encoded }
                            }),
                        ));
                        self.emitted_thought_sig = Some(sig);
                    }
                    i
                }
                GeminiActiveBlock::Text(i) => i,
            };
            out.push(format_sse(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": idx }),
            ));
        }
    }

    fn ensure_thinking_block(&mut self, out: &mut Vec<String>) -> u32 {
        if let Some(GeminiActiveBlock::Thinking(i)) = self.active_block {
            return i;
        }
        self.close_active_block(out);
        let i = self.next_block_index;
        self.next_block_index += 1;
        self.active_block = Some(GeminiActiveBlock::Thinking(i));
        out.push(thinking_start(i));
        i
    }

    fn ensure_text_block(&mut self, out: &mut Vec<String>) -> u32 {
        if let Some(GeminiActiveBlock::Text(i)) = self.active_block {
            return i;
        }
        if self.active_block.is_none() && self.pending_thought_sig.is_some() {
            self.flush_pending_thought_sig(out);
        } else {
            self.close_active_block(out);
        }
        let i = self.next_block_index;
        self.next_block_index += 1;
        self.active_block = Some(GeminiActiveBlock::Text(i));
        out.push(text_block_start(i));
        i
    }

    fn emit_final(&mut self, out: &mut Vec<String>) {
        if self.finished {
            return;
        }
        if self.strict && self.finish_reason.is_none() && self.blocked_text.is_none() {
            out.push(self.upstream_error_event("上游 Gemini 流提前结束，未收到 finishReason 或拦截信息".into()));
            return;
        }
        self.finished = true;
        if !self.sent_message_start {
            self.emit_message_start(None, out);
        }

        if self.accumulated_text.is_empty()
            && let Some(blocked) = self.blocked_text.clone()
        {
            let idx = self.ensure_text_block(out);
            out.push(format_sse(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "text_delta", "text": blocked }
                }),
            ));
        }

        self.close_active_block(out);
        // 仅在尚未发出可见正文（含托管 web_search 缓冲模式）或后续还有 tool_use 块时，
        // 才补发迟到的 thoughtSignature；纯文本 end_turn 轮次不在 text 块之后追加尾部 thinking 块，
        // 避免 Claude Code `-p` / SDK 因末尾块不是 text 而将最终回复判为空。
        let text_already_emitted = self.hosted_web_search_name.is_none() && !self.accumulated_text.is_empty();
        if !text_already_emitted || !self.tool_calls.is_empty() {
            self.flush_pending_thought_sig(out);
        }

        let ws_name = self.hosted_web_search_name.as_deref().unwrap_or("web_search");
        let mut ws_count = 0u64;
        if let Some((use_blk, res_blk)) =
            build_gemini_grounding_blocks(ws_name, &self.grounding_queries, &self.grounding_results)
        {
            ws_count = 1;
            let use_idx = self.next_block_index;
            self.next_block_index += 1;
            let sid = use_blk["id"].as_str().unwrap_or("");
            let input_json = serde_json::to_string(&use_blk["input"]).unwrap_or_else(|_| "{}".into());
            out.push(format_sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": use_idx,
                    "content_block": {
                        "type": "server_tool_use",
                        "id": sid,
                        "name": ws_name,
                        "input": {}
                    }
                }),
            ));
            if input_json != "{}" {
                out.push(format_sse(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": use_idx,
                        "delta": { "type": "input_json_delta", "partial_json": input_json }
                    }),
                ));
            }
            out.push(format_sse(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": use_idx }),
            ));

            let res_idx = self.next_block_index;
            self.next_block_index += 1;
            out.push(format_sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": res_idx,
                    "content_block": res_blk
                }),
            ));
            out.push(format_sse(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": res_idx }),
            ));
        }

        // 托管 web_search 模式下缓冲的正文在搜索结果块之后吐出（移动所有权零拷贝）
        if self.hosted_web_search_name.is_some() && !self.accumulated_text.is_empty() {
            let text = std::mem::take(&mut self.accumulated_text);
            let idx = self.ensure_text_block(out);
            out.push(text_delta(idx, &text));
            self.close_active_block(out);
        }

        for tc in &self.tool_calls {
            let (tc_name, tc_args) = match self.tool_mapper.and_then(|f| f(&tc.name, &tc.args)) {
                Some((n, a)) => (n, a),
                None => (tc.name.clone(), tc.args.clone()),
            };
            let idx = self.next_block_index;
            self.next_block_index += 1;
            out.push(format_sse(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc_name,
                        "input": {}
                    }
                }),
            ));
            let partial_json = serde_json::to_string(&tc_args).unwrap_or_else(|_| "{}".into());
            out.push(input_json_delta(idx, &partial_json));
            out.push(block_stop(idx));
        }

        let stop_reason = map_gemini_stop_reason(
            self.finish_reason.as_deref(),
            !self.tool_calls.is_empty(),
            self.blocked_text.is_some(),
        );
        let mut usage = map_gemini_usage(self.latest_usage.as_ref());
        if self.prior_output_tokens > 0 {
            let cur = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            usage["output_tokens"] = json!(self.prior_output_tokens.saturating_add(cur));
        }
        attach_web_search_usage(&mut usage, ws_count.saturating_add(self.emitted_web_search_count));
        out.push(format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": usage
            }),
        ));
        out.push(format_sse("message_stop", &json!({"type": "message_stop"})));
    }
}

/// 将上游 Google Gemini SSE 字节流实时转为 Anthropic SSE 字节流（边收边发）。
/// 若指定 `keepalive`，上游长时间无新数据时定期发 Anthropic `ping` 保活。
pub fn gemini_sse_to_anthropic_sse<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    gemini_sse_to_anthropic_sse_with_options(upstream, None, None)
}

pub fn gemini_sse_to_anthropic_sse_with_keepalive<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    keepalive: Option<std::time::Duration>,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    gemini_sse_to_anthropic_sse_with_options(upstream, keepalive, None)
}

pub fn gemini_sse_to_anthropic_sse_with_options<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    keepalive: Option<std::time::Duration>,
    web_search_name: Option<String>,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    gemini_sse_to_anthropic_sse_with_mapping(upstream, keepalive, web_search_name, None)
}

pub fn gemini_sse_to_anthropic_sse_with_mapping<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    keepalive: Option<std::time::Duration>,
    web_search_name: Option<String>,
    map_call: Option<ToolMap>,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    let mut conv = GeminiSseConverter::with_web_search_name(web_search_name);
    conv.tool_mapper = map_call;
    gemini_sse_stream(upstream, keepalive, conv)
}

pub(crate) fn gemini_sse_stream<E: std::fmt::Display + Send + 'static>(
    upstream: impl Stream<Item = std::result::Result<Bytes, E>> + Send + 'static,
    keepalive: Option<std::time::Duration>,
    mut conv: GeminiSseConverter,
) -> impl Stream<Item = std::io::Result<Bytes>> + Send {
    let strict = conv.strict;
    let events = async_stream::stream! {
        tokio::pin!(upstream);

        while let Some(item) = upstream.next().await {
            match item {
                Ok(bytes) => {
                    if let Some(chunk) = concat_events_bytes(conv.push_bytes(&bytes)) {
                        yield Ok(chunk);
                    }
                    if conv.finished {
                        return;
                    }
                }
                Err(e) => {
                    yield Ok(Bytes::from(stream_failure_event(&format!("上游流读取失败：{e}"), strict)));
                    return;
                }
            }
        }

        if let Some(chunk) = concat_events_bytes(conv.finish()) {
            yield Ok(chunk);
        }
    };
    let idle = (strict || keepalive.is_some()).then_some(SSE_STREAM_IDLE_TIMEOUT);
    sse_keepalive_inner(events, keepalive, idle, strict)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_sse(raw: &str) -> Vec<(String, Value)> {
        raw.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let mut event = String::new();
                let mut data = String::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data = v.trim().to_string();
                    }
                }
                (event, serde_json::from_str(&data).expect("SSE data 应为合法 JSON"))
            })
            .collect()
    }

    #[test]
    fn request_full_mapping() {
        let req = json!({
            "model": "gpt-4o",
            "system": [
                {"type": "text", "text": "你是助手", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": ""},
                {"type": "text", "text": "请简洁回答"}
            ],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "看这张图"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "QUJD"}},
                        {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "先想一下"},
                        {"type": "redacted_thinking", "data": "secret"},
                        {"type": "text", "text": "我来查一下"},
                        {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}},
                        {"type": "tool_use", "id": "toolu_2", "name": "list_dir", "input": {"dir": "."}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "hello"},
                        {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "text", "text": "line1"}, {"type": "text", "text": "line2"}]}
                    ]
                }
            ],
            "tools": [
                {
                    "name": "read_file",
                    "description": "读文件",
                    "input_schema": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "cache_control": {"type": "ephemeral"},
                        "properties": {
                            "path": {"type": "string", "cache_control": {"type": "ephemeral"}}
                        },
                        "required": ["path"]
                    }
                },
                {
                    "name": "ping",
                    "description": "",
                    "input_schema": {}
                }
            ],
            "tool_choice": {"type": "tool", "name": "read_file"},
            "max_tokens": 1024,
            "temperature": 0.5,
            "top_p": 0.9,
            "stop_sequences": ["END"],
            "stream": true,
            "metadata": {"user_id": "u1"},
            "thinking": {"type": "enabled", "budget_tokens": 2000}
        });

        let out = anthropic_to_openai_chat(&req).unwrap();
        assert_eq!(out["model"], "gpt-4o");
        assert_eq!(out["max_tokens"], 1024);
        assert!(out.get("max_completion_tokens").is_none());
        assert_eq!(out["temperature"], 0.5);
        assert_eq!(out["top_p"], 0.9);
        assert_eq!(out["stop"], json!(["END"]));
        assert_eq!(out["stream"], true);
        assert_eq!(out["stream_options"], json!({"include_usage": true}));
        // 不透传 Anthropic 专有字段
        assert!(out.get("metadata").is_none());
        assert!(out.get("thinking").is_none());

        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role": "system", "content": "你是助手\n请简洁回答"}));
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"][0], json!({"type": "text", "text": "看这张图"}));
        assert_eq!(msgs[1]["content"][1], json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUJD"}}));
        assert_eq!(msgs[1]["content"][2], json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}));

        // assistant 消息丢弃 thinking/redacted_thinking，保留文本和 tool_calls
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "我来查一下");
        let tcs = msgs[2]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0]["id"], "toolu_1");
        assert_eq!(tcs[0]["function"]["name"], "read_file");
        assert_eq!(serde_json::from_str::<Value>(tcs[0]["function"]["arguments"].as_str().unwrap()).unwrap(), json!({"path": "a.txt"}));

        // 两个 tool_result 各发一条 role: tool
        assert_eq!(msgs[3], json!({"role": "tool", "tool_call_id": "toolu_1", "content": "hello"}));
        assert_eq!(msgs[4], json!({"role": "tool", "tool_call_id": "toolu_2", "content": "line1\nline2"}));

        // tools schema 清理
        let tools = out["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["description"], "读文件");
        let params0 = &tools[0]["function"]["parameters"];
        assert_eq!(params0["type"], "object");
        assert!(params0.get("$schema").is_none());
        assert!(params0.get("cache_control").is_none());
        assert!(params0["properties"]["path"].get("cache_control").is_none());
        // 空 description 省略
        assert!(tools[1]["function"].get("description").is_none());
        assert_eq!(tools[1]["function"]["parameters"]["type"], "object");

        // tool_choice
        assert_eq!(out["tool_choice"], json!({"type": "function", "function": {"name": "read_file"}}));
    }

    #[test]
    fn request_o_series_and_tool_choice_and_empty_system() {
        for model in ["o1", "o1-mini", "o3-mini", "o4-mini", "openai/o3"] {
            let out = anthropic_to_openai_chat(&json!({
                "model": model,
                "system": "",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 500,
                "tool_choice": {"type": "any"}
            }))
            .unwrap();
            assert_eq!(out["max_completion_tokens"], 500, "{model}");
            assert!(out.get("max_tokens").is_none(), "{model}");
            assert_eq!(out["tool_choice"], "required");
            assert_eq!(out["messages"].as_array().unwrap().len(), 1, "空 system 不发");
            assert!(out.get("stream_options").is_none());
        }

        let out_auto = anthropic_to_openai_chat(&json!({"model": "gpt-4o", "messages": [], "tool_choice": {"type": "auto"}})).unwrap();
        assert_eq!(out_auto["tool_choice"], "auto");
        let out_none = anthropic_to_openai_chat(&json!({"model": "gpt-4o", "messages": [], "tool_choice": {"type": "none"}})).unwrap();
        assert_eq!(out_none["tool_choice"], "none");
    }

    #[test]
    fn non_streaming_response_mapping() {
        let up = json!({
            "id": "chatcmpl-123",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "reasoning_content": "应该被丢弃的思考",
                    "content": "好的，马上执行",
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "run", "arguments": "{\"cmd\":\"ls\"}"}
                        },
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {"name": "broken", "arguments": "{not json"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 35,
                "prompt_tokens_details": {"cached_tokens": 40}
            }
        });
        let out = openai_chat_to_anthropic(&up).unwrap();
        assert_eq!(out["id"], "msg_chatcmpl-123");
        assert_eq!(out["type"], "message");
        assert_eq!(out["role"], "assistant");
        assert_eq!(out["model"], "gpt-4o");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["stop_sequence"], Value::Null);
        assert_eq!(
            out["usage"],
            json!({"input_tokens": 80, "output_tokens": 35, "cache_read_input_tokens": 40})
        );
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 3, "reasoning_content 应被丢弃");
        assert_eq!(content[0], json!({"type": "text", "text": "好的，马上执行"}));
        assert_eq!(content[1], json!({"type": "tool_use", "id": "call_1", "name": "run", "input": {"cmd": "ls"}}));
        assert_eq!(content[2], json!({"type": "tool_use", "id": "call_2", "name": "broken", "input": {}}));
    }

    #[test]
    fn streaming_chunked_text_and_tools() {
        let sse_input = concat!(
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"世界\"}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"p\\\"\"}}]}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"x\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"write\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"cmpl-1\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":22,\"prompt_tokens_details\":{\"cached_tokens\":10}}}\n\n",
            "data: [DONE]\n\n"
        );

        // 故意按 7 字节切块（会劈开多字节 UTF-8 中文和行边界）
        let mut conv = SseConverter::new();
        let mut raw = String::new();
        for piece in sse_input.as_bytes().chunks(7) {
            for ev in conv.push_bytes(piece) {
                raw.push_str(&ev);
            }
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }

        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // index 0: text
                "content_block_delta", // "你好"
                "content_block_delta", // "世界"
                "content_block_stop",  // stop text 0
                "content_block_start", // index 1: tool read
                "content_block_delta", // "{\"p\""
                "content_block_delta", // ":\"x\"}"
                "content_block_stop",  // stop tool 1
                "content_block_start", // index 2: tool write
                "content_block_delta", // "{}"
                "content_block_stop",  // stop tool 2
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[0].1["message"]["id"], "msg_cmpl-1");
        assert_eq!(events[0].1["message"]["model"], "gpt-4o");
        assert_eq!(events[2].1["delta"]["text"], "你好");
        assert_eq!(events[3].1["delta"]["text"], "世界");
        assert_eq!(events[5].1["content_block"], json!({"type": "tool_use", "id": "call_a", "name": "read", "input": {}}));
        assert_eq!(events[12].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(
            events[12].1["usage"],
            json!({"input_tokens": 70, "output_tokens": 22, "cache_read_input_tokens": 10})
        );
    }

    #[test]
    fn chat_streams_thinking_before_text_and_tools() {
        let mut conv = SseConverter::new();
        let first = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"分析\"}}]}\r\n\r\n";
        let mut raw = String::new();
        for piece in first.as_bytes().chunks(1) {
            raw.push_str(&conv.push_bytes(piece).concat());
        }
        assert_eq!(parse_sse(&raw).last().unwrap().1["delta"]["thinking"], "分析");
        for delta in [
            json!({"reasoning":"完成", "content":"正文"}),
            json!({"reasoning_content":"准备调用"}),
            json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{}"}}]}),
        ] {
            let frame = format!("data: {}\n\n", json!({"choices":[{"delta":delta}]}));
            raw.push_str(&conv.push_bytes(frame.as_bytes()).concat());
        }
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let content = reconstruct_anthropic_content(&events);
        assert_eq!(content[0], json!({"type":"thinking","thinking":"分析完成"}));
        assert_eq!(content[1], json!({"type":"text","text":"正文"}));
        assert_eq!(content[2]["thinking"], "准备调用");
        assert_eq!(content[3]["name"], "read");
    }

    #[test]
    fn responses_streams_summary_once_across_done_snapshots() {
        let mut conv = ResponsesSseConverter::new();
        let mut raw = String::new();
        let first = "event: response.reasoning_summary_text.delta\ndata: {\"delta\":\"第一\"}\n\n";
        for piece in first.as_bytes().chunks(3) {
            raw.push_str(&conv.push_bytes(piece).concat());
        }
        assert_eq!(parse_sse(&raw).last().unwrap().1["delta"]["thinking"], "第一");
        for frame in [
            json!({"type":"response.reasoning_summary_text.done","text":"第一段"}),
            json!({"type":"response.reasoning_summary_part.done","part":{"text":"第一段"}}),
            json!({"type":"response.reasoning_summary_text.delta","summary_index":1,"delta":"第二段"}),
            json!({"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"opaque",
                "summary":[{"type":"summary_text","text":"第一段"},{"type":"summary_text","text":"第二段"}]}}),
            json!({"type":"response.output_text.delta","delta":"回答"}),
            json!({"type":"response.output_item.done","item":{"type":"reasoning","summary":[{"text":"补充"}]}}),
            json!({"type":"response.completed","response":{"usage":{"output_tokens":12}}}),
        ] {
            raw.push_str(&conv.push_bytes(format!("data: {frame}\n\n").as_bytes()).concat());
        }
        assert!(!raw.contains("opaque"));
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        assert_eq!(reconstruct_anthropic_content(&events), vec![
            json!({"type":"thinking","thinking":"第一段\n\n第二段"}),
            json!({"type":"text","text":"回答"}),
            json!({"type":"thinking","thinking":"补充"}),
        ]);
        assert_eq!(events[events.len() - 2].1["usage"]["output_tokens"], 12);
        assert!(conv.finish().is_empty());
    }

    #[test]
    fn openai_respects_hidden_thinking_and_non_streaming() {
        let mut body = json!({"model":"gpt-5.4","stream":true,"messages":[{"role":"user","content":"hi"}],
            "output_config":{"effort":"high"}});
        for thinking in [json!({"type":"disabled"}), json!({"type":"adaptive","display":"omitted"})] {
            body["thinking"] = thinking;
            assert!(anthropic_to_openai_responses(&body).unwrap()["reasoning"]["summary"].is_null());
            let mut conv = ResponsesSseConverter::new();
            conv.show_thinking = show_thinking(&body);
            let raw = conv.push_bytes(concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"hidden\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: [DONE]\n\n"
            ).as_bytes()).concat();
            assert_eq!(reconstruct_anthropic_content(&parse_sse(&raw)), vec![json!({"type":"text","text":"ok"})]);
        }
        body["thinking"] = json!({"type":"adaptive"});
        body["stream"] = json!(false);
        let req = anthropic_to_codex_oauth_responses(&body).unwrap();
        assert_eq!(req["reasoning"], json!({"effort":"high"}));
    }

    #[test]
    fn openai_ping_during_silence_preserves_partial_frame() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (tx, rx) = futures::channel::mpsc::unbounded::<std::io::Result<Bytes>>();
            tx.unbounded_send(Ok(Bytes::from_static(b"data: {\"choices\":["))).unwrap();
            let events = openai_sse_to_anthropic_sse(rx);
            let mut stream = std::pin::pin!(with_sse_keepalive(
                events,
                Some(std::time::Duration::from_millis(10)),
                Some(SSE_STREAM_IDLE_TIMEOUT),
            ));
            assert_eq!(stream.next().await.unwrap().unwrap(), SSE_PING);
            tx.unbounded_send(Ok(Bytes::from_static(b"{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"))).unwrap();
            drop(tx);
            let mut raw = String::new();
            while let Some(chunk) = stream.next().await {
                raw.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
            }
            assert!(raw.contains("\"text\":\"ok\""));
            assert_eq!(raw.matches("event: message_stop").count(), 1);
        });
    }

    #[test]
    fn streaming_edge_cases_error_eof_and_empty() {
        // 1. 上游发 error 对象
        let mut conv = SseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(b"data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"too fast\"}}\n\n") {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "error");
        assert_eq!(events[0].1["error"]["message"], "too fast");

        // 2. 没有 [DONE] 就断流，补齐 content_block_stop / message_delta / message_stop
        let mut conv = SseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(b"data: {\"id\":\"c2\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n") {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec!["message_start", "content_block_start", "content_block_delta", "content_block_stop", "message_delta", "message_stop"]
        );

        // 3. 一直没内容的流也要发 message_start / message_delta / message_stop
        let mut conv = SseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(b"data: [DONE]\n\n") {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(names, vec!["message_start", "message_delta", "message_stop"]);
    }

    #[test]
    fn responses_request_mapping() {
        let req = json!({
            "model": "gpt-5.4",
            "system": [
                {"type": "text", "text": "规则一"},
                {"type": "text", "text": "规则二"}
            ],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "帮我看看"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "思考"},
                        {"type": "text", "text": "调用工具"},
                        {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "a.rs"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "call_1", "content": "fn main() {}"}
                    ]
                }
            ],
            "tools": [
                {
                    "name": "read",
                    "description": "读文件",
                    "input_schema": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "properties": {"path": {"type": "string", "cache_control": {"type": "ephemeral"}}}
                    }
                }
            ],
            "tool_choice": {"type": "tool", "name": "read"},
            "max_tokens": 1,
            "stop_sequences": ["STOP"],
            "stream": true,
            "metadata": {"user_id": "u1"}
        });
        let out = anthropic_to_openai_responses(&req).unwrap();
        assert_eq!(out["model"], "gpt-5.4");
        assert_eq!(out["instructions"], "规则一\n\n规则二");
        assert_eq!(out["max_output_tokens"], 16, "低于 16 的预算抬到 16");
        assert!(out.get("stop_sequences").is_none() && out.get("stop").is_none());
        assert!(out.get("metadata").is_none());
        assert_eq!(out["tool_choice"], json!({"type": "function", "name": "read"}));
        assert_eq!(out["tools"][0]["type"], "function");
        assert_eq!(out["tools"][0]["strict"], false);
        assert_eq!(out["tools"][0]["name"], "read");
        assert_eq!(out["tools"][0]["parameters"]["type"], "object");
        assert!(out["tools"][0]["parameters"].get("$schema").is_none());
        assert!(out["tools"][0]["parameters"]["properties"]["path"].get("cache_control").is_none());

        let input = out["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0], json!({"type": "input_text", "text": "帮我看看"}));
        assert_eq!(input[0]["content"][1], json!({"type": "input_image", "image_url": "data:image/png;base64,QUJD"}));
        assert_eq!(input[1], json!({"role": "assistant", "content": [{"type": "output_text", "text": "调用工具"}]}));
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["name"], "read");
        assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_1", "output": "fn main() {}"}));
    }

    #[test]
    fn responses_non_streaming_response() {
        let up = json!({
            "id": "resp_123",
            "model": "gpt-5.4",
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "内部思考"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "完成"}]},
                {"type": "function_call", "call_id": "fc_1", "name": "ls", "arguments": "{\"dir\":\".\"}"}
            ],
            "usage": {
                "input_tokens": 50,
                "output_tokens": 12,
                "input_tokens_details": {"cached_tokens": 10}
            }
        });
        let out = openai_responses_to_anthropic(&up).unwrap();
        assert_eq!(out["id"], "msg_resp_123");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"], json!({"input_tokens": 40, "output_tokens": 12, "cache_read_input_tokens": 10}));
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "reasoning 应被丢弃");
        assert_eq!(content[0], json!({"type": "text", "text": "完成"}));
        assert_eq!(content[1], json!({"type": "tool_use", "id": "fc_1", "name": "ls", "input": {"dir": "."}}));

        let failed = json!({"status": "failed", "error": {"message": "bad req"}});
        assert!(openai_responses_to_anthropic(&failed).is_err());
    }

    #[test]
    fn responses_streaming_chunked_and_edges() {
        let sse_input = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_s1\",\"model\":\"gpt-5.4\"}}\n\n",
            "event: response.content_part.added\ndata: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"世界\"}\n\n",
            "event: response.content_part.done\ndata: {\"type\":\"response.content_part.done\",\"part\":{\"type\":\"output_text\",\"text\":\"你好世界\"}}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_x\",\"name\":\"read\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"a\\\"\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\":1}\"}\n\n",
            "event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"arguments\":\"{\\\"a\\\":1}\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":5}}}}\n\n"
        );

        let mut conv = ResponsesSseConverter::new();
        let mut raw = String::new();
        for piece in sse_input.as_bytes().chunks(11) {
            for ev in conv.push_bytes(piece) {
                raw.push_str(&ev);
            }
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }

        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // text 0
                "content_block_delta", // "你好"
                "content_block_delta", // "世界"
                "content_block_stop",  // stop text 0
                "content_block_start", // tool 1
                "content_block_delta", // "{\"a\""
                "content_block_delta", // ":1}"
                "content_block_stop",  // stop tool 1
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[0].1["message"]["id"], "msg_resp_s1");
        assert_eq!(events[5].1["content_block"], json!({"type": "tool_use", "id": "call_x", "name": "read", "input": {}}));
        assert_eq!(events[9].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(events[9].1["usage"], json!({"input_tokens": 25, "output_tokens": 10, "cache_read_input_tokens": 5}));

        // response.failed → error 事件
        let mut conv = ResponsesSseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}}\n\n") {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "error");
        assert_eq!(events[0].1["error"]["message"], "boom");

        // 断流补齐
        let mut conv = ResponsesSseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n") {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec!["message_start", "content_block_start", "content_block_delta", "content_block_stop", "message_delta", "message_stop"]
        );
    }

    #[test]
    fn gemini_request_mapping() {
        let req = json!({
            "model": "gemini-3-pro-preview",
            "system": [{"type": "text", "text": "你是助手"}],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "看图"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "QUJD"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "内部"},
                        {"type": "tool_use", "id": "gemini_synth_abc", "name": "read", "input": {"path": "a.rs"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "gemini_synth_abc", "content": "ok"},
                        {"type": "text", "text": "继续"}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call_2", "name": "simple", "input": {"q": "x"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "call_2", "content": "done"}
                    ]
                }
            ],
            "tools": [
                {
                    "name": "simple",
                    "description": "简单工具",
                    "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}
                },
                {
                    "name": "strict_tool",
                    "description": "带 additionalProperties",
                    "input_schema": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "object",
                        "properties": {"p": {"type": "string"}},
                        "additionalProperties": false
                    }
                }
            ],
            "tool_choice": {"type": "tool", "name": "simple"},
            "top_k": 32,
            "max_tokens": 512,
            "temperature": 0.3,
            "stop_sequences": ["END"]
        });

        let out = anthropic_to_gemini(&req).unwrap();
        assert_eq!(out["systemInstruction"], json!({"parts": [{"text": "你是助手"}]}));
        assert_eq!(out["generationConfig"]["maxOutputTokens"], 512);
        assert_eq!(out["generationConfig"]["topK"], 32);
        assert_eq!(out["generationConfig"]["stopSequences"], json!(["END"]));
        assert_eq!(out["toolConfig"], json!({"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["simple"]}}));

        let decls = out["tools"][0]["functionDeclarations"].as_array().unwrap();
        assert!(decls[0].get("parameters").is_some() && decls[0].get("parametersJsonSchema").is_none());
        assert!(decls[1].get("parametersJsonSchema").is_some() && decls[1].get("parameters").is_none());

        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][1], json!({"inlineData": {"mimeType": "image/jpeg", "data": "QUJD"}}));
        // 合成 id 不发给上游
        assert_eq!(contents[1]["role"], "model");
        assert!(contents[1]["parts"][0]["functionCall"].get("id").is_none());
        // functionResponse 与 text 拆成两条 user content
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "read");
        assert_eq!(contents[2]["parts"][0]["functionResponse"]["response"]["content"], "ok");
        assert_eq!(contents[3], json!({"role": "user", "parts": [{"text": "继续"}]}));
        // 当前轮次（以纯 functionResponse 结尾）的 Gemini 3 functionCall 自动补 skip_thought_signature_validator
        assert_eq!(contents[4]["role"], "model");
        assert_eq!(contents[4]["parts"][0]["functionCall"]["id"], "call_2");
        assert_eq!(contents[4]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
        assert_eq!(contents[5]["parts"][0]["functionResponse"]["name"], "simple");
    }

    #[test]
    fn gemini_non_streaming_response() {
        let up = json!({
            "responseId": "resp-g1",
            "modelVersion": "gemini-2.5-pro",
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "内部思考"},
                        {"text": "准备读取"},
                        {"functionCall": {"name": "read", "args": {"path": "README.md"}}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 40,
                "candidatesTokenCount": 15,
                "cachedContentTokenCount": 8
            }
        });
        let out = gemini_to_anthropic(&up).unwrap();
        assert_eq!(out["id"], "msg_resp-g1");
        assert_eq!(out["model"], "gemini-2.5-pro");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["usage"], json!({"input_tokens": 32, "output_tokens": 15, "cache_read_input_tokens": 8}));
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 3, "thought 应映射为 thinking 块");
        assert_eq!(content[0], json!({"type": "thinking", "thinking": "内部思考"}));
        assert_eq!(content[1], json!({"type": "text", "text": "准备读取"}));
        assert_eq!(content[2]["type"], "tool_use");
        assert_eq!(content[2]["name"], "read");
        assert!(content[2]["id"].as_str().unwrap().starts_with("gemini_synth_"));
    }

    #[test]
    fn gemini_stream_preserves_interleaved_parts_and_skips_snapshot_prefixes() {
        let mut conv = GeminiSseConverter::new();
        let mut raw = String::new();
        for parts in [
            json!([{"text":"开头"},{"thought":true,"text":"思考"},{"text":"正文"}]),
            json!([{"text":"开"},{"text":"头正文追加"},{"thought":true,"text":"思"},{"thought":true,"text":"考"}]),
            json!([{"text":"！"},{"text":"！"}]),
        ] {
            let frame = json!({"candidates":[{"content":{"parts":parts}}]});
            for bytes in format!("data: {frame}\r\n\r\n").as_bytes().chunks(2) {
                raw.push_str(&conv.push_bytes(bytes).concat());
            }
        }
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        assert_eq!(reconstruct_anthropic_content(&events), vec![
            json!({"type":"text","text":"开头"}),
            json!({"type":"thinking","thinking":"思考"}),
            json!({"type":"text","text":"正文追加！！"}),
        ]);
    }

    #[test]
    fn gemini_hidden_thought_keeps_tool_signature() {
        let mut body = json!({"model":"models/gemini-3-pro","stream":true,"messages":[],
            "thinking":{"type":"adaptive","display":"omitted"}});
        let req = anthropic_to_gemini(&body).unwrap();
        assert!(req.pointer("/generationConfig/thinkingConfig").is_none());
        let mut conv = GeminiSseConverter::for_request(&body, &req);
        let frame = json!({"candidates":[{"content":{"parts":[
            {"thought":true,"text":"隐藏摘要"},
            {"functionCall":{"name":"read","args":{}},"thoughtSignature":"sig"}
        ]}}]});
        let mut raw = conv.push_bytes(format!("data: {frame}\n\n").as_bytes()).concat();
        raw.push_str(&conv.finish().concat());
        assert_valid_sse_blocks(&parse_sse(&raw));
        assert!(!raw.contains("隐藏摘要"));
        assert!(raw.contains("clade_gemini_sig:sig"));
        assert!(raw.contains("tool_use"));

        body["thinking"] = json!({"type":"enabled"});
        assert_eq!(anthropic_to_gemini(&body).unwrap()["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
        body["model"] = json!("gemini-2.0-flash");
        assert!(anthropic_to_gemini(&body).unwrap().pointer("/generationConfig/thinkingConfig").is_none());
    }

    #[test]
    fn gemini_streaming_chunked_and_edges() {
        let sse_input = concat!(
            "data: {\"responseId\":\"g-s1\",\"modelVersion\":\"gemini-2.5-flash\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"想一下\"},{\"text\":\"你好\"}]}}]}\n\n",
            "data: {\"responseId\":\"g-s1\",\"modelVersion\":\"gemini-2.5-flash\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"世界\"},{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"ls\",\"args\":{\"dir\":\".\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":25,\"candidatesTokenCount\":9,\"cachedContentTokenCount\":5}}\n\n"
        );
        let mut conv = GeminiSseConverter::new();
        let mut raw = String::new();
        for piece in sse_input.as_bytes().chunks(13) {
            for ev in conv.push_bytes(piece) {
                raw.push_str(&ev);
            }
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // thinking 0
                "content_block_delta", // "想一下"
                "content_block_stop",  // stop thinking 0
                "content_block_start", // text 1
                "content_block_delta", // "你好"
                "content_block_delta", // "世界"
                "content_block_stop",  // stop text 1
                "content_block_start", // tool 2
                "content_block_delta", // "{\"dir\":\".\"}"
                "content_block_stop",  // stop tool 2
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[0].1["message"]["id"], "msg_g-s1");
        assert_eq!(events[1].1["content_block"], json!({"type": "thinking", "thinking": ""}));
        assert_eq!(events[2].1["delta"], json!({"type": "thinking_delta", "thinking": "想一下"}));
        assert_eq!(events[4].1["content_block"], json!({"type": "text", "text": ""}));
        assert_eq!(events[11].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(events[11].1["usage"], json!({"input_tokens": 20, "output_tokens": 9, "cache_read_input_tokens": 5}));
    }

    #[test]
    fn gemini_split_usage_matches_stream_and_collected_response() {
        let sse = concat!(
            "data: {\"usageMetadata\":{\"promptTokenCount\":100},\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
            "data: {\"usageMetadata\":{\"cachedContentTokenCount\":80,\"thoughtsTokenCount\":3}}\n\n",
            "data: {\"usageMetadata\":{\"candidatesTokenCount\":7},\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
        );
        let expected = json!({"input_tokens":20,"cache_read_input_tokens":80,"output_tokens":10});
        let mut conv = GeminiSseConverter::new();
        let mut raw = conv.push_bytes(sse.as_bytes()).concat();
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        let delta = events.iter().find(|(name, _)| name == "message_delta").unwrap();
        assert_eq!(delta.1["usage"], expected);
        assert_eq!(collect_gemini_sse_to_anthropic(sse.as_bytes()).unwrap()["usage"], expected);

        let mut usage = None;
        merge_gemini_usage(&mut usage, &json!({"promptTokenCount":100,"candidatesTokenCount":2}));
        merge_gemini_usage(&mut usage, &json!({"totalTokenCount":110}));
        assert_eq!(map_gemini_usage(usage.as_ref())["output_tokens"], 10);
    }

    #[test]
    fn gemini_early_thinking_reuses_or_closes_block_cleanly() {
        // 1. 抢先进入 thinking 块后，上游陆续返回 thought + text，复用 index=0 不重复发 message_start
        let mut conv = GeminiSseConverter::new();
        let mut raw = conv.start_early_thinking("gemini-4-neon-high").concat();
        let sse_with_thought = concat!(
            "data: {\"response\":{\"responseId\":\"g-e1\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"第一步\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"结论\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5}}}\n\n"
        );
        for ev in conv.push_bytes(sse_with_thought.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // early thinking 0
                "content_block_delta", // thinking_delta "第一步"
                "content_block_stop",  // stop thinking 0
                "content_block_start", // text 1
                "content_block_delta", // text_delta "结论"
                "content_block_stop",  // stop text 1
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[0].1["message"]["model"], "gemini-4-neon-high");
        assert_eq!(events[2].1["index"], 0);
        assert_eq!(events[2].1["delta"], json!({"type": "thinking_delta", "thinking": "第一步"}));
        assert_eq!(events[4].1["index"], 1);
        assert_eq!(events[5].1["delta"], json!({"type": "text_delta", "text": "结论"}));

        // 2. 抢先进入 thinking 块后，上游直接返回 text（无 thought），先关掉空 thinking 0 再开 text 1
        let mut conv2 = GeminiSseConverter::new();
        let mut raw2 = conv2.start_early_thinking("gemini-4-carbon-high").concat();
        let sse_text_only = "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"直接回答\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":8,\"candidatesTokenCount\":4}}}\n\n";
        for ev in conv2.push_bytes(sse_text_only.as_bytes()) {
            raw2.push_str(&ev);
        }
        for ev in conv2.finish() {
            raw2.push_str(&ev);
        }
        let events2 = parse_sse(&raw2);
        let names2: Vec<&str> = events2.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names2,
            vec![
                "message_start",
                "content_block_start", // early thinking 0
                "content_block_stop",  // stop empty thinking 0
                "content_block_start", // text 1
                "content_block_delta", // text_delta "直接回答"
                "content_block_stop",  // stop text 1
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events2[2].1["index"], 0);
        assert_eq!(events2[3].1["index"], 1);
    }

    #[test]
    fn gemini_sse_keepalive_emits_ping_during_silence() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let raw = rt.block_on(async {
            let upstream = async_stream::stream! {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
                ));
            };
            let mut sse = std::pin::pin!(gemini_sse_to_anthropic_sse_with_keepalive(
                upstream,
                Some(std::time::Duration::from_millis(25)),
            ));
            let mut out = String::new();
            while let Some(chunk) = sse.next().await {
                out.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
            }
            out
        });
        assert!(raw.contains("event: ping\ndata: {\"type\":\"ping\"}\n\n"), "{raw}");
        assert!(raw.contains("\"text\":\"ok\""), "{raw}");
        assert!(raw.contains("event: message_stop"), "{raw}");
    }

    #[test]
    fn tool_result_images_extracted_across_protocols() {
        let base_messages = json!([
            {
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call_img_1", "name": "Read", "input": {"file_path": "a.png"}},
                    {"type": "tool_use", "id": "call_img_2", "name": "Read", "input": {"file_path": "b.png"}}
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_img_1",
                        "content": [
                            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "IMG_DATA_1"}}
                        ]
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_img_2",
                        "content": [
                            {"type": "text", "text": "说明文字"},
                            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "IMG_DATA_2"}}
                        ]
                    }
                ]
            }
        ]);

        // 1. Gemini 3+/4（含 Antigravity）：图片进入 functionResponse.parts，不序列化进 response.content
        let g4 = anthropic_to_gemini(&json!({
            "model": "gemini-4-neon-high",
            "messages": base_messages
        }))
        .unwrap();
        let g4_contents = g4["contents"].as_array().unwrap();
        assert_eq!(g4_contents.len(), 2);
        let frs = g4_contents[1]["parts"].as_array().unwrap();
        assert_eq!(frs.len(), 2);
        assert_eq!(frs[0]["functionResponse"]["response"]["content"], "[tool result image attached]");
        assert_eq!(
            frs[0]["functionResponse"]["parts"],
            json!([{"inlineData": {"mimeType": "image/png", "data": "IMG_DATA_1"}}])
        );
        assert_eq!(frs[1]["functionResponse"]["response"]["content"], "说明文字");
        assert_eq!(
            frs[1]["functionResponse"]["parts"],
            json!([{"inlineData": {"mimeType": "image/jpeg", "data": "IMG_DATA_2"}}])
        );

        // 2. Gemini 2.x：functionResponse 不放 parts，图片拆到紧随其后的 user content
        let g2 = anthropic_to_gemini(&json!({
            "model": "gemini-2.5-pro",
            "messages": base_messages
        }))
        .unwrap();
        let g2_contents = g2["contents"].as_array().unwrap();
        assert_eq!(g2_contents.len(), 3);
        assert!(g2_contents[1]["parts"][0]["functionResponse"].get("parts").is_none());
        assert!(!g2_contents[1]["parts"][0]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap()
            .contains("IMG_DATA_1"));
        assert_eq!(
            g2_contents[2]["parts"][1],
            json!({"inlineData": {"mimeType": "image/png", "data": "IMG_DATA_1"}})
        );
        assert_eq!(
            g2_contents[2]["parts"][3],
            json!({"inlineData": {"mimeType": "image/jpeg", "data": "IMG_DATA_2"}})
        );

        // 3a. 通用 OpenAI Responses：function_call_output.output 保持纯字符串，图片集中放到全部并列 tool_result 之后的 user 消息
        let resp = anthropic_to_openai_responses(&json!({
            "model": "subq-savant-1.4",
            "messages": base_messages
        }))
        .unwrap();
        let input = resp["input"].as_array().unwrap();
        assert_eq!(input.len(), 5);
        assert_eq!(input[2], json!({"type": "function_call_output", "call_id": "call_img_1", "output": "[tool result image attached]"}));
        assert_eq!(input[3], json!({"type": "function_call_output", "call_id": "call_img_2", "output": "说明文字"}));
        assert_eq!(input[4]["role"], "user");
        assert_eq!(
            input[4]["content"][1],
            json!({"type": "input_image", "image_url": "data:image/png;base64,IMG_DATA_1"})
        );
        assert_eq!(
            input[4]["content"][3],
            json!({"type": "input_image", "image_url": "data:image/jpeg;base64,IMG_DATA_2"})
        );

        // 3b. OpenAI Responses 在同一 user 消息中 tool_result 后紧跟文本时，图片与文本合并到同一条 user 消息
        let resp_tail = anthropic_to_openai_responses(&json!({
            "model": "subq-savant-1.4",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_img_1",
                            "is_error": true,
                            "content": [
                                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "IMG_DATA_1"}}
                            ]
                        },
                        {"type": "text", "text": "请总结"}
                    ]
                }
            ]
        }))
        .unwrap();
        let tail_in = resp_tail["input"].as_array().unwrap();
        assert_eq!(tail_in.len(), 2);
        assert_eq!(tail_in[0]["output"], "[Tool Error]\n[tool result image attached]");
        assert_eq!(tail_in[1]["role"], "user");
        assert_eq!(tail_in[1]["content"].as_array().unwrap().len(), 3);
        assert_eq!(tail_in[1]["content"][1], json!({"type": "input_image", "image_url": "data:image/png;base64,IMG_DATA_1"}));
        assert_eq!(tail_in[1]["content"][2], json!({"type": "input_text", "text": "请总结"}));

        // 3c. Codex OAuth Responses：原生支持 output 为 input_text / input_image 数组
        let codex = anthropic_to_codex_oauth_responses(&json!({
            "model": "gpt-6.3-astra",
            "messages": base_messages
        }))
        .unwrap();
        let codex_in = codex["input"].as_array().unwrap();
        assert_eq!(
            codex_in[2]["output"],
            json!([{"type": "input_image", "image_url": "data:image/png;base64,IMG_DATA_1"}])
        );
        assert_eq!(
            codex_in[3]["output"],
            json!([
                {"type": "input_text", "text": "说明文字"},
                {"type": "input_image", "image_url": "data:image/jpeg;base64,IMG_DATA_2"}
            ])
        );

        // 4. OpenAI Chat：tool 消息仅留文本，图片集中放到紧随其后的 user 消息
        let chat = anthropic_to_openai_chat(&json!({
            "model": "gpt-4o",
            "messages": base_messages
        }))
        .unwrap();
        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs[1], json!({"role": "tool", "tool_call_id": "call_img_1", "content": "[tool result image attached]"}));
        assert_eq!(msgs[2], json!({"role": "tool", "tool_call_id": "call_img_2", "content": "说明文字"}));
        assert_eq!(msgs[3]["role"], "user");
        assert_eq!(
            msgs[3]["content"][1],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,IMG_DATA_1"}})
        );
        assert_eq!(
            msgs[3]["content"][3],
            json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,IMG_DATA_2"}})
        );
    }

    #[test]
    fn gemini_web_search_request_and_grounding_response() {
        // 1. 仅含 web_search_20250305（Claude Code 内置 WebSearch 专用请求）：映射为 googleSearch 且不写 functionCallingConfig
        let req = json!({
            "model": "gemini-4-neon-high",
            "messages": [{"role": "user", "content": "latest rust version"}],
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}],
            "tool_choice": {"type": "tool", "name": "web_search"}
        });
        assert_eq!(anthropic_web_search_tool_name(&req), Some("web_search"));
        let g = anthropic_to_gemini(&req).unwrap();
        assert_eq!(g["tools"], json!([{ "googleSearch": {} }]));
        assert!(g.get("toolConfig").is_none());

        // 2. 同时带普通函数与 web_search 时：避免 Gemini/v1internal 400，只发 functionDeclarations
        let mixed = json!({
            "model": "gemini-4-neon-high",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "read_file", "description": "读文件", "input_schema": {"type": "object", "properties": {}}}
            ]
        });
        let gm = anthropic_to_gemini(&mixed).unwrap();
        assert_eq!(gm["tools"][0]["functionDeclarations"][0]["name"], "read_file");
        assert!(gm["tools"][0].get("googleSearch").is_none());
        let mut mixed_conv = GeminiSseConverter::for_request(&mixed, &gm);
        let frame = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"立即返回\"}]}}]}\n\n";
        let first = mixed_conv.push_bytes(frame.as_bytes()).concat();
        assert!(first.contains("立即返回"));
        assert!(!mixed_conv.finish().concat().contains("立即返回"));

        // 3. 非流式响应带 groundingMetadata → server_tool_use + web_search_tool_result + text + usage
        let resp = json!({
            "response": {
                "responseId": "g_ws_1",
                "modelVersion": "gemini-4-neon",
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": "Rust 1.100.0 is the latest."}]},
                    "finishReason": "STOP",
                    "groundingMetadata": {
                        "webSearchQueries": ["latest stable rust version"],
                        "groundingChunks": [
                            {"web": {"title": "rust-lang.org", "uri": "https://example.com/rust"}},
                            {"web": {"title": "releases.rs", "uri": "https://example.com/releases"}}
                        ]
                    }
                }],
                "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 12}
            }
        });
        let anth = gemini_to_anthropic_with_web_search(&resp, Some("web_search")).unwrap();
        assert_eq!(anth["content"][0]["type"], "server_tool_use");
        assert_eq!(anth["content"][0]["name"], "web_search");
        assert_eq!(anth["content"][0]["input"]["query"], "latest stable rust version");
        let sid = anth["content"][0]["id"].as_str().unwrap();
        assert_eq!(anth["content"][1]["type"], "web_search_tool_result");
        assert_eq!(anth["content"][1]["tool_use_id"], sid);
        assert_eq!(anth["content"][1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(anth["content"][1]["content"][0]["url"], "https://example.com/rust");
        assert_eq!(anth["content"][2], json!({"type": "text", "text": "Rust 1.100.0 is the latest."}));
        assert_eq!(anth["usage"]["server_tool_use"]["web_search_requests"], 1);

        // 4. 流式 SSE 带 groundingMetadata → 产出 server_tool_use + web_search_tool_result 事件与 usage
        let sse = concat!(
            "data: {\"response\":{\"responseId\":\"g_ws_2\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"最新是 1.100.0\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\",\"groundingMetadata\":{\"webSearchQueries\":[\"rust latest\"],\"groundingChunks\":[{\"web\":{\"title\":\"rust-lang.org\",\"uri\":\"https://example.com/rust\"}}]}}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5}}}\n\n"
        );
        let mut conv = GeminiSseConverter::for_request(&req, &g);
        let mut raw = String::new();
        for ev in conv.push_bytes(sse.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let start_types: Vec<&str> = events
            .iter()
            .filter(|(e, _)| e == "content_block_start")
            .filter_map(|(_, v)| v.pointer("/content_block/type").and_then(Value::as_str))
            .collect();
        assert_eq!(start_types, vec!["server_tool_use", "web_search_tool_result", "text"]);
        let delta_ev = events.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(delta_ev.1["usage"]["server_tool_use"]["web_search_requests"], 1);

        // 5. collect_gemini_sse_to_anthropic 同样保留 grounding 结果
        let collected = collect_gemini_sse_to_anthropic_with_web_search(sse.as_bytes(), Some("web_search")).unwrap();
        assert_eq!(collected["content"][0]["type"], "server_tool_use");
        assert_eq!(collected["content"][1]["type"], "web_search_tool_result");
        assert_eq!(collected["content"][2]["text"], "最新是 1.100.0");
    }

    #[test]
    fn responses_and_chat_web_search_mapping() {
        let req = json!({
            "model": "gpt-6-luna",
            "messages": [{"role": "user", "content": "search rust"}],
            "tools": [{
                "type": "web_search_20250305",
                "name": "web_search",
                "allowed_domains": ["rust-lang.org"],
                "blocked_domains": ["spam.invalid"]
            }],
            "tool_choice": {"type": "tool", "name": "web_search"}
        });

        // 1. OpenAI Responses API
        let resp_req = anthropic_to_openai_responses(&req).unwrap();
        assert_eq!(
            resp_req["tools"][0],
            json!({
                "type": "web_search",
                "filters": {
                    "allowed_domains": ["rust-lang.org"],
                    "blocked_domains": ["spam.invalid"]
                }
            })
        );
        assert_eq!(resp_req["tool_choice"], json!({"type": "web_search"}));
        assert_eq!(resp_req["include"], json!(["web_search_call.action.sources"]));

        // 2. Codex OAuth Responses
        let codex_req = anthropic_to_codex_oauth_responses(&req).unwrap();
        assert_eq!(codex_req["tools"][0]["type"], "web_search");
        assert_eq!(codex_req["tools"][0]["external_web_access"], true);
        assert!(codex_req["tools"][0]["filters"].get("blocked_domains").is_none());
        assert_eq!(codex_req["tool_choice"], "required");
        let inc = codex_req["include"].as_array().unwrap();
        assert!(inc.contains(&json!("reasoning.encrypted_content")));
        assert!(inc.contains(&json!("web_search_call.action.sources")));

        // 3. OpenAI Chat Completions：过滤托管 web_search，不发无效 tool_choice
        let chat_req = anthropic_to_openai_chat(&req).unwrap();
        assert!(chat_req.get("tools").is_none());
        assert!(chat_req.get("tool_choice").is_none());

        // 4. Responses 非流式响应：web_search_call + url_citation → server_tool_use + web_search_tool_result
        let up_resp = json!({
            "id": "resp_ws_1",
            "status": "completed",
            "model": "gpt-6-luna",
            "output": [
                {
                    "type": "web_search_call",
                    "id": "ws_1",
                    "status": "completed",
                    "action": {
                        "type": "search",
                        "query": "rust docs",
                        "sources": [{"type": "url", "url": "https://doc.rust-lang.org/"}]
                    }
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "See Rust docs.",
                        "annotations": [{
                            "type": "url_citation",
                            "url": "https://doc.rust-lang.org/",
                            "title": "Rust Documentation"
                        }]
                    }]
                }
            ],
            "usage": {"input_tokens": 10, "output_tokens": 20}
        });
        let anth = openai_responses_to_anthropic_with_web_search(&up_resp, Some("web_search")).unwrap();
        assert_eq!(anth["content"][0]["type"], "server_tool_use");
        assert_eq!(anth["content"][0]["id"], "ws_1");
        assert_eq!(anth["content"][0]["input"]["query"], "rust docs");
        assert_eq!(anth["content"][1]["type"], "web_search_tool_result");
        assert_eq!(anth["content"][1]["content"][0]["title"], "Rust Documentation");
        assert_eq!(anth["content"][2], json!({"type": "text", "text": "See Rust docs."}));
        assert_eq!(anth["usage"]["server_tool_use"]["web_search_requests"], 1);

        // 5. Responses 流式 SSE
        let sse = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws_2\",\"model\":\"gpt-6-luna\"}}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_2\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"rust\",\"sources\":[{\"url\":\"https://rust-lang.org/\",\"title\":\"Rust\"}]}}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Found it.\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n"
        );
        let mut conv = ResponsesSseConverter::with_web_search_name(Some("web_search".into()));
        let mut raw = String::new();
        for ev in conv.push_bytes(sse.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        let start_types: Vec<&str> = events
            .iter()
            .filter(|(e, _)| e == "content_block_start")
            .filter_map(|(_, v)| v.pointer("/content_block/type").and_then(Value::as_str))
            .collect();
        assert_eq!(start_types, vec!["server_tool_use", "web_search_tool_result", "text"]);
        let delta_ev = events.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(delta_ev.1["usage"]["server_tool_use"]["web_search_requests"], 1);
    }

    #[test]
    fn usage_mapping_avoids_double_counting_cached_tokens() {
        // OpenAI Chat: prompt_tokens 含 cached_tokens，且 cached > prompt 时 saturating_sub 不下溢
        assert_eq!(
            map_usage(Some(&json!({"prompt_tokens": 100, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 100}}))),
            json!({"input_tokens": 0, "output_tokens": 10, "cache_read_input_tokens": 100})
        );
        assert_eq!(
            map_usage(Some(&json!({"prompt_tokens": 50, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 80}}))),
            json!({"input_tokens": 0, "output_tokens": 5, "cache_read_input_tokens": 80})
        );

        // OpenAI Responses: cached_tokens 从 input_tokens 扣除；原生 cache_read_input_tokens 不扣
        assert_eq!(
            map_responses_usage(Some(&json!({"input_tokens": 100, "output_tokens": 10, "input_tokens_details": {"cached_tokens": 90}}))),
            json!({"input_tokens": 10, "output_tokens": 10, "cache_read_input_tokens": 90})
        );
        assert_eq!(
            map_responses_usage(Some(&json!({"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 90}))),
            json!({"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 90})
        );

        // Gemini: promptTokenCount 含 cachedContentTokenCount
        assert_eq!(
            map_gemini_usage(Some(&json!({"promptTokenCount": 651558, "candidatesTokenCount": 221, "cachedContentTokenCount": 648354}))),
            json!({"input_tokens": 3204, "output_tokens": 221, "cache_read_input_tokens": 648354})
        );
        assert_eq!(
            map_gemini_usage(Some(&json!({"promptTokenCount": 20, "candidatesTokenCount": 5, "cachedContentTokenCount": 50}))),
            json!({"input_tokens": 0, "output_tokens": 5, "cache_read_input_tokens": 50})
        );
    }

    /// 辅助：验证 Anthropic SSE 事件序列的 content_block 索引严格递增且 start/delta/stop 配对合法。
    fn assert_valid_sse_blocks(events: &[(String, Value)]) {
        let mut expected_next_idx: u64 = 0;
        let mut open_idx: Option<u64> = None;
        for (ev, data) in events {
            match ev.as_str() {
                "content_block_start" => {
                    assert!(open_idx.is_none(), "前一个块尚未关闭就开启新块: {data}");
                    let idx = data["index"].as_u64().expect("content_block_start 缺少 index");
                    assert_eq!(idx, expected_next_idx, "content_block index 必须严格递增: {data}");
                    open_idx = Some(idx);
                    expected_next_idx += 1;
                }
                "content_block_delta" => {
                    let idx = data["index"].as_u64().expect("content_block_delta 缺少 index");
                    assert_eq!(open_idx, Some(idx), "content_block_delta 的 index 与当前开启块不匹配: {data}");
                }
                "content_block_stop" => {
                    let idx = data["index"].as_u64().expect("content_block_stop 缺少 index");
                    assert_eq!(open_idx, Some(idx), "content_block_stop 与当前开启块不匹配: {data}");
                    open_idx = None;
                }
                "message_delta" | "message_stop" => {
                    assert!(open_idx.is_none(), "消息结束时仍有未关闭的块: {open_idx:?}");
                }
                _ => {}
            }
        }
    }

    /// 辅助：将解析后的 Anthropic SSE 事件重建为 assistant `content` 数组（模拟 Claude Code 落盘）。
    fn reconstruct_anthropic_content(events: &[(String, Value)]) -> Vec<Value> {
        let mut blocks: Vec<Value> = Vec::new();
        let mut partial_inputs: HashMap<usize, String> = HashMap::new();
        for (ev, data) in events {
            match ev.as_str() {
                "content_block_start" => {
                    blocks.push(data["content_block"].clone());
                }
                "content_block_delta" => {
                    let idx = data["index"].as_u64().unwrap() as usize;
                    let delta = &data["delta"];
                    match delta["type"].as_str().unwrap_or("") {
                        "thinking_delta" => {
                            let cur = blocks[idx]["thinking"].as_str().unwrap_or("").to_string();
                            blocks[idx]["thinking"] = json!(format!("{cur}{}", delta["thinking"].as_str().unwrap_or("")));
                        }
                        "signature_delta" => {
                            let cur = blocks[idx]["signature"].as_str().unwrap_or("").to_string();
                            blocks[idx]["signature"] =
                                json!(format!("{cur}{}", delta["signature"].as_str().unwrap_or("")));
                        }
                        "text_delta" => {
                            let cur = blocks[idx]["text"].as_str().unwrap_or("").to_string();
                            blocks[idx]["text"] = json!(format!("{cur}{}", delta["text"].as_str().unwrap_or("")));
                        }
                        "input_json_delta" => {
                            partial_inputs
                                .entry(idx)
                                .or_default()
                                .push_str(delta["partial_json"].as_str().unwrap_or(""));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        for (idx, raw) in partial_inputs {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                blocks[idx]["input"] = parsed;
            }
        }
        blocks
    }

    #[test]
    fn gemini_sse_thought_signature_on_function_call_only() {
        // 无 thought: true 文本、未触发 start_early_thinking，签名仅挂在 functionCall part 上
        let sse = concat!(
            "data: {\"response\":{\"responseId\":\"g-sig-1\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_read_1\",\"name\":\"Read\",\"args\":{\"file_path\":\"tauri.conf.json\"}},\"thoughtSignature\":\"RAW_SIG_FC_ONLY\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":10}}}\n\n"
        );
        let mut conv = GeminiSseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(sse.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // thinking 0
                "content_block_delta", // signature_delta 0
                "content_block_stop",  // stop 0
                "content_block_start", // tool_use 1
                "content_block_delta", // input_json_delta 1
                "content_block_stop",  // stop 1
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[1].1["content_block"], json!({"type": "thinking", "thinking": ""}));
        assert_eq!(
            events[2].1["delta"],
            json!({"type": "signature_delta", "signature": "clade_gemini_sig:RAW_SIG_FC_ONLY"})
        );
        assert_eq!(events[4].1["content_block"]["type"], "tool_use");
        assert_eq!(events[4].1["content_block"]["id"], "fc_read_1");
        assert_eq!(events[7].1["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn gemini_sse_early_thinking_receives_function_call_thought_signature() {
        // start_early_thinking 抢先开启空 thinking 块 0，随后上游仅返回带 thoughtSignature 的 functionCall
        let mut conv = GeminiSseConverter::new();
        let mut raw = conv.start_early_thinking("gemini-4-neon-high").concat();
        let sse = "data: {\"response\":{\"responseId\":\"g-sig-2\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_early\",\"name\":\"Read\",\"args\":{\"file_path\":\"Cargo.toml\"}},\"thoughtSignature\":\"EARLY_FC_SIG\"}]},\"finishReason\":\"STOP\"}]}}\n\n";
        for ev in conv.push_bytes(sse.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let thinking_starts = events
            .iter()
            .filter(|(e, v)| e == "content_block_start" && v.pointer("/content_block/type") == Some(&json!("thinking")))
            .count();
        assert_eq!(thinking_starts, 1, "应直接复用抢先开启的 thinking 块，不重复开块");
        let sig_deltas: Vec<&Value> = events
            .iter()
            .filter(|(e, v)| e == "content_block_delta" && v.pointer("/delta/type") == Some(&json!("signature_delta")))
            .map(|(_, v)| v)
            .collect();
        assert_eq!(sig_deltas.len(), 1);
        assert_eq!(sig_deltas[0]["index"], 0);
        assert_eq!(sig_deltas[0]["delta"]["signature"], "clade_gemini_sig:EARLY_FC_SIG");
    }

    #[test]
    fn gemini_sse_thought_text_and_signature_split_across_chunks() {
        // 1. 先 thought: true 文本 chunk，后 functionCall chunk 带 thoughtSignature（同一 thinking 块衔接）
        let sse1 = concat!(
            "data: {\"response\":{\"responseId\":\"g-sig-3\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"先检查配置\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_1\",\"name\":\"Read\",\"args\":{\"file_path\":\"a.json\"}},\"thoughtSignature\":\"SPLIT_SIG_1\"},{\"functionCall\":{\"id\":\"fc_2\",\"name\":\"Read\",\"args\":{\"file_path\":\"b.json\"}}}]},\"finishReason\":\"STOP\"}]}}\n\n"
        );
        let mut conv1 = GeminiSseConverter::new();
        let mut raw1 = String::new();
        for ev in conv1.push_bytes(sse1.as_bytes()) {
            raw1.push_str(&ev);
        }
        for ev in conv1.finish() {
            raw1.push_str(&ev);
        }
        let events1 = parse_sse(&raw1);
        assert_valid_sse_blocks(&events1);
        let content1 = reconstruct_anthropic_content(&events1);
        assert_eq!(content1.len(), 3);
        assert_eq!(
            content1[0],
            json!({"type": "thinking", "thinking": "先检查配置", "signature": "clade_gemini_sig:SPLIT_SIG_1"})
        );
        assert_eq!(content1[1]["id"], "fc_1");
        assert_eq!(content1[2]["id"], "fc_2");

        // 2. 先 thought 文本、再可见 text（关闭了 thinking 0）、最后 functionCall 才带 thoughtSignature（不丢弃签名且不重复发）
        let sse2 = concat!(
            "data: {\"response\":{\"responseId\":\"g-sig-4\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"推理中\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"马上读取文件\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_after_text\",\"name\":\"Read\",\"args\":{}},\"thoughtSignature\":\"AFTER_TEXT_SIG\"}]},\"finishReason\":\"STOP\"}]}}\n\n"
        );
        let mut conv2 = GeminiSseConverter::new();
        let mut raw2 = String::new();
        for ev in conv2.push_bytes(sse2.as_bytes()) {
            raw2.push_str(&ev);
        }
        for ev in conv2.finish() {
            raw2.push_str(&ev);
        }
        let events2 = parse_sse(&raw2);
        assert_valid_sse_blocks(&events2);
        let content2 = reconstruct_anthropic_content(&events2);
        assert_eq!(content2.len(), 4);
        assert_eq!(content2[0], json!({"type": "thinking", "thinking": "推理中"}));
        assert_eq!(content2[1], json!({"type": "text", "text": "马上读取文件"}));
        assert_eq!(
            content2[2],
            json!({"type": "thinking", "thinking": "", "signature": "clade_gemini_sig:AFTER_TEXT_SIG"})
        );
        assert_eq!(content2[3]["id"], "fc_after_text");

        // 3. 相同签名在 thought 与 functionCall 上重复出现时，不重复发送 signature_delta
        let sse3 = concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"想好了\",\"thoughtSignature\":\"DUP_SIG\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"执行\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_dup\",\"name\":\"Read\",\"args\":{}},\"thoughtSignature\":\"DUP_SIG\"}]},\"finishReason\":\"STOP\"}]}}\n\n"
        );
        let mut conv3 = GeminiSseConverter::new();
        let mut raw3 = String::new();
        for ev in conv3.push_bytes(sse3.as_bytes()) {
            raw3.push_str(&ev);
        }
        for ev in conv3.finish() {
            raw3.push_str(&ev);
        }
        let events3 = parse_sse(&raw3);
        assert_valid_sse_blocks(&events3);
        let sig_count = events3
            .iter()
            .filter(|(e, v)| e == "content_block_delta" && v.pointer("/delta/type") == Some(&json!("signature_delta")))
            .count();
        assert_eq!(sig_count, 1, "重复出现的相同 thoughtSignature 不应重复发送");

        // 4. 纯文本 end_turn 轮次：签名在终包 text 之后才到达时，不在 text 块后再追加尾部 thinking 块（避免 -p / SDK 吞输出）
        let sse4 = concat!(
            "data: {\"response\":{\"responseId\":\"g-sig-5\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"你好\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\",\"thoughtSignature\":\"LATE_TEXT_END_SIG\"}]},\"finishReason\":\"STOP\"}]}}\n\n"
        );
        let mut conv4 = GeminiSseConverter::new();
        let mut raw4 = conv4.start_early_thinking("gemini-4-neon-high").concat();
        for ev in conv4.push_bytes(sse4.as_bytes()) {
            raw4.push_str(&ev);
        }
        for ev in conv4.finish() {
            raw4.push_str(&ev);
        }
        let events4 = parse_sse(&raw4);
        assert_valid_sse_blocks(&events4);
        let content4 = reconstruct_anthropic_content(&events4);
        assert_eq!(content4.len(), 2);
        assert_eq!(content4[0]["type"], "thinking");
        assert_eq!(content4[1], json!({"type": "text", "text": "你好"}));
    }

    #[test]
    fn gemini_non_streaming_and_collect_sse_capture_function_call_signature() {
        // 1. 非流式：仅 functionCall 带 thoughtSignature（无 thought 文本）
        let non_stream_fc_only = json!({
            "response": {
                "responseId": "g-ns-1",
                "modelVersion": "gemini-4-neon",
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"functionCall": {"id": "fc_ns_1", "name": "Read", "args": {"path": "a.rs"}}, "thoughtSignature": "NS_SIG_1"}
                        ]
                    },
                    "finishReason": "STOP"
                }]
            }
        });
        let anth1 = gemini_to_anthropic(&non_stream_fc_only).unwrap();
        assert_eq!(
            anth1["content"][0],
            json!({"type": "thinking", "thinking": "", "signature": "clade_gemini_sig:NS_SIG_1"})
        );
        assert_eq!(anth1["content"][1]["type"], "tool_use");
        assert_eq!(anth1["content"][1]["id"], "fc_ns_1");

        // 2. 非流式：thought 文本无签名，签名挂在 functionCall 上 → 合并到已有 thinking 块
        let non_stream_with_thought = json!({
            "responseId": "g-ns-2",
            "modelVersion": "gemini-4-neon",
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "思考过程"},
                        {"functionCall": {"id": "fc_ns_2", "name": "Read", "args": {}}, "thoughtSignature": "NS_SIG_2"}
                    ]
                },
                "finishReason": "STOP"
            }]
        });
        let anth2 = gemini_to_anthropic(&non_stream_with_thought).unwrap();
        assert_eq!(anth2["content"].as_array().unwrap().len(), 2);
        assert_eq!(
            anth2["content"][0],
            json!({"type": "thinking", "thinking": "思考过程", "signature": "clade_gemini_sig:NS_SIG_2"})
        );

        // 3. collect_gemini_sse_to_anthropic：签名在 functionCall 上且无 thought 文本
        let sse = "data: {\"response\":{\"responseId\":\"g-col-1\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_col_1\",\"name\":\"Read\",\"args\":{\"path\":\"x\"}},\"thoughtSignature\":\"COL_SIG_1\"}]},\"finishReason\":\"STOP\"}]}}\n\n";
        let collected = collect_gemini_sse_to_anthropic(sse.as_bytes()).unwrap();
        assert_eq!(
            collected["content"][0],
            json!({"type": "thinking", "thinking": "", "signature": "clade_gemini_sig:COL_SIG_1"})
        );
        assert_eq!(collected["content"][1]["type"], "tool_use");
        assert_eq!(collected["content"][1]["id"], "fc_col_1");
    }

    #[test]
    fn gemini_thought_signature_round_trip_and_cross_model_isolation() {
        // 1. 完整流式往返：Gemini SSE（并行双 tool call，仅首个带真实签名）→ Anthropic assistant 消息 → 下轮 anthropic_to_gemini
        let sse_turn1 = concat!(
            "data: {\"response\":{\"responseId\":\"g-rt-1\",\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"读取两个文件\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"fc_a\",\"name\":\"Read\",\"args\":{\"file_path\":\"a.rs\"}},\"thoughtSignature\":\"REAL_BASE64_SIG_TURN1==\"},{\"functionCall\":{\"id\":\"fc_b\",\"name\":\"Read\",\"args\":{\"file_path\":\"b.rs\"}}}]},\"finishReason\":\"STOP\"}]}}\n\n"
        );
        let mut conv = GeminiSseConverter::new();
        let mut raw = String::new();
        for ev in conv.push_bytes(sse_turn1.as_bytes()) {
            raw.push_str(&ev);
        }
        for ev in conv.finish() {
            raw.push_str(&ev);
        }
        let assistant_content = reconstruct_anthropic_content(&parse_sse(&raw));

        // 下一轮请求：同时包含纯文本多段轮次带真实签名 + 并行工具调用轮次带真实签名
        let next_req = json!({
            "model": "gemini-4-neon-high",
            "messages": [
                {"role": "user", "content": "先打个招呼"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "", "signature": "clade_gemini_sig:REAL_TEXT_SIG=="},
                        {"type": "text", "text": "你好！"},
                        {"type": "text", "text": "第二段"}
                    ]
                },
                {"role": "user", "content": "读取 a.rs 和 b.rs"},
                {"role": "assistant", "content": assistant_content},
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "fc_a", "content": "a content"},
                        {"type": "tool_result", "tool_use_id": "fc_b", "content": "b content"}
                    ]
                }
            ]
        });
        let gemini_req = anthropic_to_gemini(&next_req).unwrap();
        let contents = gemini_req["contents"].as_array().unwrap();
        // 纯文本多段 model turn 对齐 agy：thoughtSignature 挂在首个非 thought 的 text part 上
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["text"], "你好！");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "REAL_TEXT_SIG==");
        assert_eq!(contents[1]["parts"][1]["text"], "第二段");
        assert!(contents[1]["parts"][1].get("thoughtSignature").is_none());
        // 工具调用 model turn 对齐 agy：有真实签名时将非空 thinking 摘要还原为 thought: true part 置于头部，
        // 真实签名挂在首个 functionCall，不替换成 skip_thought_signature_validator，且第二个并行调用不重复挂
        assert_eq!(contents[3]["role"], "model");
        assert_eq!(contents[3]["parts"][0], json!({"text": "读取两个文件", "thought": true}));
        assert_eq!(contents[3]["parts"][1]["functionCall"]["id"], "fc_a");
        assert_eq!(contents[3]["parts"][1]["thoughtSignature"], "REAL_BASE64_SIG_TURN1==");
        assert_eq!(contents[3]["parts"][2]["functionCall"]["id"], "fc_b");
        assert!(contents[3]["parts"][2].get("thoughtSignature").is_none());

        // 2. 跨模型安全隔离：Anthropic 原生签名 / 空签名 / 空载荷前缀 绝不透传给 Gemini，也不还原外模型 thinking 文本，
        // 安全回退为 skip_thought_signature_validator
        let cross_model_req = json!({
            "model": "gemini-4-neon-high",
            "messages": [
                {"role": "user", "content": "继续排查"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Claude 推理", "signature": "EqoBCkgIARgCIkD_anthropic_native_sig"},
                        {"type": "tool_use", "id": "toolu_claude_1", "name": "Read", "input": {"file_path": "x.rs"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "toolu_claude_1", "content": "ok"}]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "", "signature": "clade_gemini_sig:"},
                        {"type": "tool_use", "id": "toolu_empty_1", "name": "Read", "input": {"file_path": "y.rs"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "toolu_empty_1", "content": "ok"}]
                }
            ]
        });
        let safe_req = anthropic_to_gemini(&cross_model_req).unwrap();
        let safe_contents = safe_req["contents"].as_array().unwrap();
        assert_eq!(safe_contents[1]["parts"].as_array().unwrap().len(), 1);
        assert_eq!(safe_contents[1]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
        assert_eq!(safe_contents[3]["parts"].as_array().unwrap().len(), 1);
        assert_eq!(safe_contents[3]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
    }

    #[test]
    fn gemini_skip_thought_signature_covers_all_history_turns() {
        // 最后一条 user 是普通文本：早先的纯文本轮次和工具轮次同样要补 skip，
        // 对应 agy 1.5.24 `BuildRequest` 在 IsGeminiTarget 为真时遍历全部 model turn 的行为。
        let req = json!({
            "model": "gemini-4-neon-high",
            "messages": [
                {"role": "user", "content": "开始"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "第一段"},
                    {"type": "text", "text": "第二段"}
                ]},
                {"role": "user", "content": "继续"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}
                ]},
                {"role": "user", "content": "最后一句"}
            ]
        });
        let out = anthropic_to_gemini(&req).unwrap();
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
        assert!(contents[1]["parts"][1].get("thoughtSignature").is_none());
        assert_eq!(contents[3]["role"], "model");
        assert_eq!(contents[3]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
    }

    #[test]
    fn gemini_skip_signature_attaches_to_first_function_call() {
        // 文本 + functionCall 同轮且无签名时，占位符应挂在首个 functionCall part 上，避免 Gemini 3+ 报 400。
        let req = json!({
            "model": "gemini-4-neon-high",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "先说明"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}
                ]}
            ]
        });
        let out = anthropic_to_gemini(&req).unwrap();
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[1]["parts"][0]["text"], "先说明");
        assert!(contents[1]["parts"][0].get("thoughtSignature").is_none());
        assert_eq!(
            contents[1]["parts"][1]["thoughtSignature"],
            "skip_thought_signature_validator"
        );
    }

    #[test]
    fn gemini_signature_not_forwarded_to_non_gemini_model() {
        // 对齐 agy `model_config.IsGeminiTarget`：切到 Claude 模型时忽略历史里的 Gemini 签名，
        // 不还原 thought part，也不补 skip。
        let req = json!({
            "model": "claude-opus-5-high",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "旧 Gemini 思考", "signature": "clade_gemini_sig:OLD_SIG"},
                    {"type": "text", "text": "回答"}
                ]}
            ]
        });
        let out = anthropic_to_gemini(&req).unwrap();
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents[1]["parts"], json!([{"text": "回答"}]));
    }

    #[test]
    fn gemini_sse_search_web_round_flushes_buf_drops_hidden_sig_and_accumulates_output_tokens() {
        let mut conv = GeminiSseConverter::with_tool_mapping(|name, args| {
            if name == "search_web" {
                Some(("WebSearch".into(), args.clone()))
            } else {
                None
            }
        });
        // 第 1 轮：思考 + 无尾随换行的 search_web（携带隐藏轮 thoughtSignature）
        let mut emitted = conv.push_bytes(
            "data: {\"response\":{\"responseId\":\"r1\",\"modelVersion\":\"gemini-4-neon-high\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"先搜一下\"}]}}]}}\n".as_bytes(),
        );
        // 故意不带末尾 \n，验证 flush_buf 能识别最后一帧 search_web
        emitted.extend(conv.push_bytes(
            b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"sw1\",\"name\":\"search_web\",\"args\":{\"query\":\"rust\"}},\"thoughtSignature\":\"HIDDEN_ROUND_SIG==\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":6}}}",
        ));
        assert!(!conv.has_only_search_web_calls(), "未刷新缓冲前最后一帧尚未解析");
        emitted.extend(conv.flush_buf());
        assert!(conv.has_only_search_web_calls(), "刷新缓冲后应识别 search_web");
        let queries = conv.take_search_web_queries();
        assert_eq!(queries, vec![json!({"query": "rust"})]);
        emitted.extend(conv.end_round());

        // 托管搜索结果块
        emitted.extend(conv.emit_hosted_web_search(
            "web_search",
            "rust",
            json!([make_web_search_result("https://rust-lang.org", Some("Rust"), None)]),
        ));

        // 第 2 轮：纯文本回答（无 thoughtSignature），output_tokens = 9
        emitted.extend(conv.push_bytes(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Rust 很棒\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":40,\"candidatesTokenCount\":9}}}\n\n".as_bytes(),
        ));
        emitted.extend(conv.finish());

        let all = emitted.concat();
        assert!(!all.contains("HIDDEN_ROUND_SIG=="), "隐藏轮 thoughtSignature 不应泄漏给客户端：{all}");
        assert!(!all.contains("\"signature_delta\""), "隐藏轮不应发出 signature_delta：{all}");
        assert!(all.contains("\"type\":\"server_tool_use\""), "{all}");
        assert!(all.contains("\"type\":\"web_search_tool_result\""), "{all}");
        assert!(all.contains("https://rust-lang.org"), "{all}");
        assert!(all.contains("\"output_tokens\":15"), "应累加两轮 output_tokens (6+9=15)：{all}");
        assert!(all.contains("\"web_search_requests\":1"), "{all}");
    }

    #[test]
    fn chat_sse_handles_interleaved_and_missing_index_tools_and_stop_reason_fallback() {
        // 1. 交错工具参数 delta：0 和 1 交叉推送，输出必须严格满足 start -> delta -> stop 不对已关闭块发 delta
        let mut conv = SseConverter::new();
        let sse = concat!(
            "data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut raw = conv.push_bytes(sse.as_bytes()).concat();
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let blocks = reconstruct_anthropic_content(&events);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["id"], "call_a");
        assert_eq!(blocks[0]["input"]["path"], "a.rs");
        assert_eq!(blocks[1]["id"], "call_b");
        assert_eq!(blocks[1]["input"]["path"], "b.rs");
        // 有 tool_calls 且上游发 finish_reason="stop" 应兜底为 tool_use
        assert!(raw.contains("\"stop_reason\":\"tool_use\""), "{raw}");

        // 2. 省略 index（默认都为 0）但 id 不同：不得把第二个工具参数拼进第一个
        let mut conv2 = SseConverter::new();
        let sse2 = concat!(
            "data: {\"id\":\"c2\",\"model\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"t1\",\"function\":{\"name\":\"A\",\"arguments\":\"{\\\"k\\\":1}\"}}]}}]}\n\n",
            "data: {\"id\":\"c2\",\"model\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"t2\",\"function\":{\"name\":\"B\",\"arguments\":\"{\\\"k\\\":2}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut raw2 = conv2.push_bytes(sse2.as_bytes()).concat();
        raw2.push_str(&conv2.finish().concat());
        let events2 = parse_sse(&raw2);
        assert_valid_sse_blocks(&events2);
        let blocks2 = reconstruct_anthropic_content(&events2);
        assert_eq!(blocks2.len(), 2);
        assert_eq!(blocks2[0]["name"], "A");
        assert_eq!(blocks2[0]["input"]["k"], 1);
        assert_eq!(blocks2[1]["name"], "B");
        assert_eq!(blocks2[1]["input"]["k"], 2);
    }

    #[test]
    fn chat_request_gpt5_uses_max_completion_tokens_and_preserves_is_error() {
        let req = anthropic_to_openai_chat(&json!({
            "model": "gpt-5.2",
            "max_tokens": 1024,
            "temperature": 0.7,
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "file not found"}]}
            ]
        }))
        .unwrap();
        assert_eq!(req["max_completion_tokens"], 1024);
        assert!(req.get("max_tokens").is_none());
        assert!(req.get("temperature").is_none(), "启用 reasoning_effort 时应省略 temperature");
        assert_eq!(req["messages"][0]["content"], "[Tool Error]\nfile not found");
    }

    #[test]
    fn responses_sse_handles_parallel_tools_no_added_and_dedups_done_text() {
        let mut conv = ResponsesSseConverter::new();
        let sse = concat!(
            "\u{FEFF}event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"model\":\"gpt-5\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m1\",\"content_index\":0,\"delta\":\"hello\"}\n\n",
            "event: response.content_part.done\ndata: {\"type\":\"response.content_part.done\",\"item_id\":\"m1\",\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"hello\"}}\n\n",
            "event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"item_id\":\"m1\",\"content_index\":0,\"text\":\"hello\"}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"Read\"}}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"Bash\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_2\",\"delta\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"x.rs\\\"}\"}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"x.rs\\\"}\"}}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":3,\"item\":{\"id\":\"fc_3\",\"type\":\"function_call\",\"call_id\":\"c3\",\"name\":\"Glob\",\"arguments\":\"{\\\"pattern\\\":\\\"*.rs\\\"}\"}}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n"
        );
        let mut raw = conv.push_bytes(sse.as_bytes()).concat();
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let blocks = reconstruct_anthropic_content(&events);
        // 1 个 text（未重复输出）+ 3 个 tool_use（并行 fc_1/fc_2 + 无 added 直接 done 的 fc_3）
        assert_eq!(blocks.len(), 4, "{blocks:?}");
        assert_eq!(blocks[0], json!({"type": "text", "text": "hello"}));
        let names: Vec<&str> = blocks[1..].iter().filter_map(|b| b["name"].as_str()).collect();
        assert!(names.contains(&"Read") && names.contains(&"Bash") && names.contains(&"Glob"), "{names:?}");
    }

    #[test]
    fn gemini_sse_preserves_multi_chunk_idless_tools_short_prefix_and_thoughts_tokens() {
        let mut conv = GeminiSseConverter::new();
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"#\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"## 标题\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"Read\",\"args\":{\"path\":\"a.rs\"}}}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"Read\",\"args\":{\"path\":\"b.rs\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":10,\"thoughtsTokenCount\":30}}\n\n"
        );
        let mut raw = conv.push_bytes(sse.as_bytes()).concat();
        raw.push_str(&conv.finish().concat());
        let events = parse_sse(&raw);
        assert_valid_sse_blocks(&events);
        let blocks = reconstruct_anthropic_content(&events);
        assert_eq!(blocks[0], json!({"type": "text", "text": "### 标题"}));
        assert_eq!(blocks.len(), 3, "两帧无 id 的 functionCall 应全部保留：{blocks:?}");
        assert_eq!(blocks[1]["input"]["path"], "a.rs");
        assert_eq!(blocks[2]["input"]["path"], "b.rs");
        // output_tokens = candidates(10) + thoughts(30) = 40
        assert!(raw.contains("\"output_tokens\":40"), "{raw}");

        // Gemini 2.5 应被视为 is_gemini_target 并保留 thoughtSignature
        let g25 = anthropic_to_gemini_mapped(
            &json!({
                "model": "gemini-2.5-pro",
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "plan", "signature": "clade_gemini_sig:SIG25"},
                        {"type": "text", "text": "ok"}
                    ]}
                ]
            }),
            None,
            None,
        )
        .unwrap();
        let model_parts = g25["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(model_parts[0]["thought"], true);
        assert_eq!(model_parts[1]["thoughtSignature"], "SIG25");
    }

    #[test]
    fn strict_chat_sse_requires_valid_finish_reason_and_preserves_usage() {
        // 1. 提前 EOF（无 finish_reason）与仅有 [DONE] 必须报错且标记 upstream_failed，不能伪造 message_stop
        for payload in [
            "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}\n\ndata: [DONE]\n\n",
        ] {
            let mut conv = SseConverter::new();
            conv.strict = true;
            let mut raw = conv.push_bytes(payload.as_bytes()).concat();
            raw.push_str(&conv.finish().concat());
            let events = parse_sse(&raw);
            assert!(!events.iter().any(|(e, _)| e == "message_stop"), "{raw}");
            let err = events.iter().find(|(e, _)| e == "error").expect("应发出 error");
            assert_eq!(err.1["error"]["code"], "upstream_failed", "{raw}");
        }

        // 2. 截断 JSON 帧标记可重试，非法非截断 JSON 与未知 finish_reason 报错但不标记可重试
        let mut trunc = SseConverter::new();
        trunc.strict = true;
        let mut raw = trunc.push_bytes(b"data: {\"choices\":[{\"delta\":\n\n").concat();
        raw.push_str(&trunc.finish().concat());
        let events = parse_sse(&raw);
        assert_eq!(events.iter().find(|(e, _)| e == "error").unwrap().1["error"]["code"], "upstream_failed");

        let mut bad_fr = SseConverter::new();
        bad_fr.strict = true;
        let mut raw = bad_fr
            .push_bytes(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"mystery\"}]}\n\ndata: [DONE]\n\n")
            .concat();
        raw.push_str(&bad_fr.finish().concat());
        let events = parse_sse(&raw);
        let err = events.iter().find(|(e, _)| e == "error").expect("无效 finish_reason 应报错");
        assert!(err.1["error"].get("code").is_none(), "{raw}");

        // 3. 合法 finish_reason + 尾部 usage 块 + [DONE] 正常完成并保留 usage
        let mut ok = SseConverter::new();
        ok.strict = true;
        let sse = concat!(
            "data: {\"id\":\"c3\",\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
            "data: {\"id\":\"c3\",\"model\":\"m\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"c3\",\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":21,\"completion_tokens\":9}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut raw = ok.push_bytes(sse.as_bytes()).concat();
        raw.push_str(&ok.finish().concat());
        let events = parse_sse(&raw);
        assert!(events.iter().any(|(e, _)| e == "message_stop"), "{raw}");
        assert!(raw.contains("\"output_tokens\":9"), "{raw}");
        assert!(!events.iter().any(|(e, _)| e == "error"), "{raw}");
    }

    #[test]
    fn strict_responses_sse_validates_terminal_status_and_error_codes() {
        // 1. 仅有正文与 [DONE]、缺少 response.completed 必须标记 upstream_failed
        let mut eof_conv = ResponsesSseConverter::new();
        eof_conv.strict = true;
        let mut raw = eof_conv
            .push_bytes(concat!(
                "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"半段\"}\n\n",
                "data: [DONE]\n\n"
            ).as_bytes())
            .concat();
        raw.push_str(&eof_conv.finish().concat());
        let events = parse_sse(&raw);
        assert!(!events.iter().any(|(e, _)| e == "message_stop"), "{raw}");
        assert_eq!(events.iter().find(|(e, _)| e == "error").unwrap().1["error"]["code"], "upstream_failed");

        // 2. response.failed 保留上游 error.code；response.cancelled 保留 cancelled 分类（非瞬时）
        let mut fail_conv = ResponsesSseConverter::new();
        fail_conv.strict = true;
        let raw = fail_conv
            .push_bytes(
                b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"upstream_failed\",\"message\":\"boom\"}}}\n\n",
            )
            .concat();
        let err = parse_sse(&raw).into_iter().find(|(e, _)| e == "error").unwrap().1;
        assert_eq!(err["error"]["code"], "upstream_failed");

        let mut cancel_conv = ResponsesSseConverter::new();
        cancel_conv.strict = true;
        let raw = cancel_conv
            .push_bytes(
                b"event: response.cancelled\ndata: {\"type\":\"response.cancelled\",\"response\":{\"status\":\"cancelled\"}}\n\n",
            )
            .concat();
        let err = parse_sse(&raw).into_iter().find(|(e, _)| e == "error").unwrap().1;
        assert_eq!(err["error"]["type"], "cancelled");

        // 3. 合法 incomplete（max_output_tokens / refusal）正常交付；未知原因报错
        for (reason, expected_stop) in [("max_output_tokens", "max_tokens"), ("refusal", "refusal")] {
            let mut inc = ResponsesSseConverter::new();
            inc.strict = true;
            let sse = format!(
                "event: response.incomplete\ndata: {{\"type\":\"response.incomplete\",\"response\":{{\"id\":\"r2\",\"status\":\"incomplete\",\"incomplete_details\":{{\"reason\":\"{reason}\"}}}}}}\n\n"
            );
            let mut raw = inc.push_bytes(sse.as_bytes()).concat();
            raw.push_str(&inc.finish().concat());
            let events = parse_sse(&raw);
            assert!(events.iter().any(|(e, _)| e == "message_stop"), "{raw}");
            assert!(raw.contains(&format!("\"stop_reason\":\"{expected_stop}\"")), "{raw}");
        }

        let mut bad_inc = ResponsesSseConverter::new();
        bad_inc.strict = true;
        let raw = bad_inc
            .push_bytes(
                b"event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r3\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"network_drop\"}}}\n\n",
            )
            .concat();
        assert!(parse_sse(&raw).iter().any(|(e, _)| e == "error"), "{raw}");
    }

    #[test]
    fn strict_gemini_sse_requires_real_finish_or_block_reason() {
        // 1. 缺少 finishReason 或 FINISH_REASON_UNSPECIFIED 均判定提前结束
        for payload in [
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"半截\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"半截\"}]},\"finishReason\":\"FINISH_REASON_UNSPECIFIED\"}]}\n\n",
        ] {
            let mut conv = GeminiSseConverter::new().strict_completion(true);
            let mut raw = conv.push_bytes(payload.as_bytes()).concat();
            raw.push_str(&conv.finish().concat());
            let events = parse_sse(&raw);
            assert!(!events.iter().any(|(e, _)| e == "message_stop"), "{raw}");
            assert_eq!(events.iter().find(|(e, _)| e == "error").unwrap().1["error"]["code"], "upstream_failed");
        }

        // 2. 有效 STOP 与 promptFeedback.blockReason 均正常交付
        let mut ok = GeminiSseConverter::new().strict_completion(true);
        let mut raw = ok
            .push_bytes("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"完成\"}]},\"finishReason\":\"STOP\"}]}\n\n".as_bytes())
            .concat();
        raw.push_str(&ok.finish().concat());
        assert!(parse_sse(&raw).iter().any(|(e, _)| e == "message_stop"), "{raw}");

        let mut blocked = GeminiSseConverter::new().strict_completion(true);
        let mut raw = blocked
            .push_bytes(b"data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n")
            .concat();
        raw.push_str(&blocked.finish().concat());
        assert!(parse_sse(&raw).iter().any(|(e, _)| e == "message_stop"), "{raw}");

        // 3. upstream_error_event 仅在 strict=true 时标记 upstream_failed
        let mut strict_c = GeminiSseConverter::new().strict_completion(true);
        let err = parse_sse(&strict_c.upstream_error_event("读取失败".into())).pop().unwrap().1;
        assert_eq!(err["error"]["code"], "upstream_failed");
        let mut loose_c = GeminiSseConverter::new().strict_completion(false);
        let err = parse_sse(&loose_c.upstream_error_event("读取失败".into())).pop().unwrap().1;
        assert!(err["error"].get("code").is_none());
    }

    #[test]
    fn anthropic_to_siwc_responses_enforces_preview_limits_and_error_detail() {
        let req = json!({
            "model": "gpt-6.2-sol",
            "system": "You are helpful.",
            "max_tokens": 512,
            "temperature": 0.7,
            "top_p": 0.9,
            "stream": false,
            "messages": [
                {"role": "system", "content": "injected reminder"},
                {"role": "user", "content": "hello"}
            ]
        });
        let out = anthropic_to_siwc_responses(&req).unwrap();
        assert_eq!(out["model"], "gpt-6.2-sol");
        assert_eq!(out["instructions"], "You are helpful.");
        assert_eq!(out["store"], false);
        assert_eq!(out["stream"], true);
        assert!(out.get("max_output_tokens").is_none());
        assert!(out.get("temperature").is_none());
        assert!(out.get("top_p").is_none());
        assert_eq!(out["input"][0]["role"], "developer");
        assert_eq!(out["input"][1]["role"], "user");

        // SIWC direct-route admission {"detail": "..."} 与结构化 error.code 转换
        let detail_err = openai_error_to_anthropic(403, br#"{"detail":"Region not allowed"}"#);
        assert_eq!(detail_err["error"]["type"], "permission_error");
        assert_eq!(detail_err["error"]["message"], "Region not allowed");

        let code_err = openai_error_to_anthropic(
            429,
            br#"{"error":{"type":"rate_limit_error","code":"subscription_sharing_usage_limit_exceeded","message":"Limit reached"}}"#,
        );
        assert_eq!(code_err["error"]["code"], "subscription_sharing_usage_limit_exceeded");
        assert_eq!(code_err["error"]["message"], "Limit reached");
    }
}
