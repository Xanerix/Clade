//! 网关测试：本机起一个假上游，经网关转发。不碰真实数据，不需要 #[ignore]。

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::post,
    Router,
};
use clade_lib::antigravity::AntigravityCreds;
use clade_lib::core::{ApiFormat, Auth, Card, CardKind, CardModel};
use clade_lib::gateway::{self, Config, Proxy, Route, RouteAuth};
use clade_lib::openai_oauth::{CLIENT_VERSION, OpenAiOAuthCreds};
use clade_lib::openai_siwc::{OpenAiSiwcCreds, PLAN_USAGE_SCOPE};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

/// 发出指定分片后保持连接打开，验证客户端能在上游尚未结束时读到首段正文。
fn unfinished_sse(frames: &'static [&'static str]) -> axum::response::Response {
    let stream = async_stream::stream! {
        for frame in frames {
            yield Ok::<_, std::io::Error>(*frame);
        }
        std::future::pending::<()>().await;
    };
    ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
}

fn read_until_first_text(response: reqwest::blocking::Response) -> Vec<Value> {
    use std::io::BufRead;
    assert_eq!(response.status(), 200);
    let mut deltas = Vec::new();
    for line in std::io::BufReader::new(response).lines() {
        let line = line.unwrap();
        let Some(data) = line.strip_prefix("data: ") else { continue };
        let frame: Value = serde_json::from_str(data).unwrap();
        if frame["type"] == "content_block_delta" {
            deltas.push(frame["delta"].clone());
            if frame["delta"]["type"] == "text_delta" {
                break;
            }
        }
    }
    deltas
}

/// 假上游：记录收到的路径、头和请求体。
/// - /api/v1/*：模拟 Anthropic 上游（模型名 bad 返回 400，否则返回一段 SSE）
/// - /openai/*：模拟 OpenAI Chat Completions 上游（非流式、流式、错误）
fn fake_upstream(seen: Seen) -> u16 {
    fake_upstream_with_gate(seen, Default::default())
}

fn fake_upstream_with_gate(seen: Seen, gate: Arc<tokio::sync::Notify>) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let seen_ant = seen.clone();
            let seen_oa = seen.clone();
            let seen_resp = seen.clone();
            let seen_gem = seen.clone();
            let seen_gem_ca = seen.clone();
            let app = Router::new()
                .route(
                    "/codeassist/{*rest}",
                    post(move |uri: Uri, h: HeaderMap, body: Bytes| {
                        let seen = seen_gem_ca.clone();
                        async move {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            let path = uri.path().to_string();
                            let stream = path.contains("streamGenerateContent");
                            let model = v["model"].as_str().unwrap_or("").to_string();
                            seen.lock().unwrap().push((path.clone(), h, v.clone()));
                            if path.contains("generateContent") && !path.contains("streamGenerateContent") {
                                let resp = json!({
                                    "response": {
                                        "candidates": [{
                                            "content": {"parts": [{"text": "最新 Rust 为 1.100.0"}]},
                                            "groundingMetadata": {
                                                "webSearchQueries": ["rust latest"],
                                                "groundingChunks": [{"web": {"title": "rust-lang.org", "uri": "https://example.com/rust"}}]
                                            }
                                        }],
                                        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
                                    }
                                });
                                return (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response();
                            }
                            if model == "agy-tool" {
                                let sse = "data: {\"response\":{\"responseId\":\"ca-tool\",\"modelVersion\":\"agy-tool\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"Path\":\"a.rs\",\"StartLine\":11,\"EndLine\":15}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":8}}}\n\n";
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if model == "slow-think" {
                                tokio::time::sleep(std::time::Duration::from_millis(2400)).await;
                                let sse = concat!(
                                    "data: {\"response\":{\"responseId\":\"ca-slow\",\"modelVersion\":\"slow-think\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"深入思考\"}]}}]}}\n\n",
                                    "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"慢思考完成\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":15,\"candidatesTokenCount\":7}}}\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if model == "slow-err" {
                                tokio::time::sleep(std::time::Duration::from_millis(2400)).await;
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    [("content-type", "application/json")],
                                    r#"{"error":{"message":"slow rate limit","type":"rate_limit_error"}}"#,
                                )
                                    .into_response();
                            }
                            if model == "ws-mixed" {
                                let sse = "data: {\"response\":{\"responseId\":\"ca-wsm\",\"modelVersion\":\"ws-mixed\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"search_web\",\"args\":{\"query\":\"rust latest\"}}},{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"Path\":\"a.rs\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":6}}}\n\n";
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if model == "ws-search" || model == "gemini-4-ws-parallel" {
                                let second = v
                                    .pointer("/request/contents")
                                    .and_then(Value::as_array)
                                    .is_some_and(|cs| {
                                        cs.iter().any(|c| {
                                            c.pointer("/parts").and_then(Value::as_array).is_some_and(|ps| {
                                                ps.iter().any(|p| p.get("functionResponse").is_some())
                                            })
                                        })
                                    });
                                let sse = if second {
                                    "data: {\"response\":{\"responseId\":\"ca-ws2\",\"modelVersion\":\"ws-search\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"最新 Rust 为 1.100.0\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":8}}}\n\n"
                                } else if model == "gemini-4-ws-parallel" {
                                    "data: {\"response\":{\"responseId\":\"ca-wsp\",\"modelVersion\":\"gemini-4-ws-parallel\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"search_web\",\"args\":{\"query\":\"rust latest\"}}},{\"functionCall\":{\"name\":\"search_web\",\"args\":{\"query\":\"cargo clippy\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":6}}}\n\n"
                                } else {
                                    "data: {\"response\":{\"responseId\":\"ca-ws\",\"modelVersion\":\"ws-search\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"search_web\",\"args\":{\"query\":\"rust latest\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":6}}}\n\n"
                                };
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if model == "ws-4-rounds" || model == "ws-limit-graceful" || model == "ws-limit-stubborn" {
                                let contents = v
                                    .pointer("/request/contents")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                let resp_turns = contents
                                    .iter()
                                    .filter(|c| {
                                        c.pointer("/parts").and_then(Value::as_array).is_some_and(|ps| {
                                            ps.iter().any(|p| p.get("functionResponse").is_some())
                                        })
                                    })
                                    .count();
                                let saw_limit_notice = contents.iter().any(|c| {
                                    c.pointer("/parts").and_then(Value::as_array).is_some_and(|ps| {
                                        ps.iter().any(|p| {
                                            p.pointer("/functionResponse/response/output")
                                                .and_then(Value::as_str)
                                                .is_some_and(|s| s.contains("Search limit reached"))
                                        })
                                    })
                                });
                                let sse = if model == "ws-4-rounds" && resp_turns >= 4 {
                                    "data: {\"response\":{\"responseId\":\"ca-ws4\",\"modelVersion\":\"ws-4-rounds\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"4 轮搜索汇总完成\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":8}}}\n\n".to_string()
                                } else if model == "ws-limit-graceful" && saw_limit_notice {
                                    "data: {\"response\":{\"responseId\":\"ca-wsl\",\"modelVersion\":\"ws-limit-graceful\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"达到搜索上限后正常收尾\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":30,\"candidatesTokenCount\":8}}}\n\n".to_string()
                                } else {
                                    let q = format!("round-{}", resp_turns + 1);
                                    format!(
                                        "data: {{\"response\":{{\"responseId\":\"ca-wsr-{}\",\"modelVersion\":\"{model}\",\"candidates\":[{{\"content\":{{\"parts\":[{{\"functionCall\":{{\"name\":\"search_web\",\"args\":{{\"query\":\"{q}\"}}}}}}]}},\"finishReason\":\"STOP\"}}],\"usageMetadata\":{{\"promptTokenCount\":20,\"candidatesTokenCount\":5}}}}}}\n\n",
                                        resp_turns + 1
                                    )
                                };
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if stream {
                                let sse = "data: {\"response\":{\"responseId\":\"ca-s1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"来自CodeAssist\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":4}}}\n\n";
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            let resp = json!({
                                "response": {
                                    "responseId": "ca-n1",
                                    "modelVersion": "gemini-2.5-pro",
                                    "candidates": [{
                                        "content": {"role": "model", "parts": [{"text": "hello from code assist"}]},
                                        "finishReason": "STOP"
                                    }],
                                    "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 5}
                                }
                            });
                            (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response()
                        }
                    }),
                )
                .route(
                    "/api/v1/{*rest}",
                    post(move |uri: Uri, h: HeaderMap, body: Bytes| {
                        let seen = seen_ant.clone();
                        let gate = gate.clone();
                        async move {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            let model = v["model"].as_str().unwrap_or_default().to_owned();
                            let attempt = {
                                let mut requests = seen.lock().unwrap();
                                requests.push((uri.path().to_string(), h, v));
                                requests.len()
                            };
                            if uri.path() == "/api/v1/messages/count_tokens" {
                                return axum::Json(json!({"input_tokens": 1234})).into_response();
                            }
                            if model.starts_with("buffer-") {
                                if model == "buffer-slow" {
                                    gate.notified().await;
                                }
                                return buffered::anthropic_reply(&model, attempt, gate);
                            }
                            if model == "bad" {
                                return (StatusCode::BAD_REQUEST, r#"{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}"#).into_response();
                            }
                            ([("content-type", "text/event-stream")], "event: message_stop\ndata: {}\n\n").into_response()
                        }
                    }),
                )
                .route(
                    "/gemini/{*rest}",
                    post(move |uri: Uri, h: HeaderMap, body: Bytes| {
                        let seen = seen_gem.clone();
                        async move {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            let path = uri.path().to_string();
                            let stream = path.ends_with(":streamGenerateContent");
                            let is_err = path.contains("err-gem");
                            let has_functions = v.pointer("/tools/0/functionDeclarations").is_some();
                            let attempt = {
                                let mut requests = seen.lock().unwrap();
                                requests.push((path.clone(), h, v));
                                requests.len()
                            };
                            if stream && attempt == 1 && path.contains("buffer-eof") {
                                return ([("content-type", "text/event-stream")], "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"废弃Gemini\"}]}}]}\n\n").into_response();
                            }
                            if stream && has_functions {
                                return unfinished_sse(&[
                                    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"首段\"}]}}]}\n\n",
                                ]);
                            }
                            if is_err {
                                return (
                                    StatusCode::FORBIDDEN,
                                    [("content-type", "application/json")],
                                    r#"{"error":{"code":403,"message":"api key invalid","status":"PERMISSION_DENIED"}}"#,
                                )
                                    .into_response();
                            }
                            if stream {
                                let sse = concat!(
                                    "data: {\"responseId\":\"gem-s1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"整理中\"},{\"text\":\"来自Gemini\"}]}}]}\n\n",
                                    "data: {\"responseId\":\"gem-s1\",\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"gc_1\",\"name\":\"read\",\"args\":{\"p\":\"a\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":14,\"candidatesTokenCount\":6}}\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            let resp = json!({
                                "responseId": "gem-n1",
                                "modelVersion": "gemini-2.5-pro",
                                "candidates": [{
                                    "content": {"role": "model", "parts": [{"text": "hello from gemini"}]},
                                    "finishReason": "STOP"
                                }],
                                "usageMetadata": {"promptTokenCount": 16, "candidatesTokenCount": 5, "cachedContentTokenCount": 2}
                            });
                            (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response()
                        }
                    }),
                )
                .route(
                    "/openai-resp/{*rest}",
                    post(move |uri: Uri, h: HeaderMap, body: Bytes| {
                        let seen = seen_resp.clone();
                        async move {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            let model = v["model"].as_str().unwrap_or("").to_string();
                            let stream = v["stream"].as_bool().unwrap_or(false);
                            let attempt = {
                                let mut requests = seen.lock().unwrap();
                                requests.push((uri.path().to_string(), h, v));
                                requests.len()
                            };
                            if attempt == 1 && model == "buffer-502" {
                                return (StatusCode::BAD_GATEWAY, axum::Json(json!({
                                    "error": {"type": "server_error", "message": "失败轮次"}
                                }))).into_response();
                            }
                            if attempt == 1 && model == "buffer-failed" {
                                let sse = concat!(
                                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"discarded\"}}\n\n",
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"废弃正文\"}\n\n",
                                    "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"upstream_failed\",\"message\":\"失败轮次\"}}}\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if model == "err-resp" {
                                return (
                                    StatusCode::BAD_REQUEST,
                                    [("content-type", "application/json")],
                                    r#"{"error":{"message":"invalid input","type":"invalid_request_error"}}"#,
                                )
                                    .into_response();
                            }
                            if model == "ws-resp" {
                                let sse = concat!(
                                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ws\",\"model\":\"ws-resp\"}}\n\n",
                                    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_call_1\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"rust release\",\"sources\":[{\"url\":\"https://rust-lang.org/\",\"title\":\"Rust\"}]}}}\n\n",
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Rust 1.100.0\"}\n\n",
                                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            if stream {
                                let sse = concat!(
                                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_s1\",\"model\":\"gpt-5.4\"}}\n\n",
                                    "event: response.reasoning_summary_text.delta\ndata: {\"delta\":\"推理摘要\"}\n\n",
                                    "event: response.content_part.added\ndata: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"来自Responses\"}\n\n",
                                    "event: response.content_part.done\ndata: {\"type\":\"response.content_part.done\",\"part\":{\"type\":\"output_text\",\"text\":\"来自Responses\"}}\n\n",
                                    "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"it_1\",\"call_id\":\"fc_1\",\"name\":\"read\"}}\n\n",
                                    "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"p\\\":\\\"a\\\"}\"}\n\n",
                                    "event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"arguments\":\"{\\\"p\\\":\\\"a\\\"}\"}\n\n",
                                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":15,\"output_tokens\":7}}}\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            let resp = json!({
                                "id": "resp_n1",
                                "model": model,
                                "status": "completed",
                                "output": [
                                    {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello from responses"}]}
                                ],
                                "usage": {
                                    "input_tokens": 18,
                                    "output_tokens": 6,
                                    "input_tokens_details": {"cached_tokens": 3}
                                }
                            });
                            (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response()
                        }
                    }),
                )
                .route(
                    "/openai/{*rest}",
                    post(move |uri: Uri, h: HeaderMap, body: Bytes| {
                        let seen = seen_oa.clone();
                        async move {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            let model = v["model"].as_str().unwrap_or("").to_string();
                            let stream = v["stream"].as_bool().unwrap_or(false);
                            let attempt = {
                                let mut requests = seen.lock().unwrap();
                                requests.push((uri.path().to_string(), h, v));
                                requests.len()
                            };
                            if stream && attempt == 1 && model == "buffer-eof" {
                                return ([("content-type", "text/event-stream")], "data: {\"id\":\"chat-bad\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"废弃Chat\"}}]}\n\n").into_response();
                            }
                            if model == "err-model" {
                                return (
                                    StatusCode::TOO_MANY_REQUESTS,
                                    [("content-type", "application/json")],
                                    r#"{"error":{"message":"quota exceeded","type":"rate_limit_error"}}"#,
                                )
                                    .into_response();
                            }
                            if stream && model == "o3-mini" {
                                return unfinished_sse(&[
                                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"开始\"}}]}\n\n",
                                    "data: {\"choices\":[{\"delta\":{\"content\":\"首段\"}}]}\n\n",
                                ]);
                            }
                            if stream {
                                let sse = concat!(
                                    "data: {\"id\":\"chatcmpl-s1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"思考中\"}}]}\n\n",
                                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好\"}}]}\n\n",
                                    "data: {\"id\":\"chatcmpl-s1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"p\\\":\\\".\\\"}\"}}]}}]}\n\n",
                                    "data: {\"id\":\"chatcmpl-s1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                                    "data: {\"id\":\"chatcmpl-s1\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
                                    "data: [DONE]\n\n"
                                );
                                return ([("content-type", "text/event-stream")], sse).into_response();
                            }
                            let resp = json!({
                                "id": "chatcmpl-n1",
                                "model": model,
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "hello from openai",
                                        "reasoning_content": "should drop"
                                    },
                                    "finish_reason": "stop"
                                }],
                                "usage": {
                                    "prompt_tokens": 20,
                                    "completion_tokens": 5,
                                    "prompt_tokens_details": {"cached_tokens": 4}
                                }
                            });
                            (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response()
                        }
                    }),
                );
            axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app).await.unwrap();
        })
    });
    port
}

fn card(id: &str, port: u16, auth: Auth, models: &[(&str, u64)]) -> Card {
    Card {
        id: id.into(),
        name: format!("卡{id}"),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{port}/api/"),
        auth,
        model_list: models.iter().map(|(m, c)| CardModel { id: (*m).into(), context: *c, rate_limit: None }).collect(),
        strip_system_prompt: None,
        ..Default::default()
    }
}

fn openai_card(id: &str, base_url: String, models: &[(&str, u64)]) -> Card {
    Card {
        id: id.into(),
        name: format!("卡{id}"),
        kind: CardKind::Api,
        protocol: ApiFormat::OpenAiChat,
        base_url,
        auth: Auth::XApiKey, // OpenAI 卡应忽略此项，固定用 Bearer
        model_list: models.iter().map(|(m, c)| CardModel { id: (*m).into(), context: *c, rate_limit: None }).collect(),
        strip_system_prompt: None,
        ..Default::default()
    }
}

#[test]
fn api_client_headers_are_independent_of_protocol() {
    use clade_lib::core::ClientHeaderPreset::{ClaudeCode, CodexCli, GeminiCli, Minimal};
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let protocols = [
        (ApiFormat::Anthropic, "api"), (ApiFormat::OpenAiChat, "openai"),
        (ApiFormat::OpenAiResponses, "openai-resp"), (ApiFormat::GeminiNative, "gemini"),
    ];
    let presets = [None, Some(ClaudeCode), Some(CodexCli), Some(GeminiCli), Some(Minimal)];
    let mut routes = Vec::new();
    for (protocol, path) in protocols {
        for (i, preset) in presets.iter().enumerate() {
            let mut c = card(&format!("{path}-{i}"), up, Auth::XApiKey, &[("demo", 200_000)]);
            c.base_url = format!("http://127.0.0.1:{up}/{path}");
            c.protocol = protocol;
            c.client_header_preset = *preset;
            routes.push(Route { card: c, protocol, auth: RouteAuth::ApiKey("real-key".into()) });
        }
    }
    let port = gateway::start(Config {
        routes, proxy: Proxy::Off, token: "test-token".into(), log: None, usage: None,
        classifier_prompt: None, web_search_model: None, web_fetch_model: None,
        haiku_explicit: false, compact_model: None, agy_sidecar: false,
    }).unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    for (protocol, path) in protocols {
        for (i, preset) in presets.into_iter().enumerate() {
            let resp = http.post(format!("http://127.0.0.1:{port}/v1/messages"))
                .bearer_auth("test-token").header("user-agent", "claude-cli/2.1.330 (external, cli)")
                .header("x-app", "cli").header("x-stainless-lang", "js")
                .header("x-stainless-os", "Windows").header("connection", "x-stainless-os")
                .header("originator", "old").header("version", "old").header("x-goog-api-client", "old")
                .header("x-claude-code-session-id", "test-session").header("anthropic-version", "2023-06-01")
                .header("anthropic-beta", "context-1m-2025-08-07,other")
                .json(&json!({"model":format!("cl-claude-{path}-{i}--demo"), "max_tokens":100,
                    "stream":true, "messages":[{"role":"user","content":"hi"}]}))
                .send().unwrap();
            assert_eq!(resp.status(), 200, "{protocol:?} {preset:?}");
            let (_, h, _) = seen.lock().unwrap().pop().unwrap();
            assert_eq!(h["accept-encoding"], "identity");
            assert!(!h.contains_key("x-stainless-os"));
            let anthropic = protocol == ApiFormat::Anthropic;
            if anthropic {
                assert_eq!(h["anthropic-version"], "2023-06-01");
                assert_eq!(h["anthropic-beta"], "other");
                assert_eq!(h["x-api-key"], "real-key");
            } else {
                assert!(!h.contains_key("anthropic-version") && !h.contains_key("anthropic-beta"));
                if protocol == ApiFormat::GeminiNative {
                    assert_eq!(h["x-goog-api-key"], "real-key");
                } else {
                    assert_eq!(h["authorization"], "Bearer real-key");
                }
                if protocol == ApiFormat::OpenAiResponses {
                    assert_eq!(h["session-id"], "test-session");
                    assert_eq!(h["thread-id"], "test-session");
                }
            }
            let claude = preset == Some(ClaudeCode) || (preset.is_none() && anthropic);
            assert_eq!(h.contains_key("x-app"), claude);
            assert_eq!(h.contains_key("x-stainless-lang"), claude);
            assert_eq!(h.contains_key("originator"), preset.is_none() || preset == Some(CodexCli));
            assert_eq!(h.contains_key("version"), preset.is_none() || preset == Some(CodexCli));
            assert_eq!(h.contains_key("x-goog-api-client"), preset.is_none() || preset == Some(GeminiCli));
            assert_eq!(h.get_all("user-agent").iter().count(), usize::from(preset != Some(Minimal)));
            match preset {
                None | Some(ClaudeCode) => assert_eq!(h["user-agent"], "claude-cli/2.1.330 (external, cli)"),
                Some(CodexCli) => {
                    assert_eq!(h["originator"], "codex_cli_rs");
                    assert_eq!(h["version"], CLIENT_VERSION);
                    assert_eq!(h["user-agent"], clade_lib::openai_oauth::USER_AGENT);
                }
                Some(GeminiCli) => {
                    assert!(h["user-agent"].to_str().unwrap().contains("/demo (win32; x64; terminal)"));
                    assert!(h["x-goog-api-client"].to_str().unwrap().starts_with("google-genai-sdk/"));
                }
                Some(Minimal) => {}
            }
        }
    }
}

#[test]
fn model_ids() {
    assert_eq!(gateway::model_id("op", &CardModel { id: "glm-5".into(), context: 200_000, rate_limit: None }), "cl-claude-op--glm-5");
    assert_eq!(gateway::model_id("op", &CardModel { id: "k2".into(), context: 1_000_000, rate_limit: None }), "cl-claude-op--k2[1m]");
    assert_eq!(gateway::model_id("op", &CardModel { id: "k3".into(), context: 400_000, rate_limit: None }), "cl-claude-op--k3", "只有 1M 及以上才加 [1m]");
}

#[test]
fn forward() {
    // 环境里设了 http_proxy 时，网关访问本机的假上游也会走代理；只有这个测试建 HTTP 客户端，在它们创建之前设好
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-test-{}.log", std::process::id()));
    let port = gateway::start(Config {
        routes: vec![
            Route { card: card("a", up, Auth::Bearer, &[("m1", 200_000), ("big", 1_000_000), ("bad", 200_000)]), auth: RouteAuth::ApiKey("key-a".into()), protocol: ApiFormat::Anthropic },
            Route { card: card("b", up, Auth::XApiKey, &[("m2", 128_000)]), auth: RouteAuth::ApiKey("key-b".into()), protocol: ApiFormat::Anthropic },
        ],
        token: "tok-9f3a".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::new();

    // token 不对
    let r = http.get(format!("{base}/v1/models")).bearer_auth("wrong").send().unwrap();
    assert_eq!(r.status(), 401);

    // 模型列表
    let v: Value = http.get(format!("{base}/v1/models?limit=1000")).bearer_auth("tok-9f3a").send().unwrap().json().unwrap();
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["cl-claude-a--m1", "cl-claude-a--big[1m]", "cl-claude-a--bad", "cl-claude-b--m2"]);
    assert_eq!(v["data"][1]["display_name"], "big");
    assert_eq!(v["data"][1]["description"], "卡a · 1M");
    assert_eq!(v["data"][3]["description"], "卡b");

    // 转发到卡 a：换回原名、换 Bearer key、去掉 1M beta、保留其余头和 query，流式内容原样返回
    let r = http
        .post(format!("{base}/v1/messages?beta=true"))
        .bearer_auth("tok-9f3a")
        .header("anthropic-beta", "claude-code-20250219,context-1m-2025-08-07,effort-2025-11-24")
        .header("anthropic-version", "2023-06-01")
        .header("x-claude-code-session-id", "claude-a")
        .header("x-claude-code-agent-id", "worker")
        .header("x-claude-code-parent-agent-id", "parent")
        .json(&json!({
            "model": "cl-claude-a--big", "stream": true,
            "cache_control": {"type":"ephemeral"}, "metadata":{"user_id":"test-user"}
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().unwrap(), "event: message_stop\ndata: {}\n\n");
    {
        let s = seen.lock().unwrap();
        let (_, h, body) = s.last().unwrap();
        assert_eq!(body["model"], "big");
        assert_eq!(h["x-claude-code-session-id"], "claude-a");
        assert_eq!(h["x-claude-code-agent-id"], "worker");
        assert_eq!(h["x-claude-code-parent-agent-id"], "parent");
        assert_eq!(body["cache_control"]["type"], "ephemeral");
        assert_eq!(body["metadata"]["user_id"], "test-user");
        assert_eq!(body["stream"], true);
        assert_eq!(h["authorization"], "Bearer key-a");
        assert!(h.get("x-api-key").is_none());
        assert_eq!(h["anthropic-beta"], "claude-code-20250219,effort-2025-11-24");
        assert_eq!(h["anthropic-version"], "2023-06-01");
    }

    // 卡 b 用 x-api-key；claude 用 x-api-key 带 token 也认；带 [1m] 的 ID 也能找到
    let r = http
        .post(format!("{base}/v1/messages/count_tokens"))
        .header("x-api-key", "tok-9f3a")
        .json(&json!({ "model": "cl-claude-b--m2[1m]", "messages": [{"role": "user", "content": "hi"}] }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().unwrap(), json!({"input_tokens": 1234}));
    {
        let s = seen.lock().unwrap();
        let (_, h, body) = s.last().unwrap();
        assert_eq!(body["model"], "m2");
        assert_eq!(h["x-api-key"], "key-b");
        assert!(h.get("authorization").is_none());
    }

    // 未知模型
    let r = http.post(format!("{base}/v1/messages")).bearer_auth("tok-9f3a").json(&json!({ "model": "claude-sonnet-5" })).send().unwrap();
    assert_eq!(r.status(), 404);
    let v: Value = r.json().unwrap();
    assert_eq!(v["type"], "error");

    // 上游报错原样返回，并记进日志
    let r = http.post(format!("{base}/v1/messages")).bearer_auth("tok-9f3a").json(&json!({ "model": "cl-claude-a--bad" })).send().unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().unwrap().contains("nope"));
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=anthropic") && text.contains("model=big card=a 200"), "{text}");
    assert!(text.contains("model=bad card=a 400") && text.contains("nope"), "{text}");
    assert!(!text.contains("key-a") && !text.contains("tok-9f3a"), "日志里不能有 key 和 token：{text}");

    // 上游连不上
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let port2 = gateway::start(Config {
        routes: vec![Route { card: card("c", dead, Auth::Bearer, &[("m", 200_000)]), auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
        token: "tok-9f3a".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let r = http.post(format!("http://127.0.0.1:{port2}/v1/messages")).bearer_auth("tok-9f3a").json(&json!({ "model": "cl-claude-c--m" })).send().unwrap();
    assert_eq!(r.status(), 502);
    let _ = std::fs::remove_file(&log);
}

#[test]
fn openai_chat_forward() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    assert_eq!(gateway::openai_chat_url("https://api.openai.com"), "https://api.openai.com/v1/chat/completions");
    assert_eq!(gateway::openai_chat_url("https://api.openai.com/v1/"), "https://api.openai.com/v1/chat/completions");
    assert_eq!(
        gateway::openai_chat_url("https://api.openai.com/v1/chat/completions/"),
        "https://api.openai.com/v1/chat/completions"
    );

    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-oa-{}.log", std::process::id()));
    let port = gateway::start(Config {
        routes: vec![
            Route {
                card: openai_card("oa1", format!("http://127.0.0.1:{up}/openai"), &[("gpt-4o", 200_000), ("err-model", 200_000)]),
                auth: RouteAuth::ApiKey("sk-oa-secret".into()),
                protocol: ApiFormat::OpenAiChat,
            },
            Route {
                card: openai_card("oa2", format!("http://127.0.0.1:{up}/openai/v1"), &[("o3-mini", 200_000)]),
                auth: RouteAuth::ApiKey("sk-oa2".into()),
                protocol: ApiFormat::OpenAiChat,
            },
        ],
        token: "tok-oa".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 非流式：路径补 /v1/chat/completions，认证固定 Bearer，去掉 anthropic-* 头，响应转为 Anthropic JSON
    let r = http
        .post(format!("{base}/v1/messages?beta=true"))
        .bearer_auth("tok-oa")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "interleaved-thinking-2025-05-14")
        .json(&json!({
            "model": "cl-claude-oa1--gpt-4o",
            "system": "sys prompt",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["id"], "msg_chatcmpl-n1");
    assert_eq!(v["model"], "gpt-4o");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(v["content"], json!([{"type": "text", "text": "hello from openai"}]));
    assert_eq!(v["usage"], json!({"input_tokens": 16, "output_tokens": 5, "cache_read_input_tokens": 4}));
    {
        let s = seen.lock().unwrap();
        let (path, h, body) = s.last().unwrap();
        assert_eq!(path, "/openai/v1/chat/completions");
        assert_eq!(h["authorization"], "Bearer sk-oa-secret");
        assert!(h.get("x-api-key").is_none());
        assert!(h.get("anthropic-version").is_none());
        assert!(h.get("anthropic-beta").is_none());
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["messages"][0], json!({"role": "system", "content": "sys prompt"}));
    }

    // 2. base_url 以 /v1 结尾时不重复补 /v1；o3-mini 用 max_completion_tokens
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-oa")
        .json(&json!({
            "model": "cl-claude-oa2--o3-mini",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 300
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let s = seen.lock().unwrap();
        let (path, h, body) = s.last().unwrap();
        assert_eq!(path, "/openai/v1/chat/completions");
        assert_eq!(h["authorization"], "Bearer sk-oa2");
        assert_eq!(body["max_completion_tokens"], 300);
        assert!(body.get("max_tokens").is_none());
    }

    // 3. 流式：带 stream_options.include_usage，返回 Anthropic SSE 事件序列
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-oa")
        .json(&json!({
            "model": "cl-claude-oa1--gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers()["content-type"].to_str().unwrap().contains("text/event-stream"));
    let sse_text = r.text().unwrap();
    assert!(sse_text.contains("event: message_start"), "{sse_text}");
    assert!(sse_text.contains("\"thinking\":\"思考中\""), "{sse_text}");
    assert!(sse_text.contains("\"text\":\"你好\""), "{sse_text}");
    assert!(sse_text.contains("\"type\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("\"type\":\"input_json_delta\""), "{sse_text}");
    assert!(sse_text.contains("event: message_delta"), "{sse_text}");
    assert!(sse_text.contains("\"stop_reason\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("event: message_stop"), "{sse_text}");
    {
        let s = seen.lock().unwrap();
        let (_, headers, body) = s.last().unwrap();
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(headers["accept-encoding"], "identity");
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    // 4. 上游尚未结束就能读到首段正文，关闭思考显示时也不影响正文。
    for thinking in ["enabled", "disabled"] {
        let response = http.post(format!("{base}/v1/messages"))
            .bearer_auth("tok-oa")
            .timeout(std::time::Duration::from_secs(5))
            .json(&json!({
                "model": "cl-claude-oa2--o3-mini", "stream": true,
                "thinking": {"type": thinking, "budget_tokens": 1024},
                "messages": [{"role":"user", "content":"hi"}]
            }))
            .send().unwrap();
        let deltas = read_until_first_text(response);
        let mut expected = Vec::new();
        if thinking == "enabled" {
            expected.push(json!({"type":"thinking_delta", "thinking":"开始"}));
        }
        expected.push(json!({"type":"text_delta", "text":"首段"}));
        assert_eq!(deltas, expected);
    }

    // 5. 上游 HTTP 错误：状态码保留，错误体转为 Anthropic 格式
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-oa")
        .json(&json!({
            "model": "cl-claude-oa1--err-model",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 429);
    let err_v: Value = r.json().unwrap();
    assert_eq!(err_v, json!({"type": "error", "error": {"type": "rate_limit_error", "message": "quota exceeded"}}));

    // 日志包含协议和上游路径，不含 key 和 token
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=openai_chat upstream=/openai/v1/chat/completions model=gpt-4o card=oa1 200"), "{text}");
    assert!(text.contains("model=err-model card=oa1 429"), "{text}");
    assert!(!text.contains("sk-oa-secret") && !text.contains("tok-oa"), "日志里不能有 key 和 token：{text}");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn openai_responses_forward() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    assert_eq!(gateway::openai_responses_url("https://api.openai.com"), "https://api.openai.com/v1/responses");
    assert_eq!(gateway::openai_responses_url("https://api.openai.com/v1/"), "https://api.openai.com/v1/responses");
    assert_eq!(gateway::openai_responses_url("https://api.openai.com/v1/responses/"), "https://api.openai.com/v1/responses");

    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-resp-{}.log", std::process::id()));
    let mut rcard = openai_card("resp1", format!("http://127.0.0.1:{up}/openai-resp"), &[("gpt-5.4", 200_000), ("err-resp", 200_000)]);
    rcard.protocol = ApiFormat::OpenAiResponses;
    let port = gateway::start(Config {
        routes: vec![Route { card: rcard, auth: RouteAuth::ApiKey("sk-resp-secret".into()), protocol: ApiFormat::OpenAiResponses }],
        token: "tok-resp".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 非流式
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-resp")
        .header("anthropic-version", "2023-06-01")
        .header("x-claude-code-session-id", "claude-a")
        .json(&json!({
            "model": "cl-claude-resp1--gpt-5.4",
            "system": "be concise",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().unwrap();
    assert_eq!(v["id"], "msg_resp_n1");
    assert_eq!(v["content"], json!([{"type": "text", "text": "hello from responses"}]));
    assert_eq!(v["usage"], json!({"input_tokens": 15, "output_tokens": 6, "cache_read_input_tokens": 3}));
    {
        let s = seen.lock().unwrap();
        let (path, h, body) = s.last().unwrap();
        assert_eq!(path, "/openai-resp/v1/responses");
        assert_eq!(h["authorization"], "Bearer sk-resp-secret");
        assert!(!h.contains_key("x-claude-code-session-id"));
        assert_eq!(h.get("session-id").and_then(|v| v.to_str().ok()), Some("claude-a"));
        assert_eq!(h.get("thread-id").and_then(|v| v.to_str().ok()), Some("claude-a"));
        assert!(h.get("anthropic-version").is_none());
        assert_eq!(body["instructions"], "be concise");
        assert_eq!(body["max_output_tokens"], 100);
    }

    // 2. 流式 SSE
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-resp")
        .json(&json!({
            "model": "cl-claude-resp1--gpt-5.4",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": "adaptive"},
            "stream": true
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse_text = r.text().unwrap();
    assert!(sse_text.contains("event: message_start"), "{sse_text}");
    assert_eq!(seen.lock().unwrap().last().unwrap().2["reasoning"]["summary"], "auto");
    assert!(sse_text.contains("\"thinking\":\"推理摘要\""), "{sse_text}");
    assert!(sse_text.contains("\"text\":\"来自Responses\""), "{sse_text}");
    assert!(sse_text.contains("\"type\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("\"stop_reason\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("event: message_stop"), "{sse_text}");

    // 3. 上游错误
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-resp")
        .json(&json!({
            "model": "cl-claude-resp1--err-resp",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 400);
    let err_v: Value = r.json().unwrap();
    assert_eq!(err_v["error"]["message"], "invalid input");

    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=openai_responses upstream=/openai-resp/v1/responses model=gpt-5.4 card=resp1 200"), "{text}");
    assert!(!text.contains("sk-resp-secret") && !text.contains("tok-resp"), "日志里不能有 key 和 token：{text}");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn gemini_native_vertex_global_forward() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let upstream_base = format!("http://127.0.0.1:{up}/gemini/v1/projects/test-project/locations/global/publishers/google");
    let mut card = openai_card("vertex-global", upstream_base, &[("gemini-test", 200_000)]);
    card.protocol = ApiFormat::GeminiNative;
    let port = gateway::start(Config {
        routes: vec![Route { card, auth: RouteAuth::ApiKey("test-vertex-key".into()), protocol: ApiFormat::GeminiNative }],
        token: "tok-vertex-global".into(),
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
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    for stream in [false, true] {
        let response = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok-vertex-global")
            .json(&json!({
                "model": "cl-claude-vertex-global--gemini-test",
                "messages": [{"role": "user", "content": "Hi"}],
                "stream": stream,
                "max_tokens": 128
            }))
            .send()
            .unwrap();
        assert_eq!(response.status(), 200);
        if stream {
            let text = response.text().unwrap();
            assert!(text.contains("event: message_stop"), "{text}");
        } else {
            let value: Value = response.json().unwrap();
            assert_eq!(value["content"][0]["text"], "hello from gemini");
        }
        let requests = seen.lock().unwrap();
        let (path, headers, body) = requests.last().unwrap();
        let action = if stream { "streamGenerateContent" } else { "generateContent" };
        assert_eq!(path, &format!("/gemini/v1/projects/test-project/locations/global/publishers/google/models/gemini-test:{action}"));
        assert_eq!(headers["x-goog-api-key"], "test-vertex-key");
        assert!(headers.get("authorization").is_none());
        assert_eq!(body["contents"][0]["parts"][0]["text"], "Hi");
    }
}

#[test]
fn gemini_native_forward() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    assert_eq!(
        gateway::gemini_url("https://generativelanguage.googleapis.com", "gemini-2.5-pro", false),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
    );
    assert_eq!(
        gateway::gemini_url("https://generativelanguage.googleapis.com/v1beta/", "models/gemini-2.5-pro", true),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );

    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-gem-{}.log", std::process::id()));
    let mut gcard = openai_card("gem1", format!("http://127.0.0.1:{up}/gemini"), &[("gemini-2.5-pro", 200_000), ("err-gem", 200_000)]);
    gcard.protocol = ApiFormat::GeminiNative;
    let port = gateway::start(Config {
        routes: vec![Route { card: gcard, auth: RouteAuth::ApiKey("AIza-secret".into()), protocol: ApiFormat::GeminiNative }],
        token: "tok-gem".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 非流式
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-gem")
        .header("anthropic-version", "2023-06-01")
        .header("x-claude-code-session-id", "claude-a")
        .header("x-claude-code-agent-id", "worker")
        .header("x-claude-code-parent-agent-id", "parent")
        .json(&json!({
            "model": "cl-claude-gem1--gemini-2.5-pro",
            "system": [{"type":"text", "text":"be brief", "cache_control":{"type":"ephemeral"}}],
            "metadata": {"user_id":"test-user"},
            "top_k": 32,
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 128
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().unwrap();
    assert_eq!(v["id"], "msg_gem-n1");
    assert_eq!(v["content"], json!([{"type": "text", "text": "hello from gemini"}]));
    assert_eq!(v["usage"], json!({"input_tokens": 14, "output_tokens": 5, "cache_read_input_tokens": 2}));
    {
        let s = seen.lock().unwrap();
        let (path, h, body) = s.last().unwrap();
        assert_eq!(path, "/gemini/v1beta/models/gemini-2.5-pro:generateContent");
        assert_eq!(h["x-goog-api-key"], "AIza-secret");
        assert!(!h.keys().any(|k| k.as_str().starts_with("x-claude-")));
        assert!(!h.contains_key("session-id") && !h.contains_key("thread-id"));
        assert!(body.get("sessionId").is_none() && body.get("metadata").is_none());
        assert_eq!(body["generationConfig"]["topK"], 32);
        assert!(h.get("authorization").is_none());
        assert!(h.get("anthropic-version").is_none());
        assert_eq!(body["systemInstruction"], json!({"parts": [{"text": "be brief"}]}));
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 128);
    }

    // 2. 流式 SSE
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-gem")
        .json(&json!({
            "model": "cl-claude-gem1--gemini-2.5-pro",
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type":"adaptive"},
            "stream": true
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse_text = r.text().unwrap();
    assert!(sse_text.contains("event: message_start"), "{sse_text}");
    assert!(sse_text.contains("\"thinking\":\"整理中\""), "{sse_text}");
    assert!(sse_text.contains("\"text\":\"来自Gemini\""), "{sse_text}");
    {
        let s = seen.lock().unwrap();
        let (_, headers, body) = s.last().unwrap();
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(headers["accept-encoding"], "identity");
        assert_eq!(body["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
    }
    assert!(sse_text.contains("\"type\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("\"stop_reason\":\"tool_use\""), "{sse_text}");
    assert!(sse_text.contains("event: message_stop"), "{sse_text}");

    // 3. 混合工具只发普通函数，不该为了等待搜索来源而缓冲整轮正文。
    let response = http.post(format!("{base}/v1/messages"))
        .bearer_auth("tok-gem")
        .timeout(std::time::Duration::from_secs(5))
        .json(&json!({
            "model": "cl-claude-gem1--gemini-2.5-pro", "stream": true,
            "messages": [{"role":"user","content":"hi"}],
            "tools": [
                {"type":"web_search_20250305","name":"web_search"},
                {"name":"read","input_schema":{"type":"object","properties":{}}}
            ]
        }))
        .send().unwrap();
    assert_eq!(read_until_first_text(response), vec![json!({"type":"text_delta","text":"首段"})]);

    // 4. 上游错误
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-gem")
        .json(&json!({
            "model": "cl-claude-gem1--err-gem",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 403);
    let err_v: Value = r.json().unwrap();
    assert_eq!(err_v["error"]["message"], "api key invalid");

    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=gemini_native upstream=/gemini/v1beta/models/gemini-2.5-pro:generateContent model=gemini-2.5-pro card=gem1 200"), "{text}");
    assert!(!text.contains("AIza-secret") && !text.contains("tok-gem"), "日志里不能有 key 和 token：{text}");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn log_in_use() {
    // 同一个 profile 开两个会话：第二个网关的日志换成 -2，不和第一个写到同一个文件里
    let dir = std::env::temp_dir();
    let log = dir.join(format!("clade-gateway-dup-{}.log", std::process::id()));
    let log2 = dir.join(format!("clade-gateway-dup-{}-2.log", std::process::id()));
    let cfg = || Config {
        routes: vec![Route { card: card("a", 1, Auth::Bearer, &[("m", 200_000)]), auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
        token: "t".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    };
    let _p1 = gateway::start(cfg()).unwrap();
    let p2 = gateway::start(cfg()).unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let r = http.get(format!("http://127.0.0.1:{p2}/v1/models")).bearer_auth("wrong").send().unwrap();
    assert_eq!(r.status(), 401);
    assert!(std::fs::read_to_string(&log2).unwrap().contains("401"));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "");
    // 日志打开期间也能删
    std::fs::remove_file(&log).unwrap();
    std::fs::remove_file(&log2).unwrap();
}

#[test]
fn id_collision() {
    // 卡 a 的 b--x 和卡 a--b 的 x 发布出来是同一个 ID
    let r = gateway::start(Config {
        routes: vec![
            Route { card: card("a", 1, Auth::Bearer, &[("b--x", 200_000)]), auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic },
            Route { card: card("a--b", 1, Auth::Bearer, &[("x", 200_000)]), auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic },
        ],
        token: "t".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    });
    assert!(r.is_err());
}

#[test]
fn codex_fast_is_opt_in_and_scoped_to_the_oauth_card() {
    let mut card: Card = serde_json::from_value(json!({
        "id": "chatgpt", "kind": "openai_oauth", "modelList": [{"id":"gpt-6-luna", "context":1000000}]
    })).unwrap();
    assert!(!card.codex_fast("gpt-6-luna"));
    assert!(serde_json::to_value(&card).unwrap().get("codexFastModels").is_none());
    card.codex_fast_models.insert("gpt-6-luna".into());
    let saved = serde_json::to_value(&card).unwrap();
    assert_eq!(saved["codexFastModels"], json!(["gpt-6-luna"]));
    let mut restored: Card = serde_json::from_value(saved).unwrap();
    assert_eq!(gateway::model_description(&restored, &restored.model_list[0]), "chatgpt · 1M · Fast");
    restored.kind = CardKind::Api;
    assert_eq!(gateway::model_description(&restored, &restored.model_list[0]), "chatgpt · 1M");
}

#[test]
fn openai_oauth_card_forwards_codex_responses() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-oauth-{}.log", std::process::id()));
    let ocard = Card {
        id: "chatgpt".into(),
        name: "ChatGPT Pro".into(),
        kind: CardKind::OpenAiOAuth,
        protocol: ApiFormat::OpenAiResponses,
        base_url: format!("http://127.0.0.1:{up}/openai-resp/v1/responses"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "gpt-5.4".into(), ..Default::default() },
            CardModel { id: "gpt-6-luna".into(), context: 1_000_000, ..Default::default() },
        ],
        codex_fast_models: ["gpt-6-luna".to_string()].into(),
        strip_system_prompt: None,
        ..Default::default()
    };
    let creds = OpenAiOAuthCreds {
        access_token: "oa-access-secret".into(),
        refresh_token: "oa-refresh-secret".into(),
        chatgpt_account_id: "acct_xyz".into(),
        email: "dev@example.com".into(),
        plan_type: "plus".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: ocard,
            auth: RouteAuth::OpenAiOAuth(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::OpenAiResponses,
        }],
        token: "tok-oauth".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 流式请求：验证 Codex OAuth 专用头与请求体约束（store=false, stream=true, 去掉 max_output_tokens/temperature）
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-oauth")
        .header("x-claude-code-session-id", "claude-a")
        .header("x-codex-routing-hint", "model=other;tier=priority")
        .json(&json!({
            "model": "cl-claude-chatgpt--gpt-5.4",
            "output_config": {"effort": "high"},
            "service_tier": "priority",
            "max_tokens": 128,
            "temperature": 0.5,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("event: message_start"), "{sse}");
    assert!(sse.contains("\"thinking\":\"推理摘要\""), "{sse}");
    assert_eq!(seen.lock().unwrap().last().unwrap().2["reasoning"], json!({"effort":"high","summary":"auto"}));
    assert!(sse.contains("event: message_stop"), "{sse}");

    // 2. 非流式请求：上游仍收到 stream=true，网关把 SSE 聚合为 Anthropic JSON 返回
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-oauth")
        .header("x-claude-code-session-id", "claude-a")
        .json(&json!({
            "model": "cl-claude-chatgpt--gpt-5.4",
            "max_tokens": 64,
            "stream": false,
            "messages": [{"role": "user", "content": "hi non-stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");

    for stream in [true, false] {
        let request = http.post(format!("{base}/v1/messages"))
            .bearer_auth("tok-oauth")
            .header("x-codex-routing-hint", "model=other");
        let request = if stream {
            request.header("x-claude-code-session-id", "claude-b")
                .header("x-claude-code-agent-id", "worker")
                .header("session-id", "explicit-session")
                .header("thread-id", "explicit-thread")
        } else {
            request
        };
        let r = request
            .json(&json!({
                "model": "cl-claude-chatgpt--gpt-6-luna[1m]",
                "stream": stream, "max_tokens": 64,
                "messages": [{"role": "user", "content": "hi fast"}]
            }))
            .send().unwrap();
        assert_eq!(r.status(), 200);
        assert!(!r.bytes().unwrap().is_empty());
    }
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 4);
    for (i, (path, headers, req_body)) in calls.iter().enumerate() {
        assert_eq!(path, "/openai-resp/v1/responses");
        assert_eq!(headers.get("authorization").unwrap(), "Bearer oa-access-secret");
        assert!(!headers.contains_key("x-claude-code-session-id"));
        assert!(req_body.get("prompt_cache_key").is_none());
        if i == 2 {
            assert_eq!(headers["session-id"], "explicit-session");
            assert_eq!(headers["thread-id"], "explicit-thread");
        } else if i == 3 {
            assert!(!headers.contains_key("session-id"));
            assert!(!headers.contains_key("thread-id"));
        }
        if i < 2 {
            assert_eq!(headers["session-id"], "claude-a");
            assert_eq!(headers["thread-id"], "claude-a");
            assert!(req_body.get("service_tier").is_none());
            assert!(!headers.contains_key("x-codex-routing-hint"));
        } else {
            assert_eq!(req_body["model"], "gpt-6-luna");
            assert_eq!(req_body["service_tier"], "priority");
            assert_eq!(headers["x-codex-routing-hint"], "model=gpt-6-luna;tier=priority");
        }
        assert_eq!(headers.get("chatgpt-account-id").unwrap(), "acct_xyz");
        assert_eq!(headers.get("originator").unwrap(), "codex_cli_rs");
        assert_eq!(headers["version"], CLIENT_VERSION);
        let ua = headers["user-agent"].to_str().unwrap();
        assert!(ua.starts_with(&format!("codex_cli_rs/{CLIENT_VERSION} ")), "{ua}");
        assert_eq!(req_body["store"], false);
        assert_eq!(req_body["stream"], true);
        assert!(req_body.get("max_output_tokens").is_none());
        assert!(req_body.get("temperature").is_none());
        assert!(req_body.get("instructions").is_some());
        assert!(req_body.get("tools").is_some());
        assert_eq!(req_body["parallel_tool_calls"], true);
        assert!(req_body["include"].as_array().unwrap().iter().any(|v| v == "reasoning.encrypted_content"));
    }

    drop(calls);

    // 同一子 Agent 跨轮次复用线程，嵌套 Agent 用自己的 ID，跨会话隔离同名 Agent。
    let agent_thread = |session: &str, agent: &str, parent: Option<&str>, stream: bool| {
        let mut request = http.post(format!("{base}/v1/messages"))
            .bearer_auth("tok-oauth")
            .header("x-claude-code-session-id", session)
            .header("x-claude-code-agent-id", agent);
        if let Some(parent) = parent {
            request = request.header("x-claude-code-parent-agent-id", parent);
        }
        let r = request.json(&json!({
            "model": "cl-claude-chatgpt--gpt-5.4", "stream": stream, "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}]
        })).send().unwrap();
        assert_eq!(r.status(), 200);
        assert!(!r.bytes().unwrap().is_empty());
        let calls = seen.lock().unwrap();
        let (_, headers, _) = calls.last().unwrap();
        assert_eq!(headers["session-id"], session);
        assert!(!headers.keys().any(|k| k.as_str().starts_with("x-claude-")));
        let thread = uuid::Uuid::parse_str(headers["thread-id"].to_str().unwrap()).unwrap();
        assert_eq!(thread.get_version_num(), 5);
        thread
    };
    let worker = agent_thread("claude-a", "worker", None, true);
    assert_eq!(worker, agent_thread("claude-a", "worker", None, false));
    assert_ne!(worker, agent_thread("claude-a", "sibling", None, true));
    assert_ne!(worker, agent_thread("claude-a", "child", Some("worker"), false));
    assert_ne!(worker, agent_thread("claude-b", "worker", None, false));

    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=openai_oauth"), "{text}");
    assert!(text.contains("requested_tier=priority"), "{text}");
    assert!(!text.contains("oa-access-secret") && !text.contains("tok-oauth"), "日志里不能有 token：{text}");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn antigravity_card_forwards_code_assist() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-agy-{}.log", std::process::id()));
    let acard = Card {
        id: "agy-login".into(),
        name: "Antigravity".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "gemini-2.5-pro".into(), context: 1_000_000, rate_limit: None },
            CardModel { id: "gemini-4-neon-high".into(), context: 1_000_000, rate_limit: None },
        ],
        strip_system_prompt: None,
        ..Default::default()
    };
    let creds = AntigravityCreds {
        access_token: "agy-access-secret".into(),
        refresh_token: "agy-refresh-secret".into(),
        email: "dev@gmail.com".into(),
        project_id: "proj-abc".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: acard,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-agy".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 流式请求
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-agy")
        .json(&json!({
            "model": "cl-claude-agy-login--gemini-2.5-pro[1m]",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("来自CodeAssist"), "{sse}");
    assert!(sse.contains("event: message_stop"), "{sse}");

    // 2. 非流式请求（上游统一走 streamGenerateContent，由网关聚合 SSE 返回 Anthropic JSON）
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-agy")
        .json(&json!({
            "model": "cl-claude-agy-login--gemini-2.5-pro",
            "max_tokens": 64,
            "stream": false,
            "messages": [{"role": "user", "content": "hi non-stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().unwrap();
    assert_eq!(body["content"][0]["text"], "来自CodeAssist");

    // 3. Gemini 4 现代模型应下发 262144 与 thinkingLevel
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-agy")
        .json(&json!({
            "model": "cl-claude-agy-login--gemini-4-neon-high[1m]",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "hi g4"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().unwrap();

    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, "/codeassist/v1internal:streamGenerateContent");
    assert_eq!(calls[1].0, "/codeassist/v1internal:streamGenerateContent");
    assert_eq!(calls[2].0, "/codeassist/v1internal:streamGenerateContent");
    for (idx, (_, headers, req_body)) in calls.iter().enumerate() {
        assert_eq!(headers.get("authorization").unwrap(), "Bearer agy-access-secret");
        let ua = headers.get("user-agent").unwrap().to_str().unwrap();
        assert!(ua.starts_with("antigravity/cli/"), "{ua}");
        assert!(ua.contains("(aidev_client; os_type=windows; arch=amd64; cl="), "{ua}");
        assert!(headers.get("x-aicode-trajectory-id").is_none());
        assert!(headers.get("x-aicode-request-id").is_none());
        assert_ne!(
            headers.get("accept").and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(req_body["project"], "aicode-consumers");
        assert_eq!(req_body["userAgent"], "antigravity");
        assert_eq!(req_body["requestType"], "agent");
        let rid = req_body["requestId"].as_str().unwrap();
        assert!(rid.starts_with("agent/"), "{rid}");
        assert_eq!(rid.matches('/').count(), 4, "{rid}");
        assert!(req_body["request"]["sessionId"].as_str().unwrap().starts_with('-'));
        assert!(req_body["request"]["contents"].is_array());
        assert!(req_body["request"].get("toolConfig").is_none());
        if idx < 2 {
            // gemini-2.5-pro：不发 thinkingLevel，maxOutputTokens 沿用请求值（上限 65536）
            assert_eq!(req_body["model"], "gemini-2.5-pro");
            let expected_max = if idx == 0 { 128 } else { 64 };
            assert_eq!(req_body["request"]["generationConfig"]["maxOutputTokens"], expected_max);
            assert_eq!(req_body["request"]["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
            assert!(req_body["request"]["generationConfig"]["thinkingConfig"].get("thinkingLevel").is_none());
        } else {
            // gemini-4-neon-high：支持 262144 与 thinkingLevel
            assert_eq!(req_body["model"], "gemini-4-neon-high");
            assert_eq!(req_body["request"]["generationConfig"]["maxOutputTokens"], 262144);
            assert_eq!(req_body["request"]["generationConfig"]["thinkingConfig"]["includeThoughts"], true);
            assert_eq!(req_body["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
        }
        assert!(req_body["request"]["labels"]["cascade_id"].is_string());
        assert!(req_body["request"]["labels"]["trajectory_id"].is_string());
        assert_eq!(req_body["request"]["labels"]["trajectory_source"], "CORTEX_TRAJECTORY_SOURCE_CLI");
        let sys = req_body["request"]["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
        assert!(sys.contains("You are Antigravity"), "{sys}");
        assert!(sys.contains("<tool_scope>"), "{sys}");
        assert!(sys.contains("<user_information>"), "{sys}");
        let contents = req_body["request"]["contents"].as_array().unwrap();
        assert!(
            contents[0]["parts"][0]["text"].as_str().unwrap().starts_with("<USER_REQUEST>"),
            "{:?}",
            contents[0]
        );
    }

    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("proto=antigravity"), "{text}");
    assert!(!text.contains("agy-access-secret") && !text.contains("tok-agy"), "日志里不能有 token：{text}");
    let _ = std::fs::remove_file(&log);
}

#[test]
fn antigravity_maps_tools_and_history() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let acard = Card {
        id: "agy-tool".into(),
        name: "Antigravity".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "agy-tool".into(), context: 1_000_000, rate_limit: None }],
        strip_system_prompt: None,
        ..Default::default()
    };
    let creds = AntigravityCreds {
        access_token: "agy-access-secret".into(),
        refresh_token: String::new(),
        email: "dev@gmail.com".into(),
        project_id: "proj-abc".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: acard,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-agy".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-agy")
        .json(&json!({
            "model": "cl-claude-agy-tool--agy-tool",
            "max_tokens": 128,
            "stream": true,
            "tools": [{
                "name": "Read",
                "description": "Read a file",
                "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}}}
            }],
            "messages": [
                {"role": "user", "content": "read a.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "a.rs", "offset": 10, "limit": 5}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "line 11"}]},
                {"role": "user", "content": "continue"}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("\"type\":\"tool_use\""), "{sse}");
    assert!(sse.contains("\"name\":\"Read\""), "{sse}");
    assert!(sse.contains("\"input_json_delta\""), "{sse}");
    assert!(sse.contains("file_path"), "{sse}");
    assert!(sse.contains("a.rs"), "{sse}");

    let calls = seen.lock().unwrap();
    let body = &calls[0].2;
    let decls = body["request"]["tools"][0]["functionDeclarations"].as_array().unwrap();
    assert!(decls.iter().any(|d| d["name"] == "read_file"), "{decls:?}");
    assert!(decls.iter().all(|d| d["name"] != "Read"), "{decls:?}");
    let mut saw_fc = false;
    let mut saw_fr = false;
    for c in body["request"]["contents"].as_array().unwrap() {
        for p in c["parts"].as_array().unwrap() {
            if let Some(fc) = p.get("functionCall") {
                assert_eq!(fc["name"], "read_file");
                assert_eq!(fc["args"]["Path"], "a.rs");
                assert_eq!(fc["args"]["StartLine"], 10);
                assert_eq!(fc["args"]["EndLine"], 14);
                saw_fc = true;
            }
            if let Some(fr) = p.get("functionResponse") {
                assert_eq!(fr["name"], "read_file");
                saw_fr = true;
            }
        }
    }
    assert!(saw_fc && saw_fr);
}

#[test]
fn antigravity_slow_stream_opens_early_thinking() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let acard = Card {
        id: "agy-slow".into(),
        name: "Antigravity".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "slow-think".into(), context: 1_000_000, rate_limit: None },
            CardModel { id: "slow-err".into(), context: 1_000_000, rate_limit: None },
        ],
        strip_system_prompt: None,
        ..Default::default()
    };
    let creds = AntigravityCreds {
        access_token: "agy-access-secret".into(),
        refresh_token: "agy-refresh-secret".into(),
        email: "dev@gmail.com".into(),
        project_id: "proj-abc".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: acard,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-slow".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 上游延迟 > 2s：客户端应在 ~2s 收到 200 SSE + thinking block，后续无缝接上 thought 与 text
    let t0 = std::time::Instant::now();
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-slow")
        .json(&json!({
            "model": "cl-claude-agy-slow--slow-think[1m]",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    let headers_ms = t0.elapsed().as_millis();
    assert_eq!(r.status(), 200);
    assert!(headers_ms < 2350, "应在抢先阈值附近返回响应头，实际耗时 {headers_ms}ms");
    let sse = r.text().unwrap();
    assert_eq!(sse.matches("event: message_start").count(), 1, "不能重复发 message_start：{sse}");
    assert_eq!(sse.matches("\"type\":\"thinking\"").count(), 1, "只应开一个 thinking 块：{sse}");
    assert!(sse.contains("\"type\":\"thinking_delta\""), "{sse}");
    assert!(sse.contains("深入思考"), "{sse}");
    assert!(sse.contains("慢思考完成"), "{sse}");
    assert!(sse.contains("event: message_stop"), "{sse}");

    // 2. 抢先开启 SSE 后上游报错：通过 SSE error 事件透出错误信息
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-slow")
        .json(&json!({
            "model": "cl-claude-agy-slow--slow-err[1m]",
            "max_tokens": 128,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("event: error"), "{sse}");
    assert!(sse.contains("rate_limit_error"), "{sse}");
    assert!(sse.contains("slow rate limit"), "{sse}");
}

#[test]
fn strip_system_prompt_keeps_only_scratchpad() {
    let scratchpad = "Scratchpad directory: C:\\Temp\\claude\\abc\\sess\\scratchpad\n\
        Always use this directory for temporary files (intermediate results, scripts, outputs that don't belong in the project) \
        instead of /tmp or other system temp directories. It is session-specific and isolated from the project. \
        Only use /tmp if the user explicitly asks.";

    // 1. 数组格式（Claude Code 主提示词块 + scratchpad 块）
    let mut v = json!({
        "model": "x",
        "system": [
            { "type": "text", "text": "You are Claude Code, Anthropic's official CLI." },
            { "type": "text", "text": scratchpad }
        ]
    });
    gateway::strip_system_prompt_keep_scratchpad(&mut v);
    assert_eq!(v["system"], scratchpad);

    // 2. 字符串格式（主提示词与 scratchpad 拼在同一个字符串里）
    let mut v2 = json!({
        "model": "x",
        "system": format!("You are Claude Code.\n\n{scratchpad}\n\nExtra trailing stuff")
    });
    gateway::strip_system_prompt_keep_scratchpad(&mut v2);
    assert_eq!(v2["system"], scratchpad);

    // 3. 不含 scratchpad 时完全移除 system
    let mut v3 = json!({
        "model": "x",
        "system": [{ "type": "text", "text": "You are Claude Code." }]
    });
    gateway::strip_system_prompt_keep_scratchpad(&mut v3);
    assert!(v3.get("system").is_none());
}

#[test]
fn classifier_prompt_rewrite_unit_and_e2e() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };

    // 1. 单元测试：识别分类器请求、保留计费头和 cache_control、丢弃 14 万字符默认模板和附加块
    let mut cls_req = json!({
        "model": "m",
        "max_tokens": 64,
        "stop_sequences": ["</block>"],
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.330;" },
            {
                "type": "text",
                "text": "You are a security monitor for autonomous AI coding agents.\n<cc_automode_permissions>\n...huge...\n</cc_automode_permissions>",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            },
            { "type": "text", "text": "\n\n## Session Context\n- extra" }
        ],
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "<transcript>\nuser: ls\n</transcript>\n" }] }
        ]
    });
    assert!(gateway::is_auto_mode_classifier_request(&cls_req));
    assert!(gateway::rewrite_classifier_system_prompt(&mut cls_req, "SHORT CLASSIFIER PROMPT"));
    assert_eq!(
        cls_req["system"],
        json!([
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.330;" },
            {
                "type": "text",
                "text": "SHORT CLASSIFIER PROMPT",
                "cache_control": { "type": "ephemeral", "ttl": "1h" }
            }
        ])
    );

    // 2. 普通主对话（带 tools，或无分类器标记）不误伤
    let mut normal_with_tools = json!({
        "model": "m",
        "tools": [{ "name": "Bash", "input_schema": { "type": "object" } }],
        "system": [{ "type": "text", "text": "You are a security monitor for autonomous AI coding agents. <cc_automode_permissions>" }],
        "messages": [{ "role": "user", "content": "<transcript>hi</transcript>" }]
    });
    assert!(!gateway::is_auto_mode_classifier_request(&normal_with_tools));
    assert!(!gateway::rewrite_classifier_system_prompt(&mut normal_with_tools, "SHORT"));

    let mut normal_chat = json!({
        "model": "m",
        "system": [{ "type": "text", "text": "You are Claude Code." }],
        "messages": [{ "role": "user", "content": "hello" }]
    });
    assert!(!gateway::rewrite_classifier_system_prompt(&mut normal_chat, "SHORT"));

    // 3. 端到端：即使卡开启了 strip_system_prompt（如 Antigravity 默认行为），分类器自定义提示词仍应保留并送达上游
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let mut c = card("a", up, Auth::Bearer, &[("m1", 200_000)]);
    c.strip_system_prompt = Some(true);
    let port = gateway::start(Config {
        routes: vec![Route { card: c, auth: RouteAuth::ApiKey("key-a".into()), protocol: ApiFormat::Anthropic }],
        token: "tok-cls".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: Some("CUSTOM MINI CLASSIFIER".into()),
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{port}");

    // 分类器请求 -> 替换为自定义提示词，不被 strip_system_prompt 剥掉
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-cls")
        .json(&json!({
            "model": "cl-claude-a--m1",
            "system": [
                { "type": "text", "text": "You are a security monitor for autonomous AI coding agents.\n<cc_automode_permissions>rules</cc_automode_permissions>" }
            ],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "<transcript>\nrun cargo test\n</transcript>" }] }]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let s = seen.lock().unwrap();
        let (_, _, body) = s.last().unwrap();
        assert_eq!(body["system"], json!([{ "type": "text", "text": "CUSTOM MINI CLASSIFIER" }]));
    }

    // 普通对话 -> 仍按卡的 strip_system_prompt 剥离
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-cls")
        .json(&json!({
            "model": "cl-claude-a--m1",
            "system": [{ "type": "text", "text": "You are Claude Code." }],
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let s = seen.lock().unwrap();
        let (_, _, body) = s.last().unwrap();
        assert!(body.get("system").is_none());
    }
}

#[test]
fn system_prompt_and_reminder_policies() {
    use clade_lib::core::PromptPolicy;

    let scratchpad = "Scratchpad directory: C:\\Temp\\claude\\abc\\sess\\scratchpad\n\
        Always use this directory for temporary files (intermediate results, scripts, outputs that don't belong in the project) \
        instead of /tmp or other system temp directories. It is session-specific and isolated from the project. \
        Only use /tmp if the user explicitly asks.";
    let full_sys = format!(
        "You are Claude Code.\n\n# Harness\n- rule\n\n# Memory\n\nYou have a persistent file-based memory at `C:\\mem`.\nSave facts here.\n\n# Environment\n- Claude 5\n\n{scratchpad}"
    );

    // 1. Strip + preserve_memory=true => 保留 # Memory 与 scratchpad
    let mut v1 = json!({ "model": "m", "system": [{ "type": "text", "text": full_sys }] });
    gateway::apply_system_prompt_policy(&mut v1, &PromptPolicy::Strip, true);
    let s1 = v1["system"].as_str().unwrap();
    assert!(s1.starts_with("# Memory\n\nYou have a persistent file-based memory"));
    assert!(!s1.contains("# Environment"));
    assert!(!s1.contains("You are Claude Code."));
    assert!(s1.ends_with(scratchpad));

    // 2. Custom + preserve_memory=true => 自定义文本 + # Memory + scratchpad
    let mut v2 = json!({ "model": "m", "system": [{ "type": "text", "text": full_sys }] });
    gateway::apply_system_prompt_policy(&mut v2, &PromptPolicy::Custom { text: "Be concise.".into() }, true);
    let s2 = v2["system"].as_str().unwrap();
    assert!(s2.starts_with("Be concise.\n\n# Memory\n"));
    assert!(s2.ends_with(scratchpad));

    // 3. Custom + preserve_memory=false => 自定义文本 + scratchpad（不含 # Memory）
    let mut v3 = json!({ "model": "m", "system": [{ "type": "text", "text": full_sys }] });
    gateway::apply_system_prompt_policy(&mut v3, &PromptPolicy::Custom { text: "Only custom.".into() }, false);
    assert_eq!(v3["system"], format!("Only custom.\n\n{scratchpad}"));

    // 4. system-reminder 策略：Strip 移除 <system-reminder> 块和 role=system 消息，保留用户原文
    let sample_msgs = || {
        json!({
            "model": "m",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "<system-reminder>\nAttribution...\n</system-reminder>" },
                        { "type": "text", "text": "prefix <system-reminder>inline</system-reminder> real question" }
                    ]
                },
                {
                    "role": "system",
                    "content": [{ "type": "text", "text": "# Environment\nDeferred tools..." }]
                },
                {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "answer" }]
                }
            ]
        })
    };

    let mut m_strip = sample_msgs();
    gateway::apply_system_reminder_policy(&mut m_strip, &PromptPolicy::Strip);
    assert_eq!(
        m_strip["messages"],
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "prefix  real question" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "answer" }] }
        ])
    );

    // 5. system-reminder 策略：Custom 剥离原有块后在首条 user 消息前注入自定义 <system-reminder>
    let mut m_custom = sample_msgs();
    gateway::apply_system_reminder_policy(&mut m_custom, &PromptPolicy::Custom { text: "Always reply in Chinese.".into() });
    assert_eq!(
        m_custom["messages"],
        json!([
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "<system-reminder>\nAlways reply in Chinese.\n</system-reminder>" },
                    { "type": "text", "text": "prefix  real question" }
                ]
            },
            { "role": "assistant", "content": [{ "type": "text", "text": "answer" }] }
        ])
    );

    // 6. 端到端：验证自定义 system 与自定义 system-reminder 经网关转发到上游，且分类器请求不受主对话策略影响
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let mut c = card("p", up, Auth::Bearer, &[("m1", 200_000)]);
    c.system_prompt_policy = Some(PromptPolicy::Custom { text: "MY SYS".into() });
    c.preserve_memory_prompt = Some(true);
    c.system_reminder_policy = Some(PromptPolicy::Strip);
    let port = gateway::start(Config {
        routes: vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
        token: "tok-pol".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{port}");

    // 主对话：应用 system 与 reminder 策略
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-pol")
        .json(&json!({
            "model": "cl-claude-p--m1",
            "system": [{ "type": "text", "text": "You are Claude Code.\n\n# Memory\nmem body\n\n# Environment\nenv" }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "<system-reminder>git</system-reminder>" }, { "type": "text", "text": "hello" }] },
                { "role": "system", "content": [{ "type": "text", "text": "# Environment\ntools" }] }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let s = seen.lock().unwrap();
        let (_, _, body) = s.last().unwrap();
        assert_eq!(body["system"], "MY SYS\n\n# Memory\nmem body");
        assert_eq!(body["messages"], json!([{ "role": "user", "content": [{ "type": "text", "text": "hello" }] }]));
    }

    // 分类器请求（未配置自定义 classifier_prompt）：不被主对话的 MY SYS 覆盖
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-pol")
        .json(&json!({
            "model": "cl-claude-p--m1",
            "system": [{ "type": "text", "text": "You are a security monitor for autonomous AI coding agents.\n<cc_automode_permissions>rules</cc_automode_permissions>" }],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "<transcript>\nrun ls\n</transcript>" }] }]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let s = seen.lock().unwrap();
        let (_, _, body) = s.last().unwrap();
        assert!(body["system"][0]["text"].as_str().unwrap().contains("<cc_automode_permissions>"));
    }
}

#[test]
fn web_search_e2e_antigravity_and_codex_oauth() {
    unsafe { std::env::set_var("NO_PROXY", "127.0.0.1") };
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());

    let agy_card = Card {
        id: "agy-ws".into(),
        name: "AgyWS".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "ws-search".into(), context: 1_000_000, rate_limit: None }],
        ..Default::default()
    };
    let agy_creds = AntigravityCreds {
        access_token: "ya29.ws".into(),
        refresh_token: String::new(),
        email: "u@example.com".into(),
        project_id: "proj-ws".into(),
        plan: "PRO".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: 0,
    };

    let oa_card = Card {
        id: "oa-ws".into(),
        name: "OaWS".into(),
        kind: CardKind::OpenAiOAuth,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/openai-resp/v1/responses"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "ws-resp".into(), context: 200_000, rate_limit: None }],
        ..Default::default()
    };
    let oa_creds = OpenAiOAuthCreds {
        access_token: "at-ws".into(),
        refresh_token: String::new(),
        chatgpt_account_id: "acct-ws".into(),
        email: "u@example.com".into(),
        plan_type: "plus".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: 0,
    };

    let port = gateway::start(Config {
        routes: vec![
            Route {
                card: agy_card,
                auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(agy_creds))),
                protocol: ApiFormat::Anthropic,
            },
            Route {
                card: oa_card,
                auth: RouteAuth::OpenAiOAuth(Arc::new(tokio::sync::Mutex::new(oa_creds))),
                protocol: ApiFormat::Anthropic,
            },
        ],
        token: "tok-ws".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{port}");

    // 1. Antigravity 流式托管 WebSearch：内部走 search_web 循环，同时返回 server_tool_use + web_search_tool_result 与用量
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-ws")
        .json(&json!({
            "model": "cl-claude-agy-ws--ws-search[1m]",
            "max_tokens": 128,
            "stream": true,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "tool", "name": "web_search"},
            "messages": [{"role": "user", "content": "latest rust"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("\"type\":\"server_tool_use\""), "{sse}");
    assert!(sse.contains("\"type\":\"web_search_tool_result\""), "{sse}");
    assert!(sse.contains("https://example.com/rust"), "{sse}");
    assert!(sse.contains("\"web_search_requests\":1"), "{sse}");
    assert!(sse.contains("\"output_tokens\":14"), "应跨轮累加 output_tokens (6+8=14)：{sse}");
    assert!(sse.contains("最新 Rust 为 1.100.0"), "{sse}");
    assert!(!sse.contains("\"type\":\"tool_use\""), "{sse}");

    // 2. OpenAI Codex OAuth 流式 WebSearch：发 web_search + external_web_access + include，收回结果块
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-ws")
        .json(&json!({
            "model": "cl-claude-oa-ws--ws-resp",
            "max_tokens": 128,
            "stream": true,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "tool_choice": {"type": "tool", "name": "web_search"},
            "messages": [{"role": "user", "content": "latest rust"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("\"type\":\"server_tool_use\""), "{sse}");
    assert!(sse.contains("\"type\":\"web_search_tool_result\""), "{sse}");
    assert!(sse.contains("https://rust-lang.org/"), "{sse}");
    assert!(sse.contains("Rust 1.100.0"), "{sse}");

    let calls = seen.lock().unwrap();
    // Antigravity：第一轮 stream、搜索 generateContent、第二轮 stream；OpenAI：1 次
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, "/codeassist/v1internal:streamGenerateContent");
    let agy_tools = &calls[0].2["request"]["tools"];
    assert_eq!(agy_tools[0]["functionDeclarations"][0]["name"], "search_web");
    assert!(agy_tools[0].get("googleSearch").is_none());

    assert_eq!(calls[1].0, "/codeassist/v1internal:generateContent");
    assert_eq!(calls[1].2["requestType"], "web_search");
    assert_eq!(calls[1].2["model"], "gemini-3.5-flash-lite");
    assert_eq!(
        calls[1].2["request"]["tools"][0]["googleSearch"]["enhancedContent"]["imageSearch"]["maxResultCount"],
        5
    );

    assert_eq!(calls[2].0, "/codeassist/v1internal:streamGenerateContent");
    let contents = calls[2].2["request"]["contents"].as_array().unwrap();
    assert!(contents.iter().any(|c| {
        c.pointer("/parts")
            .and_then(Value::as_array)
            .is_some_and(|ps| ps.iter().any(|p| p.get("functionResponse").is_some()))
    }));

    assert_eq!(calls[3].2["tools"][0]["type"], "web_search");
    assert_eq!(calls[3].2["tools"][0]["external_web_access"], true);
    assert_eq!(calls[3].2["tool_choice"], "required");
}

#[test]
fn antigravity_parallel_search_web_merges_turn_and_sets_part_signature() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let agy_card = Card {
        id: "agy-wsp".into(),
        name: "Antigravity Parallel WS".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gemini-4-ws-parallel".into(), context: 1_000_000, rate_limit: None }],
        ..Default::default()
    };
    let agy_creds = AntigravityCreds {
        access_token: "at-wsp".into(),
        refresh_token: String::new(),
        email: "u@gmail.com".into(),
        project_id: "proj-wsp".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: 0,
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: agy_card,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(agy_creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-wsp".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsp")
        .json(&json!({
            "model": "cl-claude-agy-wsp--gemini-4-ws-parallel",
            "max_tokens": 128,
            "stream": true,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "messages": [{"role": "user", "content": "check rust and clippy"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("最新 Rust 为 1.100.0"), "{sse}");

    let calls = seen.lock().unwrap();
    // 第 1 轮 stream + 2 次并行 search generateContent + 第 2 轮 stream
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].0, "/codeassist/v1internal:streamGenerateContent");
    assert_eq!(calls[1].0, "/codeassist/v1internal:generateContent");
    assert_eq!(calls[2].0, "/codeassist/v1internal:generateContent");
    assert_eq!(calls[3].0, "/codeassist/v1internal:streamGenerateContent");

    // 续接轮次应推进 requestId 和 labels.last_step_index
    assert_ne!(calls[0].2["requestId"], calls[3].2["requestId"]);
    assert_eq!(calls[0].2["request"]["labels"]["last_step_index"], "0");
    assert_eq!(calls[3].2["request"]["labels"]["last_step_index"], "1");

    // 并行 2 个 search_web 合并进单个 model turn 和单个 user turn，
    // thoughtSignature 挂在首个 Part（与 functionCall 同级），不放在 functionCall 内部
    let contents = calls[3].2["request"]["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 3, "{contents:?}");
    let model_parts = contents[1]["parts"].as_array().unwrap();
    let user_parts = contents[2]["parts"].as_array().unwrap();
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(model_parts.len(), 2);
    assert_eq!(user_parts.len(), 2);
    assert_eq!(model_parts[0]["thoughtSignature"], "skip_thought_signature_validator");
    assert!(model_parts[0]["functionCall"].get("thoughtSignature").is_none());
    assert!(model_parts[1].get("thoughtSignature").is_none());
    assert_eq!(model_parts[0]["functionCall"]["id"], user_parts[0]["functionResponse"]["id"]);
    assert_eq!(model_parts[1]["functionCall"]["id"], user_parts[1]["functionResponse"]["id"]);
}

#[test]
fn antigravity_search_web_mixed_round_and_non_stream() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let agy_card = Card {
        id: "agy-wsx".into(),
        name: "Antigravity WS Extra".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "ws-mixed".into(), context: 200_000, rate_limit: None },
            CardModel { id: "ws-search".into(), context: 200_000, rate_limit: None },
        ],
        ..Default::default()
    };
    let agy_creds = AntigravityCreds {
        access_token: "at-wsx".into(),
        refresh_token: String::new(),
        email: "u@gmail.com".into(),
        project_id: "proj-wsx".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: 0,
    };
    let log = std::env::temp_dir().join(format!("clade-gateway-test-wsx-{}.log", std::process::id()));
    let port = gateway::start(Config {
        routes: vec![Route {
            card: agy_card,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(agy_creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-wsx".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let tools = json!([
        {"name": "Read", "input_schema": {"type": "object"}},
        {"name": "WebSearch", "input_schema": {"type": "object"}}
    ]);

    // 1. 同一轮 search_web + read_file：不在网关内部搜索，两个调用都交给客户端
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsx")
        .json(&json!({
            "model": "cl-claude-agy-wsx--ws-mixed",
            "max_tokens": 128,
            "stream": true,
            "tools": tools,
            "messages": [{"role": "user", "content": "search and read"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("\"name\":\"WebSearch\""), "{sse}");
    assert!(sse.contains("\"name\":\"Read\""), "{sse}");
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1, "混合轮次不应触发内部搜索");
    }

    // 2. 主对话（普通客户端 WebSearch 工具，不含托管 web_search_*）：流式与非流式均不截胡，映射为 WebSearch 交给客户端
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsx")
        .json(&json!({
            "model": "cl-claude-agy-wsx--ws-search",
            "max_tokens": 128,
            "stream": true,
            "tools": tools,
            "messages": [{"role": "user", "content": "latest rust stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let main_sse = r.text().unwrap();
    assert!(main_sse.contains("\"type\":\"tool_use\""), "{main_sse}");
    assert!(main_sse.contains("\"name\":\"WebSearch\""), "{main_sse}");
    assert!(main_sse.contains("\"stop_reason\":\"tool_use\""), "{main_sse}");

    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsx")
        .json(&json!({
            "model": "cl-claude-agy-wsx--ws-search",
            "max_tokens": 128,
            "stream": false,
            "tools": tools,
            "messages": [{"role": "user", "content": "latest rust"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().unwrap();
    let content = body["content"].as_array().unwrap();
    assert!(content.iter().any(|b| b["type"] == "tool_use" && b["name"] == "WebSearch" && b["input"]["query"] == "rust latest"), "{body}");
    assert_eq!(body["stop_reason"], "tool_use", "{body}");
    {
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 3, "主对话普通 WebSearch 不应触发内部 generateContent 搜索：{calls:?}");
        assert!(calls.iter().all(|c| c.0 == "/codeassist/v1internal:streamGenerateContent"));
    }

    // 2b. stream:false 且请求托管 web_search_20250305 时，走内部搜索循环并返回 server_tool_use + web_search_tool_result 与用量
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsx")
        .json(&json!({
            "model": "cl-claude-agy-wsx--ws-search",
            "max_tokens": 128,
            "stream": false,
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "messages": [{"role": "user", "content": "latest rust hosted"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let hosted_body: Value = r.json().unwrap();
    let hosted_content = hosted_body["content"].as_array().unwrap();
    assert!(hosted_content.iter().all(|b| b["type"] != "tool_use"), "{hosted_body}");
    assert!(hosted_content.iter().any(|b| b["type"] == "server_tool_use" && b["name"] == "web_search"), "{hosted_body}");
    assert!(hosted_content.iter().any(|b| b["type"] == "web_search_tool_result"), "{hosted_body}");
    assert!(hosted_content.iter().any(|b| b["text"] == "最新 Rust 为 1.100.0"), "{hosted_body}");
    assert_eq!(hosted_body["stop_reason"], "end_turn", "{hosted_body}");
    assert_eq!(hosted_body["usage"]["server_tool_use"]["web_search_requests"], 1, "{hosted_body}");
    assert_eq!(hosted_body["usage"]["output_tokens"], 14, "非流式也应跨轮累加 output_tokens (6+8=14)：{hosted_body}");
    {
        let calls = seen.lock().unwrap();
        let paths: Vec<&str> = calls[3..].iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/codeassist/v1internal:streamGenerateContent",
                "/codeassist/v1internal:generateContent",
                "/codeassist/v1internal:streamGenerateContent",
            ]
        );
        assert_eq!(calls[5].2["request"]["labels"]["last_step_index"], "1");
    }

    // 3. 日志不记搜索 query
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("search_web round=1"), "{text}");
    assert!(!text.contains("rust latest"), "{text}");
}

#[test]
fn antigravity_search_web_multi_round_and_graceful_limit() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let agy_card = Card {
        id: "agy-wsl".into(),
        name: "Antigravity WS Limit".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "ws-4-rounds".into(), context: 200_000, rate_limit: None },
            CardModel { id: "ws-limit-graceful".into(), context: 200_000, rate_limit: None },
            CardModel { id: "ws-limit-stubborn".into(), context: 200_000, rate_limit: None },
        ],
        ..Default::default()
    };
    let agy_creds = AntigravityCreds {
        access_token: "at-wsl".into(),
        refresh_token: String::new(),
        email: "u@gmail.com".into(),
        project_id: "proj-wsl".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: 0,
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: agy_card,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(agy_creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-wsl".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let hosted_tools = json!([{"type": "web_search_20250305", "name": "web_search"}]);

    // 1. 超过旧 3 轮限制（4 轮连续搜索）应正常完成
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsl")
        .json(&json!({
            "model": "cl-claude-agy-wsl--ws-4-rounds",
            "max_tokens": 128,
            "stream": true,
            "tools": hosted_tools,
            "messages": [{"role": "user", "content": "deep research"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("4 轮搜索汇总完成"), "{sse}");
    assert!(!sse.contains("event: error"), "{sse}");
    assert!(sse.contains("\"web_search_requests\":4"), "{sse}");
    {
        let mut calls = seen.lock().unwrap();
        let search_count = calls.iter().filter(|c| c.0 == "/codeassist/v1internal:generateContent").count();
        assert_eq!(search_count, 4);
        calls.clear();
    }

    // 2. 流式达到 10 轮上限时不再发真实搜索，而是回传上限提示让模型收尾作答
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsl")
        .json(&json!({
            "model": "cl-claude-agy-wsl--ws-limit-graceful",
            "max_tokens": 128,
            "stream": true,
            "tools": hosted_tools,
            "messages": [{"role": "user", "content": "endless search"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("达到搜索上限后正常收尾"), "{sse}");
    assert!(!sse.contains("event: error"), "{sse}");
    assert!(sse.contains("\"web_search_requests\":10"), "{sse}");
    {
        let mut calls = seen.lock().unwrap();
        let search_count = calls.iter().filter(|c| c.0 == "/codeassist/v1internal:generateContent").count();
        assert_eq!(search_count, 10, "超过上限后不应再执行真实搜索");
        calls.clear();
    }

    // 3. 非流式达到 10 轮上限同样优雅收尾
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsl")
        .json(&json!({
            "model": "cl-claude-agy-wsl--ws-limit-graceful",
            "max_tokens": 128,
            "stream": false,
            "tools": hosted_tools,
            "messages": [{"role": "user", "content": "endless search non-stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().unwrap();
    let content = body["content"].as_array().unwrap();
    assert!(content.iter().any(|b| b["text"] == "达到搜索上限后正常收尾"), "{body}");
    assert_eq!(body["stop_reason"], "end_turn", "{body}");
    assert_eq!(body["usage"]["server_tool_use"]["web_search_requests"], 10, "{body}");
    {
        let mut calls = seen.lock().unwrap();
        let search_count = calls.iter().filter(|c| c.0 == "/codeassist/v1internal:generateContent").count();
        assert_eq!(search_count, 10);
        calls.clear();
    }

    // 4. 模型无视上限提示继续调用 search_web 时兜底熔断报错（流式 & 非流式）
    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsl")
        .json(&json!({
            "model": "cl-claude-agy-wsl--ws-limit-stubborn",
            "max_tokens": 128,
            "stream": true,
            "tools": hosted_tools,
            "messages": [{"role": "user", "content": "stubborn stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("event: error"), "{sse}");
    assert!(sse.contains("search_web 循环超过 10 轮"), "{sse}");
    {
        let mut calls = seen.lock().unwrap();
        let search_count = calls.iter().filter(|c| c.0 == "/codeassist/v1internal:generateContent").count();
        assert_eq!(search_count, 10);
        calls.clear();
    }

    let r = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-wsl")
        .json(&json!({
            "model": "cl-claude-agy-wsl--ws-limit-stubborn",
            "max_tokens": 128,
            "stream": false,
            "tools": hosted_tools,
            "messages": [{"role": "user", "content": "stubborn non-stream"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 502);
    let err: Value = r.json().unwrap();
    assert_eq!(err["error"]["message"], "search_web 循环超过 10 轮", "{err}");
    {
        let calls = seen.lock().unwrap();
        let search_count = calls.iter().filter(|c| c.0 == "/codeassist/v1internal:generateContent").count();
        assert_eq!(search_count, 10);
    }
}

/// 实机联调：使用 ~/.clade 里已登录的 OpenAI 登录卡测试状态、拉取模型、查额度、流式/非流式/工具调用转发。
#[test]
#[ignore]
fn live_openai_oauth_e2e() {
    let store = clade_lib::core::load().unwrap();
    let card = store
        .cards
        .iter()
        .find(|c| c.kind == CardKind::OpenAiOAuth)
        .expect("clade.json 里没有 OpenAI 登录卡")
        .clone();
    let model = card
        .model_list
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "gpt-5.4".into());

    // 1. 登录状态
    let st = clade_lib::core::card_auth_status(&card.id).unwrap();
    println!("[status] logged_in={} email={} org={} plan={}", st.logged_in, st.email, st.org_name, st.subscription_type);
    assert!(st.logged_in, "OpenAI 登录卡 {} 未登录", card.id);

    // 2. 拉取模型列表
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let models = rt
        .block_on(clade_lib::openai_oauth::fetch_models(&card.id, &store.global))
        .unwrap();
    println!("[models] count={} sample={:?}", models.len(), &models[..models.len().min(8)]);
    assert!(!models.is_empty(), "没有拉到模型");

    // 3. 查询额度
    let usage = clade_lib::core::usage(&card.id).unwrap();
    println!("[usage] windows={:?}", usage.windows);
    assert!(!usage.windows.is_empty(), "没有查到额度");

    // 4. 启动本地网关，走真实 ChatGPT Codex 后端
    let creds = clade_lib::openai_oauth::load_creds(&card.id).unwrap().unwrap();
    let mut test_card = card.clone();
    if test_card.model_list.is_empty() {
        test_card.model_list.push(CardModel { id: model.clone(), context: 200_000, rate_limit: None });
    }
    let published = gateway::model_id(&test_card.id, &test_card.model_list[0]);
    let port = gateway::start(Config {
        routes: vec![Route {
            card: test_card,
            auth: RouteAuth::OpenAiOAuth(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::OpenAiResponses,
        }],
        token: "live-tok".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .unwrap();

    // 4a. 流式对话
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("live-tok")
        .json(&json!({
            "model": published,
            "max_tokens": 64,
            "stream": true,
            "system": "You are a concise assistant.",
            "messages": [{"role": "user", "content": "Reply with exactly: OK"}]
        }))
        .send()
        .unwrap();
    let status = r.status();
    let sse = r.text().unwrap();
    println!("[stream] status={status} len={}", sse.len());
    assert_eq!(status, 200, "stream failed: {sse}");
    assert!(sse.contains("event: message_start"), "{sse}");
    assert!(sse.contains("event: content_block_delta"), "{sse}");
    assert!(sse.contains("event: message_stop"), "{sse}");

    // 4b. 非流式对话（验证 SSE 聚合为 Anthropic JSON）
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("live-tok")
        .json(&json!({
            "model": published,
            "max_tokens": 64,
            "stream": false,
            "system": "You are a concise assistant.",
            "messages": [{"role": "user", "content": "Reply with exactly: PONG"}]
        }))
        .send()
        .unwrap();
    let status = r.status();
    let body_text = r.text().unwrap();
    println!("[non-stream] status={status} body={body_text}");
    assert_eq!(status, 200, "non-stream failed: {body_text}");
    let body: Value = serde_json::from_str(&body_text).unwrap();
    assert_eq!(body["type"], "message");
    assert!(!body["content"].as_array().unwrap().is_empty());

    // 4c. 工具调用
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("live-tok")
        .json(&json!({
            "model": published,
            "max_tokens": 128,
            "stream": true,
            "system": "Always call the get_weather tool when asked about weather.",
            "tools": [{
                "name": "get_weather",
                "description": "Get weather for a city",
                "input_schema": {
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"]
                }
            }],
            "messages": [{"role": "user", "content": "What is the weather in Tokyo?"}]
        }))
        .send()
        .unwrap();
    let status = r.status();
    let tool_sse = r.text().unwrap();
    println!("[tool] status={status} has_tool_use={}", tool_sse.contains("\"type\":\"tool_use\""));
    assert_eq!(status, 200, "tool failed: {tool_sse}");
    assert!(tool_sse.contains("\"type\":\"tool_use\""), "{tool_sse}");
    assert!(tool_sse.contains("get_weather"), "{tool_sse}");
}

#[test]
fn gateway_records_realtime_usage_to_sqlite() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let up_port = fake_upstream(seen);
    let tmp_dir = std::env::temp_dir().join(format!("clade-gw-usage-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("usage.db");

    let card = Card {
        id: "oa1".into(),
        name: "OpenAI 测试卡".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::OpenAiChat,
        base_url: format!("http://127.0.0.1:{up_port}/openai"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gpt-4o".into(), context: 128_000, rate_limit: None }],
        strip_system_prompt: None,
        system_prompt_policy: None,
        preserve_memory_prompt: None,
        system_reminder_policy: None,
        rate_limit: None,
        ..Default::default()
    };
    let pub_model = gateway::model_id("oa1", &card.model_list[0]);
    let port = gateway::start(Config {
        routes: vec![Route {
            card,
            auth: RouteAuth::ApiKey("sk-test".into()),
            protocol: ApiFormat::OpenAiChat,
        }],
        token: "gw-tok".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: Some(gateway::UsageContext {
            profile: "dev".into(),
            project: "C:\\repo\\demo".into(),
            db_path: Some(db_path.clone()),
        }),
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/messages");

    // 1. 流式成功请求
    let r1 = http
        .post(&url)
        .bearer_auth("gw-tok")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r1.status(), 200);
    let _ = r1.text().unwrap();

    // 2. 非流式成功请求
    let r2 = http
        .post(&url)
        .bearer_auth("gw-tok")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 64,
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r2.status(), 200);
    let _ = r2.text().unwrap();

    // 等待后台 spawn_blocking 写库完成
    let mut total = 0u64;
    for _ in 0..30 {
        if db_path.exists() {
            let conn = clade_lib::usage_store::open_db_at(&db_path).unwrap();
            let dash = clade_lib::usage_store::query_dashboard(&conn, &Default::default()).unwrap();
            total = dash.overview.total_requests;
            if total >= 2 {
                assert!(dash.overview.input_tokens > 0);
                assert!(dash.overview.output_tokens > 0);
                assert!(dash.overview.total_cost_usd > 0.0);
                assert_eq!(dash.by_card.len(), 1);
                assert_eq!(dash.by_card[0].key, "oa1");
                assert_eq!(dash.by_profile[0].key, "dev");
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(total, 2, "网关应实时记录 2 条用量");
    let _ = std::fs::remove_dir_all(tmp_dir);
}

#[test]
fn gateway_monitor_stream_captures_dual_side_and_redacts_secrets() {
    use clade_lib::monitor::{MonitorEvent, MonitorStore, MONITOR_TOKEN_HEADER};
    use std::io::{BufRead, BufReader};

    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let oa_card = Card {
        id: "oa-mon".into(),
        name: "OpenAI 监控卡".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::OpenAiChat,
        base_url: format!("http://127.0.0.1:{up}/openai"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gpt-4o".into(), context: 200_000, rate_limit: None }],
        strip_system_prompt: None,
        system_prompt_policy: None,
        preserve_memory_prompt: None,
        system_reminder_policy: None,
        rate_limit: None,
        ..Default::default()
    };
    let pub_model = gateway::model_id(&oa_card.id, &oa_card.model_list[0]);
    let (port, mon_token) = gateway::start_with_monitor_token(
        Config {
            routes: vec![Route {
                card: oa_card,
                auth: RouteAuth::ApiKey("sk-super-secret-upstream-key".into()),
                protocol: ApiFormat::OpenAiChat,
            }],
            token: "gw-secret-proxy-token".into(),
            log: None,
            proxy: Proxy::Env,
            classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
            usage: Some(gateway::UsageContext {
                profile: "mon-dev".into(),
                project: "C:\\proj".into(),
                db_path: Some(std::env::temp_dir().join("clade-mon-test-unused.db")),
            }),
            agy_sidecar: false,
        },
        false,
    )
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 监控端点鉴权隔离：不带 token 或带代理 token 必须返回 401
    let r_unauth = http
        .get(format!("http://127.0.0.1:{port}/_clade/monitor/health"))
        .header(MONITOR_TOKEN_HEADER, "gw-secret-proxy-token")
        .send()
        .unwrap();
    assert_eq!(r_unauth.status(), 401);

    let r_ok = http
        .get(format!("http://127.0.0.1:{port}/_clade/monitor/health"))
        .header(MONITOR_TOKEN_HEADER, &mon_token)
        .send()
        .unwrap();
    assert_eq!(r_ok.status(), 200);

    // 2. 订阅实时监控 SSE 流，等待 ready 事件就绪后再发起业务请求
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Vec<MonitorEvent>>();
    let mon_url = format!("http://127.0.0.1:{port}/_clade/monitor/stream");
    let mon_tok_bg = mon_token.clone();
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(&mon_url).header(MONITOR_TOKEN_HEADER, &mon_tok_bg).send().unwrap();
        assert_eq!(resp.status(), 200);
        let reader = BufReader::new(resp);
        let mut events = Vec::new();
        let mut ready_sent = false;
        for line in reader.lines().map_while(Result::ok) {
            if line == "event: ready" && !ready_sent {
                ready_sent = true;
                let _ = ready_tx.send(());
                continue;
            }
            if let Some(rest) = line.strip_prefix("data:") {
                let raw = rest.trim();
                if let Ok(ev) = serde_json::from_str::<MonitorEvent>(raw) {
                    let is_end = matches!(ev, MonitorEvent::RequestEnd { .. });
                    events.push(ev);
                    if is_end {
                        break;
                    }
                }
            }
        }
        let _ = done_tx.send(events);
    });

    ready_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("监控 SSE 流应立即发送 ready 事件");

    // 3. 发送一条流式 Anthropic 请求经网关转成 OpenAI Chat
    let resp = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("gw-secret-proxy-token")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hello monitor"}]
        }))
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.text().unwrap();

    let events = done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("应收到完整监控事件流直到 RequestEnd");

    let mut store = MonitorStore::new(16);
    for ev in events {
        store.apply_event(ev);
    }
    assert_eq!(store.traces.len(), 1);
    let tr = &store.traces[0];
    assert_eq!(tr.profile, "mon-dev");
    assert_eq!(tr.protocol, "openai_chat");
    assert_eq!(tr.status, "done");
    assert_eq!(tr.client_response_status, Some(200));
    assert!(tr.client_body.contains("hello monitor"), "应捕获客户端原始入站请求");
    assert_eq!(tr.upstream_rounds.len(), 1);
    let r0 = &tr.upstream_rounds[0];
    assert!(r0.url.ends_with("/openai/v1/chat/completions"));
    assert!(r0.request_body.contains("hello monitor"), "应捕获转换后出站请求");
    assert_eq!(r0.response_status, Some(200));
    assert!(!r0.response_body.is_empty(), "应捕获上游原始 SSE 响应");
    assert!(tr.client_response_body.contains("message_start"), "应捕获返回给客户端的 Anthropic SSE");

    // 4. 验证所有敏感凭据均已脱敏，绝不泄露明文
    let serialized = serde_json::to_string(tr).unwrap();
    assert!(!serialized.contains("sk-super-secret-upstream-key"), "不得泄露上游 API key");
    assert!(!serialized.contains("gw-secret-proxy-token"), "不得泄露网关代理 token");
    assert!(
        r0.request_headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer [REDACTED]"),
        "上游 Authorization 头应脱敏为 Bearer [REDACTED]"
    );
}

#[test]
fn hosted_web_search_reroutes_and_exempts_system_prompt_policy() {
    use clade_lib::core::PromptPolicy;

    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let up = fake_upstream(seen.clone());

    let custom_policy = Some(PromptPolicy::Custom { text: "MAIN CUSTOM SYSTEM".into() });
    let mut main_card = card("main-ant", up, Auth::Bearer, &[("deepseek-v4", 200_000)]);
    main_card.system_prompt_policy = custom_policy.clone();

    let search_card = Card {
        id: "search-resp".into(),
        name: "SearchResp".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::OpenAiResponses,
        base_url: format!("http://127.0.0.1:{up}/openai-resp"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "ws-resp".into(), context: 200_000, rate_limit: None }],
        strip_system_prompt: None,
        system_prompt_policy: custom_policy,
        preserve_memory_prompt: None,
        system_reminder_policy: None,
        rate_limit: None,
        ..Default::default()
    };

    let main_pub = gateway::model_id(&main_card.id, &main_card.model_list[0]);

    // 配置无效的 web_search_model 应在启动时报错
    let bad = gateway::start(Config {
        routes: vec![Route {
            card: main_card.clone(),
            auth: RouteAuth::ApiKey("k-main".into()),
            protocol: ApiFormat::Anthropic,
        }],
        token: "tok-bad".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: Some(("missing-card".into(), "ws-resp".into())),
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    });
    assert!(bad.is_err());

    let port = gateway::start(Config {
        routes: vec![
            Route {
                card: main_card.clone(),
                auth: RouteAuth::ApiKey("k-main".into()),
                protocol: ApiFormat::Anthropic,
            },
            Route {
                card: search_card,
                auth: RouteAuth::ApiKey("k-search".into()),
                protocol: ApiFormat::OpenAiResponses,
            },
        ],
        token: "tok-ws".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: Some(("search-resp".into(), "ws-resp".into())),
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 普通主对话（带常规函数工具）：仍走主卡，且应用 Custom system prompt
    let r_main = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-ws")
        .json(&json!({
            "model": main_pub,
            "max_tokens": 64,
            "system": [{"type": "text", "text": "ORIGINAL MAIN SYSTEM"}],
            "tools": [{"name": "WebSearch", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r_main.status(), 200);
    let _ = r_main.text().unwrap();

    // 2. Claude Code 内置 WebSearch 专用子请求：改路由到 search-resp / ws-resp，且豁免 Custom system prompt
    let r_ws = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-ws")
        .json(&json!({
            "model": main_pub,
            "max_tokens": 1024,
            "stream": true,
            "system": [
                {"type": "text", "text": "You run a web search for another Claude model."}
            ],
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}],
            "tool_choice": {"type": "auto"},
            "messages": [{"role": "user", "content": "Perform a web search for the query: rust release"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r_ws.status(), 200);
    let ws_sse = r_ws.text().unwrap();
    assert!(ws_sse.contains("server_tool_use"), "应返回托管 server_tool_use：{ws_sse}");
    assert!(ws_sse.contains("web_search_tool_result"), "应返回 web_search_tool_result：{ws_sse}");
    assert!(ws_sse.contains("Rust 1.100.0"), "应返回搜索结果正文：{ws_sse}");

    let rec = seen.lock().unwrap();
    assert_eq!(rec.len(), 2);
    assert_eq!(rec[0].0, "/api/v1/messages");
    assert_eq!(rec[0].2["model"], "deepseek-v4");
    assert_eq!(rec[0].2["system"], "MAIN CUSTOM SYSTEM");

    assert_eq!(rec[1].0, "/openai-resp/v1/responses");
    assert_eq!(rec[1].2["model"], "ws-resp");
    assert_eq!(rec[1].2["tools"][0]["type"], "web_search");
    let instr = rec[1].2["instructions"].as_str().unwrap_or_default();
    assert!(instr.contains("You run a web search for another Claude model."), "应保留原生搜索指令：{instr}");
    assert!(!instr.contains("MAIN CUSTOM SYSTEM"), "不得被主对话 Custom system 覆写：{instr}");
    drop(rec);

    // 3. 未配置 web_search_model 时，纯托管 web_search 请求留在原卡，但同样豁免 Custom system 覆写
    let seen2: Seen = Arc::new(Mutex::new(Vec::new()));
    let up2 = fake_upstream(seen2.clone());
    let mut c2 = main_card;
    c2.base_url = format!("http://127.0.0.1:{up2}/api");
    let p2 = gateway::start(Config {
        routes: vec![Route {
            card: c2,
            auth: RouteAuth::ApiKey("k-main".into()),
            protocol: ApiFormat::Anthropic,
        }],
        token: "tok-ws2".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();
    let r_ws2 = http
        .post(format!("http://127.0.0.1:{p2}/v1/messages"))
        .bearer_auth("tok-ws2")
        .json(&json!({
            "model": main_pub,
            "max_tokens": 1024,
            "system": [{"type": "text", "text": "You run a web search for another Claude model."}],
            "tools": [{"type": "web_search_20250305", "name": "web_search"}],
            "messages": [{"role": "user", "content": "Perform a web search"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r_ws2.status(), 200);
    let _ = r_ws2.text().unwrap();
    let rec2 = seen2.lock().unwrap();
    assert_eq!(rec2.len(), 1);
    assert_eq!(rec2[0].0, "/api/v1/messages");
    assert_eq!(rec2[0].2["system"][0]["text"], "You run a web search for another Claude model.");
}

#[test]
fn compact_request_routes_to_compact_model_and_exempts_custom_system() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let up = fake_upstream(seen.clone());

    let main_card = Card {
        id: "main-card".into(),
        name: "Main".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/api"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "main-m".into(), context: 200_000, rate_limit: None }],
        strip_system_prompt: None,
        system_prompt_policy: Some(clade_lib::core::PromptPolicy::Custom { text: "MAIN CUSTOM SYSTEM".into() }),
        preserve_memory_prompt: Some(false),
        system_reminder_policy: None,
        rate_limit: None,
        ..Default::default()
    };
    let compact_card = Card {
        id: "compact-card".into(),
        name: "Compact".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/api"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "fast-summarizer".into(), context: 200_000, rate_limit: None }],
        strip_system_prompt: None,
        system_prompt_policy: Some(clade_lib::core::PromptPolicy::Custom { text: "SHOULD NOT OVERRIDE COMPACT".into() }),
        preserve_memory_prompt: Some(false),
        system_reminder_policy: None,
        rate_limit: None,
        ..Default::default()
    };
    let main_pub = gateway::model_id(&main_card.id, &main_card.model_list[0]);

    // 无效 compact_model 启动时应报错
    let bad = gateway::start(Config {
        routes: vec![Route {
            card: main_card.clone(),
            auth: RouteAuth::ApiKey("k-main".into()),
            protocol: ApiFormat::Anthropic,
        }],
        token: "tok-bad-cp".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: Some(("missing-card".into(), "fast-summarizer".into())),
        usage: None,
        agy_sidecar: false,
    });
    assert!(bad.is_err());

    let port = gateway::start(Config {
        routes: vec![
            Route {
                card: main_card,
                auth: RouteAuth::ApiKey("k-main".into()),
                protocol: ApiFormat::Anthropic,
            },
            Route {
                card: compact_card,
                auth: RouteAuth::ApiKey("k-compact".into()),
                protocol: ApiFormat::Anthropic,
            },
        ],
        token: "tok-cp".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: Some(("compact-card".into(), "fast-summarizer".into())),
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 普通请求走主卡并应用 Custom system
    let r1 = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-cp")
        .json(&json!({
            "model": main_pub,
            "max_tokens": 64,
            "system": [{"type": "text", "text": "ORIGINAL"}],
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r1.status(), 200);
    let _ = r1.text().unwrap();

    // 2. /compact 请求改路由到 compact-card，且豁免主对话 Custom system 覆写
    let r2 = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-cp")
        .json(&json!({
            "model": main_pub,
            "max_tokens": 2048,
            "system": [{"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."}],
            "messages": [
                {"role": "user", "content": "fix bug"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\nYour task is to create a detailed summary of the conversation so far.\n\nREMINDER: Do NOT call any tools. Respond with plain text only."}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r2.status(), 200);
    let _ = r2.text().unwrap();

    let rec = seen.lock().unwrap();
    assert_eq!(rec.len(), 2);
    assert_eq!(rec[0].0, "/api/v1/messages");
    assert_eq!(rec[0].1.get("authorization").unwrap(), "Bearer k-main");
    assert_eq!(rec[0].2["model"], "main-m");
    assert_eq!(rec[0].2["system"], "MAIN CUSTOM SYSTEM");

    assert_eq!(rec[1].0, "/api/v1/messages");
    assert_eq!(rec[1].1.get("authorization").unwrap(), "Bearer k-compact");
    assert_eq!(rec[1].2["model"], "fast-summarizer");
    assert_eq!(
        rec[1].2["system"][0]["text"],
        "You are a helpful AI assistant tasked with summarizing conversations."
    );
}

#[test]
fn web_fetch_routing_and_trailing_system_compact() {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let up = fake_upstream(seen.clone());

    let default_card = Card {
        id: "default-card".into(),
        name: "Default".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/api"),
        auth: Auth::Bearer,
        model_list: vec![
            CardModel { id: "default-main".into(), context: 200_000, rate_limit: None },
            CardModel { id: "explicit-haiku".into(), context: 200_000, rate_limit: None },
        ],
        system_prompt_policy: Some(clade_lib::core::PromptPolicy::Custom { text: "CUSTOM MAIN".into() }),
        preserve_memory_prompt: Some(false),
        ..Default::default()
    };
    let switched_card = Card {
        id: "switched-card".into(),
        name: "Switched".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/api"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "switched-main".into(), context: 200_000, rate_limit: None }],
        ..Default::default()
    };
    let fetch_card = Card {
        id: "fetch-card".into(),
        name: "Fetch".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::Anthropic,
        base_url: format!("http://127.0.0.1:{up}/api"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "fast-fetch".into(), context: 200_000, rate_limit: None }],
        system_prompt_policy: Some(clade_lib::core::PromptPolicy::Custom { text: "SHOULD NOT OVERRIDE FETCH".into() }),
        preserve_memory_prompt: Some(false),
        ..Default::default()
    };
    let compact_resp_card = Card {
        id: "subq-compact".into(),
        name: "SubQ".into(),
        kind: CardKind::Api,
        protocol: ApiFormat::OpenAiResponses,
        base_url: format!("http://127.0.0.1:{up}/openai-resp"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "subq-savant-1.4".into(), context: 200_000, rate_limit: None }],
        ..Default::default()
    };

    let default_pub = gateway::model_id(&default_card.id, &default_card.model_list[0]);
    let haiku_pub = gateway::model_id(&default_card.id, &default_card.model_list[1]);
    let switched_pub = gateway::model_id(&switched_card.id, &switched_card.model_list[0]);

    let make_routes = || {
        vec![
            Route { card: default_card.clone(), auth: RouteAuth::ApiKey("k-default".into()), protocol: ApiFormat::Anthropic },
            Route { card: switched_card.clone(), auth: RouteAuth::ApiKey("k-switched".into()), protocol: ApiFormat::Anthropic },
            Route { card: fetch_card.clone(), auth: RouteAuth::ApiKey("k-fetch".into()), protocol: ApiFormat::Anthropic },
            Route { card: compact_resp_card.clone(), auth: RouteAuth::ApiKey("k-subq".into()), protocol: ApiFormat::OpenAiResponses },
        ]
    };

    // 1. 无效 web_fetch_model 启动报错
    assert!(gateway::start(Config {
        routes: make_routes(),
        token: "tok-bad-wf".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: Some(("missing-card".into(), "fast-fetch".into())),
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    }).is_err());

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let web_fetch_body = |model: &str| {
        json!({
            "model": model,
            "max_tokens": 256,
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.330"}],
            "tools": [],
            "messages": [{
                "role": "user",
                "content": "\nWeb page content:\n---\n# Example\nhello\n---\n\nSummarize\n\nProvide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.\n"
            }]
        })
    };

    // 2. 配置独立 web_fetch_model：命中 WebFetch 时改路由并豁免 Custom system
    let port_wf = gateway::start(Config {
        routes: make_routes(),
        token: "tok-wf".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: Some(("fetch-card".into(), "fast-fetch".into())),
        haiku_explicit: false,
        compact_model: Some(("subq-compact".into(), "subq-savant-1.4".into())),
        usage: None,
        agy_sidecar: false,
    }).unwrap();

    let r_wf = http
        .post(format!("http://127.0.0.1:{port_wf}/v1/messages"))
        .bearer_auth("tok-wf")
        .json(&web_fetch_body(&default_pub))
        .send()
        .unwrap();
    assert_eq!(r_wf.status(), 200);
    let _ = r_wf.text().unwrap();

    // 2b. 末尾附带 role: system 的 /compact 请求正确路由到 subq-compact（OpenAI Responses），
    // 且 tool_result 图片拆出，保证 function_call_output.output 为纯字符串
    let r_cp = http
        .post(format!("http://127.0.0.1:{port_wf}/v1/messages"))
        .bearer_auth("tok-wf")
        .json(&json!({
            "model": default_pub,
            "max_tokens": 512,
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_img", "name": "Read", "input": {"file_path": "a.png"}}]},
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_img",
                            "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "QUJD"}}]
                        },
                        {
                            "type": "text",
                            "text": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\nYour task is to create a detailed summary of the conversation so far.\n\nREMINDER: Do NOT call any tools."
                        }
                    ]
                },
                {"role": "system", "content": "ToolSearch is no longer available."}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r_cp.status(), 200);
    let _ = r_cp.text().unwrap();

    // 3. 未配置 web_fetch_model 且 haiku_explicit = false：/model 切换后，WebFetch 跟随当前活跃模型而非默认主模型
    let port_follow = gateway::start(Config {
        routes: make_routes(),
        token: "tok-follow".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    }).unwrap();

    // 主对话切到了 switched-card / switched-main
    let r_main = http
        .post(format!("http://127.0.0.1:{port_follow}/v1/messages"))
        .bearer_auth("tok-follow")
        .json(&json!({
            "model": switched_pub,
            "max_tokens": 64,
            "tools": [{"name": "WebFetch", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "fetch docs"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r_main.status(), 200);
    let _ = r_main.text().unwrap();

    // 客户端 WebFetch 仍带启动默认主模型（ANTHROPIC_DEFAULT_HAIKU_MODEL），网关应改发到 switched-main
    let r_wf_follow = http
        .post(format!("http://127.0.0.1:{port_follow}/v1/messages"))
        .bearer_auth("tok-follow")
        .json(&web_fetch_body(&default_pub))
        .send()
        .unwrap();
    assert_eq!(r_wf_follow.status(), 200);
    let _ = r_wf_follow.text().unwrap();

    // 4. 未配置 web_fetch_model 且 haiku_explicit = true：WebFetch 保持走用户显式指定的 Haiku 位
    let port_haiku = gateway::start(Config {
        routes: make_routes(),
        token: "tok-haiku".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: true,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    }).unwrap();

    let r_main2 = http
        .post(format!("http://127.0.0.1:{port_haiku}/v1/messages"))
        .bearer_auth("tok-haiku")
        .json(&json!({
            "model": switched_pub,
            "max_tokens": 64,
            "tools": [{"name": "WebFetch", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": "fetch docs"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r_main2.status(), 200);
    let _ = r_main2.text().unwrap();

    let r_wf_haiku = http
        .post(format!("http://127.0.0.1:{port_haiku}/v1/messages"))
        .bearer_auth("tok-haiku")
        .json(&web_fetch_body(&haiku_pub))
        .send()
        .unwrap();
    assert_eq!(r_wf_haiku.status(), 200);
    let _ = r_wf_haiku.text().unwrap();

    let rec = seen.lock().unwrap();
    assert_eq!(rec.len(), 6);

    // 断言 2：独立 web_fetch_model
    assert_eq!(rec[0].1.get("authorization").unwrap(), "Bearer k-fetch");
    assert_eq!(rec[0].2["model"], "fast-fetch");
    assert_eq!(rec[0].2["system"][0]["text"], "x-anthropic-billing-header: cc_version=2.1.330");

    // 断言 2b：末尾带 role: system 的 compact 命中 subq-compact，且 function_call_output.output 为纯字符串
    assert_eq!(rec[1].0, "/openai-resp/v1/responses");
    assert_eq!(rec[1].1.get("authorization").unwrap(), "Bearer k-subq");
    assert_eq!(rec[1].2["model"], "subq-savant-1.4");
    let cp_input = rec[1].2["input"].as_array().unwrap();
    let fco = cp_input.iter().find(|it| it["type"] == "function_call_output").unwrap();
    assert!(fco["output"].is_string(), "OpenAI Responses function_call_output.output 应为字符串：{fco}");

    // 断言 3：haiku 留空时跟随当前活跃主模型 switched-main
    assert_eq!(rec[2].2["model"], "switched-main");
    assert_eq!(rec[3].1.get("authorization").unwrap(), "Bearer k-switched");
    assert_eq!(rec[3].2["model"], "switched-main");

    // 断言 4：haiku 显式配置时走 explicit-haiku
    assert_eq!(rec[4].2["model"], "switched-main");
    assert_eq!(rec[5].1.get("authorization").unwrap(), "Bearer k-default");
    assert_eq!(rec[5].2["model"], "explicit-haiku");
}

#[test]
fn antigravity_sanitizes_compact_and_continuation_requests() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let acard = Card {
        id: "agy-compact".into(),
        name: "Antigravity".into(),
        kind: CardKind::Antigravity,
        protocol: ApiFormat::GeminiNative,
        base_url: format!("http://127.0.0.1:{up}/codeassist"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gemini-4-neon-xhigh".into(), context: 1_000_000, rate_limit: None }],
        strip_system_prompt: None,
        ..Default::default()
    };
    let creds = AntigravityCreds {
        access_token: "agy-tok".into(),
        refresh_token: "agy-ref".into(),
        email: "dev@gmail.com".into(),
        project_id: "proj-1".into(),
        plan: "AI Pro".into(),
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let port = gateway::start(Config {
        routes: vec![Route {
            card: acard,
            auth: RouteAuth::Antigravity(Arc::new(tokio::sync::Mutex::new(creds))),
            protocol: ApiFormat::GeminiNative,
        }],
        token: "tok-agy-cp".into(),
        log: None,
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 直接落到 Antigravity 的 /compact 请求：彻底清洗 Claude Code 压缩提示词与指纹
    let r1 = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-agy-cp")
        .json(&json!({
            "model": "cl-claude-agy-compact--gemini-4-neon-xhigh[1m]",
            "max_tokens": 4096,
            "stream": true,
            "system": [
                {"type": "text", "text": "You are a helpful AI assistant tasked with summarizing conversations."}
            ],
            "messages": [
                {"role": "user", "content": "You are powered by the model cl-claude-agy-compact--gemini-4-neon-xhigh[1m].\nFix gateway."},
                {"role": "assistant", "content": "Done."},
                {"role": "user", "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\nYour task is to create a detailed summary of the conversation so far.\n\nAdditional Instructions:\nKeep exact file paths.\n\nREMINDER: Do NOT call any tools. Respond with plain text only — an <analysis> block followed by a <summary> block."}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r1.status(), 200);
    let _ = r1.text().unwrap();

    // 2. /compact 之后的续接对话：续接模板转为 <CONTEXT_SUMMARY>，剥离 .clade 路径和工具指纹
    let r2 = http
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .bearer_auth("tok-agy-cp")
        .json(&json!({
            "model": "cl-claude-agy-compact--gemini-4-neon-xhigh[1m]",
            "max_tokens": 4096,
            "stream": true,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n<system-reminder>\n<tools-used-before-summary>Read, Edit, Bash</tools-used-before-summary>\n</system-reminder>\nSummary:\nGateway fixed.\n\nIf you need specific details from before compaction (like exact code snippets, error messages, or content you generated), read the full transcript at: C:\\Users\\u\\.clade\\Agents\\antigravity\\projects\\s.jsonl\nContinue the conversation from where it left off without asking the user any further questions. Pick up the last task as if the break never happened."
                        },
                        {
                            "type": "text",
                            "text": "<system-reminder>\nPostCompact [ok]\n</system-reminder>"
                        }
                    ]
                }
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r2.status(), 200);
    let _ = r2.text().unwrap();

    let rec = seen.lock().unwrap();
    assert_eq!(rec.len(), 2);

    // 验证第 1 条（/compact 压缩请求）上游报文
    let up1 = &rec[0].2["request"];
    let sys1 = up1["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
    assert!(!sys1.contains("claude_code_instructions"), "{sys1}");
    assert!(!sys1.contains(".clade"), "{sys1}");
    assert!(!sys1.contains("summarizing conversations"), "{sys1}");

    let contents1 = up1["contents"].as_array().unwrap();
    let first_user = contents1[0]["parts"][0]["text"].as_str().unwrap();
    assert!(!first_user.contains("cl-claude-"), "{first_user}");
    assert!(first_user.contains("gemini-4-neon-xhigh"), "{first_user}");

    let compact_msg = contents1.last().unwrap()["parts"][0]["text"].as_str().unwrap();
    assert!(!compact_msg.contains("CRITICAL: Respond with TEXT ONLY"), "{compact_msg}");
    assert!(!compact_msg.contains("Read, Bash, Grep, Glob, Edit, Write"), "{compact_msg}");
    assert!(!compact_msg.starts_with("<USER_REQUEST>"), "compact 提示不应套 <USER_REQUEST>：{compact_msg}");
    assert!(compact_msg.contains("Write a continuation summary"), "{compact_msg}");
    assert!(compact_msg.contains("Keep exact file paths."), "{compact_msg}");
    assert!(compact_msg.contains("<summary></summary>"), "{compact_msg}");

    // 验证第 2 条（/compact 后续接请求）上游报文
    let up2 = &rec[1].2["request"];
    let parts2 = up2["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(parts2.len(), 1, "{parts2:?}");
    let cont_text = parts2[0]["text"].as_str().unwrap();
    assert!(cont_text.starts_with("<CONTEXT_SUMMARY>"), "{cont_text}");
    assert!(cont_text.contains("Gateway fixed."), "{cont_text}");
    assert!(!cont_text.contains("This session is being continued"), "{cont_text}");
    assert!(!cont_text.contains("tools-used-before-summary"), "{cont_text}");
    assert!(!cont_text.contains(".clade"), "{cont_text}");
    assert!(!cont_text.contains("Pick up the last task"), "{cont_text}");
    assert!(!cont_text.contains("PostCompact"), "{cont_text}");
}

#[test]
fn ai_studio_bridge_e2e_stream_and_non_stream() {
    use clade_lib::aistudio::{AiStudioCreds, AiStudioRoute};

    // 分配临时空闲端口，避免干扰本机正在运行的 clade Bridge
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bridge_port = probe.local_addr().unwrap().port();
    drop(probe);

    let bridge_token = format!("e2e-tok-{}", uuid::Uuid::new_v4().simple());
    unsafe {
        std::env::set_var("CLADE_AISTUDIO_BRIDGE_PORT", bridge_port.to_string());
        std::env::set_var("CLADE_AISTUDIO_BRIDGE_TOKEN", &bridge_token);
    }
    clade_lib::aistudio::ensure_bridge_running().unwrap();

    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let bridge_base = format!("http://127.0.0.1:{bridge_port}");

    // 注册假油猴标签页
    let reg = http
        .post(format!("{bridge_base}/bridge/register"))
        .header("X-Clade-Token", &bridge_token)
        .json(&json!({
            "clientId": "e2e-tab-1",
            "email": "e2e@gmail.com",
            "authUser": 0,
            "tier": "Pro",
            "hasApiKey": true,
            "hasWaa": true,
            "ready": true,
            "pageUrl": "https://aistudio.google.com/prompts/new_chat"
        }))
        .send()
        .unwrap();
    assert_eq!(reg.status(), 200);

    // 后台假油猴线程处理 3 个任务：1=流式(thinking+text+tool_use), 2=非流式, 3=429错误
    let worker_base = bridge_base.clone();
    let worker_tok = bridge_token.clone();
    let worker = std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        for idx in 0..3 {
            let task: Value = loop {
                let r = client
                    .get(format!("{worker_base}/bridge/poll?client_id=e2e-tab-1"))
                    .header("X-Clade-Token", &worker_tok)
                    .send()
                    .unwrap();
                if r.status() == 200 {
                    break r.json().unwrap();
                }
            };
            let task_id = task["taskId"].as_str().unwrap().to_string();
            assert_eq!(task["kind"], "generate");
            assert_eq!(task["g1TierHeader"], "TIER1");
            assert!(!task["digest"].as_str().unwrap().is_empty());

            let post_ev = |ev: Value| {
                let r = client
                    .post(format!("{worker_base}/bridge/task/{task_id}/event"))
                    .header("X-Clade-Token", &worker_tok)
                    .json(&ev)
                    .send()
                    .unwrap();
                assert_eq!(r.status(), 200);
            };

            match idx {
                0 => {
                    // 流式：分两块推送 thinking + text + functionCall + usage
                    let fc_args = clade_lib::aistudio_wire::encode_wire_struct(&json!({ "path": "README.md" }));
                    let fc_part = json!([
                        null, null, null, null, null, null, null, null, null, null,
                        ["Read", fc_args, "call_42"], null, null, null, "sig_xyz"
                    ]);
                    let f0 = r#"[[[[[[,"plan first",,,,,,,,,,,1]],"model"]]]]"#;
                    let f1 = format!(
                        r#"[[[[[[,"reading file"],{fc_part}],"model"],1]],,[50,12,65,5,,,,,,3]]"#
                    );
                    post_ev(json!({ "seq": 0, "kind": "head", "status": 200 }));
                    post_ev(json!({ "seq": 1, "kind": "chunk", "text": format!("[[{f0},") }));
                    // 故意延迟第二块，验证流式日志记录的是全程耗时而非 head 到达耗时
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    post_ev(json!({ "seq": 2, "kind": "chunk", "text": format!("{f1}]]") }));
                    post_ev(json!({ "seq": 3, "kind": "done", "status": 200 }));
                }
                1 => {
                    // 非流式
                    let f = r#"[[[[[[,"pong"]],"model"],1]],,[10,4,14]]"#;
                    post_ev(json!({ "seq": 0, "kind": "head", "status": 200 }));
                    post_ev(json!({ "seq": 1, "kind": "chunk", "text": format!("[[{f}]]") }));
                    post_ev(json!({ "seq": 2, "kind": "done", "status": 200 }));
                }
                _ => {
                    // 429 限流错误
                    post_ev(json!({ "seq": 0, "kind": "head", "status": 429 }));
                    post_ev(json!({ "seq": 1, "kind": "chunk", "text": r#"[8,"Resource has been exhausted"]"# }));
                    post_ev(json!({ "seq": 2, "kind": "done", "status": 429 }));
                }
            }
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!("clade-ai-e2e-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let log_path = tmp_dir.join("clade-gateway.log");
    let db_path = tmp_dir.join("usage.db");

    let ai_card = Card {
        id: "ai-e2e".into(),
        name: "AI Studio".into(),
        kind: CardKind::AiStudio,
        protocol: ApiFormat::Anthropic,
        base_url: String::new(),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gemini-2.5-pro".into(), context: 1_048_576, rate_limit: None }],
        ..Default::default()
    };
    let pub_model = gateway::model_id(&ai_card.id, &ai_card.model_list[0]);
    let gw_port = gateway::start(Config {
        routes: vec![Route {
            card: ai_card,
            auth: RouteAuth::AiStudio(AiStudioRoute::new(
                "ai-e2e".into(),
                AiStudioCreds { email: "e2e@gmail.com".into(), auth_user: 0, tier: "Pro".into() },
            )),
            protocol: ApiFormat::Anthropic,
        }],
        token: "tok-ai-e2e".into(),
        log: Some(log_path.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: Some(gateway::UsageContext {
            profile: "ai-e2e-prof".into(),
            project: "C:\\demo".into(),
            db_path: Some(db_path.clone()),
        }),
        agy_sidecar: false,
    })
    .unwrap();

    // 1. 流式请求
    let r1 = http
        .post(format!("http://127.0.0.1:{gw_port}/v1/messages"))
        .bearer_auth("tok-ai-e2e")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 1024,
            "stream": true,
            "thinking": { "type": "enabled", "budget_tokens": 2048 },
            "tools": [{ "name": "Read", "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } }],
            "messages": [{ "role": "user", "content": "read README" }]
        }))
        .send()
        .unwrap();
    assert_eq!(r1.status(), 200);
    let sse = r1.text().unwrap();
    assert!(sse.contains("thinking_delta"), "{sse}");
    assert!(sse.contains("plan first"), "{sse}");
    assert!(sse.contains("reading file"), "{sse}");
    assert!(sse.contains("\"name\":\"Read\""), "{sse}");
    assert!(sse.contains("README.md"), "{sse}");
    assert!(sse.contains("message_stop"), "{sse}");

    // 2. 非流式请求
    let r2 = http
        .post(format!("http://127.0.0.1:{gw_port}/v1/messages"))
        .bearer_auth("tok-ai-e2e")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "ping" }]
        }))
        .send()
        .unwrap();
    assert_eq!(r2.status(), 200);
    let body2: Value = r2.json().unwrap();
    assert_eq!(body2["content"][0]["text"], "pong");

    // 3. 429 错误透传为 Anthropic rate_limit_error
    let r3 = http
        .post(format!("http://127.0.0.1:{gw_port}/v1/messages"))
        .bearer_auth("tok-ai-e2e")
        .json(&json!({
            "model": pub_model,
            "max_tokens": 64,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .unwrap();
    assert_eq!(r3.status(), 429);
    let body3: Value = r3.json().unwrap();
    assert_eq!(body3["error"]["type"], "rate_limit_error");
    assert!(body3["error"]["message"].as_str().unwrap().contains("exhausted"));

    worker.join().unwrap();

    // 验证流式日志在全程结束后才打 200（耗时包含 chunk 间 80ms 延迟）
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    let stream_log_line = log_text
        .lines()
        .find(|l| l.contains("proto=ai_studio") && l.contains(" 200 "))
        .expect(&format!("应存在 AI Studio 200 日志行：{log_text}"));
    let stream_ms: u64 = stream_log_line
        .split_whitespace()
        .find_map(|tok| tok.strip_suffix("ms")?.parse::<u64>().ok())
        .expect(&format!("日志行缺少耗时：{stream_log_line}"));
    assert!(stream_ms >= 70, "流式日志耗时应为全程耗时（>=70ms），实际：{stream_log_line}");

    // 验证 AI Studio 请求的流式/非流式/错误均正常写入 usage.db（spawn_blocking 异步落库，轮询等待）
    let mut recorded = false;
    for _ in 0..40 {
        if db_path.exists() {
            let conn = clade_lib::usage_store::open_db_at(&db_path).unwrap();
            let dash = clade_lib::usage_store::query_dashboard(&conn, &Default::default()).unwrap();
            if dash.overview.total_requests == 3 {
                // 流式：prompt=50, cached=5 -> input=45；cand=12, thoughts=3 -> output=15；非流式：input=10, output=4
                assert_eq!(dash.overview.input_tokens, 55);
                assert_eq!(dash.overview.output_tokens, 19);
                assert_eq!(dash.overview.cache_read_tokens, 5);
                assert_eq!(dash.overview.success_requests, 2);
                assert_eq!(dash.overview.error_requests, 1);
                let logs = clade_lib::usage_store::query_logs(&conn, &Default::default(), 10, 0).unwrap();
                assert!(logs.items.iter().all(|r| r.protocol == "ai_studio"));
                recorded = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = std::fs::remove_dir_all(&tmp_dir);
    assert!(recorded, "AI Studio 的 3 条请求应在超时前全部写入 usage.db");
}

#[test]
fn card_rate_limit_concurrency_interval_log_and_monitor() {
    use clade_lib::core::RateLimit;
    use clade_lib::monitor::{MonitorEvent, MonitorStore, MONITOR_TOKEN_HEADER};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    // 慢速 SSE 假上游：记录同时在途的最大并发数，每段 SSE 耗时约 120ms
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = Arc::new(AtomicUsize::new(0));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let up_port = listener.local_addr().unwrap().port();
    let inf_c = Arc::clone(&inflight);
    let max_c = Arc::clone(&max_inflight);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let app = Router::new().route(
                "/api/v1/messages",
                post(move || {
                    let inf = Arc::clone(&inf_c);
                    let max_s = Arc::clone(&max_c);
                    async move {
                        let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                        max_s.fetch_max(cur, Ordering::SeqCst);
                        let stream = async_stream::stream! {
                            yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_rl\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                            ));
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            yield Ok(Bytes::from_static(
                                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                            ));
                            yield Ok(Bytes::from_static(
                                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                            ));
                            yield Ok(Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
                            inf.fetch_sub(1, Ordering::SeqCst);
                        };
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            axum::body::Body::from_stream(stream),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });

    let log_path = std::env::temp_dir().join(format!("clade-rl-test-{}.log", uuid::Uuid::new_v4().simple()));
    let mut c = card("rlcard", up_port, Auth::Bearer, &[("m1", 200_000)]);
    c.rate_limit = Some(RateLimit {
        max_concurrency: Some(1),
        min_interval_ms: Some(150),
        rpm: Some(60),
        tpm: Some(100_000),
    });
    let pub_model = gateway::model_id(&c.id, &c.model_list[0]);

    let (gw_port, monitor_token) = gateway::start_with_monitor_token(
        Config {
            routes: vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
            token: "tok-rl".into(),
            log: Some(log_path.clone()),
            proxy: Proxy::Off,
            classifier_prompt: None,
            web_search_model: None,
            web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
            usage: None,
            agy_sidecar: false,
        },
        false,
    )
    .unwrap();

    // 开启监控 SSE 订阅线程，收集 RateLimitWait 事件
    let store = Arc::new(Mutex::new(MonitorStore::new(50)));
    let store_bg = Arc::clone(&store);
    let mon_url = format!("http://127.0.0.1:{gw_port}/_clade/monitor/stream");
    let mon_tok = monitor_token.clone();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let resp = cli.get(&mon_url).header(MONITOR_TOKEN_HEADER, &mon_tok).send().unwrap();
        let reader = BufReader::new(resp);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(data) = line.strip_prefix("data: ")
                && let Ok(ev) = serde_json::from_str::<MonitorEvent>(data)
            {
                store_bg.lock().unwrap().apply_event(ev);
            }
        }
    });
    std::thread::sleep(Duration::from_millis(80));

    // 同时发起 3 个流式请求：max_concurrency=1 + min_interval_ms=150，
    // 整个 SSE 期间都必须占位，所以峰值并发严格为 1，总耗时至少 >= 300ms
    let t0 = Instant::now();
    let mut threads = Vec::new();
    for _ in 0..3 {
        let url = format!("http://127.0.0.1:{gw_port}/v1/messages");
        let m = pub_model.clone();
        threads.push(std::thread::spawn(move || {
            let cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
            let resp = cli
                .post(&url)
                .bearer_auth("tok-rl")
                .json(&json!({
                    "model": m,
                    "max_tokens": 32,
                    "stream": true,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .send()
                .unwrap();
            assert_eq!(resp.status(), 200);
            let txt = resp.text().unwrap();
            assert!(txt.contains("message_stop"), "{txt}");
        }));
    }
    for h in threads {
        h.join().unwrap();
    }
    let total = t0.elapsed();

    assert_eq!(max_inflight.load(Ordering::SeqCst), 1, "SSE 期间并发峰值应严格限制为 1");
    assert_eq!(inflight.load(Ordering::SeqCst), 0);
    assert!(total >= Duration::from_millis(300), "预期 3 个串行限速请求总耗时 >= 300ms，实际 {total:?}");

    // 验证网关日志包含 rate_limit 等待记录
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    assert!(log_text.contains("rate_limit waited="), "日志未记录限速等待：{log_text}");

    // 验证监控收到 RateLimitWait 且合并进 MonitorTrace.rate_limit_wait_ms
    std::thread::sleep(Duration::from_millis(80));
    let traces = store.lock().unwrap().traces_vec();
    let waited_count = traces.iter().filter(|t| t.rate_limit_wait_ms > 0).count();
    assert!(waited_count >= 2, "预期至少 2 条监控记录带有 rate_limit_wait_ms > 0，实际 {waited_count}");
}

#[test]
fn per_model_rate_limit_isolates_models_on_same_card() {
    use clade_lib::core::RateLimit;
    use std::time::{Duration, Instant};

    let seen: Seen = Default::default();
    let up_port = fake_upstream(seen);

    // 同张卡：卡级设最小间隔 250ms；fast-m 覆写为 1ms（放宽）；slow-m 沿用卡级 250ms
    let mut c = card("multi", up_port, Auth::Bearer, &[("slow-m", 200_000), ("fast-m", 200_000)]);
    c.rate_limit = Some(RateLimit {
        min_interval_ms: Some(250),
        ..Default::default()
    });
    c.model_list[1].rate_limit = Some(RateLimit {
        min_interval_ms: Some(1),
        ..Default::default()
    });
    let slow_pub = gateway::model_id(&c.id, &c.model_list[0]);
    let fast_pub = gateway::model_id(&c.id, &c.model_list[1]);

    let gw_port = gateway::start(Config {
        routes: vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
        token: "tok-pm".into(),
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
    .unwrap();

    let cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://127.0.0.1:{gw_port}/v1/messages");

    // 1. fast-m 连续 2 次：覆写了 min_interval_ms=1，不应被卡级 250ms 拖慢
    let t_fast = Instant::now();
    for _ in 0..2 {
        let r = cli
            .post(&url)
            .bearer_auth("tok-pm")
            .json(&json!({"model": fast_pub, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.text();
    }
    assert!(
        t_fast.elapsed() < Duration::from_millis(180),
        "fast-m 覆写间隔后不应受卡级 250ms 限制，实际 {:?}",
        t_fast.elapsed()
    );

    // 2. slow-m 连续 2 次：未覆写，沿用卡级 250ms 最小间隔
    let t_slow = Instant::now();
    for _ in 0..2 {
        let r = cli
            .post(&url)
            .bearer_auth("tok-pm")
            .json(&json!({"model": slow_pub, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.text();
    }
    assert!(
        t_slow.elapsed() >= Duration::from_millis(220),
        "slow-m 应受卡级 250ms 间隔限制，实际 {:?}",
        t_slow.elapsed()
    );
}

mod buffered {
    use super::*;
    use std::io::BufRead;
    use std::time::{Duration, Instant};

    fn ok_sse(id: &str, text: &str, tool: Option<(&str, &str, &str)>) -> String {
        let mut s = format!(
            "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{id}\",\"role\":\"assistant\",\"content\":[],\"usage\":{{\"input_tokens\":18,\"output_tokens\":1}}}}}}\n\n\
             event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
             event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{text}\"}}}}\n\n\
             event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n"
        );
        let stop_reason = if let Some((tid, name, args)) = tool {
            s.push_str(&format!(
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{tid}\",\"name\":\"{name}\",\"input\":{{}}}}}}\n\n\
                 event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}\n\n\
                 event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n",
                serde_json::to_string(args).unwrap()
            ));
            "tool_use"
        } else {
            "end_turn"
        };
        s.push_str(&format!(
            "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{stop_reason}\"}},\"usage\":{{\"output_tokens\":7}}}}\n\n\
             event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        ));
        s
    }

    pub(super) fn anthropic_reply(model: &str, attempt: usize, _gate: Arc<tokio::sync::Notify>) -> axum::response::Response {
        match model {
            "buffer-err" => {
                if attempt == 1 {
                    let partial = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_discard\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"废弃正文\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tool_bad\",\"name\":\"Bash\",\"input\":{}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"rm\"}}\n\n",
                        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"upstream_error\",\"code\":\"upstream_failed\",\"message\":\"The upstream request failed.\"}}\n\n"
                    );
                    return ([("content-type", "text/event-stream")], partial).into_response();
                }
                ([("content-type", "text/event-stream")], ok_sse("msg_good", "最终正文", Some(("tool_ok", "Read", r#"{"path":"a.rs"}"#)))).into_response()
            }
            "buffer-eof" => {
                if attempt == 1 {
                    let partial = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_trunc\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"半截正文\"}}\n\n"
                    );
                    return ([("content-type", "text/event-stream")], partial).into_response();
                }
                ([("content-type", "text/event-stream")], ok_sse("msg_eof_ok", "断流后成功", None)).into_response()
            }
            "buffer-always-502" => (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({"type":"error","error":{"type":"upstream_error","code":"upstream_failed","message":"always down"}})),
            )
                .into_response(),
            "buffer-bad" => (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"bad arg"}})),
            )
                .into_response(),
            "buffer-json-502" => {
                if attempt == 1 {
                    return (
                        StatusCode::BAD_GATEWAY,
                        axum::Json(json!({"type":"error","error":{"type":"upstream_error","message":"try again"}})),
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "id": "msg_json_ok",
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "text", "text": "JSON重试成功"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 11, "output_tokens": 4}
                    })),
                )
                    .into_response()
            }
            "buffer-slow" => ([("content-type", "text/event-stream")], ok_sse("msg_slow", "慢响应完成", None)).into_response(),
            _ => ([("content-type", "text/event-stream")], ok_sse("msg_def", "默认成功", None)).into_response(),
        }
    }

    fn buffered_card(base: Card) -> Card {
        Card { buffered_responses: true, ..base }
    }

    fn start_gw(routes: Vec<Route>, token: &str, usage: Option<gateway::UsageContext>) -> (u16, String) {
        gateway::start_with_monitor_token(
            Config {
                routes,
                token: token.into(),
                log: None,
                proxy: Proxy::Off,
                classifier_prompt: None,
                web_search_model: None,
                web_fetch_model: None,
                haiku_explicit: false,
                compact_model: None,
                usage,
                agy_sidecar: false,
            },
            false,
        )
        .unwrap()
    }

    #[test]
    fn count_tokens_estimates_rewritten_input_without_buffering_or_upstream() {
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let protocols = [ApiFormat::OpenAiChat, ApiFormat::OpenAiResponses, ApiFormat::GeminiNative];
        let routes = protocols.into_iter().enumerate().map(|(i, protocol)| {
            let mut c = buffered_card(card(&format!("c{i}"), up, Auth::Bearer, &[("m", 1_000_000)]));
            c.protocol = protocol;
            c.system_prompt_policy = Some(clade_lib::core::PromptPolicy::Strip);
            Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol }
        }).collect();
        let (port, _) = start_gw(routes, "tok", None);
        let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let count = |token: &str, model: &str| {
            http.post(format!("http://127.0.0.1:{port}/v1/messages/count_tokens"))
                .bearer_auth(token)
                .json(&json!({
                    "model": model, "system": "removed".repeat(1000),
                    "messages": [{"role": "user", "content": "你好"}]
                }))
                .send().unwrap()
        };
        assert_eq!(count("wrong", "cl-claude-c0--m").status(), 401);
        assert_eq!(count("tok", "unknown").status(), 404);
        for i in 0..protocols.len() {
            let r = count("tok", &format!("cl-claude-c{i}--m[1m]"));
            assert_eq!(r.status(), 200);
            let tokens = r.json::<Value>().unwrap()["input_tokens"].as_u64().unwrap();
            assert!((1..100).contains(&tokens), "应排除已剥离的 system：{tokens}");
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn anthropic_retries_partial_error_eof_caps_at_3_and_handles_json() {
        let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

        // 1. 半轮正文 + 工具参数后 SSE upstream_failed：重试成功，丢弃轮不可见，工具调用仅 1 次
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-err", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }], "tok", None);
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-err", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let body = r.text().unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(!body.contains("废弃正文") && !body.contains("tool_bad") && !body.contains("msg_discard"), "{body}");
        assert!(body.contains("最终正文") && body.contains("tool_ok") && body.contains("event: message_stop"), "{body}");
        assert_eq!(body.matches("\"type\":\"tool_use\"").count(), 1, "{body}");

        // 2. 缺少 message_stop 提前断流：重试成功且不泄出半截正文
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-eof", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }], "tok", None);
        let body = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-eof", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(!body.contains("半截正文") && body.contains("断流后成功") && body.contains("event: message_stop"), "{body}");

        // 3. 持续 502：最多尝试 3 次，下游仅收到一次 error；永久 400 只尝试 1 次
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-always-502", 200_000), ("buffer-bad", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }], "tok", None);
        let body = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-always-502", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 3, "持续失败最多尝试 3 次");
        assert_eq!(body.matches("event: error").count(), 1, "{body}");
        assert!(body.contains("always down"), "{body}");

        seen.lock().unwrap().clear();
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-bad", "stream": false, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(seen.lock().unwrap().len(), 1, "永久 400 不能重试");

        // 4. 非流式 JSON 502 重试成功，返回纯 JSON 且不混入 ping
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-json-502", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }], "tok", None);
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-json-502", "stream": false, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let raw = r.text().unwrap();
        assert!(!raw.contains("event: ping"), "{raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["content"][0]["text"], "JSON重试成功");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn responses_chat_gemini_and_oauth_follow_buffered_flag() {
        let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

        // 1. OpenAI Responses：502 重试成功、半途 response.failed 重试成功且丢弃正文不可见
        for model in ["buffer-502", "buffer-failed"] {
            let seen: Seen = Default::default();
            let up = fake_upstream(seen.clone());
            let mut c = buffered_card(openai_card("resp", format!("http://127.0.0.1:{up}/openai-resp"), &[(model, 200_000)]));
            c.protocol = ApiFormat::OpenAiResponses;
            let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::OpenAiResponses }], "tok", None);
            let body = http
                .post(format!("http://127.0.0.1:{port}/v1/messages"))
                .bearer_auth("tok")
                .json(&json!({"model": format!("cl-claude-resp--{model}"), "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
                .send()
                .unwrap()
                .text()
                .unwrap();
            assert_eq!(seen.lock().unwrap().len(), 2, "model={model}");
            assert!(!body.contains("废弃正文") && !body.contains("失败轮次"), "{body}");
            assert!(body.contains("event: message_stop"), "{body}");
        }

        // 2. 关闭 buffered_responses 时：Responses 502 不重试
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let mut off_card = openai_card("resp-off", format!("http://127.0.0.1:{up}/openai-resp"), &[("buffer-502", 200_000)]);
        off_card.protocol = ApiFormat::OpenAiResponses;
        let (port, _) = start_gw(vec![Route { card: off_card, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::OpenAiResponses }], "tok", None);
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-resp-off--buffer-502", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 502);
        assert_eq!(seen.lock().unwrap().len(), 1, "未开启缓冲不得重试");

        // 3. OpenAI Chat：截断缺 finish_reason 重试成功，且保留尾部 usage
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let c = buffered_card(openai_card("chat", format!("http://127.0.0.1:{up}/openai"), &[("buffer-eof", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::OpenAiChat }], "tok", None);
        let body = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-chat--buffer-eof", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(!body.contains("废弃Chat") && body.contains("你好") && body.contains("\"output_tokens\":8") && body.contains("event: message_stop"), "{body}");

        // 4. Gemini Native：截断缺 finishReason 重试成功
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let mut c = buffered_card(openai_card("gem", format!("http://127.0.0.1:{up}/gemini"), &[("buffer-eof", 200_000)]));
        c.protocol = ApiFormat::GeminiNative;
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::GeminiNative }], "tok", None);
        let body = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-gem--buffer-eof", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(!body.contains("废弃Gemini") && body.contains("来自Gemini") && body.contains("event: message_stop"), "{body}");

        // 5. OpenAI OAuth 非流式：底层走流式严格转换 + 重试，最终聚合为合法 JSON 返回
        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let ocard = Card {
            id: "oa".into(),
            name: "OAuth".into(),
            kind: CardKind::OpenAiOAuth,
            protocol: ApiFormat::OpenAiResponses,
            base_url: format!("http://127.0.0.1:{up}/openai-resp/v1/responses"),
            auth: Auth::Bearer,
            model_list: vec![CardModel { id: "buffer-failed".into(), ..Default::default() }],
            buffered_responses: true,
            ..Default::default()
        };
        let creds = OpenAiOAuthCreds {
            access_token: "acc".into(),
            refresh_token: "ref".into(),
            chatgpt_account_id: "acct".into(),
            email: "u@example.com".into(),
            plan_type: "plus".into(),
            expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
            updated_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let (port, _) = start_gw(
            vec![Route {
                card: ocard,
                auth: RouteAuth::OpenAiOAuth(Arc::new(tokio::sync::Mutex::new(creds))),
                protocol: ApiFormat::OpenAiResponses,
            }],
            "tok",
            None,
        );
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-oa--buffer-failed", "stream": false, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let raw = r.text().unwrap();
        assert!(!raw.contains("event: ping") && !raw.contains("废弃正文"), "{raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["type"], "message");
        assert!(v["content"].is_array());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn slow_upstream_emits_ping_before_delivery_and_stops_on_client_cancel() {
        // 1. 慢上游未完成前等待 8 秒收到标准 ping 且无业务内容，放行后立即交付完整消息
        let seen: Seen = Default::default();
        let gate = Arc::new(tokio::sync::Notify::new());
        let up = fake_upstream_with_gate(seen.clone(), gate.clone());
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-slow", 200_000)]));
        let (port, _) = start_gw(vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }], "tok", None);
        let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let resp = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .timeout(Duration::from_secs(15))
            .json(&json!({"model": "cl-claude-ant--buffer-slow", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let mut reader = std::io::BufReader::new(resp);
        let mut saw_ping = false;
        let mut got_text = false;
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            if line.trim() == "event: ping" {
                assert!(!got_text, "收到 ping 时不应提前发出业务事件");
                saw_ping = true;
                gate.notify_one();
            }
            if line.contains("慢响应完成") {
                got_text = true;
            }
            if line.trim() == "event: message_stop" {
                break;
            }
            line.clear();
        }
        assert!(saw_ping, "等待慢上游超过 8 秒应先收到 SSE ping");
        assert!(got_text, "放行后应收到完整业务内容");

        // 2. 客户端在等待期间主动断开连接：不会产生后续重试请求
        seen.lock().unwrap().clear();
        let cancel_resp = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-slow", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "cancel"}]}))
            .send()
            .unwrap();
        // 等待上游确实收到第 1 次请求后立即关闭客户端连接
        let deadline = Instant::now() + Duration::from_secs(2);
        while seen.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
        drop(cancel_resp);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(seen.lock().unwrap().len(), 1, "客户端取消后不应再发起重试");
    }

    #[test]
    fn buffered_retry_records_monitor_rounds_and_single_usage() {
        use clade_lib::monitor::{MonitorEvent, MonitorStore, MONITOR_TOKEN_HEADER};

        let seen: Seen = Default::default();
        let up = fake_upstream(seen.clone());
        let db_path = std::env::temp_dir().join(format!("clade-buf-usage-{}.db", uuid::Uuid::new_v4().simple()));
        let c = buffered_card(card("ant", up, Auth::Bearer, &[("buffer-err", 200_000)]));
        let (port, mon_token) = start_gw(
            vec![Route { card: c, auth: RouteAuth::ApiKey("k".into()), protocol: ApiFormat::Anthropic }],
            "tok",
            Some(gateway::UsageContext {
                db_path: Some(db_path.clone()),
                profile: "buf-test".into(),
                project: "proj".into(),
            }),
        );

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Vec<MonitorEvent>>();
        let mon_url = format!("http://127.0.0.1:{port}/_clade/monitor/stream");
        std::thread::spawn(move || {
            let cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
            let Ok(resp) = cli.get(&mon_url).header(MONITOR_TOKEN_HEADER, &mon_token).send() else { return };
            let mut events = Vec::new();
            let mut ready_sent = false;
            for line in std::io::BufReader::new(resp).lines().map_while(Result::ok) {
                if line == "event: ready" && !ready_sent {
                    ready_sent = true;
                    let _ = ready_tx.send(());
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else { continue };
                if let Ok(ev) = serde_json::from_str::<MonitorEvent>(data.trim()) {
                    let is_end = matches!(ev, MonitorEvent::RequestEnd { .. });
                    events.push(ev);
                    if is_end {
                        break;
                    }
                }
            }
            let _ = done_tx.send(events);
        });
        ready_rx.recv_timeout(Duration::from_secs(3)).expect("监控 SSE 流应就绪");

        let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let body = http
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth("tok")
            .json(&json!({"model": "cl-claude-ant--buffer-err", "stream": true, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(body.contains("最终正文"), "{body}");

        // 等待异步监控事件与 usage.db 落库完成
        let events = done_rx.recv_timeout(Duration::from_secs(5)).expect("应收到 RequestEnd");
        let mut store = MonitorStore::new(16);
        for ev in events {
            store.apply_event(ev);
        }
        assert_eq!(store.traces.len(), 1);
        let tr = &store.traces[0];
        assert_eq!(tr.status, "done");
        assert_eq!(tr.upstream_rounds.len(), 2, "监控应在同一个请求下记录 2 轮上游尝试");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut records = Vec::new();
        while Instant::now() < deadline {
            if let Ok(conn) = clade_lib::usage_store::open_db_at(&db_path)
                && let Ok(logs) = clade_lib::usage_store::query_logs(&conn, &Default::default(), 10, 0)
                && !logs.items.is_empty()
            {
                records = logs.items;
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(records.len(), 1, "重试后 usage.db 应仅记录最终一次用量，实际：{records:?}");
        assert_eq!(records[0].input_tokens, 18);
        assert_eq!(records[0].output_tokens, 7);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    }
}

#[test]
fn openai_siwc_card_forwards_public_responses_without_codex_headers() {
    let seen: Seen = Default::default();
    let up = fake_upstream(seen.clone());
    let log = std::env::temp_dir().join(format!("clade-gateway-siwc-{}.log", std::process::id()));
    let scard = Card {
        id: "siwc".into(),
        name: "ChatGPT SIWC".into(),
        kind: CardKind::OpenAiSiwc,
        protocol: ApiFormat::OpenAiResponses,
        base_url: format!("http://127.0.0.1:{up}/openai-resp/v1/responses"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gpt-6.2-sol".into(), ..Default::default() }],
        ..Default::default()
    };
    let creds = OpenAiSiwcCreds {
        client_id: "oaiapp_test".into(),
        ext_agent_host_id: "urn:uuid:11111111-2222-4333-8444-555555555555".into(),
        subject: "user_42".into(),
        email: "siwc@example.com".into(),
        id_token: "id-tok".into(),
        access_token: "siwc-access-secret".into(),
        refresh_token: "siwc-refresh-secret".into(),
        scopes: vec!["openid".into(), PLAN_USAGE_SCOPE.into()],
        expires_at_ms: chrono::Utc::now().timestamp_millis() + 3_600_000,
        earliest_refresh_at_ms: 0,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    };
    let no_plan_card = Card {
        id: "siwc-noplan".into(),
        name: "SIWC No Plan".into(),
        kind: CardKind::OpenAiSiwc,
        protocol: ApiFormat::OpenAiResponses,
        base_url: format!("http://127.0.0.1:{up}/openai-resp/v1/responses"),
        auth: Auth::Bearer,
        model_list: vec![CardModel { id: "gpt-6.2-sol".into(), ..Default::default() }],
        ..Default::default()
    };
    let no_plan_creds = OpenAiSiwcCreds {
        scopes: vec!["openid".into(), "email".into()],
        ..creds.clone()
    };

    let port = gateway::start(Config {
        routes: vec![
            Route {
                card: scard,
                auth: RouteAuth::OpenAiSiwc(Arc::new(tokio::sync::Mutex::new(creds))),
                protocol: ApiFormat::OpenAiResponses,
            },
            Route {
                card: no_plan_card,
                auth: RouteAuth::OpenAiSiwc(Arc::new(tokio::sync::Mutex::new(no_plan_creds))),
                protocol: ApiFormat::OpenAiResponses,
            },
        ],
        token: "tok-siwc".into(),
        log: Some(log.clone()),
        proxy: Proxy::Env,
        classifier_prompt: None,
        web_search_model: None,
        web_fetch_model: None,
        haiku_explicit: false,
        compact_model: None,
        usage: None,
        agy_sidecar: false,
    })
    .unwrap();

    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::blocking::Client::builder().no_proxy().build().unwrap();

    // 1. 流式请求：验证 Bearer 认证、无 Codex 伪装头、session-id/thread-id 缓存亲和头、store=false/stream=true、system→developer
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-siwc")
        .header("x-claude-code-session-id", "siwc-sess-1")
        .json(&json!({
            "model": "cl-claude-siwc--gpt-6.2-sol",
            "system": "Be concise.",
            "max_tokens": 128,
            "temperature": 0.4,
            "top_p": 0.9,
            "stream": true,
            "messages": [
                {"role": "system", "content": "context"},
                {"role": "user", "content": "hello"}
            ]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let sse = r.text().unwrap();
    assert!(sse.contains("event: message_start"), "{sse}");
    assert!(sse.contains("event: message_stop"), "{sse}");

    let (path, headers, body) = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(path, "/openai-resp/v1/responses");
    assert_eq!(headers.get("authorization").and_then(|v| v.to_str().ok()), Some("Bearer siwc-access-secret"));
    assert_eq!(headers.get("session-id").and_then(|v| v.to_str().ok()), Some("siwc-sess-1"));
    assert_eq!(headers.get("thread-id").and_then(|v| v.to_str().ok()), Some("siwc-sess-1"));
    assert!(!headers.contains_key("x-claude-code-session-id"));
    assert!(headers.get("originator").is_none(), "SIWC 不应发送 Codex originator 头");
    assert!(headers.get("chatgpt-account-id").is_none(), "SIWC 不应发送 chatgpt-account-id 头");
    assert!(headers.get("x-codex-routing-hint").is_none(), "SIWC 不应发送 x-codex-routing-hint 头");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["instructions"], "Be concise.");
    assert!(body.get("max_output_tokens").is_none());
    assert!(body.get("temperature").is_none());
    assert!(body.get("top_p").is_none());
    assert_eq!(body["input"][0]["role"], "developer");

    // 2. 非流式请求：上游仍收到 stream=true，网关聚合为 Anthropic JSON
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-siwc")
        .json(&json!({
            "model": "cl-claude-siwc--gpt-6.2-sol",
            "stream": false,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().unwrap();
    assert_eq!(j["type"], "message");
    assert_eq!(j["role"], "assistant");

    // 3. 缺少 chatgpt.tokens.use.direct 权限时直接返回 401，不向上游发请求
    let before = seen.lock().unwrap().len();
    let r = http
        .post(format!("{base}/v1/messages"))
        .bearer_auth("tok-siwc")
        .json(&json!({
            "model": "cl-claude-siwc-noplan--gpt-6.2-sol",
            "stream": true,
            "messages": [{"role": "user", "content": "blocked"}]
        }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 401);
    let err_j: Value = r.json().unwrap();
    assert!(err_j["error"]["message"].as_str().unwrap_or_default().contains(PLAN_USAGE_SCOPE));
    assert_eq!(seen.lock().unwrap().len(), before);

    // 4. 登录卡在本地估算输入，不发起生成请求
    let body = json!({
        "model": "cl-claude-siwc--gpt-6.2-sol",
        "system": "Be concise.",
        "messages": [{"role": "user", "content": "你好"}],
        "tools": [{"name": "read", "input_schema": {"type": "object"}}]
    });
    let r = http
        .post(format!("{base}/v1/messages/count_tokens?beta=true"))
        .bearer_auth("tok-siwc")
        .json(&body)
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().unwrap(), json!({"input_tokens": clade_lib::rate_limit::estimate_request_tokens(&body)}));
    assert_eq!(seen.lock().unwrap().len(), before);

    let _ = std::fs::remove_file(&log);
}

#[test]
fn live_rate_limit_control_endpoint_updates_running_gateway_and_wakes_waiters() {
    use clade_lib::core::RateLimit;
    use clade_lib::gateway::{RateLimitUpdate, RATE_LIMIT_CONTROL_PATH};
    use clade_lib::monitor::{GatewayRegistration, MONITOR_TOKEN_HEADER};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    let seen: Seen = Default::default();
    let up_port = fake_upstream(seen);
    let mut c = card("dyn", up_port, Auth::Bearer, &[("m-live", 200_000)]);
    let pub_model = gateway::model_id(&c.id, &c.model_list[0]);

    let log_path = std::env::temp_dir().join(format!("clade-live-rl-{}.log", uuid::Uuid::new_v4()));
    let (gw_port, mon_token) = gateway::start_with_monitor_token(
        Config {
            routes: vec![Route {
                card: c.clone(),
                auth: RouteAuth::ApiKey("k".into()),
                protocol: ApiFormat::Anthropic,
            }],
            token: "tok-live".into(),
            log: Some(log_path.clone()),
            proxy: Proxy::Off,
            classifier_prompt: None,
            web_search_model: None,
            web_fetch_model: None,
            haiku_explicit: false,
            compact_model: None,
            usage: None,
            agy_sidecar: false,
        },
        false,
    )
    .unwrap();

    let cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
    let msg_url = format!("http://127.0.0.1:{gw_port}/v1/messages");
    let ctrl_url = format!("http://127.0.0.1:{gw_port}{RATE_LIMIT_CONTROL_PATH}");

    // 1. 鉴权失败返回 401，非法 0 值返回 400
    let r = cli
        .post(&ctrl_url)
        .header(MONITOR_TOKEN_HEADER, "wrong-token")
        .json(&json!({"cardId": "dyn", "rateLimit": {"rpm": 2}}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 401);

    let r = cli
        .post(&ctrl_url)
        .header(MONITOR_TOKEN_HEADER, &mon_token)
        .json(&json!({"cardId": "dyn", "rateLimit": {"rpm": 0}}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 400);

    // 2. 不存在的卡返回 200 matched=false
    let r = cli
        .post(&ctrl_url)
        .header(MONITOR_TOKEN_HEADER, &mon_token)
        .json(&json!({"cardId": "other-card", "rateLimit": {"rpm": 5}}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().unwrap();
    assert_eq!(body["matched"], false);

    // 3. 启动时无限速：连续 2 次请求瞬间完成
    let t0 = Instant::now();
    for _ in 0..2 {
        let r = cli
            .post(&msg_url)
            .bearer_auth("tok-live")
            .json(&json!({"model": pub_model, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.text();
    }
    assert!(t0.elapsed() < Duration::from_millis(200), "初始无限速耗时异常 {:?}", t0.elapsed());

    // 4. 运行期热更新：启用 min_interval_ms = 240ms
    let reg = GatewayRegistration {
        id: format!("gw-test-{gw_port}"),
        pid: std::process::id(),
        port: gw_port,
        monitor_token: mon_token.clone(),
        profile: "test".into(),
        project: String::new(),
        started_at: 0,
    };
    c.rate_limit = Some(RateLimit {
        min_interval_ms: Some(240),
        ..Default::default()
    });
    assert_eq!(
        gateway::notify_rate_limit_update_to(&[reg.clone()], &RateLimitUpdate::from_card(&c)),
        1
    );

    let t1 = Instant::now();
    for _ in 0..2 {
        let r = cli
            .post(&msg_url)
            .bearer_auth("tok-live")
            .json(&json!({"model": pub_model, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.text();
    }
    assert!(
        t1.elapsed() >= Duration::from_millis(210),
        "热更新启用 240ms 最小间隔后应立刻生效，实际 {:?}",
        t1.elapsed()
    );

    // 5. 清空后再设 5000ms 超长间隔，让第 2 个请求进入排队等待，随后热更新清空限速 → 等待者应立刻提前放行
    let clear = RateLimitUpdate {
        card_id: c.id.clone(),
        rate_limit: None,
        model_limits: HashMap::new(),
    };
    assert_eq!(gateway::notify_rate_limit_update_to(&[reg.clone()], &clear), 1);

    c.rate_limit = Some(RateLimit {
        min_interval_ms: Some(5000),
        ..Default::default()
    });
    assert_eq!(
        gateway::notify_rate_limit_update_to(&[reg.clone()], &RateLimitUpdate::from_card(&c)),
        1
    );
    let r = cli
        .post(&msg_url)
        .bearer_auth("tok-live")
        .json(&json!({"model": pub_model, "max_tokens": 16, "messages": [{"role": "user", "content": "first"}]}))
        .send()
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text();

    let msg_url_bg = msg_url.clone();
    let pub_model_bg = pub_model.clone();
    let handle = std::thread::spawn(move || {
        let bg_cli = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let start = Instant::now();
        let resp = bg_cli
            .post(&msg_url_bg)
            .bearer_auth("tok-live")
            .json(&json!({"model": pub_model_bg, "max_tokens": 16, "messages": [{"role": "user", "content": "second"}]}))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let _ = resp.text();
        start.elapsed()
    });

    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(gateway::notify_rate_limit_update_to(&[reg], &clear), 1);
    let waited = handle.join().unwrap();
    assert!(
        waited < Duration::from_millis(1200),
        "清空限速后正在等待的请求应立刻放行（远小于 5000ms），实际 {waited:?}"
    );

    // 6. 日志应记录热更新与限速等待
    std::thread::sleep(Duration::from_millis(60));
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    assert!(log_text.contains("rate_limit 热更新 card=dyn"), "日志未记录热更新：{log_text}");
    assert!(log_text.contains("rate_limit waited="), "日志未记录限速等待：{log_text}");
}



