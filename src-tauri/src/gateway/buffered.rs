//! 按卡启用的交付屏障：只有完整的一轮响应才能离开网关。所有尝试都由下游请求持有。
use super::*;
use tokio::time::{Instant as Clock, timeout, timeout_at};

const MAX_ATTEMPTS: u32 = 3;
const TOTAL_BUDGET: Duration = Duration::from_secs(600);
const MAX_BUFFER: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Policy {
    max_attempts: u32,
    idle: Duration,
    total_budget: Duration,
    keepalive: Duration,
    backoff_base: Duration,
    max_buffer: usize,
}

impl Policy {
    const DEFAULT: Self = Self {
        max_attempts: MAX_ATTEMPTS,
        idle: UPSTREAM_STREAM_IDLE_TIMEOUT,
        total_budget: TOTAL_BUDGET,
        keepalive: convert::SSE_KEEPALIVE,
        backoff_base: Duration::from_secs(1),
        max_buffer: MAX_BUFFER,
    };
}

pub(super) struct Request {
    pub gw: Arc<Gateway>,
    pub route_idx: usize,
    pub parts: axum::http::request::Parts,
    pub model: String,
    pub body: Value,
    pub is_classifier: bool,
    pub is_compact: bool,
    pub trace: Option<TraceHandle>,
    pub proto: &'static str,
}

struct Failure {
    status: StatusCode,
    error: Value,
    retry: bool,
}

impl Failure {
    fn local(message: &str, retry: bool) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            error: json!({"type":"error","error":{"type":"api_error","message":message}}),
            retry,
        }
    }

    fn upstream(status: StatusCode, payload: Value) -> Self {
        let detail = payload.get("error").unwrap_or(&payload);
        let kind = detail["type"].as_str().unwrap_or("api_error");
        let code = detail.get("code").unwrap_or(&Value::Null);
        let permanent = status.is_client_error() || matches!(kind,
            "invalid_request_error" | "authentication_error" | "permission_error" | "not_found_error" |
            "rate_limit_error" | "cancelled" | "refusal") || matches!(code.as_str(),
            Some("invalid_api_key" | "context_length_exceeded" | "content_filter" | "insufficient_quota"
                | "subscription_sharing_usage_limit_exceeded" | "subscription_sharing_user_not_eligible"
                | "subscription_sharing_unsupported_capability" | "subscription_sharing_route_not_supported"
                | "subscription_sharing_invalid_user" | "chatpass_v2_scope_not_authorized"
                | "chatpass_v2_invalid_authorization_context"));
        let retry = !permanent && (matches!(status.as_u16(), 502 | 503 | 504 | 529)
            || matches!(kind, "upstream_error" | "upstream_failed" | "overloaded_error")
            || matches!(code.as_str(), Some("upstream_failed" | "upstream_error" | "server_error"
                | "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable"))
            || matches!(code.as_u64(), Some(502 | 503 | 504 | 529)));
        let status = if status.is_success() {
            code.as_u64().and_then(|n| u16::try_from(n).ok()).and_then(|n| StatusCode::from_u16(n).ok())
                .filter(|s| s.is_client_error() || s.is_server_error()).unwrap_or(StatusCode::BAD_GATEWAY)
        } else { status };
        let message = detail["message"].as_str().or_else(|| detail.as_str()).map(str::to_owned)
            .unwrap_or_else(|| format!("上游返回 HTTP {status}"));
        let mut error = json!({"type":"error","error":{"type":kind,"message":message}});
        if !code.is_null() { error["error"]["code"] = code.clone(); }
        Self { status, error, retry }
    }

    fn idle() -> Self { Self::local("等待上游响应超时", true) }
    fn limit() -> Self { Self::local("完整响应超过 32 MiB 缓冲上限", false) }
    fn truncated() -> Self { Self::local("上游响应未完整结束", true) }
}

// 只保留同一轮的已转换业务事件，不转发内部心跳、失败轮的正文或工具调用。
#[derive(Default)]
struct Batch {
    data: Vec<u8>,
    started: bool,
    stopped: bool,
    open_blocks: usize,
    server_tool: bool,
}

impl Batch {
    fn push(&mut self, event: &str, data: &str, max_buffer: usize) -> Result<(), Failure> {
        let v: Value = serde_json::from_str(data).map_err(|_| Failure::truncated())?;
        let kind = v["type"].as_str().unwrap_or(event);
        match kind {
            "ping" => return Ok(()),
            "error" => return Err(Failure::upstream(StatusCode::OK, v)),
            "message_start" if !self.started => self.started = true,
            "message_start" => return Err(Failure::truncated()),
            "content_block_start" => {
                self.server_tool |= v["content_block"]["type"] == "server_tool_use";
                self.open_blocks += 1;
            }
            "content_block_stop" => self.open_blocks = self.open_blocks.checked_sub(1).ok_or_else(Failure::truncated)?,
            "message_stop" => {
                if !self.started || self.open_blocks != 0 { return Err(Failure::truncated()); }
                self.stopped = true;
            }
            _ => {}
        }
        if !self.started || kind.contains(['\n', '\r']) { return Err(Failure::truncated()); }
        append_event(&mut self.data, kind, &v, max_buffer)
    }
}

fn append_event(buf: &mut Vec<u8>, kind: &str, v: &Value, max_buffer: usize) -> Result<(), Failure> {
    let frame = format!("event: {kind}\ndata: {v}\n\n");
    if buf.len() + frame.len() > max_buffer { return Err(Failure::limit()); }
    buf.extend_from_slice(frame.as_bytes());
    Ok(())
}

impl Request {
    pub(super) async fn respond(self, stream: bool) -> Response {
        self.respond_with(stream, Policy::DEFAULT).await
    }

    async fn respond_with(mut self, stream: bool, policy: Policy) -> Response {
        // 这些卡本来就使用流式上游。让严格转换器先验证终态，再按原客户端格式交付。
        if !stream && matches!(self.gw.routes[self.route_idx].card.kind,
            CardKind::OpenAiOAuth | CardKind::OpenAiSiwc | CardKind::Antigravity | CardKind::AiStudio) {
            self.body["stream"] = json!(true);
        }
        if !stream {
            let mut guard = PendingCancelGuard { trace: self.trace.clone(), permit: None };
            let result = self.run(false, policy).await;
            guard.trace = None;
            return match result {
                Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
                Err(f) => (f.status, Json(f.error)).into_response(),
            };
        }
        let events = async_stream::stream! {
            match self.run(true, policy).await {
                Ok(bytes) => {
                    // 分块交付，避免大响应一次喂给下游用量解析器。到这里重试循环已退出。
                    let mut bytes = Bytes::from(bytes);
                    while !bytes.is_empty() {
                        yield Ok(bytes.split_to(bytes.len().min(16 * 1024)));
                    }
                }
                Err(f) => yield Ok(Bytes::from(format!("event: error\ndata: {}\n\n", f.error))),
            }
        };
        let stream = convert::with_sse_keepalive(events, Some(policy.keepalive), None);
        Response::builder().header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache").body(Body::from_stream(stream)).unwrap()
    }

    async fn run(&self, stream: bool, policy: Policy) -> Result<Vec<u8>, Failure> {
        let deadline = Clock::now() + policy.total_budget;
        for attempt in 1..=policy.max_attempts {
            let start = Instant::now();
            let result = timeout_at(deadline, self.attempt(stream, policy)).await
                .unwrap_or_else(|_| Err(Failure::local("完整响应等待超过总时限", false)));
            let retry = attempt < policy.max_attempts && result.as_ref().is_err_and(|e| e.retry);
            let (status, err_kind) = match &result {
                Ok(_) => (200, ""),
                Err(f) => (f.status.as_u16(), f.error["error"]["type"].as_str().unwrap_or("api_error")),
            };
            let err_note = if err_kind.is_empty() { String::new() } else { format!(" err={err_kind}") };
            self.gw.log(&format!("POST /v1/messages proto={} model={} card={} buffered attempt={attempt} status={status}{err_note} retry={retry} {}ms",
                self.proto, self.model, self.gw.routes[self.route_idx].card.id, start.elapsed().as_millis()));
            if !retry { return result; }
            let delay = policy.backoff_base.saturating_mul(1u32 << (attempt - 1));
            if Clock::now() + delay >= deadline { return result; }
            tokio::time::sleep(delay).await;
        }
        unreachable!()
    }

    async fn attempt(&self, stream: bool, policy: Policy) -> Result<Vec<u8>, Failure> {
        let trace = self.trace.as_ref();
        let permit = acquire_limit(&self.gw, self.route_idx, &self.model, &self.body, self.proto, trace).await;
        let mut guard = PendingCancelGuard { permit, trace: None };
        let resp = timeout(policy.idle, dispatch(&self.gw, self.route_idx, &self.parts,
            &self.model, &self.body, self.is_classifier, self.is_compact, Instant::now(), trace))
            .await.map_err(|_| Failure::idle())?;
        let mut batch = Batch::default();
        let result = collect(resp, stream, policy, &mut batch).await;
        if let Some(mut permit) = guard.permit.take() {
            let actual = if batch.started || stream && result.is_ok() {
                let mut tap = AnthropicSseUsageTap::default();
                for part in batch.data.chunks(16384) { tap.push(part); }
                tap.finish();
                tap.input_tokens.saturating_add(tap.output_tokens).saturating_add(tap.cache_creation_tokens)
            } else {
                serde_json::from_slice::<Value>(&batch.data).ok().as_ref()
                    .and_then(usage_store::extract_anthropic_json_usage)
                    .map_or(0, |(_, i, o, _, c, _)| i.saturating_add(o).saturating_add(c))
            };
            if actual != 0 { permit.settle_tokens(actual); }
            else if result.is_err() { permit.cancel_tpm(); }
        }
        result.map_err(|mut f| {
            if batch.server_tool { f.retry = false; }
            f
        })?;
        Ok(batch.data)
    }
}

async fn collect(resp: Response, stream: bool, policy: Policy, batch: &mut Batch) -> Result<(), Failure> {
    let status = resp.status();
    let sse = status.is_success() && resp.headers().get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok()).is_some_and(|ct| ct.contains("text/event-stream"));
    let mut body = resp.into_body().into_data_stream();
    let mut lines = convert::SseLineBuffer::new();
    let mut idle = Clock::now() + policy.idle;
    let mut total = 0usize;
    loop {
        let next = timeout_at(idle, body.next()).await.map_err(|_| Failure::idle())?;
        let mut failure = None;
        let mut progressed = false;
        let max_buffer = policy.max_buffer;
        let mut on_data = |event: &str, data: &str| {
            let before = batch.data.len();
            if let Err(e) = batch.push(event, data, max_buffer) { failure = Some(e); }
            if batch.data.len() > before { progressed = true; }
            batch.stopped || failure.is_some()
        };
        let eof = next.is_none();
        if let Some(chunk) = next {
            let chunk = chunk.map_err(|_| Failure::truncated())?;
            total = total.saturating_add(chunk.len());
            if total > policy.max_buffer { return Err(Failure::limit()); }
            if !sse {
                batch.data.extend_from_slice(&chunk);
                if !chunk.is_empty() {
                    idle = Clock::now() + policy.idle;
                }
                continue;
            }
            lines.push(&chunk, &mut on_data).map_err(|_| Failure::limit())?;
            if progressed {
                idle = Clock::now() + policy.idle;
            }
        } else if sse {
            lines.flush(&mut on_data);
        }
        if let Some(f) = failure { return Err(f); }
        if eof || batch.stopped { break; }
    }
    if sse {
        if !batch.stopped {
            if let Some(raw) = lines.take_non_sse_fallback()
                && let Ok(v) = serde_json::from_str::<Value>(&raw)
                && (v["type"] == "error" || !v["error"].is_null())
            {
                return Err(Failure::upstream(status, v));
            }
            return Err(Failure::truncated());
        }
        if !stream {
            batch.data = message_json(&batch.data, policy.max_buffer)?;
            batch.started = false;
        }
    } else {
        let value = serde_json::from_slice::<Value>(&batch.data);
        if !status.is_success() {
            return Err(Failure::upstream(status, value.unwrap_or(Value::Null)));
        }
        let v = value.map_err(|_| Failure::truncated())?;
        if v["type"] == "error" || !v["error"].is_null() { return Err(Failure::upstream(status, v)); }
        if !v["content"].is_array() { return Err(Failure::truncated()); }
        if stream { batch.data = message_events(v, policy.max_buffer)?; }
    }
    Ok(())
}

/// 部分上游忽略 stream:true 而返回 JSON，客户端仍需要合法的 Anthropic 流。
fn message_events(mut message: Value, max_buffer: usize) -> Result<Vec<u8>, Failure> {
    let blocks = message["content"].as_array_mut().map(std::mem::take).ok_or_else(Failure::truncated)?;
    let reason = message["stop_reason"].take();
    let sequence = message["stop_sequence"].take();
    let usage = message["usage"].clone();
    let mut out = Vec::new();
    append_event(&mut out, "message_start", &json!({"type":"message_start", "message":message}), max_buffer)?;
    for (index, mut block) in blocks.into_iter().enumerate() {
        let mut deltas = Vec::new();
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].take();
                block["text"] = json!("");
                deltas.push(json!({"type":"text_delta", "text":text}));
            }
            Some("thinking") => {
                let thinking = block["thinking"].take();
                block["thinking"] = json!("");
                deltas.push(json!({"type":"thinking_delta", "thinking":thinking}));
                if let Some(sig) = block.as_object_mut().and_then(|b| b.remove("signature")) {
                    deltas.push(json!({"type":"signature_delta", "signature":sig}));
                }
            }
            Some("tool_use" | "server_tool_use") => {
                let input = block["input"].take();
                block["input"] = json!({});
                deltas.push(json!({"type":"input_json_delta", "partial_json":input.to_string()}));
            }
            None => return Err(Failure::truncated()),
            _ => {}
        }
        append_event(&mut out, "content_block_start", &json!({"type":"content_block_start","index":index,"content_block":block}), max_buffer)?;
        for delta in deltas {
            append_event(&mut out, "content_block_delta", &json!({"type":"content_block_delta","index":index,"delta":delta}), max_buffer)?;
        }
        append_event(&mut out, "content_block_stop", &json!({"type":"content_block_stop","index":index}), max_buffer)?;
    }
    append_event(&mut out, "message_delta", &json!({"type":"message_delta", "usage":usage,
        "delta":{"stop_reason":reason,"stop_sequence":sequence}}), max_buffer)?;
    append_event(&mut out, "message_stop", &json!({"type":"message_stop"}), max_buffer)?;
    Ok(out)
}

/// 聚合已验证的单行 Anthropic 事件，保留并行工具、签名、引用和最终用量。
fn message_json(data: &[u8], max_buffer: usize) -> Result<Vec<u8>, Failure> {
    let mut message = Value::Null;
    let mut blocks = Vec::<Value>::new();
    let mut inputs = HashMap::<usize, String>::new();
    for line in data.split(|&b| b == b'\n') {
        let Some(raw) = line.strip_prefix(b"data: ") else { continue };
        let mut v: Value = serde_json::from_slice(raw).map_err(|_| Failure::truncated())?;
        let index = v["index"].as_u64().unwrap_or(0) as usize;
        match v["type"].as_str() {
            Some("message_start") => {
                message = v["message"].take();
                if !message.is_object() { return Err(Failure::truncated()); }
            }
            Some("content_block_start") => {
                if index != blocks.len() || !v["content_block"].is_object() { return Err(Failure::truncated()); }
                blocks.push(v["content_block"].take());
            }
            Some("content_block_delta") => {
                let block = blocks.get_mut(index).ok_or_else(Failure::truncated)?;
                let delta = &v["delta"];
                match delta["type"].as_str() {
                    Some("input_json_delta") => inputs.entry(index).or_default().push_str(delta["partial_json"].as_str().unwrap_or_default()),
                    Some("citations_delta") => {
                        if block["citations"].is_null() { block["citations"] = json!([]); }
                        block["citations"].as_array_mut().ok_or_else(Failure::truncated)?.push(delta["citation"].clone());
                    }
                    Some("text_delta" | "thinking_delta" | "signature_delta") => {
                        let key = delta["type"].as_str().unwrap().trim_end_matches("_delta");
                        if block[key].is_null() { block[key] = json!(""); }
                        let Value::String(s) = &mut block[key] else { return Err(Failure::truncated()) };
                        s.push_str(delta[key].as_str().ok_or_else(Failure::truncated)?);
                    }
                    _ => return Err(Failure::local("无法聚合未知内容增量", false)),
                }
            }
            Some("message_delta") => {
                if let Some(fields) = v["delta"].as_object() {
                    message.as_object_mut().ok_or_else(Failure::truncated)?.extend(fields.clone());
                }
                if let Some(usage) = v["usage"].as_object() {
                    if message["usage"].is_null() { message["usage"] = json!({}); }
                    message["usage"].as_object_mut().ok_or_else(Failure::truncated)?.extend(usage.clone());
                }
            }
            _ => {}
        }
    }
    for (index, input) in inputs {
        if !input.is_empty() {
            blocks[index]["input"] = serde_json::from_str(&input).map_err(|_| Failure::truncated())?;
        }
    }
    message["content"] = Value::Array(blocks);
    let bytes = serde_json::to_vec(&message).map_err(|_| Failure::truncated())?;
    if bytes.len() > max_buffer { return Err(Failure::limit()); }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Auth, Card, CardKind, CardModel, RateLimit};
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_gateway(base_url: String, rate_limit: Option<RateLimit>) -> Arc<Gateway> {
        let card = Card {
            id: "buf".into(),
            name: "BufCard".into(),
            kind: CardKind::Api,
            protocol: ApiFormat::Anthropic,
            base_url,
            auth: Auth::Bearer,
            model_list: vec![CardModel { id: "m".into(), ..Default::default() }],
            rate_limit,
            buffered_responses: true,
            ..Default::default()
        };
        Arc::new(
            Gateway::new(Config {
                routes: vec![Route { card, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
                token: "tok".into(),
                log: None,
                proxy: Proxy::Off,
                classifier_prompt: None,
                web_search_model: None,
                web_fetch_model: None,
                haiku_explicit: false,
                compact_model: None,
                usage: None,
                agy_sidecar: false,
            })
            .unwrap(),
        )
    }

    fn test_request(gw: Arc<Gateway>, model: &str, stream: bool) -> Request {
        let (parts, _) = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(())
            .unwrap()
            .into_parts();
        Request {
            gw,
            route_idx: 0,
            parts,
            model: model.into(),
            body: json!({"model": model, "stream": stream, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
            is_classifier: false,
            is_compact: false,
            trace: None,
            proto: "anthropic",
        }
    }

    fn ok_sse(text: &str) -> String {
        format!(
            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_ok\",\"role\":\"assistant\",\"content\":[],\"usage\":{{\"input_tokens\":10,\"output_tokens\":1}}}}}}\n\n\
             event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
             event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}\n\n\
             event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
             event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":5}}}}\n\n\
             event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    async fn spawn_mock(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn read_body_text(resp: Response) -> String {
        let mut s = resp.into_body().into_data_stream();
        let mut out = Vec::new();
        while let Some(chunk) = s.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn idle_timeout_ignores_pings_and_retries_with_keepalive() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_h = calls.clone();
        let base = spawn_mock(Router::new().route(
            "/v1/messages",
            post(move || {
                let n = calls_h.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n == 1 {
                        // 持续发送 ping 与注释但无业务进展，不能续期 idle 超时
                        let stream = async_stream::stream! {
                            loop {
                                yield Ok::<_, std::io::Error>(Bytes::from_static(b": keepalive\n\nevent: ping\ndata: {\"type\":\"ping\"}\n\n"));
                                tokio::time::sleep(Duration::from_millis(15)).await;
                            }
                        };
                        return ([("content-type", "text/event-stream")], Body::from_stream(stream)).into_response();
                    }
                    ([("content-type", "text/event-stream")], ok_sse("二次成功")).into_response()
                }
            }),
        ))
        .await;

        let gw = test_gateway(base, None);
        let policy = Policy {
            max_attempts: 3,
            idle: Duration::from_millis(80),
            total_budget: Duration::from_secs(2),
            keepalive: Duration::from_millis(25),
            backoff_base: Duration::from_millis(20),
            max_buffer: 64 * 1024,
        };
        let resp = test_request(gw, "m", true).respond_with(true, policy).await;
        let text = read_body_text(resp).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "空闲超时后应重试一次：{text}");
        assert!(text.contains("event: ping"), "等待与退避期间应发送 SSE ping：{text}");
        assert!(text.contains("二次成功"), "{text}");
        assert!(text.contains("event: message_stop"), "{text}");
    }

    #[tokio::test]
    async fn total_budget_and_buffer_limit_stop_without_partial_leak() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_h = calls.clone();
        let base = spawn_mock(Router::new().route(
            "/v1/messages",
            post(move |body: Bytes| {
                let n = calls_h.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    match v["model"].as_str().unwrap_or("") {
                        "over-limit" => {
                            let huge = "X".repeat(2048);
                            ([("content-type", "text/event-stream")], ok_sse(&huge)).into_response()
                        }
                        "slow-budget" => {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            ([("content-type", "text/event-stream")], ok_sse(&format!("late-{n}"))).into_response()
                        }
                        "server-tool" => {
                            let partial = concat!(
                                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"s1\",\"name\":\"web_search\",\"input\":{}}}\n\n",
                                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
                            );
                            ([("content-type", "text/event-stream")], partial).into_response()
                        }
                        "raw-err" => (
                            [("content-type", "text/event-stream")],
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad prompt"}}"#,
                        )
                            .into_response(),
                        _ => ([("content-type", "text/event-stream")], ok_sse("ok")).into_response(),
                    }
                }
            }),
        ))
        .await;

        let gw = test_gateway(base, None);
        let policy = Policy {
            max_attempts: 3,
            idle: Duration::from_millis(500),
            total_budget: Duration::from_millis(90),
            keepalive: Duration::from_millis(25),
            backoff_base: Duration::from_millis(10),
            max_buffer: 512,
        };

        // 1. 超过缓存上限：只尝试一次、不泄出任何半轮正文
        calls.store(0, Ordering::SeqCst);
        let text = read_body_text(test_request(gw.clone(), "over-limit", true).respond_with(true, policy).await).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(text.contains("event: error") && text.contains("缓冲上限"), "{text}");
        assert!(!text.contains("event: message_start") && !text.contains("XXXX"), "{text}");

        // 2. 总预算耗尽：返回一次总时限错误，不继续重试
        calls.store(0, Ordering::SeqCst);
        let text = read_body_text(test_request(gw.clone(), "slow-budget", true).respond_with(true, policy).await).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(text.contains("event: ping"), "{text}");
        assert!(text.contains("总时限"), "{text}");

        // 3. 已出现 server_tool_use 副作用后断流：不重试
        calls.store(0, Ordering::SeqCst);
        let text = read_body_text(test_request(gw.clone(), "server-tool", true).respond_with(true, policy).await).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(text.contains("event: error"), "{text}");

        // 4. text/event-stream 中返回原始 JSON 永久错误：保留错误分类且不重试
        calls.store(0, Ordering::SeqCst);
        let text = read_body_text(test_request(gw.clone(), "raw-err", true).respond_with(true, policy).await).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(text.contains("invalid_request_error") && text.contains("bad prompt"), "{text}");
    }

    #[tokio::test]
    async fn backoff_and_cancel_release_concurrency_slot() {
        let calls = Arc::new(AtomicUsize::new(0));
        let failed_once = Arc::new(tokio::sync::Notify::new());
        let hung = Arc::new(tokio::sync::Notify::new());
        let calls_h = calls.clone();
        let failed_h = failed_once.clone();
        let hung_h = hung.clone();
        let base = spawn_mock(Router::new().route(
            "/v1/messages",
            post(move |body: Bytes| {
                let calls_h = calls_h.clone();
                let failed_h = failed_h.clone();
                let hung_h = hung_h.clone();
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    match v["model"].as_str().unwrap_or("") {
                        "fail-once" => {
                            let n = calls_h.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 1 {
                                failed_h.notify_one();
                                return (StatusCode::BAD_GATEWAY, Json(json!({"error":{"type":"upstream_error","message":"tmp"}}))).into_response();
                            }
                            ([("content-type", "text/event-stream")], ok_sse("recovered")).into_response()
                        }
                        "hang" => {
                            hung_h.notify_one();
                            std::future::pending::<()>().await;
                            unreachable!()
                        }
                        _ => ([("content-type", "text/event-stream")], ok_sse("fast-b")).into_response(),
                    }
                }
            }),
        ))
        .await;

        let rl = RateLimit {
            max_concurrency: Some(1),
            ..Default::default()
        };
        let gw = test_gateway(base, Some(rl));
        let policy = Policy {
            max_attempts: 3,
            idle: Duration::from_secs(2),
            total_budget: Duration::from_secs(5),
            keepalive: Duration::from_millis(20),
            backoff_base: Duration::from_millis(200),
            max_buffer: 64 * 1024,
        };

        // 1. 请求 A 第 1 次 502 后进入 200ms 退避，期间必须已释放 max_concurrency=1 槽位，让请求 B 在退避结束前立即通过
        let gw_a = gw.clone();
        let req_a = tokio::spawn(async move {
            let resp = test_request(gw_a, "fail-once", true).respond_with(true, policy).await;
            read_body_text(resp).await
        });
        failed_once.notified().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let t_b = Instant::now();
        let text_b = read_body_text(test_request(gw.clone(), "fast", true).respond_with(true, policy).await).await;
        assert!(text_b.contains("fast-b"), "{text_b}");
        assert!(t_b.elapsed() < Duration::from_millis(120), "退避期间并发槽位应已释放，实际耗时 {:?}", t_b.elapsed());
        let text_a = req_a.await.unwrap();
        assert!(text_a.contains("recovered"), "{text_a}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 2. 请求 C 挂起时客户端主动取消（drop 响应流），并发槽位必须立即释放，且不触发后续重试
        let resp_c = test_request(gw.clone(), "hang", true).respond_with(true, policy).await;
        let mut stream_c = resp_c.into_body().into_data_stream();
        // 拉一次让 async_stream 启动并发出请求，收到首个 ping 或挂起通知后 drop
        let first_ping = timeout(Duration::from_millis(500), stream_c.next()).await.unwrap().unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first_ping).contains("event: ping"));
        hung.notified().await;
        drop(stream_c);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let text_d = timeout(Duration::from_millis(500), async {
            read_body_text(test_request(gw.clone(), "fast", true).respond_with(true, policy).await).await
        })
        .await
        .expect("取消后并发槽位应立即释放");
        assert!(text_d.contains("fast-b"), "{text_d}");
    }
}
