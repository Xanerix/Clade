//! Google AI Studio Playground（`MakerSuiteService`）JSPB wire 数组编解码器。
//!
//! 职责边界：
//! - 输入：`convert::anthropic_to_gemini` 产出的标准 Gemini JSON + 模型名 + 思考档位；
//! - 输出：拆分好 `wire[4]`（WAA proof 槽位）的请求正文前后段，以及 WAA `binding_prompt` / `digest`；
//! - 响应：增量解析 JSPB 稀疏数组流，逐帧还原为标准 Gemini chunk JSON，供 `convert::GeminiSseConverter` 复用；
//! - 目录与错误：解析 `ListModels` / `GetAiStudioBenefitTier` 与 gRPC 错误数组。

use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::core;

pub const MAKERSUITE_BASE: &str =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService";
pub const GENERATE_CONTENT_URL: &str =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/GenerateContent";
pub const LIST_MODELS_URL: &str =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/ListModels";
pub const BENEFIT_TIER_URL: &str =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/GetAiStudioBenefitTier";

const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// 思考配置：对应 `generationConfig[16]`（`thinkingConfig`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingOption {
    /// 不显式写 `thinkingConfig`（使用模型默认）。
    Default,
    /// 开启思考摘要（`[1]`）。
    Enabled,
    /// 指定思考 token 预算（`[1, budget]`；`0` 表示尝试关闭）。
    Budget(i64),
    /// 指定思考档位：`minimal=4 / low=1 / medium=2 / high=3 / xhigh=6`。
    Level(u8),
}

impl ThinkingOption {
    /// 从 Anthropic 请求体推导出 Playground `thinkingConfig`。
    pub fn from_anthropic(body: &Value) -> Self {
        if let Some(thinking) = body.get("thinking").and_then(Value::as_object) {
            match thinking.get("type").and_then(Value::as_str) {
                Some("disabled") => return Self::Budget(0),
                Some("enabled") => {
                    if let Some(budget) = thinking.get("budget_tokens").and_then(Value::as_i64)
                        && budget > 0
                    {
                        return Self::Budget(budget);
                    }
                    return Self::Enabled;
                }
                Some("adaptive") => {
                    if let Some(level) = effort_to_wire_level(crate::convert::anthropic_effort(body)) {
                        return Self::Level(level);
                    }
                    return Self::Enabled;
                }
                _ => {}
            }
        }
        if let Some(level) = effort_to_wire_level(crate::convert::anthropic_effort(body)) {
            return Self::Level(level);
        }
        Self::Default
    }
}

fn effort_to_wire_level(effort: Option<&str>) -> Option<u8> {
    match effort? {
        "none" | "minimal" => Some(4),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "xhigh" | "extra_high" | "max" => Some(6),
        _ => None,
    }
}

/// 编码好的 Playground `GenerateContent` 请求。
#[derive(Debug, Clone)]
pub struct EncodedGenerateRequest {
    /// `wire[4]`（WAA proof 槽位）之前的 JSON 片段（含 `[` 到第 4 个逗号）。
    pub body_prefix: String,
    /// `wire[4]` 之后的 JSON 片段（从 `,` 或 `]` 到末尾 `]`）。
    pub body_suffix: String,
    /// WAA proof 绑定的提示词原文（按 `contents` 中各 part 以单空格拼接）。
    pub binding_prompt: String,
    /// `lowerHex(SHA-256(binding_prompt))`，直接传入官网 `snapshot(digest)`。
    pub digest: String,
    /// 超过 63 字符被截短的函数名反查表（`wire_name -> original_name`）。
    pub tool_name_rev: HashMap<String, String>,
}

impl EncodedGenerateRequest {
    /// 拼入 WAA `proof` 字符串（以 `"!"` 开头），得到最终发送的 `application/json+protobuf` 正文。
    pub fn assemble(&self, proof: &str) -> String {
        let encoded_proof = serde_json::to_string(proof).unwrap_or_else(|_| "null".into());
        let mut out = String::with_capacity(self.body_prefix.len() + encoded_proof.len() + self.body_suffix.len());
        out.push_str(&self.body_prefix);
        out.push_str(&encoded_proof);
        out.push_str(&self.body_suffix);
        out
    }
}

/// 将标准 Gemini 请求（由 `convert::anthropic_to_gemini` 产出）编码为 Playground wire 数组。
pub fn encode_generate_request(
    model: &str,
    gemini_req: &Value,
    thinking: ThinkingOption,
) -> Result<EncodedGenerateRequest> {
    let model = model.trim();
    if model.is_empty() {
        bail!("AI Studio 请求缺少模型名");
    }
    let wire_model = if model.starts_with("models/") {
        model.to_string()
    } else {
        format!("models/{model}")
    };

    let mut tool_name_rev = HashMap::new();

    let raw_contents = gemini_req
        .get("contents")
        .and_then(Value::as_array)
        .context("Gemini 请求缺少 contents")?;
    if raw_contents.is_empty() {
        bail!("GenerateContent contents 不能为空");
    }

    let binding_prompt = build_binding_prompt(raw_contents);
    let digest = sha256_hex(binding_prompt.as_bytes());

    let mut wire_contents = Vec::with_capacity(raw_contents.len());
    for turn in raw_contents {
        let role = match turn.get("role").and_then(Value::as_str).unwrap_or("user") {
            "model" | "assistant" => "model",
            _ => "user",
        };
        let raw_parts = turn.get("parts").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut wire_parts = Vec::with_capacity(raw_parts.len());
        for p in &raw_parts {
            if let Some(encoded) = encode_part(p, &mut tool_name_rev) {
                wire_parts.push(encoded);
            }
        }
        if !wire_parts.is_empty() {
            wire_contents.push(json!([wire_parts, role]));
        }
    }
    if wire_contents.is_empty() {
        bail!("GenerateContent 编码后 contents 为空");
    }

    // safetySettings: 默认将前 4 类设为 5 (OFF)
    let safety = json!([
        [null, null, 7, 5],
        [null, null, 8, 5],
        [null, null, 9, 5],
        [null, null, 10, 5],
    ]);

    let gen_cfg = encode_generation_config(gemini_req.get("generationConfig"), &thinking);
    let system_wire = encode_system_instruction(gemini_req.get("systemInstruction"));
    let tools_wire = encode_tools(gemini_req.get("tools"), &mut tool_name_rev);

    // 外层 wire 数组（索引 0..10，proof 在索引 4）
    let mut wire: Vec<Value> = vec![Value::Null; 11];
    wire[0] = Value::String(wire_model);
    wire[1] = Value::Array(wire_contents);
    wire[2] = safety;
    wire[3] = gen_cfg;
    // wire[4] 留作 WAA proof 槽位
    if let Some(sys) = system_wire {
        wire[5] = sys;
    }
    if let Some(tools) = tools_wire {
        wire[6] = tools;
    }
    wire[10] = json!(1);

    // 尾部裁剪（至少保留到索引 4 的 proof 槽位）
    while wire.len() > 5 && wire.last().is_some_and(Value::is_null) {
        wire.pop();
    }

    // 在索引 4 处精确拆分为 prefix + suffix
    let mut body_prefix = String::from("[");
    for item in &wire[..4] {
        body_prefix.push_str(&serde_json::to_string(item)?);
        body_prefix.push(',');
    }
    let mut body_suffix = String::new();
    for item in &wire[5..] {
        body_suffix.push(',');
        body_suffix.push_str(&serde_json::to_string(item)?);
    }
    body_suffix.push(']');

    Ok(EncodedGenerateRequest {
        body_prefix,
        body_suffix,
        binding_prompt,
        digest,
        tool_name_rev,
    })
}

/// 构造 WAA `binding_prompt`：按顺序遍历 `contents` 中所有 `part`，每个 `part` 之间以单个空格分隔。
fn build_binding_prompt(contents: &[Value]) -> String {
    let mut out = String::new();
    let mut written = 0usize;
    for turn in contents {
        let Some(parts) = turn.get("parts").and_then(Value::as_array) else {
            continue;
        };
        for p in parts {
            if written > 0 {
                out.push(' ');
            }
            written += 1;
            if let Some(text) = p.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                out.push_str(text);
            } else if let Some(data) = p
                .get("inlineData")
                .and_then(Value::as_object)
                .and_then(|o| o.get("data"))
                .and_then(Value::as_str)
                && !data.is_empty()
            {
                out.push_str(data);
            }
        }
    }
    out
}

fn wire_function_name(name: &str, rev: &mut HashMap<String, String>) -> String {
    if name.len() <= 63 {
        return name.to_string();
    }
    // 截短规则与 AIStudio2API 一致：前缀 50 字节（不劈开 UTF-8 字符）+ "_" + sha256 前 6 字节（12 hex）
    let mut end = 50.min(name.len());
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    let digest = Sha256::digest(name.as_bytes());
    let mut suffix = String::with_capacity(12);
    for b in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut suffix, "{b:02x}");
    }
    let short = format!("{}_{}", &name[..end], suffix);
    rev.insert(short.clone(), name.to_string());
    short
}

fn encode_part(part: &Value, rev: &mut HashMap<String, String>) -> Option<Value> {
    let obj = part.as_object()?;
    let mut arr: Vec<Value> = Vec::new();
    let mut has_payload = false;

    let set = |arr: &mut Vec<Value>, idx: usize, val: Value| {
        if arr.len() <= idx {
            arr.resize(idx + 1, Value::Null);
        }
        arr[idx] = val;
    };

    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        set(&mut arr, 1, Value::String(text.to_string()));
        has_payload = true;
    }

    if let Some(inline) = obj.get("inlineData").and_then(Value::as_object) {
        let mime = inline.get("mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream");
        let data = inline.get("data").and_then(Value::as_str).unwrap_or("");
        if !data.is_empty() {
            set(&mut arr, 2, json!([mime, data]));
            has_payload = true;
        }
    }

    let mut is_fc = false;
    if let Some(fc) = obj.get("functionCall").and_then(Value::as_object)
        && let Some(raw_name) = fc.get("name").and_then(Value::as_str)
    {
        let name = wire_function_name(raw_name, rev);
        let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
        let args_wire = encode_wire_struct(&args);
        let fc_wire = if let Some(id) = fc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            json!([name, args_wire, id])
        } else {
            json!([name, args_wire])
        };
        set(&mut arr, 10, fc_wire);
        is_fc = true;
        has_payload = true;
    }

    if let Some(fr) = obj.get("functionResponse").and_then(Value::as_object)
        && let Some(raw_name) = fr.get("name").and_then(Value::as_str)
    {
        let name = wire_function_name(raw_name, rev);
        let resp = fr.get("response").cloned().unwrap_or_else(|| json!({}));
        let resp_obj = if resp.is_object() { resp } else { json!({ "result": resp }) };
        let resp_wire = encode_wire_struct(&resp_obj);
        let fr_wire = if let Some(id) = fr.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            json!([name, resp_wire, id])
        } else {
            json!([name, resp_wire])
        };
        set(&mut arr, 11, fr_wire);
        has_payload = true;
    }

    if obj.get("thought").and_then(Value::as_bool) == Some(true) {
        set(&mut arr, 12, json!(1));
    }

    if let Some(sig) = obj.get("thoughtSignature").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        set(&mut arr, 14, Value::String(sig.to_string()));
        if !has_payload {
            set(&mut arr, 1, Value::String(String::new()));
            has_payload = true;
        }
    } else if is_fc {
        // Playground 对 functionCall 必须带 thoughtSignature
        set(&mut arr, 14, Value::String(SKIP_THOUGHT_SIGNATURE.to_string()));
    }

    if !has_payload {
        return None;
    }
    trim_wire_nulls(&mut arr);
    Some(Value::Array(arr))
}

fn encode_system_instruction(sys: Option<&Value>) -> Option<Value> {
    let parts = sys?.get("parts")?.as_array()?;
    let mut wire_parts = Vec::new();
    for p in parts {
        if let Some(text) = p.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            wire_parts.push(json!([null, text]));
        }
    }
    if wire_parts.is_empty() {
        return None;
    }
    // 规范 2.2: systemInstruction 的 role 固定为 "user"
    Some(json!([wire_parts, "user"]))
}

fn encode_generation_config(cfg: Option<&Value>, thinking: &ThinkingOption) -> Value {
    let mut arr: Vec<Value> = Vec::new();
    let set = |arr: &mut Vec<Value>, idx: usize, val: Value| {
        if arr.len() <= idx {
            arr.resize(idx + 1, Value::Null);
        }
        arr[idx] = val;
    };

    if let Some(obj) = cfg.and_then(Value::as_object) {
        // 规范 2.4: Playground 发上游不传 stopSequences（避免部分模型拒收）
        if let Some(max_tok) = obj.get("maxOutputTokens").and_then(Value::as_i64)
            && max_tok > 0
        {
            set(&mut arr, 3, json!(max_tok));
        }
        if let Some(temp) = obj.get("temperature").and_then(Value::as_f64) {
            set(&mut arr, 4, json!(temp));
        }
        if let Some(top_p) = obj.get("topP").and_then(Value::as_f64) {
            set(&mut arr, 5, json!(top_p));
        }
        if let Some(top_k) = obj.get("topK").and_then(Value::as_i64)
            && top_k >= 0
        {
            set(&mut arr, 6, json!(top_k));
        }
    }

    match thinking {
        ThinkingOption::Default => {}
        ThinkingOption::Enabled => set(&mut arr, 16, json!([1])),
        ThinkingOption::Budget(b) => set(&mut arr, 16, json!([1, b])),
        ThinkingOption::Level(lvl) => set(&mut arr, 16, json!([1, null, null, lvl])),
    }

    trim_wire_nulls(&mut arr);
    Value::Array(arr)
}

fn encode_tools(tools: Option<&Value>, rev: &mut HashMap<String, String>) -> Option<Value> {
    let list = tools?.as_array()?;
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else { continue };
        if let Some(decls) = obj.get("functionDeclarations").and_then(Value::as_array) {
            let mut wire_decls = Vec::new();
            for d in decls {
                let Some(name) = d.get("name").and_then(Value::as_str) else { continue };
                let wire_name = wire_function_name(name, rev);
                let desc = d.get("description").and_then(Value::as_str).unwrap_or("");
                let schema = d
                    .get("parameters")
                    .or_else(|| d.get("parametersJsonSchema"))
                    .map(encode_schema)
                    .unwrap_or_else(|| json!([6]));
                wire_decls.push(json!([wire_name, desc, schema]));
            }
            if !wire_decls.is_empty() {
                out.push(json!([null, wire_decls]));
            }
        }
        if obj.contains_key("googleSearch") {
            // 规范 2.5: Google Search 在索引 3: [null, null, null, [null, [[]]]]
            out.push(json!([null, null, null, [null, [[]]]]));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Array(out))
    }
}

/// 编码 Playground JSON Schema 数组（规范 2.5）。
fn encode_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return json!([1]);
    };

    let mut arr: Vec<Value> = Vec::new();
    let set = |arr: &mut Vec<Value>, idx: usize, val: Value| {
        if arr.len() <= idx {
            arr.resize(idx + 1, Value::Null);
        }
        arr[idx] = val;
    };

    // 推断类型码（1=STRING, 2=NUMBER, 3=INTEGER, 4=BOOLEAN, 5=ARRAY, 6=OBJECT）
    let mut nullable = obj.get("nullable").and_then(Value::as_bool).unwrap_or(false);
    let mut type_code = match obj.get("type") {
        Some(Value::String(t)) => schema_type_code(t),
        Some(Value::Array(types)) => {
            let mut code = 0u8;
            for t in types {
                if let Some(s) = t.as_str() {
                    if s.eq_ignore_ascii_case("null") {
                        nullable = true;
                    } else if code == 0 {
                        code = schema_type_code(s);
                    }
                }
            }
            code
        }
        _ => 0,
    };

    if type_code == 0 {
        if obj.contains_key("properties") {
            type_code = 6;
        } else if obj.contains_key("items") {
            type_code = 5;
        } else if obj.contains_key("enum") {
            type_code = 1;
        } else if let Some(variants) = obj.get("anyOf").or_else(|| obj.get("oneOf")).and_then(Value::as_array) {
            let has_null_variant = variants
                .iter()
                .any(|s| s.get("type").and_then(Value::as_str) == Some("null"));
            if let Some(first) = variants
                .iter()
                .find(|s| s.get("type").and_then(Value::as_str) != Some("null"))
            {
                let mut encoded = encode_schema(first);
                if let Some(arr) = encoded.as_array_mut() {
                    if let Some(desc) = obj.get("description").and_then(Value::as_str).filter(|s| !s.is_empty())
                        && arr.get(2).is_none_or(Value::is_null)
                    {
                        set(arr, 2, Value::String(desc.to_string()));
                    }
                    if nullable || has_null_variant {
                        set(arr, 3, Value::Bool(true));
                    }
                }
                return encoded;
            }
            type_code = 1;
        } else {
            // Playground 工具参数不允许 TYPE_UNSPECIFIED (0)，回退为 STRING (1)
            type_code = 1;
        }
    }

    set(&mut arr, 0, json!(type_code));
    if let Some(fmt) = obj.get("format").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        set(&mut arr, 1, Value::String(fmt.to_string()));
    }
    if let Some(desc) = obj.get("description").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        set(&mut arr, 2, Value::String(desc.to_string()));
    }
    if nullable {
        set(&mut arr, 3, Value::Bool(true));
    }
    if let Some(enums) = obj.get("enum").and_then(Value::as_array) {
        let strs: Vec<Value> = enums
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(Value::String(s.clone())),
                Value::Number(n) => Some(Value::String(n.to_string())),
                Value::Bool(b) => Some(Value::String(b.to_string())),
                _ => None,
            })
            .collect();
        if !strs.is_empty() {
            set(&mut arr, 4, Value::Array(strs));
        }
    }
    if let Some(items) = obj.get("items") {
        let item_schema = items
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or(items);
        set(&mut arr, 5, encode_schema(item_schema));
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let pairs: Vec<Value> = props.iter().map(|(k, v)| json!([k, encode_schema(v)])).collect();
        if !pairs.is_empty() {
            set(&mut arr, 6, Value::Array(pairs));
        }
    }
    if let Some(req) = obj.get("required").and_then(Value::as_array) {
        let strs: Vec<Value> = req.iter().filter_map(|v| v.as_str().map(|s| Value::String(s.to_string()))).collect();
        if !strs.is_empty() {
            set(&mut arr, 7, Value::Array(strs));
        }
    }
    if let Some(n) = obj.get("minProperties").and_then(Value::as_i64) {
        set(&mut arr, 8, json!(n));
    }
    if let Some(n) = obj.get("maxProperties").and_then(Value::as_i64) {
        set(&mut arr, 9, json!(n));
    }
    if let Some(n) = obj.get("minimum").and_then(Value::as_f64) {
        set(&mut arr, 10, json!(n));
    }
    if let Some(n) = obj.get("maximum").and_then(Value::as_f64) {
        set(&mut arr, 11, json!(n));
    }
    if let Some(n) = obj.get("minLength").and_then(Value::as_i64) {
        set(&mut arr, 12, json!(n));
    }
    if let Some(n) = obj.get("maxLength").and_then(Value::as_i64) {
        set(&mut arr, 13, json!(n));
    }
    if let Some(p) = obj.get("pattern").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        set(&mut arr, 14, Value::String(p.to_string()));
    }
    if let Some(n) = obj.get("maxItems").and_then(Value::as_i64) {
        set(&mut arr, 20, json!(n));
    }
    if let Some(n) = obj.get("minItems").and_then(Value::as_i64) {
        set(&mut arr, 21, json!(n));
    }

    trim_wire_nulls(&mut arr);
    Value::Array(arr)
}

fn schema_type_code(t: &str) -> u8 {
    match t.to_ascii_lowercase().as_str() {
        "string" => 1,
        "number" => 2,
        "integer" => 3,
        "boolean" => 4,
        "array" => 5,
        "object" => 6,
        _ => 0,
    }
}

/// 编码 `google.protobuf.Struct`：`[[[k, wireValue], ...]]`，空对象为 `[]`。
pub fn encode_wire_struct(val: &Value) -> Value {
    let Some(obj) = val.as_object() else {
        return json!([]);
    };
    if obj.is_empty() {
        return json!([]);
    }
    let pairs: Vec<Value> = obj.iter().map(|(k, v)| json!([k, encode_wire_value(v)])).collect();
    json!([pairs])
}

/// 编码 `google.protobuf.Value`（6 槽 oneof）。
pub fn encode_wire_value(val: &Value) -> Value {
    match val {
        Value::Null => json!([0]),
        Value::Number(n) => json!([null, n]),
        Value::String(s) => json!([null, null, s]),
        Value::Bool(b) => json!([null, null, null, b]),
        Value::Object(_) => json!([null, null, null, null, encode_wire_struct(val)]),
        Value::Array(items) => {
            let encoded: Vec<Value> = items.iter().map(encode_wire_value).collect();
            json!([null, null, null, null, null, [encoded]])
        }
    }
}

/// 解码 `google.protobuf.Struct` 回普通 JSON 对象。
pub fn decode_wire_struct(val: &Value) -> Value {
    let mut map = Map::new();
    let Some(outer) = val.as_array() else {
        return Value::Object(map);
    };
    let Some(pairs) = outer.first().and_then(Value::as_array) else {
        return Value::Object(map);
    };
    for pair in pairs {
        let Some(p) = pair.as_array() else { continue };
        let Some(k) = p.first().and_then(Value::as_str) else { continue };
        let v = p.get(1).map(decode_wire_value).unwrap_or(Value::Null);
        map.insert(k.to_string(), v);
    }
    Value::Object(map)
}

/// 解码 `google.protobuf.Value`（6 槽 oneof）。
pub fn decode_wire_value(val: &Value) -> Value {
    let Some(arr) = val.as_array() else {
        return Value::Null;
    };
    if arr.get(5).is_some_and(|v| !v.is_null()) {
        // listValue: [[items...]]
        let items = arr[5]
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_array)
            .map(|list| list.iter().map(decode_wire_value).collect())
            .unwrap_or_default();
        return Value::Array(items);
    }
    if arr.get(4).is_some_and(|v| !v.is_null()) {
        return decode_wire_struct(&arr[4]);
    }
    if let Some(b) = arr.get(3).and_then(Value::as_bool) {
        return Value::Bool(b);
    }
    if let Some(n) = arr.get(3).and_then(Value::as_i64) {
        return Value::Bool(n != 0);
    }
    if let Some(s) = arr.get(2).and_then(Value::as_str) {
        return Value::String(s.to_string());
    }
    if let Some(n) = arr.get(1).filter(|v| v.is_number()) {
        return n.clone();
    }
    Value::Null
}

fn trim_wire_nulls(arr: &mut Vec<Value>) {
    while arr.last().is_some_and(Value::is_null) {
        arr.pop();
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

// ---------- JSPB 稀疏数组补全与流式增量帧扫描 ----------

/// 将完整 JSPB 稀疏 JSON（允许 `[,1]`, `[1,,2]`, `[1,]`）规范化为标准 JSON（单遍字节级快路径）。
pub fn normalize_sparse_json(input: &str) -> String {
    let trimmed = input.trim_start();
    let trimmed = trimmed.strip_prefix(")]}'").unwrap_or(trimmed);
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 32);
    let mut in_string = false;
    let mut escaped = false;
    let mut prev_token = 0u8;
    for &b in bytes {
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
                prev_token = b'"';
            }
            continue;
        }
        if b.is_ascii_whitespace() {
            out.push(b);
            continue;
        }
        if (b == b',' && (prev_token == b'[' || prev_token == b',')) || (b == b']' && prev_token == b',') {
            out.extend_from_slice(b"null");
        }
        out.push(b);
        if b == b'"' {
            in_string = true;
        } else {
            prev_token = b;
        }
    }
    // 仅向合法 UTF-8 字节流中插入 ASCII `null`，结果必然是合法 UTF-8
    String::from_utf8(out).unwrap_or_default()
}

/// 单帧最大允许 32 MiB，防止异常/无闭合响应流打爆内存。
const MAX_WIRE_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// 帧缓冲清空后若容量超过此阈值自动收缩。
const WIRE_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

/// 流式扫描出的事件：一个完整数据帧，或流尾 `google.rpc.Status` 错误。
#[derive(Debug, Clone)]
pub enum WireStreamItem {
    Frame(Value),
    TrailerError(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanPhase {
    /// 等待最外层 `[`（兼容 Google 常见 XSSI 前缀 `)]}'`）
    WaitOuterOpen,
    /// 等待 `$[0]` 的 `[`（或 `null` 表示无帧只有错误，或数字表示顶层一维 `[grpcCode, msg]` 错误）
    WaitListOpen,
    /// 等待帧开头或 `$[0]` 闭合 `]`
    WaitFrameOrEnd,
    /// 正在读取一帧（`depth >= 1`）
    InFrame,
    /// 帧结束，等待 `,`（下一帧）或 `]`（退出 `$[0]`）
    AfterFrame,
    /// 退出 `$[0]`，等待 `,`（进入 `$[1]` trailer）或 `]`（结束）
    AfterList,
    /// 等待 `$[1]` trailer 开始
    WaitTrailer,
    /// 正在读取 `$[1]` trailer
    InTrailer,
    Done,
}

/// 单遍字节级增量扫描器：同步完成 JSPB 稀疏数组补 `null` 与帧切分。
/// 相比旧的两遍 `chars()` 扫描，彻底消除每片中间 `String` 分配与双遍 UTF-8 编解码；
/// 所有 JSON 语法字节均 `< 0x80`，不会与任何 UTF-8 多字节序列冲突。
pub struct SparseFrameScanner {
    phase: ScanPhase,
    depth: usize,
    in_string: bool,
    escaped: bool,
    prev_token: u8,
    xssi_buf: Vec<u8>,
    buf: Vec<u8>,
}

impl Default for SparseFrameScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl SparseFrameScanner {
    pub fn new() -> Self {
        Self {
            phase: ScanPhase::WaitOuterOpen,
            depth: 0,
            in_string: false,
            escaped: false,
            prev_token: 0,
            xssi_buf: Vec::new(),
            buf: Vec::new(),
        }
    }

    fn reset_buf(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > WIRE_BUF_SHRINK_THRESHOLD {
            self.buf.shrink_to(8192);
        }
    }

    fn push_buf_byte(&mut self, b: u8) -> Result<()> {
        if self.buf.len() >= MAX_WIRE_FRAME_BYTES {
            self.reset_buf();
            bail!("AI Studio 单帧大小超过 32 MiB 上限");
        }
        self.buf.push(b);
        Ok(())
    }

    fn push_buf_slice(&mut self, s: &[u8]) -> Result<()> {
        if self.buf.len().saturating_add(s.len()) > MAX_WIRE_FRAME_BYTES {
            self.reset_buf();
            bail!("AI Studio 单帧大小超过 32 MiB 上限");
        }
        self.buf.extend_from_slice(s);
        Ok(())
    }

    /// 喂入一段新收到的响应文本，返回本次切出的所有完整帧或流尾状态。
    pub fn push(&mut self, chunk: &str) -> Result<Vec<WireStreamItem>> {
        let mut items = Vec::new();
        for &b in chunk.as_bytes() {
            // 先执行单遍 JSPB 稀疏数组规范化（字符串内原样透传；仅在帧/trailer 内才需补 null）
            let insert_null = if self.in_string || b.is_ascii_whitespace() {
                false
            } else {
                (b == b',' && (self.prev_token == b'[' || self.prev_token == b','))
                    || (b == b']' && self.prev_token == b',')
            };

            match self.phase {
                ScanPhase::WaitOuterOpen => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    // 跳过 Google 常见 XSSI 前缀 `)]}'`
                    if matches!(b, b')' | b']' | b'}' | b'\'') && self.xssi_buf.len() < 4 {
                        self.xssi_buf.push(b);
                        continue;
                    }
                    if b == b'[' {
                        self.xssi_buf.clear();
                        self.prev_token = b'[';
                        self.phase = ScanPhase::WaitListOpen;
                    } else {
                        bail!("AI Studio 响应流不是数组开头：{}", b as char);
                    }
                }
                ScanPhase::WaitListOpen => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b'[' {
                        self.prev_token = b'[';
                        self.phase = ScanPhase::WaitFrameOrEnd;
                    } else if b == b']' {
                        self.phase = ScanPhase::Done;
                    } else if b == b'n' || b == b',' {
                        // `[null, [grpcCode, msg]]` 或 `[, [grpcCode, msg]]` 错误形态
                        self.prev_token = b;
                        self.phase = if b == b',' { ScanPhase::WaitTrailer } else { ScanPhase::AfterList };
                    } else if b.is_ascii_digit() || b == b'-' {
                        // 顶层一维 gRPC 错误数组 `[8, "Quota exceeded", ...]`：补回开头 `[` 转入 InTrailer
                        self.reset_buf();
                        self.push_buf_byte(b'[')?;
                        self.push_buf_byte(b)?;
                        self.depth = 1;
                        self.in_string = false;
                        self.escaped = false;
                        self.prev_token = b;
                        self.phase = ScanPhase::InTrailer;
                    }
                }
                ScanPhase::WaitFrameOrEnd => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b']' {
                        self.prev_token = b']';
                        self.phase = ScanPhase::AfterList;
                    } else if b == b'[' || b == b'{' {
                        self.reset_buf();
                        self.push_buf_byte(b)?;
                        self.depth = 1;
                        self.in_string = false;
                        self.escaped = false;
                        self.prev_token = b;
                        self.phase = ScanPhase::InFrame;
                    } else if b == b',' {
                        self.prev_token = b',';
                    }
                }
                ScanPhase::InFrame => {
                    if insert_null {
                        self.push_buf_slice(b"null")?;
                    }
                    self.push_buf_byte(b)?;
                    let done = self.step_composite_byte(b);
                    if done {
                        let val: Value = serde_json::from_slice(&self.buf).with_context(|| {
                            let s = String::from_utf8_lossy(&self.buf);
                            format!("解析 AI Studio 响应帧失败：{}", preview(&s, 200))
                        })?;
                        self.reset_buf();
                        items.push(WireStreamItem::Frame(val));
                        self.phase = ScanPhase::AfterFrame;
                    }
                }
                ScanPhase::AfterFrame => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    self.prev_token = b;
                    if b == b',' {
                        self.phase = ScanPhase::WaitFrameOrEnd;
                    } else if b == b']' {
                        self.phase = ScanPhase::AfterList;
                    }
                }
                ScanPhase::AfterList => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    self.prev_token = b;
                    if b == b',' {
                        self.phase = ScanPhase::WaitTrailer;
                    } else if b == b']' {
                        self.phase = ScanPhase::Done;
                    }
                }
                ScanPhase::WaitTrailer => {
                    if b.is_ascii_whitespace() {
                        continue;
                    }
                    if b == b'[' || b == b'{' {
                        self.reset_buf();
                        self.push_buf_byte(b)?;
                        self.depth = 1;
                        self.in_string = false;
                        self.escaped = false;
                        self.prev_token = b;
                        self.phase = ScanPhase::InTrailer;
                    } else if b == b']' {
                        self.phase = ScanPhase::Done;
                    }
                }
                ScanPhase::InTrailer => {
                    if insert_null {
                        self.push_buf_slice(b"null")?;
                    }
                    self.push_buf_byte(b)?;
                    let done = self.step_composite_byte(b);
                    if done {
                        let val: Value = serde_json::from_slice(&self.buf).with_context(|| {
                            let s = String::from_utf8_lossy(&self.buf);
                            format!("解析 AI Studio 流尾状态失败：{}", preview(&s, 200))
                        })?;
                        self.reset_buf();
                        items.push(WireStreamItem::TrailerError(val));
                        self.phase = ScanPhase::Done;
                    }
                }
                ScanPhase::Done => {}
            }
        }
        Ok(items)
    }

    /// 校验流结束时是否已完整闭合（无截断的半截帧、半截 trailer 或未闭合外层结构）。
    pub fn finish(&mut self) -> Result<()> {
        if self.phase != ScanPhase::Done || !self.buf.is_empty() {
            let snippet = String::from_utf8_lossy(&self.buf);
            let msg = if snippet.is_empty() {
                "AI Studio 响应流在中途截断（未收到完整闭合结构）".to_string()
            } else {
                format!("AI Studio 响应流在中途截断：{}", preview(&snippet, 120))
            };
            self.reset_buf();
            bail!("{msg}");
        }
        Ok(())
    }

    fn step_composite_byte(&mut self, b: u8) -> bool {
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_string = false;
                self.prev_token = b'"';
            }
            return false;
        }
        if !b.is_ascii_whitespace() {
            self.prev_token = b;
        }
        match b {
            b'"' => self.in_string = true,
            b'[' | b'{' => self.depth += 1,
            b']' | b'}' => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
        false
    }
}

/// 将单条 MakerSuite 响应帧解码为标准 Gemini `GenerateContentResponse` JSON。
///
/// 返回 `Ok(None)` 表示该帧无有效输出（例如交错生成被跳过或空帧）。
pub fn decode_frame_to_gemini_chunk(
    frame: &Value,
    tool_name_rev: &HashMap<String, String>,
    model: &str,
    primary_gen_id: &mut Option<String>,
) -> Result<Option<Value>> {
    let Some(arr) = frame.as_array() else {
        return Ok(None);
    };

    // 交错生成过滤（规范 3.2: frame[4][0]）
    if let Some(gen_id) = arr
        .get(4)
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        match primary_gen_id {
            Some(existing) if existing != gen_id => return Ok(None),
            None => *primary_gen_id = Some(gen_id.to_string()),
            _ => {}
        }
    }

    let mut out = Map::new();
    if !model.is_empty() {
        out.insert("modelVersion".into(), Value::String(model.to_string()));
    }

    let mut has_any = false;

    // frame[0]: candidates = [candidate]
    if let Some(cand) = arr.first().and_then(Value::as_array).and_then(|c| c.first()).and_then(Value::as_array) {
        let mut cand_obj = Map::new();
        let mut parts_out = Vec::new();

        if let Some(raw_parts) = cand
            .first()
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(Value::as_array)
        {
            for rp in raw_parts {
                if let Some(p) = decode_part(rp, tool_name_rev) {
                    parts_out.push(p);
                }
            }
        }

        if !parts_out.is_empty() {
            cand_obj.insert("content".into(), json!({ "role": "model", "parts": parts_out }));
            has_any = true;
        }

        if let Some(fr_code) = cand.get(1).and_then(Value::as_i64)
            && fr_code != 0
        {
            cand_obj.insert("finishReason".into(), Value::String(finish_reason_name(fr_code).to_string()));
            has_any = true;
        }

        if !cand_obj.is_empty() {
            out.insert("candidates".into(), Value::Array(vec![Value::Object(cand_obj)]));
        }
    }

    // frame[1]: promptFeedback = [blockReasonCode, safetyRatings, message]（独立检查，不被空 candidate 遮蔽）
    if let Some(fb) = arr.get(1).and_then(Value::as_array)
        && let Some(code) = fb.first().and_then(Value::as_i64)
        && code != 0
    {
        out.insert(
            "promptFeedback".into(),
            json!({ "blockReason": block_reason_name(code) }),
        );
        has_any = true;
    }

    // frame[2]: usageMetadata（兼容 proto3 省略 0 值字段为 null 的情形）
    if let Some(u) = arr.get(2).and_then(Value::as_array) {
        let prompt = u.first().and_then(Value::as_u64);
        let cand_opt = u.get(1).and_then(Value::as_u64);
        let total_opt = u.get(2).and_then(Value::as_u64);
        let thoughts_opt = u.get(9).and_then(Value::as_u64);
        if prompt.is_some() || cand_opt.is_some() || total_opt.is_some() || thoughts_opt.is_some() {
            let prompt_tokens = prompt.unwrap_or(0);
            let cached = u.get(3).and_then(Value::as_u64).unwrap_or(0);
            let tool_tokens = u.get(7).and_then(Value::as_u64).unwrap_or(0);
            let thoughts = thoughts_opt.unwrap_or(0);
            let candidates = cand_opt.unwrap_or_else(|| {
                total_opt
                    .unwrap_or(0)
                    .saturating_sub(prompt_tokens.saturating_add(tool_tokens).saturating_add(thoughts))
            });
            let total_tokens = total_opt.unwrap_or_else(|| {
                prompt_tokens
                    .saturating_add(candidates)
                    .saturating_add(tool_tokens)
                    .saturating_add(thoughts)
            });
            let mut usage = Map::new();
            usage.insert("promptTokenCount".into(), json!(prompt_tokens));
            usage.insert("candidatesTokenCount".into(), json!(candidates));
            usage.insert("totalTokenCount".into(), json!(total_tokens));
            if cached > 0 {
                usage.insert("cachedContentTokenCount".into(), json!(cached));
            }
            if thoughts > 0 {
                usage.insert("thoughtsTokenCount".into(), json!(thoughts));
            }
            out.insert("usageMetadata".into(), Value::Object(usage));
            has_any = true;
        }
    }

    if !has_any {
        return Ok(None);
    }
    Ok(Some(Value::Object(out)))
}

fn decode_part(part: &Value, tool_name_rev: &HashMap<String, String>) -> Option<Value> {
    let arr = part.as_array()?;
    let is_thought = raw_bool(arr.get(12));
    let thought_sig = arr.get(14).and_then(Value::as_str).filter(|s| !s.is_empty());

    let mut obj = Map::new();

    if let Some(fc) = arr.get(10).and_then(Value::as_array)
        && let Some(raw_name) = fc.first().and_then(Value::as_str)
    {
        let name = tool_name_rev.get(raw_name).map(String::as_str).unwrap_or(raw_name);
        let args = fc.get(1).map(decode_wire_struct).unwrap_or_else(|| json!({}));
        let mut fc_obj = json!({ "name": name, "args": args });
        if let Some(id) = fc.get(2).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            fc_obj["id"] = Value::String(id.to_string());
        }
        obj.insert("functionCall".into(), fc_obj);
        if let Some(sig) = thought_sig {
            obj.insert("thoughtSignature".into(), Value::String(sig.to_string()));
        }
        return Some(Value::Object(obj));
    }

    if let Some(text) = arr.get(1).and_then(Value::as_str) {
        if !text.is_empty() {
            obj.insert("text".into(), Value::String(text.to_string()));
            if is_thought {
                obj.insert("thought".into(), Value::Bool(true));
            }
            if let Some(sig) = thought_sig {
                obj.insert("thoughtSignature".into(), Value::String(sig.to_string()));
            }
            return Some(Value::Object(obj));
        }
    }

    if let Some(inline) = arr.get(2).and_then(Value::as_array)
        && let (Some(mime), Some(data)) = (inline.first().and_then(Value::as_str), inline.get(1).and_then(Value::as_str))
        && !data.is_empty()
    {
        obj.insert("inlineData".into(), json!({ "mimeType": mime, "data": data }));
        if is_thought {
            obj.insert("thought".into(), Value::Bool(true));
        }
        if let Some(sig) = thought_sig {
            obj.insert("thoughtSignature".into(), Value::String(sig.to_string()));
        }
        return Some(Value::Object(obj));
    }

    if let Some(sig) = thought_sig {
        // 纯 thoughtSignature 帧
        obj.insert("thought".into(), Value::Bool(true));
        obj.insert("text".into(), Value::String(String::new()));
        obj.insert("thoughtSignature".into(), Value::String(sig.to_string()));
        return Some(Value::Object(obj));
    }

    None
}

fn raw_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

fn finish_reason_name(code: i64) -> &'static str {
    match code {
        1 => "STOP",
        2 => "MAX_TOKENS",
        3 => "SAFETY",
        4 => "RECITATION",
        6 => "LANGUAGE",
        7 => "BLOCKLIST",
        8 => "PROHIBITED_CONTENT",
        9 => "SPII",
        10 => "MALFORMED_FUNCTION_CALL",
        12 => "UNEXPECTED_TOOL_CALL",
        13 => "TOO_MANY_TOOL_CALLS",
        18 => "MISSING_THOUGHT_SIGNATURE",
        19 => "MALFORMED_RESPONSE",
        _ => "OTHER",
    }
}

fn block_reason_name(code: i64) -> &'static str {
    match code {
        1 => "SAFETY",
        3 => "BLOCKLIST",
        4 => "PROHIBITED_CONTENT",
        5 => "IMAGE_SAFETY",
        _ => "OTHER",
    }
}

/// 解析 gRPC 错误数组（非 200 响应体或流尾 `$[1]`）为 `(http_status, message)`。
pub fn decode_rpc_error(body: &[u8]) -> (u16, String) {
    let raw = String::from_utf8_lossy(body);
    let norm = normalize_sparse_json(&raw);
    if let Ok(v) = serde_json::from_str::<Value>(&norm)
        && let Some((code, msg)) = extract_grpc_status(&v)
    {
        return (grpc_to_http_status(code), msg);
    }
    let snippet = preview(&raw, 400);
    (502, if snippet.is_empty() { "AI Studio 返回空错误".into() } else { snippet })
}

/// 从已解析的 JSON 值中提取 `(grpc_code, message)`；若 `grpc_code == 0` 返回 `None`。
/// 兼容 `[code, msg]`、`[null, [code, msg]]` 以及 `[[], [code, msg]]` 三种形态。
pub fn extract_grpc_status(v: &Value) -> Option<(i64, String)> {
    let arr = v.as_array()?;
    let target = if (arr.first().is_some_and(Value::is_null) || arr.first().is_some_and(Value::is_array))
        && let Some(inner) = arr.get(1).and_then(Value::as_array)
        && inner.first().and_then(Value::as_i64).is_some_and(|c| c != 0)
    {
        inner
    } else {
        arr
    };
    let code = target.first().and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let msg = target
        .get(1)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("AI Studio RPC 错误 (gRPC code {code})"));
    Some((code, msg))
}

pub fn grpc_to_http_status(code: i64) -> u16 {
    match code {
        3 => 400,
        4 => 504,
        5 => 404,
        7 => 403,
        8 => 429,
        9 => 400,
        13 => 500,
        14 => 503,
        16 => 401,
        _ => 502,
    }
}

// ---------- ListModels 与 BenefitTier 解析 ----------

/// 解析 `GetAiStudioBenefitTier` 响应，返回 `(tier_code, tier_name)`。
pub fn parse_benefit_tier(raw: &str) -> (u8, String) {
    let norm = normalize_sparse_json(raw);
    let code = serde_json::from_str::<Value>(&norm)
        .ok()
        .and_then(|v| v.as_array()?.first()?.as_u64())
        .unwrap_or(0) as u8;
    let name = match code {
        1 => "Pro",
        2 => "Ultra",
        3 => "Plus",
        _ => "Free",
    };
    (code, name.to_string())
}

/// 按套餐枚举值返回 `X-AIStudio-G1-Tier` 请求头值（仅 Pro/Ultra 需要发送）。
pub fn tier_request_header(tier: &str) -> Option<&'static str> {
    match tier.to_ascii_lowercase().as_str() {
        "pro" => Some("TIER1"),
        "ultra" => Some("TIER2"),
        _ => None,
    }
}

/// 解析 `MakerSuiteService/ListModels` 响应，过滤出当前套餐可用的 Playground 聊天模型。
pub fn parse_list_models(raw: &str, tier_code: u8) -> Result<Vec<core::CardModel>> {
    let norm = normalize_sparse_json(raw);
    let root: Value = serde_json::from_str(&norm).context("解析 AI Studio ListModels 响应失败")?;
    let rows = root
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_array)
        .context("AI Studio ListModels 响应缺少模型数组")?;

    let mut out: Vec<core::CardModel> = Vec::new();
    for row in rows {
        let Some(cols) = row.as_array() else { continue };
        let Some(full_name) = cols.first().and_then(Value::as_str) else { continue };
        let id = full_name.strip_prefix("models/").unwrap_or(full_name).trim().to_string();
        if id.is_empty() || id.ends_with("-build") {
            continue;
        }

        // methods (index 7): 必须包含 generateContent
        let methods = cols.get(7).and_then(Value::as_array);
        if !methods.is_some_and(|m| m.iter().any(|x| x.as_str() == Some("generateContent"))) {
            continue;
        }

        // capabilityCodes (index 64): 必须含 1 (chat_model)，且排除纯视频/图片/live/语音/音乐路由模型
        // 注：48 (code_assistant) 表示聊天模型同时可衍生代码助手，属于正常主力聊天模型（如 gemini-4-neon），不能排除。
        let caps: Vec<i64> = cols
            .get(64)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        if !caps.contains(&1) {
            continue;
        }
        if caps.iter().any(|c| matches!(c, 20 | 21 | 26 | 37 | 53)) {
            continue;
        }

        // InteractionConfig (index 78): kind 为 1/2 走 Interaction 端点而非 GenerateContent
        if let Some(kind) = cols
            .get(78)
            .and_then(Value::as_array)
            .and_then(|ic| ic.get(3))
            .and_then(Value::as_i64)
            && matches!(kind, 1 | 2)
        {
            continue;
        }

        // accessModes (index 82): 1=仅付费 API Key, 3=Pro/Ultra, 4=Ultra
        let access: Vec<i64> = cols
            .get(82)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        if !access.is_empty() {
            if access.iter().all(|&m| m == 1) {
                continue;
            }
            let allowed = match tier_code {
                2 => true,
                1 | 3 => access.contains(&3) || !access.contains(&4),
                _ => !access.contains(&3) && !access.contains(&4),
            };
            if !allowed {
                continue;
            }
        }

        let context = cols
            .get(5)
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .unwrap_or(core::DEFAULT_CONTEXT);
        if !out.iter().any(|m| m.id == id) {
            out.push(core::CardModel { id, context, rate_limit: None });
        }
    }
    Ok(out)
}

fn preview(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_json_inserts_missing_nulls_without_touching_strings() {
        let raw = r#"[[[,"hello,,world",],[,1,,3,]],[0,"ok"]]"#;
        let norm = normalize_sparse_json(raw);
        let v: Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v[0][0][0], Value::Null);
        assert_eq!(v[0][0][1], json!("hello,,world"));
        assert_eq!(v[0][0][2], Value::Null);
        assert_eq!(v[0][1][0], Value::Null);
        assert_eq!(v[0][1][1], json!(1));
        assert_eq!(v[0][1][2], Value::Null);
        assert_eq!(v[0][1][3], json!(3));
        assert_eq!(v[0][1][4], Value::Null);
    }

    #[test]
    fn encode_generate_splits_proof_at_index_4_and_computes_digest() {
        let gemini = json!({
            "systemInstruction": { "parts": [{ "text": "You are helpful." }] },
            "contents": [
                { "role": "user", "parts": [{ "text": "hello" }, { "text": "world" }] }
            ],
            "generationConfig": { "maxOutputTokens": 4096, "temperature": 0.5 },
            "tools": [{
                "functionDeclarations": [{
                    "name": "read_file",
                    "description": "Read a file",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string", "description": "File path" } },
                        "required": ["path"]
                    }
                }]
            }]
        });

        let enc = encode_generate_request("gemini-2.5-pro", &gemini, ThinkingOption::Level(3)).unwrap();
        assert_eq!(enc.binding_prompt, "hello world");
        assert_eq!(enc.digest, sha256_hex(b"hello world"));

        let assembled = enc.assemble("!test-proof-123");
        let wire: Value = serde_json::from_str(&assembled).unwrap();
        assert_eq!(wire[0], json!("models/gemini-2.5-pro"));
        assert_eq!(wire[1][0][1], json!("user"));
        assert_eq!(wire[1][0][0][0][1], json!("hello"));
        assert_eq!(wire[1][0][0][1][1], json!("world"));
        assert_eq!(wire[2][0], json!([null, null, 7, 5]));
        assert_eq!(wire[3][3], json!(4096));
        assert_eq!(wire[3][16], json!([1, null, null, 3]));
        assert_eq!(wire[4], json!("!test-proof-123"));
        assert_eq!(wire[5], json!([[[null, "You are helpful."]], "user"]));
        assert_eq!(wire[6][0][1][0][0], json!("read_file"));
        assert_eq!(wire[10], json!(1));
    }

    #[test]
    fn wire_struct_roundtrip_and_long_tool_name_restore() {
        let long_name = "mcp__very_long_server_namespace__extremely_verbose_tool_identifier_name_over_63";
        assert!(long_name.len() > 63);
        let gemini = json!({
            "contents": [
                { "role": "model", "parts": [{ "functionCall": { "name": long_name, "args": { "a": 1, "b": ["x", true, null] } } }] },
                { "role": "user", "parts": [{ "functionResponse": { "name": long_name, "response": { "content": "ok" } } }] }
            ],
            "tools": [{ "functionDeclarations": [{ "name": long_name, "parameters": { "type": "object" } }] }]
        });
        let enc = encode_generate_request("gemini-2.5-pro", &gemini, ThinkingOption::Default).unwrap();
        let assembled = enc.assemble("!p");
        let wire: Value = serde_json::from_str(&assembled).unwrap();
        let short = wire[6][0][1][0][0].as_str().unwrap().to_string();
        assert!(short.len() <= 63);
        assert_eq!(enc.tool_name_rev.get(&short).map(String::as_str), Some(long_name));
        // functionCall 必须自动补 skip_thought_signature_validator
        assert_eq!(wire[1][0][0][0][14], json!(SKIP_THOUGHT_SIGNATURE));

        // 解码响应中带截短名的 functionCall 应自动还原
        let fc_args = encode_wire_struct(&json!({ "path": "a.rs", "lines": [1, 2] }));
        let part_wire = json!([
            null, null, null, null, null, null, null, null, null, null,
            [short, fc_args, "call_1"], null, null, null, "sig_abc"
        ]);
        let content_wire = json!([[part_wire], "model"]);
        let frame = json!([[[content_wire, 1]]]);
        let mut gen_id = None;
        let chunk = decode_frame_to_gemini_chunk(&frame, &enc.tool_name_rev, "gemini-2.5-pro", &mut gen_id)
            .unwrap()
            .unwrap();
        let part = &chunk["candidates"][0]["content"]["parts"][0];
        assert_eq!(part["functionCall"]["name"], json!(long_name));
        assert_eq!(part["functionCall"]["args"]["path"], json!("a.rs"));
        assert_eq!(part["functionCall"]["args"]["lines"], json!([1, 2]));
        assert_eq!(part["thoughtSignature"], json!("sig_abc"));
        assert_eq!(chunk["candidates"][0]["finishReason"], json!("STOP"));
    }

    #[test]
    fn sparse_frame_scanner_handles_arbitrary_chunks_and_trailer_error() {
        // frame=[cands,fb,usage], cands=[cand], cand=[content,fr], content=[parts,"model"], parts=[part]
        // part: [0=null, 1="thinking...", 2..11=null (10个), 12=1] → "thinking..." 后 11 个逗号
        let f0 = r#"[[[[[[,"thinking...",,,,,,,,,,,1]],"model"]]]]"#;
        // usage: [0=100, 1=25, 2=130, 3=10, 4..8=null (5个), 9=5] → 10 后 6 个逗号
        let f1 = r#"[[[[[[,"answer"]],"model"],1]],,[100,25,130,10,,,,,,5]]"#;
        let stream = format!(r#"[[{f0},{f1}],[8,"Quota exceeded"]]"#);
        let mut scanner = SparseFrameScanner::new();
        let mut frames = Vec::new();
        let mut trailer = None;
        // 故意按 7 字节切块测试跨 chunk 拼接
        for part in stream.as_bytes().chunks(7) {
            let s = std::str::from_utf8(part).unwrap();
            for item in scanner.push(s).unwrap() {
                match item {
                    WireStreamItem::Frame(f) => frames.push(f),
                    WireStreamItem::TrailerError(e) => trailer = Some(e),
                }
            }
        }
        assert_eq!(frames.len(), 2);
        let rev = HashMap::new();
        let mut gen_id = None;
        let c0 = decode_frame_to_gemini_chunk(&frames[0], &rev, "gemini-2.5-pro", &mut gen_id).unwrap().unwrap();
        assert_eq!(c0["candidates"][0]["content"]["parts"][0]["text"], json!("thinking..."));
        assert_eq!(c0["candidates"][0]["content"]["parts"][0]["thought"], json!(true));

        let c1 = decode_frame_to_gemini_chunk(&frames[1], &rev, "gemini-2.5-pro", &mut gen_id).unwrap().unwrap();
        assert_eq!(c1["candidates"][0]["content"]["parts"][0]["text"], json!("answer"));
        assert_eq!(c1["usageMetadata"]["promptTokenCount"], json!(100));
        assert_eq!(c1["usageMetadata"]["candidatesTokenCount"], json!(25));
        assert_eq!(c1["usageMetadata"]["thoughtsTokenCount"], json!(5));

        let (code, msg) = extract_grpc_status(trailer.as_ref().unwrap()).unwrap();
        assert_eq!(code, 8);
        assert_eq!(grpc_to_http_status(code), 429);
        assert_eq!(msg, "Quota exceeded");
    }

    #[test]
    fn parse_list_models_filters_by_chat_and_tier() {
        let mut row_ok = vec![Value::Null; 83];
        row_ok[0] = json!("models/gemini-2.5-pro");
        row_ok[5] = json!(1_048_576);
        row_ok[7] = json!(["generateContent"]);
        row_ok[64] = json!([1, 10, 25]);

        let mut row_neon = row_ok.clone();
        row_neon[0] = json!("models/gemini-4-neon");
        row_neon[64] = json!([1, 10, 25, 48, 52]);
        row_neon[82] = json!([3]);

        let mut row_ultra = row_ok.clone();
        row_ultra[0] = json!("models/gemini-ultra-only");
        row_ultra[82] = json!([4]);

        let mut row_img = row_ok.clone();
        row_img[0] = json!("models/imagen-4");
        row_img[64] = json!([1, 21]);

        let raw = serde_json::to_string(&json!([[row_ok, row_neon, row_ultra, row_img]])).unwrap();
        let free_models = parse_list_models(&raw, 0).unwrap();
        assert_eq!(free_models.len(), 1);
        assert_eq!(free_models[0].id, "gemini-2.5-pro");
        assert_eq!(free_models[0].context, 1_048_576);

        let pro_models = parse_list_models(&raw, 1).unwrap();
        assert!(pro_models.iter().any(|m| m.id == "gemini-4-neon"));
        assert!(!pro_models.iter().any(|m| m.id == "gemini-ultra-only"));

        let ultra_models = parse_list_models(&raw, 2).unwrap();
        assert_eq!(ultra_models.len(), 3);

        let plus_models = parse_list_models(&raw, 3).unwrap();
        assert!(plus_models.iter().any(|m| m.id == "gemini-4-neon"));
    }

    #[test]
    fn sparse_scanner_handles_xssi_flat_error_truncation_and_anyof_metadata() {
        // 1. XSSI 前缀 + 顶层一维 gRPC 错误数组（含字符串内的 [）
        let mut s1 = SparseFrameScanner::new();
        let items = s1.push(")]}'\n[8, \"Quota [exceeded]\"]").unwrap();
        assert_eq!(items.len(), 1);
        match &items[0] {
            WireStreamItem::TrailerError(v) => {
                let (code, msg) = extract_grpc_status(v).unwrap();
                assert_eq!(code, 8);
                assert_eq!(msg, "Quota [exceeded]");
            }
            _ => panic!("期望 TrailerError"),
        }
        assert!(s1.finish().is_ok());

        // 2. [[], [8, "Quota"]] 形态错误提取
        let (code, msg) = extract_grpc_status(&json!([[], [8, "Quota"]])).unwrap();
        assert_eq!(code, 8);
        assert_eq!(msg, "Quota");

        // 3. 中途截断的流 finish() 必须报错
        let mut s2 = SparseFrameScanner::new();
        let _ = s2.push("[[[[[[,\"half").unwrap();
        assert!(s2.finish().is_err());

        // 4. anyOf + null 应保留外层 description 和 nullable=true
        let encoded = encode_schema(&json!({
            "anyOf": [{"type": "string"}, {"type": "null"}],
            "description": "可选备注"
        }));
        assert_eq!(encoded[0], json!(1));
        assert_eq!(encoded[2], json!("可选备注"));
        assert_eq!(encoded[3], json!(true));
    }
}
