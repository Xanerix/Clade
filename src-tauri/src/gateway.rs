//! 聚合模式的本地网关：在 clade 进程里起一个 HTTP 服务（127.0.0.1 随机端口），和 claude 同生同死。
//! /v1/models 发布所选各卡的模型（ID 是 cl-claude-<卡id>--<模型>），/v1/messages 按 ID 找到对应的卡，
//! 把模型名换回原名、换上这张卡的真 key 转发，默认实时转发。可按卡启用完整响应缓冲和有限重试。

mod buffered;

use crate::antigravity::{self, AntigravityCreds};
use crate::antigravity_sim;
use crate::convert;
use crate::core::{
    ApiFormat, Auth, Card, CardKind, CardModel, ClientHeaderPreset, PromptPolicy, RateLimit, CONTEXT_1M, SCRATCHPAD_PROMPT_PREFIX,
    SCRATCHPAD_PROMPT_SUFFIX,
};
use crate::monitor::{self, GatewayRegistration, MonitorEvent, MonitorHub, MONITOR_TOKEN_HEADER};
use crate::oauth;
use crate::openai_oauth::{self, OpenAiOAuthCreds};
use crate::openai_siwc::{self, OpenAiSiwcCreds};
use crate::rate_limit::{self, CombinedPermit, RouteRateLimiter};
use crate::usage_store::{self, AnthropicSseUsageTap, RecordInput};
use anyhow::{bail, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};

/// 网关本机控制端点：运行期热更新指定模型卡的限速配置（使用 `x-clade-monitor-token` 鉴权）
pub const RATE_LIMIT_CONTROL_PATH: &str = "/_clade/control/rate-limit";

/// 模型卡限速热更新请求体（由 GUI 保存模型卡后推送给本机所有活跃网关）
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitUpdate {
    pub card_id: String,
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    #[serde(default)]
    pub model_limits: HashMap<String, RateLimit>,
}

impl RateLimitUpdate {
    pub fn from_card(card: &Card) -> Self {
        if card.kind == CardKind::Official {
            return Self {
                card_id: card.id.clone(),
                rate_limit: None,
                model_limits: HashMap::new(),
            };
        }
        let model_limits = card
            .model_list
            .iter()
            .filter_map(|m| {
                m.rate_limit
                    .clone()
                    .and_then(|r| r.normalized())
                    .map(|rl| (m.id.clone(), rl))
            })
            .collect();
        Self {
            card_id: card.id.clone(),
            rate_limit: card.rate_limit.clone().and_then(|r| r.normalized()),
            model_limits,
        }
    }
}

fn format_rate_limit_brief(rl: Option<&RateLimit>) -> String {
    let Some(rl) = rl else {
        return "none".into();
    };
    let mut parts = Vec::new();
    if let Some(v) = rl.rpm {
        parts.push(format!("rpm={v}"));
    }
    if let Some(v) = rl.tpm {
        parts.push(format!("tpm={v}"));
    }
    if let Some(v) = rl.max_concurrency {
        parts.push(format!("conc={v}"));
    }
    if let Some(v) = rl.min_interval_ms {
        parts.push(format!("interval={v}ms"));
    }
    if parts.is_empty() { "none".into() } else { parts.join(",") }
}

/// 将指定模型卡的最新限速推送给本机所有运行中的聚合网关（best-effort，不阻塞也不会因旧版/已退出网关报错）。
/// 返回成功响应的网关数量。
pub fn notify_rate_limit_update(card: &Card) -> usize {
    let regs = monitor::discover_gateways();
    if regs.is_empty() {
        return 0;
    }
    let payload = RateLimitUpdate::from_card(card);
    notify_rate_limit_update_to(&regs, &payload)
}

/// 将限速更新推送给指定的网关注册列表（便于单元测试脱离本机 `~/.clade/run` 独立验证）。
pub fn notify_rate_limit_update_to(regs: &[GatewayRegistration], payload: &RateLimitUpdate) -> usize {
    if regs.is_empty() {
        return 0;
    }
    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_millis(400))
        .timeout(Duration::from_millis(1200))
        .build()
    else {
        return 0;
    };
    let send_one = |reg: &GatewayRegistration| -> bool {
        let url = format!("http://127.0.0.1:{}{}", reg.port, RATE_LIMIT_CONTROL_PATH);
        client
            .post(&url)
            .header(MONITOR_TOKEN_HEADER, &reg.monitor_token)
            .json(payload)
            .send()
            .is_ok_and(|resp| resp.status().is_success())
    };
    if regs.len() == 1 {
        return usize::from(send_one(&regs[0]));
    }
    std::thread::scope(|s| {
        let handles: Vec<_> = regs.iter().map(|reg| s.spawn(move || send_one(reg))).collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .filter(|&ok| ok)
            .count()
    })
}

/// 用量采集上下文（跟随每次聚合会话传给网关；None 表示关闭写库，如网关单元测试）
#[derive(Debug, Clone)]
pub struct UsageContext {
    pub profile: String,
    pub project: String,
    /// 指定数据库路径；None 时使用默认 `~/.clade/usage.db`
    pub db_path: Option<PathBuf>,
}

pub enum RouteAuth {
    ApiKey(String),
    OpenAiOAuth(Arc<tokio::sync::Mutex<OpenAiOAuthCreds>>),
    OpenAiSiwc(Arc<tokio::sync::Mutex<OpenAiSiwcCreds>>),
    Antigravity(Arc<tokio::sync::Mutex<AntigravityCreds>>),
    AiStudio(Arc<crate::aistudio::AiStudioRoute>),
}

pub struct Route {
    pub card: Card,
    pub auth: RouteAuth,
    pub protocol: ApiFormat,
}

impl Route {
    fn api_key(&self) -> &str {
        match &self.auth {
            RouteAuth::ApiKey(k) => k,
            RouteAuth::OpenAiOAuth(_)
            | RouteAuth::OpenAiSiwc(_)
            | RouteAuth::Antigravity(_)
            | RouteAuth::AiStudio(_) => "",
        }
    }
}

pub struct Config {
    pub routes: Vec<Route>,
    /// claude 拿到的随机 token，请求必须带上它
    pub token: String,
    /// 每次启动覆盖
    pub log: Option<PathBuf>,
    /// 访问上游用的代理，和 claude 进程拿到的代理变量一致
    pub proxy: Proxy,
    /// 非空时拦截 auto 模式分类器请求，将 ~14 万字符的默认 system 提示词替换为该文本
    pub classifier_prompt: Option<String>,
    /// 可选的联网搜索改路由目标 `(card_id, model_id)`：命中纯托管 `web_search_*` 请求时改发到该卡与模型
    pub web_search_model: Option<(String, String)>,
    /// 可选的网页抓取改路由目标 `(card_id, model_id)`：命中 Claude Code `WebFetch` 总结请求时改发到该卡与模型
    pub web_fetch_model: Option<(String, String)>,
    /// profile 是否显式指定了 Haiku 模型位；为 false 时未配置 `web_fetch_model` 的 WebFetch 请求跟随当前会话活跃模型而非启动默认主模型
    pub haiku_explicit: bool,
    /// 可选的上下文压缩改路由目标 `(card_id, model_id)`：命中 `/compact` 请求时改发到该卡与模型
    pub compact_model: Option<(String, String)>,
    /// 实时用量采集上下文（None 时不写入 usage.db）
    pub usage: Option<UsageContext>,
    /// 是否启动 Go sidecar 转发 Antigravity 上游请求（TLS 指纹与请求头对齐真实 agy）
    pub agy_sidecar: bool,
}

pub enum Proxy {
    /// 读进程环境的 HTTP(S)_PROXY（reqwest 默认行为，主要用于网关隔离测试）
    Env,
    /// 环境变量优先，无则按目标 URL 严格跟随 Windows 系统代理（静态代理 / PAC / WPAD）
    System,
    /// 不走代理
    Off,
    /// 指定 http / https 两个代理，NO_PROXY 照样读环境
    Set { http: String, https: String },
}

/// 网关发布给 claude 的模型 ID。ID 里要有 claude 才进 /model 选择器，又不能以 claude- 开头（会被当成官方模型）。
/// 窗口达到 1M 的加 [1m]：claude 按 1M 算，发请求前会自己去掉这个后缀。
pub fn model_id(card: &str, m: &CardModel) -> String {
    let suffix = if m.context >= CONTEXT_1M { "[1m]" } else { "" };
    format!("cl-claude-{card}--{}{suffix}", m.id)
}

/// /model 里的卡名、窗口与所选服务档位。
pub fn model_description(card: &Card, m: &CardModel) -> String {
    let name = if card.name.is_empty() { &card.id } else { &card.name };
    let context = if m.context >= CONTEXT_1M { " · 1M" } else { "" };
    let speed = if card.codex_fast(&m.id) { " · Fast" } else { "" };
    format!("{name}{context}{speed}")
}

/// claude 加 [1m] 时会带上这个 Anthropic 专用的 beta 头，转发前去掉
const BETA_1M: &str = "context-1m-2025-08-07";

/// 拼接 OpenAI Chat Completions 上游地址：
/// base_url 去末尾 / 后，已以 /chat/completions 结尾直接用，已以 /v1 结尾补 /chat/completions，否则补 /v1/chat/completions。
pub fn openai_chat_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// 拼接 OpenAI Responses 上游地址：
/// base_url 去末尾 / 后，已以 /responses 结尾直接用，已以 /v1 结尾补 /responses，否则补 /v1/responses。
pub fn openai_responses_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/responses") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    }
}

/// 拼接 Gemini Native 上游地址：
/// base_url 去末尾 / 后，已以 /v1beta、/v1 或 Vertex 的 /publishers/google 结尾时直接拼 /models/<model>:<action>，保留项目和区域，否则补 /v1beta。
pub fn gemini_url(base_url: &str, model: &str, stream: bool) -> String {
    let base = base_url.trim_end_matches('/');
    let model = model.strip_prefix("models/").unwrap_or(model);
    let action = if stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
    if base.ends_with("/v1beta") || base.ends_with("/v1") || base.ends_with("/publishers/google") {
        format!("{base}/models/{model}:{action}")
    } else {
        format!("{base}/v1beta/models/{model}:{action}")
    }
}

/// 从完整 URL 提取路径部分（不含 host 和 query），用于日志。
fn url_path(url: &str) -> &str {
    let without_query = url.split('?').next().unwrap_or(url);
    match without_query.find("://") {
        Some(i) => match without_query[i + 3..].find('/') {
            Some(j) => &without_query[i + 3 + j..],
            None => "/",
        },
        None => without_query,
    }
}

/// 这些头不原样转发：认证换成卡的 key，逐跳头与长度由 HTTP 库处理；accept-encoding 交给 reqwest 或 SSE identity 统一处理。
const SKIP_REQ: &[&str] = &[
    "host",
    "authorization",
    "x-api-key",
    "content-length",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
    "accept-encoding",
];
const SKIP_RESP: &[&str] = &[
    "content-length",
    "content-encoding",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// 单请求体最大允许 128 MiB，既兼容超大 1M 上下文与多张截图，又避免恶意/异常请求 OOM。
const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024 * 1024;
/// 流式读取上游单个 chunk 的最大空闲超时，防止上游半开连接叠加 8s ping 永久挂死并锁死并发槽位。
const UPSTREAM_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// 提取 `Connection` 头中按 RFC 9110 §7.6.1 声明的动态逐跳字段名（小写）。
fn collect_connection_drop_headers(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for val in headers.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for tok in s.split(',') {
                let t = tok.trim();
                if !t.is_empty() {
                    out.push(t.to_ascii_lowercase());
                }
            }
        }
    }
    out
}

fn should_skip_req_header(name: &str, conn_drops: &[String]) -> bool {
    SKIP_REQ.contains(&name) || conn_drops.iter().any(|d| d == name)
}

/// 发往非 Anthropic 上游（OpenAI / Gemini）时额外剔除 Claude Code / Anthropic 专属指纹头与 content-type。
fn should_skip_non_anthropic_req_header(name: &str, conn_drops: &[String]) -> bool {
    should_skip_req_header(name, conn_drops)
        || name == "content-type"
        || name == "x-app"
        || name.starts_with("anthropic-")
        || name.starts_with("x-stainless-")
        || name.starts_with("x-claude-")
}

/// 只匹配客户端标识，不动协议、认证、会话及线程头。
fn is_client_identity(name: &str) -> bool {
    matches!(name, "user-agent" | "x-app" | "originator" | "version" | "x-goog-api-client")
        || name.starts_with("x-stainless-")
}

/// 模型列表没有入站头和模型名，使用相同预设的默认标识。
pub(crate) fn client_identity_headers(preset: ClientHeaderPreset, incoming: &HeaderMap, model: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    match preset {
        ClientHeaderPreset::ClaudeCode => {
            let ua = incoming.get(header::USER_AGENT)
                .filter(|v| v.as_bytes().starts_with(b"claude-cli/"))
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("claude-cli/2.1.348 (external, cli)"));
            headers.insert(header::USER_AGENT, ua);
            headers.insert("x-app", HeaderValue::from_static("cli"));
            for name in ["x-stainless-lang", "x-stainless-package-version", "x-stainless-os", "x-stainless-arch",
                         "x-stainless-runtime", "x-stainless-runtime-version"] {
                if let Some(value) = incoming.get(name) {
                    headers.insert(name, value.clone());
                }
            }
        }
        ClientHeaderPreset::CodexCli => {
            headers.insert(header::USER_AGENT, HeaderValue::from_static(openai_oauth::USER_AGENT));
            headers.insert("originator", HeaderValue::from_static(openai_oauth::ORIGINATOR));
            headers.insert("version", HeaderValue::from_static(openai_oauth::CLIENT_VERSION));
        }
        ClientHeaderPreset::GeminiCli => {
            let model = if model.is_empty() || !model.bytes().all(|b| b.is_ascii_graphic()) { "auto" } else { model };
            let ua = format!("GeminiCLI/0.74.1/{model} (win32; x64; terminal)");
            headers.insert(header::USER_AGENT, HeaderValue::from_str(&ua).expect("模型名已限制为可见 ASCII"));
            headers.insert("x-goog-api-client", HeaderValue::from_static("google-genai-sdk/1.30.0"));
        }
        ClientHeaderPreset::Minimal => {}
    }
    headers
}

fn api_request_headers(route: &Route, incoming: &HeaderMap, model: &str, stream: bool) -> HeaderMap {
    let conn_drops = collect_connection_drop_headers(incoming);
    let anthropic = route.protocol == ApiFormat::Anthropic;
    let preset = route.card.client_header_preset.filter(|_| route.card.kind == CardKind::Api);
    let mut headers = HeaderMap::new();
    for (k, val) in incoming {
        let name = k.as_str();
        let skip = if anthropic {
            should_skip_req_header(name, &conn_drops)
        } else {
            should_skip_non_anthropic_req_header(name, &conn_drops)
                || (route.protocol == ApiFormat::GeminiNative && name == "x-goog-api-key")
        };
        if skip || (preset.is_some() && is_client_identity(name)) {
            continue;
        }
        if name == "anthropic-beta" {
            let kept: Vec<&str> = val
                .to_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|b| *b != BETA_1M && !b.is_empty())
                .collect();
            if !kept.is_empty()
                && let Ok(hv) = HeaderValue::from_str(&kept.join(","))
            {
                headers.append(k, hv);
            }
            continue;
        }
        headers.append(k, val.clone());
    }
    if let Some(preset) = preset {
        let identity = client_identity_headers(preset, incoming, model);
        for (k, val) in &identity {
            if !should_skip_req_header(k.as_str(), &conn_drops) {
                headers.insert(k, val.clone());
            }
        }
    }
    if anthropic {
        if stream {
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        }
    } else {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if stream {
            set_sse_headers(&mut headers);
        }
        if route.protocol == ApiFormat::OpenAiResponses {
            // 缓存路由使用原始会话与子线程标识，显式目标头优先。
            fill_codex_session_headers(incoming, &conn_drops, &mut headers);
        }
    }
    headers
}

fn should_skip_resp_header(name: &str, conn_drops: &[String]) -> bool {
    SKIP_RESP.contains(&name) || conn_drops.iter().any(|d| d == name)
}

/// 按代理配置和可选总超时构建 reqwest::Client（网关上游、OAuth 刷新、拉取模型、查额度共用）。
pub fn build_http_client(proxy: &Proxy, timeout: Option<Duration>) -> Result<reqwest::Client> {
    build_http_client_with(proxy, timeout, false)
}

/// 同 [`build_http_client`]，`http1_only` 用于 Antigravity 上游（真实 agy 的 ALPN 只协商 http/1.1）。
pub fn build_http_client_with(
    proxy: &Proxy,
    timeout: Option<Duration>,
    http1_only: bool,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .pool_idle_timeout(Some(Duration::from_secs(30)))
        .pool_max_idle_per_host(16);
    if http1_only {
        builder = builder.http1_only();
    }
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder = match proxy {
        Proxy::Env => builder,
        Proxy::System => builder
            .no_proxy()
            .proxy(reqwest::Proxy::custom(|url| crate::core::resolve_auto_proxy_for_url(url))),
        Proxy::Off => builder.no_proxy(),
        Proxy::Set { http, https } => builder
            .no_proxy()
            .proxy(reqwest::Proxy::http(http)?.no_proxy(reqwest::NoProxy::from_env()))
            .proxy(reqwest::Proxy::https(https)?.no_proxy(reqwest::NoProxy::from_env())),
    };
    Ok(builder.build()?)
}

/// sidecar 访问上游时用的代理地址（None 表示直连），并补齐 http:// 协议头。
pub(crate) fn sidecar_proxy(proxy: &Proxy) -> Option<String> {
    let raw = match proxy {
        Proxy::Off => None,
        Proxy::Env => std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .ok(),
        Proxy::System => {
            let url = reqwest::Url::parse("https://daily-cloudcode-pa.googleapis.com/").ok()?;
            crate::core::resolve_auto_proxy_for_url(&url)
        }
        Proxy::Set { https, .. } => Some(https.clone()),
    };
    raw.and_then(|s| crate::core::normalize_http_proxy(&s))
}

struct Gateway {
    routes: Vec<Route>,
    /// 每张模型卡对应的主动速率限制器（含卡级与模型级覆写，下标与 routes 一致，支持运行期热更新）
    limiters: Vec<RouteRateLimiter>,
    /// 去掉 [1m] 的发布 ID -> (第几张卡, 上游模型名)
    models: HashMap<String, (usize, String)>,
    token: String,
    /// 转发上游请求用：只设连接超时，不设总时长（流式响应可能持续很久）
    client: reqwest::Client,
    /// Antigravity 上游专用：只走 HTTP/1.1（真实 agy 的 ALPN 只协商 http/1.1）
    agy_client: reqwest::Client,
    /// Antigravity OAuth 刷新专用：启用 sidecar 时直连本机 sidecar，否则按 http1_only 走代理，带 30 秒总超时
    agy_oauth_client: reqwest::Client,
    /// Antigravity 上游的 Go 转发进程；None 时回退为 reqwest 直连
    agy_sidecar: Option<crate::agy_sidecar::AgySidecar>,
    /// Antigravity 会话级 cascade / trajectory / step
    agy_sessions: antigravity_sim::SessionRegistry,
    /// OAuth 刷新 token 专用：带 30 秒总超时，避免持锁刷新时卡死整张卡的请求
    oauth_client: reqwest::Client,
    /// 非空时替换 auto 模式分类器请求的 system 提示词
    classifier_prompt: Option<String>,
    /// 命中纯托管 `web_search_*` 请求时改路由的目标 `(第几张卡, 上游模型名)`
    web_search_route: Option<(usize, String)>,
    /// 命中 Claude Code `WebFetch` 网页总结请求时改路由的目标 `(第几张卡, 上游模型名)`
    web_fetch_route: Option<(usize, String)>,
    /// profile 是否显式指定了 Haiku 模型位
    haiku_explicit: bool,
    /// 当前会话最近一次主对话使用的 `(第几张卡, 上游模型名)`（供未配置 web_fetch/haiku 时跟踪 `/model` 切换）
    active_model: RwLock<Option<(usize, String)>>,
    /// 命中 `/compact` 上下文压缩请求时改路由的目标 `(第几张卡, 上游模型名)`
    compact_route: Option<(usize, String)>,
    usage: Option<UsageContext>,
    /// 异步非阻塞日志发送端（独立后台写线程 + BufWriter，不阻塞 Tokio worker）。
    log: Option<std::sync::mpsc::SyncSender<String>>,
    monitor: Arc<MonitorHub>,
}

/// 启动独立的带缓冲日志写线程，将同步磁盘 I/O 移出 Tokio worker 线程。
fn spawn_log_writer(file: File) -> std::sync::mpsc::SyncSender<String> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<String>(2048);
    std::thread::spawn(move || {
        let mut writer = std::io::BufWriter::new(file);
        while let Ok(first) = rx.recv() {
            let _ = writer.write_all(first.as_bytes());
            // 合并同一时刻排队的其余日志行再一次性 flush，减少系统调用
            while let Ok(more) = rx.try_recv() {
                let _ = writer.write_all(more.as_bytes());
            }
            let _ = writer.flush();
        }
    });
    tx
}

impl Gateway {
    #[cfg(test)]
    fn new(cfg: Config) -> Result<Self> {
        let gid = format!("gw-{}-0", std::process::id());
        let token = uuid::Uuid::new_v4().simple().to_string();
        Self::new_with_monitor(cfg, gid, token)
    }

    fn new_with_monitor(cfg: Config, gateway_id: String, monitor_token: String) -> Result<Self> {
        let mut models = HashMap::new();
        for (i, r) in cfg.routes.iter().enumerate() {
            for m in &r.card.model_list {
                let id = model_id(&r.card.id, m).trim_end_matches("[1m]").to_string();
                if models.insert(id.clone(), (i, m.id.clone())).is_some() {
                    bail!("网关模型 ID 冲突：{id}");
                }
            }
        }
        let web_search_route = match cfg.web_search_model {
            Some((card_id, model)) => {
                let Some(idx) = cfg.routes.iter().position(|r| r.card.id == card_id) else {
                    bail!("联网搜索模型卡 {card_id} 不在网关路由里");
                };
                if !cfg.routes[idx].card.model_list.iter().any(|m| m.id == model) {
                    bail!("联网搜索模型 {model} 不在卡 {card_id} 的模型清单里");
                }
                Some((idx, model))
            }
            None => None,
        };
        let web_fetch_route = match cfg.web_fetch_model {
            Some((card_id, model)) => {
                let Some(idx) = cfg.routes.iter().position(|r| r.card.id == card_id) else {
                    bail!("网页抓取模型卡 {card_id} 不在网关路由里");
                };
                if !cfg.routes[idx].card.model_list.iter().any(|m| m.id == model) {
                    bail!("网页抓取模型 {model} 不在卡 {card_id} 的模型清单里");
                }
                Some((idx, model))
            }
            None => None,
        };
        let compact_route = match cfg.compact_model {
            Some((card_id, model)) => {
                let Some(idx) = cfg.routes.iter().position(|r| r.card.id == card_id) else {
                    bail!("上下文压缩模型卡 {card_id} 不在网关路由里");
                };
                if !cfg.routes[idx].card.model_list.iter().any(|m| m.id == model) {
                    bail!("上下文压缩模型 {model} 不在卡 {card_id} 的模型清单里");
                }
                Some((idx, model))
            }
            None => None,
        };
        let log = match cfg.log {
            Some(p) => Some(spawn_log_writer(open_log(&p)?)),
            None => None,
        };
        let client = build_http_client(&cfg.proxy, None)?;
        let oauth_client = build_http_client(&cfg.proxy, Some(oauth::OAUTH_HTTP_TIMEOUT))?;
        let agy_sidecar = if cfg.agy_sidecar {
            match crate::agy_sidecar::AgySidecar::start(sidecar_proxy(&cfg.proxy).as_deref()) {
                Ok(s) => {
                    if let Some(tx) = &log {
                        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                        let _ = tx.try_send(format!("{now} agy sidecar 已启动 port={}\n", s.port()));
                    }
                    Some(s)
                }
                Err(e) => {
                    if let Some(tx) = &log {
                        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                        let _ = tx.try_send(format!("{now} agy sidecar 启动失败，回退直连：{e}\n"));
                    }
                    None
                }
            }
        } else {
            None
        };
        // 启用本机 sidecar 时 agy_client / agy_oauth_client 直连 127.0.0.1（不走外部代理，避免回环或双重代理），由 sidecar 自己走代理连上游。
        let agy_proxy = if agy_sidecar.is_some() { &Proxy::Off } else { &cfg.proxy };
        let agy_client = build_http_client_with(agy_proxy, None, true)?;
        let agy_oauth_client = build_http_client_with(agy_proxy, Some(oauth::OAUTH_HTTP_TIMEOUT), true)?;
        let classifier_prompt = cfg
            .classifier_prompt
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let (mon_profile, mon_project) = match &cfg.usage {
            Some(u) => (u.profile.clone(), u.project.clone()),
            None => (String::new(), String::new()),
        };
        let monitor = Arc::new(MonitorHub::new(gateway_id, mon_profile, mon_project, monitor_token));
        let limiters = cfg
            .routes
            .iter()
            .map(|r| RouteRateLimiter::from_card(&r.card))
            .collect();
        Ok(Self {
            routes: cfg.routes,
            limiters,
            models,
            token: cfg.token,
            client,
            agy_client,
            agy_oauth_client,
            agy_sidecar,
            agy_sessions: antigravity_sim::SessionRegistry::default(),
            oauth_client,
            classifier_prompt,
            web_search_route,
            web_fetch_route,
            haiku_explicit: cfg.haiku_explicit,
            active_model: RwLock::new(None),
            compact_route,
            usage: cfg.usage,
            log,
            monitor,
        })
    }

    fn log(&self, line: &str) {
        if let Some(tx) = &self.log {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = tx.try_send(format!("{now} {line}\n"));
        }
    }

    /// Antigravity 上游实际请求 URL：走 sidecar 时指向本机，并返回需要附带的 X-Clade-Upstream。
    fn agy_endpoint(&self, upstream_base: &str, path: &str) -> (String, Option<String>) {
        match &self.agy_sidecar {
            Some(s) => (
                format!("http://127.0.0.1:{}{}", s.port(), path),
                Some(upstream_base.to_string()),
            ),
            None => (format!("{}{}", upstream_base.trim_end_matches('/'), path), None),
        }
    }

    fn agy_sidecar_token(&self) -> Option<&str> {
        self.agy_sidecar.as_ref().map(crate::agy_sidecar::AgySidecar::token)
    }

    fn agy_sidecar_target(&self) -> Option<antigravity::SidecarTarget> {
        self.agy_sidecar.as_ref().map(antigravity::SidecarTarget::from_sidecar)
    }

    fn authorized(&self, h: &HeaderMap) -> bool {
        let get = |k| h.get(k).and_then(|v: &HeaderValue| v.to_str().ok());
        get(header::AUTHORIZATION).and_then(|v| v.strip_prefix("Bearer ")) == Some(self.token.as_str())
            || get(header::HeaderName::from_static("x-api-key")) == Some(self.token.as_str())
    }

    fn list_models(&self) -> Response {
        let data: Vec<Value> = self
            .routes
            .iter()
            .flat_map(|r| {
                r.card.model_list.iter().map(|m| {
                    json!({
                        "type": "model",
                        "id": model_id(&r.card.id, m),
                        "display_name": m.id,
                        "description": model_description(&r.card, m),
                        "created_at": "1970-01-01T00:00:00Z",
                    })
                })
            })
            .collect();
        Json(json!({ "data": data, "has_more": false })).into_response()
    }
}

/// 打开日志并覆盖旧内容，不让别的进程同时写（读和删可以）。同一个 profile 同时开了多个会话时，
/// 被占用就依次换成 -2、-3……，空出来的编号下次再用，所以文件数不超过同时开的会话数。
fn open_log(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ_DELETE: u32 = 0x1 | 0x4;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const MAX_LOG_SLOTS: u32 = 256;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut n = 1;
    loop {
        let p = if n == 1 { path.to_path_buf() } else { path.with_file_name(format!("{stem}-{n}{ext}")) };
        match OpenOptions::new().write(true).create(true).truncate(true).share_mode(FILE_SHARE_READ_DELETE).open(&p) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && n < MAX_LOG_SLOTS => n += 1,
            r => return Ok(r?),
        }
    }
}

/// Anthropic 格式的错误响应，claude 会把 message 显示出来
fn api_error(status: StatusCode, kind: &str, msg: String) -> Response {
    (status, Json(json!({ "type": "error", "error": { "type": kind, "message": msg } }))).into_response()
}

/// 实时监控单次请求上下文（仅在有订阅者时创建，平时为 None、零分配开销）。
#[derive(Clone)]
struct TraceHandle {
    hub: Arc<MonitorHub>,
    trace_id: String,
    start: Instant,
    next_round: Arc<AtomicU32>,
}

impl TraceHandle {
    #[allow(clippy::too_many_arguments)]
    fn start(
        hub: Arc<MonitorHub>,
        start: Instant,
        method: &str,
        path: &str,
        query: Option<String>,
        requested_model: String,
        upstream_model: String,
        card_id: String,
        card_name: String,
        protocol: String,
        is_classifier: bool,
        is_streaming: bool,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Self {
        let trace_id = format!("tr-{}", uuid::Uuid::new_v4().simple());
        let client_body_bytes = body.len();
        let client_body = String::from_utf8_lossy(body).into_owned();
        hub.emit(MonitorEvent::RequestStart {
            trace_id: trace_id.clone(),
            gateway_id: hub.gateway_id.clone(),
            profile: hub.profile.clone(),
            project: hub.project.clone(),
            timestamp_ms: monitor::now_millis(),
            method: method.to_string(),
            path: path.to_string(),
            query,
            requested_model,
            upstream_model,
            card_id,
            card_name,
            protocol,
            is_classifier,
            is_streaming,
            client_headers: monitor::sanitize_headers(headers),
            client_body,
            client_body_bytes,
            client_body_truncated: false,
        });
        Self {
            hub,
            trace_id,
            start,
            next_round: Arc::new(AtomicU32::new(0)),
        }
    }

    fn rate_limit_wait(&self, waited_ms: u64) {
        self.hub.emit(MonitorEvent::RateLimitWait {
            trace_id: self.trace_id.clone(),
            timestamp_ms: monitor::now_millis(),
            waited_ms,
        });
    }

    fn upstream_request(&self, method: &str, url: &str, headers: &HeaderMap, body: &[u8], stage: &str) -> u32 {
        self.upstream_request_ordered(method, url, monitor::sanitize_headers(headers), body, stage)
    }

    fn upstream_request_ordered(
        &self,
        method: &str,
        url: &str,
        headers: Vec<(String, String)>,
        body: &[u8],
        stage: &str,
    ) -> u32 {
        let round = self.next_round.fetch_add(1, Ordering::Relaxed) + 1;
        let body_bytes = body.len();
        let text = String::from_utf8_lossy(body).into_owned();
        let sanitized = headers
            .into_iter()
            .map(|(k, v)| {
                let sv = monitor::sanitize_header_value(&k, &v);
                (k, sv)
            })
            .collect();
        self.hub.emit(MonitorEvent::UpstreamRequest {
            trace_id: self.trace_id.clone(),
            round,
            stage: stage.to_string(),
            timestamp_ms: monitor::now_millis(),
            method: method.to_string(),
            url: url.to_string(),
            headers: sanitized,
            body: text,
            body_bytes,
            body_truncated: false,
        });
        round
    }

    fn upstream_response_head(&self, round: u32, status: u16, headers: &HeaderMap) {
        self.hub.emit(MonitorEvent::UpstreamResponseHead {
            trace_id: self.trace_id.clone(),
            round,
            timestamp_ms: monitor::now_millis(),
            status,
            headers: monitor::sanitize_headers(headers),
            elapsed_ms: self.start.elapsed().as_millis() as u64,
        });
    }

    fn upstream_response_body(&self, round: u32, bytes: &[u8]) {
        let chunk_bytes = bytes.len();
        let chunk = String::from_utf8_lossy(bytes).into_owned();
        self.hub.emit(MonitorEvent::UpstreamResponseChunk {
            trace_id: self.trace_id.clone(),
            round,
            timestamp_ms: monitor::now_millis(),
            chunk,
            chunk_bytes,
            truncated: false,
        });
    }

    fn upstream_response_chunk(&self, round: u32, chunk: &[u8], cap: &mut monitor::Utf8ChunkCapturer) {
        let chunk_bytes = chunk.len();
        let text = cap.push(chunk);
        self.hub.emit(MonitorEvent::UpstreamResponseChunk {
            trace_id: self.trace_id.clone(),
            round,
            timestamp_ms: monitor::now_millis(),
            chunk: text,
            chunk_bytes,
            truncated: false,
        });
    }

    fn flush_upstream_response_chunks(&self, round: u32, cap: &mut monitor::Utf8ChunkCapturer) {
        if let Some(text) = cap.flush() {
            self.hub.emit(MonitorEvent::UpstreamResponseChunk {
                trace_id: self.trace_id.clone(),
                round,
                timestamp_ms: monitor::now_millis(),
                chunk: text,
                chunk_bytes: 0,
                truncated: false,
            });
        }
    }

    fn client_response_head(&self, status: u16, headers: &HeaderMap) {
        self.hub.emit(MonitorEvent::ClientResponseHead {
            trace_id: self.trace_id.clone(),
            timestamp_ms: monitor::now_millis(),
            status,
            headers: monitor::sanitize_headers(headers),
            elapsed_ms: self.start.elapsed().as_millis() as u64,
        });
    }

    fn client_response_chunk(&self, chunk: &[u8], cap: &mut monitor::Utf8ChunkCapturer) {
        let chunk_bytes = chunk.len();
        let text = cap.push(chunk);
        self.hub.emit(MonitorEvent::ClientResponseChunk {
            trace_id: self.trace_id.clone(),
            timestamp_ms: monitor::now_millis(),
            chunk: text,
            chunk_bytes,
            truncated: false,
        });
    }

    fn flush_client_response_chunks(&self, cap: &mut monitor::Utf8ChunkCapturer) {
        if let Some(text) = cap.flush() {
            self.hub.emit(MonitorEvent::ClientResponseChunk {
                trace_id: self.trace_id.clone(),
                timestamp_ms: monitor::now_millis(),
                chunk: text,
                chunk_bytes: 0,
                truncated: false,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        status: u16,
        first_token_ms: Option<u64>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
        error: Option<String>,
    ) {
        self.hub.emit(MonitorEvent::RequestEnd {
            trace_id: self.trace_id.clone(),
            timestamp_ms: monitor::now_millis(),
            status,
            elapsed_ms: self.start.elapsed().as_millis() as u64,
            first_token_ms,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            error,
        });
    }
}

/// 透传上游字节流，同时在开启监控时异步拷贝增量块发往监控订阅者。
fn tap_upstream_stream<S, E>(
    stream: S,
    trace: Option<TraceHandle>,
    round: u32,
) -> impl Stream<Item = Result<Bytes, E>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    async_stream::stream! {
        let mut inner = Box::pin(stream);
        let mut cap = monitor::Utf8ChunkCapturer::default();
        while let Some(item) = inner.next().await {
            if let (Ok(bytes), Some(t)) = (&item, &trace) {
                t.upstream_response_chunk(round, bytes, &mut cap);
            }
            yield item;
        }
        if let Some(t) = &trace {
            t.flush_upstream_response_chunks(round, &mut cap);
        }
    }
}

/// 在后台线程起网关，返回端口。线程跟着进程走，claude 退出、clade 退出时一起结束。
pub fn start(cfg: Config) -> Result<u16> {
    // 真实会话（usage.db_path == None）才写入 ~/.clade/run/，隔离测试不污染本机运行目录
    let register = cfg.usage.as_ref().is_some_and(|u| u.db_path.is_none());
    Ok(start_with_monitor_token(cfg, register)?.0)
}

/// 启动网关并返回 `(端口, 监控专用 token)`；`register = true` 时在 `~/.clade/run/` 登记供 GUI 自动发现。
pub fn start_with_monitor_token(cfg: Config, register: bool) -> Result<(u16, String)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let pid = std::process::id();
    let gateway_id = format!("gw-{pid}-{port}");
    let monitor_token = uuid::Uuid::new_v4().simple().to_string();
    let gw = Arc::new(Gateway::new_with_monitor(cfg, gateway_id.clone(), monitor_token.clone())?);
    if register {
        let reg = GatewayRegistration {
            id: gateway_id,
            pid,
            port,
            monitor_token: monitor_token.clone(),
            profile: gw.monitor.profile.clone(),
            project: gw.monitor.project.clone(),
            started_at: monitor::now_millis(),
        };
        if let Err(e) = monitor::register_gateway(&reg) {
            gw.log(&format!("登记实时监控实例失败：{e}"));
        }
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;
    std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("网关监听失败");
            let app = Router::new().fallback(handle).with_state(gw);
            axum::serve(listener, app).await.expect("网关异常退出");
        })
    });
    Ok((port, monitor_token))
}

fn monitor_stream_response(gw: Arc<Gateway>) -> Response {
    let (mut rx, guard) = gw.monitor.subscribe();
    let stream = async_stream::stream! {
        let _guard = guard;
        yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"event: ready\ndata: {\"ok\":true}\n\n"));
        let mut keepalive = tokio::time::interval(Duration::from_secs(15));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await;
        loop {
            tokio::select! {
                res = rx.recv() => match res {
                    Ok(ev) => {
                        if let Ok(json) = serde_json::to_string(&ev) {
                            yield Ok(Bytes::from(format!("data: {json}\n\n")));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = keepalive.tick() => {
                    yield Ok(Bytes::from_static(b": keepalive\n\n"));
                }
            }
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// 辅助记录非 `/v1/messages`（如 `/v1/models`、401、404）的简短监控事件。
async fn record_simple_response(
    gw: &Gateway,
    start: Instant,
    method: &Method,
    path: &str,
    query: Option<String>,
    req_headers: &HeaderMap,
    resp: Response,
) -> Response {
    if !gw.monitor.is_active() {
        return resp;
    }
    let trace = TraceHandle::start(
        gw.monitor.clone(),
        start,
        method.as_str(),
        path,
        query,
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        "gateway".into(),
        false,
        false,
        req_headers,
        &[],
    );
    let status = resp.status().as_u16();
    let (parts, body) = resp.into_parts();
    trace.client_response_head(status, &parts.headers);
    let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    if !bytes.is_empty() {
        let mut cap = monitor::Utf8ChunkCapturer::default();
        trace.client_response_chunk(&bytes, &mut cap);
        trace.flush_client_response_chunks(&mut cap);
    }
    let err = if status >= 400 {
        Some(String::from_utf8_lossy(&bytes).chars().take(500).collect())
    } else {
        None
    };
    trace.finish(status, None, 0, 0, 0, 0, err);
    Response::from_parts(parts, Body::from(bytes))
}

async fn handle(State(gw): State<Arc<Gateway>>, req: Request) -> Response {
    let start = Instant::now();
    let (method, path, query) = (
        req.method().clone(),
        req.uri().path().to_string(),
        req.uri().query().map(String::from),
    );
    // 监控端点使用独立 monitor_token，不经过代理 token 鉴权
    if method == Method::GET && path == "/_clade/monitor/health" {
        if !gw.monitor.authorized(req.headers()) {
            return api_error(StatusCode::UNAUTHORIZED, "authentication_error", "监控 token 不对".into());
        }
        return Json(json!({
            "ok": true,
            "gatewayId": gw.monitor.gateway_id,
            "profile": gw.monitor.profile,
            "project": gw.monitor.project,
        }))
        .into_response();
    }
    if method == Method::GET && path == "/_clade/monitor/stream" {
        if !gw.monitor.authorized(req.headers()) {
            return api_error(StatusCode::UNAUTHORIZED, "authentication_error", "监控 token 不对".into());
        }
        return monitor_stream_response(gw);
    }
    if method == Method::POST && path == RATE_LIMIT_CONTROL_PATH {
        if !gw.monitor.authorized(req.headers()) {
            return api_error(StatusCode::UNAUTHORIZED, "authentication_error", "监控 token 不对".into());
        }
        return handle_rate_limit_update(&gw, req).await;
    }

    if !gw.authorized(req.headers()) {
        gw.log(&format!("{method} {path} 401 token 不对"));
        let resp = api_error(StatusCode::UNAUTHORIZED, "authentication_error", "clade 网关：token 不对".into());
        return record_simple_response(&gw, start, &method, &path, query, req.headers(), resp).await;
    }
    if method == Method::GET && path == "/v1/models" {
        gw.log("GET /v1/models 200");
        let resp = gw.list_models();
        return record_simple_response(&gw, start, &method, &path, query, req.headers(), resp).await;
    }
    if method == Method::POST && (path == "/v1/messages" || path == "/v1/messages/count_tokens") {
        return forward(gw, req).await;
    }
    gw.log(&format!("{method} {path} 404 不支持"));
    let resp = api_error(StatusCode::NOT_FOUND, "not_found_error", format!("clade 网关不支持 {method} {path}"));
    record_simple_response(&gw, start, &method, &path, query, req.headers(), resp).await
}

async fn forward(gw: Arc<Gateway>, req: Request) -> Response {
    let start = Instant::now();
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    let bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("length limit exceeded") {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return api_error(status, "invalid_request_error", format!("clade 网关读取请求失败：{msg}"));
        }
    };
    let mut v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let resp = api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关：请求不是 JSON：{e}"));
            return record_simple_response(&gw, start, &parts.method, path, parts.uri.query().map(String::from), &parts.headers, resp).await;
        }
    };
    let asked_raw = v["model"].as_str().unwrap_or_default().to_string();
    let asked = asked_raw.trim_end_matches("[1m]").to_string();
    let Some((orig_i, orig_upstream_model)) = gw.models.get(&asked) else {
        gw.log(&format!("POST {path} model={asked} 404 未知模型"));
        let resp = api_error(StatusCode::NOT_FOUND, "not_found_error", format!("clade 网关：未知模型 {asked}"));
        if gw.monitor.is_active() {
            let trace = TraceHandle::start(
                gw.monitor.clone(),
                start,
                parts.method.as_str(),
                path,
                parts.uri.query().map(String::from),
                asked_raw,
                String::new(),
                String::new(),
                String::new(),
                "gateway".into(),
                false,
                v.get("stream").and_then(Value::as_bool) == Some(true),
                &parts.headers,
                &bytes,
            );
            return tap_response(resp, None, Some(trace), None, String::new(), String::new(), String::new(), String::new(), false, start).await;
        }
        return resp;
    };
    // 先判定特殊子请求（分类器、纯托管 WebSearch、WebFetch 网页总结、上下文压缩 /compact），必须在主对话 system 改写之前
    let is_classifier = is_auto_mode_classifier_request(&v);
    let is_web_search_only = path == "/v1/messages" && is_hosted_web_search_only_request(&v);
    let is_compact = path == "/v1/messages" && !is_classifier && antigravity_sim::is_compact_request(&v);
    let is_web_fetch = path == "/v1/messages"
        && !is_classifier
        && !is_web_search_only
        && !is_compact
        && is_web_fetch_request(&v);
    if path == "/v1/messages" && !is_classifier && !is_web_search_only && !is_compact && !is_web_fetch {
        let has_tools = v.get("tools").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let multi_turn = v.get("messages").and_then(Value::as_array).is_some_and(|m| m.len() > 1);
        if (has_tools || multi_turn)
            && let Ok(mut guard) = gw.active_model.write()
        {
            *guard = Some((*orig_i, orig_upstream_model.clone()));
        }
    }
    let (route_idx, upstream_model_owned) = if is_web_search_only
        && let Some((ws_idx, ws_model)) = &gw.web_search_route
    {
        (*ws_idx, ws_model.clone())
    } else if is_web_fetch {
        if let Some((wf_idx, wf_model)) = &gw.web_fetch_route {
            (*wf_idx, wf_model.clone())
        } else if !gw.haiku_explicit
            && let Some((act_idx, act_model)) = gw.active_model.read().ok().and_then(|g| g.clone())
        {
            (act_idx, act_model)
        } else {
            (*orig_i, orig_upstream_model.clone())
        }
    } else if is_compact
        && let Some((cp_idx, cp_model)) = &gw.compact_route
    {
        (*cp_idx, cp_model.clone())
    } else {
        (*orig_i, orig_upstream_model.clone())
    };
    let route = &gw.routes[route_idx];
    let card_id = route.card.id.clone();
    let card_name = if route.card.name.is_empty() {
        route.card.id.clone()
    } else {
        route.card.name.clone()
    };
    let proto_label = match route.card.kind {
        CardKind::OpenAiOAuth => "openai_oauth",
        CardKind::OpenAiSiwc => "openai_siwc",
        CardKind::Antigravity => "antigravity",
        CardKind::AiStudio => "ai_studio",
        _ => route.protocol.as_str(),
    };
    v["model"] = Value::String(upstream_model_owned.clone());
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);

    // 仅在有监控订阅者时捕获客户端原始入站报文（改写/协议转换前）
    let trace = if gw.monitor.is_active() {
        Some(TraceHandle::start(
            gw.monitor.clone(),
            start,
            parts.method.as_str(),
            path,
            parts.uri.query().map(String::from),
            asked_raw,
            upstream_model_owned.clone(),
            card_id.clone(),
            card_name.clone(),
            proto_label.to_string(),
            is_classifier,
            want_stream,
            &parts.headers,
            &bytes,
        ))
    } else {
        None
    };
    // 原始入站字节已在 serde 解析与监控采集中消费完毕，立即释放避免跨 .await 滞留内存。
    drop(bytes);

    if is_classifier {
        if let Some(prompt) = gw.classifier_prompt.as_deref() {
            rewrite_classifier_system_prompt_unchecked(&mut v, prompt);
        }
    } else if is_web_search_only {
        // 豁免主对话的 systemPromptPolicy / systemReminderPolicy，保留 Claude Code 原生搜索子请求指令；
        // 仅在转发给 Antigravity 时仍剥离原始 system，避免将 Claude Code 身份声明带入 extra_system 触发风控。
        if route.card.kind == CardKind::Antigravity {
            strip_system_prompt_keep_scratchpad(&mut v);
        }
    } else if is_compact {
        // 豁免主对话的 systemPromptPolicy / systemReminderPolicy，避免自定义系统提示词干扰压缩摘要；
        // 转发给 Antigravity 时彻底移除原始 system，并在 forward_antigravity 内改写压缩提示词与消息指纹。
        if route.card.kind == CardKind::Antigravity
            && let Some(obj) = v.as_object_mut()
        {
            obj.remove("system");
        }
    } else if is_web_fetch {
        // 豁免主对话的 systemPromptPolicy / systemReminderPolicy，避免自定义系统提示词干扰网页抓取总结；
        // 转发给 Antigravity 时移除原始 system（如 billing header），避免泄漏指纹。
        if route.card.kind == CardKind::Antigravity
            && let Some(obj) = v.as_object_mut()
        {
            obj.remove("system");
        }
    } else {
        let sys_policy = route.card.system_prompt_policy.clone().unwrap_or_else(|| {
            if route.card.should_strip_system_prompt() {
                PromptPolicy::Strip
            } else {
                PromptPolicy::Keep
            }
        });
        let preserve_memory = route.card.preserve_memory_prompt.unwrap_or(true);
        apply_system_prompt_policy(&mut v, &sys_policy, preserve_memory);
        if let Some(rem_policy) = &route.card.system_reminder_policy {
            apply_system_reminder_policy(&mut v, rem_policy);
        }
    }

    let is_message = path == "/v1/messages";
    // 只有 Anthropic 协议的 API 卡透传计数；其他卡按提示词改写后的输入本地估算。
    let native_count = route.card.kind == CardKind::Api && route.protocol == ApiFormat::Anthropic;
    let (resp, permit) = if path == "/v1/messages/count_tokens" && !native_count {
        let input_tokens = rate_limit::estimate_request_tokens(&v);
        gw.log(&format!(
            "POST {path} proto={proto_label} upstream=local model={upstream_model_owned} card={card_id} 200 {}ms estimated_input_tokens={input_tokens}",
            start.elapsed().as_millis()
        ));
        (Json(json!({"input_tokens": input_tokens})).into_response(), None)
    } else if is_message && route.card.buffered_responses {
        // 首次排队也在响应流内进行，避免等到上游返回响应头才开始保活。
        let request = buffered::Request {
            gw: gw.clone(), route_idx, parts, model: upstream_model_owned.clone(),
            body: v, is_classifier, is_compact, trace: trace.clone(), proto: proto_label,
        };
        (request.respond(want_stream).await, None)
    } else {
        let mut guard = PendingCancelGuard { trace: trace.clone(), permit: None };
        if path == "/v1/messages" {
            guard.permit = acquire_limit(&gw, route_idx, &upstream_model_owned, &v, proto_label, trace.as_ref()).await;
        }
        let resp = dispatch(&gw, route_idx, &parts, &upstream_model_owned, &v, is_classifier, is_compact, start, trace.as_ref()).await;
        guard.trace = None;
        (resp, guard.permit.take())
    };

    // 仅对 /v1/messages 记录用量（跳过 count_tokens 等辅助端点）；监控开启或持有限速许可时一并包裹响应
    let usage_ctx = if is_message { gw.usage.clone() } else { None };
    if usage_ctx.is_some() || trace.is_some() || permit.is_some() {
        return tap_response(
            resp,
            usage_ctx,
            trace,
            permit,
            card_id,
            card_name,
            upstream_model_owned,
            proto_label.to_string(),
            is_classifier,
            start,
        )
        .await;
    }

    resp
}

/// 单次尝试被取消时退还预扣；缓冲模式由外层 tap_response 统一通知客户端结束。
struct PendingCancelGuard {
    trace: Option<TraceHandle>,
    permit: Option<CombinedPermit>,
}

impl Drop for PendingCancelGuard {
    fn drop(&mut self) {
        if let Some(mut p) = self.permit.take() {
            p.cancel_tpm();
        }
        if let Some(t) = self.trace.take() {
            t.finish(0, None, 0, 0, 0, 0, Some("等待期间客户端已取消或连接断开".into()));
        }
    }
}

async fn handle_rate_limit_update(gw: &Gateway, req: Request) -> Response {
    const MAX_CONTROL_BODY: usize = 1024 * 1024;
    let bytes = match to_bytes(req.into_body(), MAX_CONTROL_BODY).await {
        Ok(b) => b,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("读取限速更新请求失败：{e}"),
            );
        }
    };
    let update: RateLimitUpdate = match serde_json::from_slice(&bytes) {
        Ok(u) => u,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("限速更新请求格式不对：{e}"),
            );
        }
    };
    if let Some(rl) = &update.rate_limit
        && let Err(e) = crate::core::validate_rate_limit(rl, "")
    {
        return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", e.to_string());
    }
    for (model_id, rl) in &update.model_limits {
        if let Err(e) = crate::core::validate_rate_limit(rl, &format!("模型 {model_id} 的")) {
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", e.to_string());
        }
    }
    let Some(idx) = gw.routes.iter().position(|r| r.card.id == update.card_id) else {
        return Json(json!({ "ok": true, "matched": false, "changed": false })).into_response();
    };
    let norm_card = update.rate_limit.and_then(|r| r.normalized());
    let norm_models: HashMap<String, RateLimit> = update
        .model_limits
        .into_iter()
        .filter_map(|(k, v)| v.normalized().map(|rl| (k, rl)))
        .collect();
    let changed = gw.limiters[idx].update(norm_card.clone(), norm_models.clone());
    if changed {
        let model_note = if norm_models.is_empty() {
            String::new()
        } else {
            let mut items: Vec<_> = norm_models
                .iter()
                .map(|(m, rl)| format!("{m}:{}", format_rate_limit_brief(Some(rl))))
                .collect();
            items.sort();
            format!(" models=[{}]", items.join(" "))
        };
        gw.log(&format!(
            "rate_limit 热更新 card={} card_limit={}{model_note}",
            update.card_id,
            format_rate_limit_brief(norm_card.as_ref())
        ));
    }
    Json(json!({ "ok": true, "matched": true, "changed": changed })).into_response()
}

async fn acquire_limit(
    gw: &Gateway, idx: usize, model: &str, v: &Value, proto: &str, trace: Option<&TraceHandle>,
) -> Option<CombinedPermit> {
    let limiter = &gw.limiters[idx];
    let permit = limiter
        .acquire_with_estimator(model, || rate_limit::estimate_request_tokens(v))
        .await?;
    let waited = permit.waited_ms();
    if waited > 0 {
        let card = &gw.routes[idx].card.id;
        gw.log(&format!("POST /v1/messages proto={proto} model={model} card={card} rate_limit waited={waited}ms"));
        if let Some(t) = trace {
            t.rate_limit_wait(waited);
        }
    }
    Some(permit)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    gw: &Arc<Gateway>, route_idx: usize, parts: &axum::http::request::Parts,
    upstream_model: &str, v: &Value, is_classifier: bool, is_compact: bool, start: Instant, trace: Option<&TraceHandle>,
) -> Response {
    let path = parts.uri.path();
    let route = &gw.routes[route_idx];
    if route.card.kind == CardKind::OpenAiOAuth {
        forward_openai_oauth(gw, route, parts, path, upstream_model, v, start, trace).await
    } else if route.card.kind == CardKind::OpenAiSiwc {
        forward_openai_siwc(gw, route, parts, path, upstream_model, v, start, trace).await
    } else if route.card.kind == CardKind::Antigravity {
        forward_antigravity(gw.clone(), route_idx, parts, path, upstream_model, v, is_classifier, is_compact, start, trace.cloned()).await
    } else if route.card.kind == CardKind::AiStudio {
        forward_ai_studio(gw.clone(), route, parts, path, upstream_model, v, start, trace).await
    } else {
        match route.protocol {
            ApiFormat::Anthropic => forward_anthropic(gw, route, parts, path, upstream_model, v, start, trace).await,
            ApiFormat::OpenAiChat => forward_openai_chat(gw, route, parts, path, upstream_model, v, start, trace).await,
            ApiFormat::OpenAiResponses => forward_openai_responses(gw, route, parts, path, upstream_model, v, start, trace).await,
            ApiFormat::GeminiNative => forward_gemini_native(gw, route, parts, path, upstream_model, v, start, trace).await,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn tap_response(
    resp: Response,
    usage_ctx: Option<UsageContext>,
    trace: Option<TraceHandle>,
    permit: Option<CombinedPermit>,
    card_id: String,
    card_name: String,
    model: String,
    protocol: String,
    is_classifier: bool,
    start: Instant,
) -> Response {
    let status = resp.status();
    let status_code = status.as_u16();
    let created_at = usage_store::now_millis();
    let is_sse = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"));

    let (parts, body) = resp.into_parts();
    if let Some(t) = &trace {
        t.client_response_head(status_code, &parts.headers);
    }

    if is_sse && status.is_success() {
        // 响应流在客户端取消（按 Esc / Ctrl+C 断连）时会被 axum 直接 drop，
        // 守卫保证这种提前中断也会向监控补发 RequestEnd、结算/退还 TPM、写入 usage.db 并释放并发槽位。
        struct StreamUsageMeta {
            usage_ctx: UsageContext,
            created_at: i64,
            card_id: String,
            card_name: String,
            model: String,
            protocol: String,
            is_classifier: bool,
            start: Instant,
        }
        struct StreamFinishGuard {
            trace: Option<TraceHandle>,
            permit: Option<CombinedPermit>,
            usage_meta: Option<StreamUsageMeta>,
            status_code: u16,
            first_token_ms: Option<u64>,
            tap: AnthropicSseUsageTap,
            cap: monitor::Utf8ChunkCapturer,
            finished: bool,
        }
        impl StreamFinishGuard {
            fn settle_rate_limit(&mut self, had_error_or_cancel: bool) {
                if let Some(p) = self.permit.as_mut() {
                    let actual = self
                        .tap
                        .input_tokens
                        .saturating_add(self.tap.output_tokens)
                        .saturating_add(self.tap.cache_creation_tokens);
                    if actual > 0 {
                        p.settle_tokens(actual);
                    } else if had_error_or_cancel || self.tap.error_message.is_some() {
                        p.cancel_tpm();
                    }
                }
            }

            fn record_usage(&mut self, final_err: Option<String>) {
                if let Some(meta) = self.usage_meta.take() {
                    let rec = RecordInput {
                        id: format!("gw:{}", uuid::Uuid::new_v4().simple()),
                        source: "gateway".into(),
                        created_at: meta.created_at,
                        profile: meta.usage_ctx.profile,
                        card_id: meta.card_id,
                        card_name: meta.card_name,
                        model: meta.model,
                        protocol: meta.protocol,
                        project: meta.usage_ctx.project,
                        session_id: String::new(),
                        message_id: std::mem::take(&mut self.tap.message_id),
                        input_tokens: self.tap.input_tokens,
                        output_tokens: self.tap.output_tokens,
                        cache_read_tokens: self.tap.cache_read_tokens,
                        cache_creation_tokens: self.tap.cache_creation_tokens,
                        cache_creation_1h_tokens: self.tap.cache_creation_1h_tokens,
                        status_code: self.status_code,
                        latency_ms: meta.start.elapsed().as_millis() as u64,
                        first_token_ms: self.first_token_ms,
                        is_streaming: true,
                        is_classifier: meta.is_classifier,
                        error_message: final_err,
                    };
                    spawn_record_usage(meta.usage_ctx.db_path, rec);
                }
            }

            fn complete(&mut self, stream_err: Option<String>) {
                self.finished = true;
                self.tap.finish();
                let final_err = stream_err.or_else(|| self.tap.error_message.clone());
                self.settle_rate_limit(final_err.is_some());
                // 流结束后立即释放并发槽位，不等外部落库完成
                self.permit = None;
                if let Some(t) = &self.trace {
                    t.flush_client_response_chunks(&mut self.cap);
                    t.finish(
                        self.status_code,
                        self.first_token_ms,
                        self.tap.input_tokens,
                        self.tap.output_tokens,
                        self.tap.cache_read_tokens,
                        self.tap.cache_creation_tokens,
                        final_err.clone(),
                    );
                }
                self.record_usage(final_err);
            }
        }
        impl Drop for StreamFinishGuard {
            fn drop(&mut self) {
                if self.finished {
                    return;
                }
                self.tap.finish();
                let err = self
                    .tap
                    .error_message
                    .clone()
                    .or_else(|| Some("客户端已取消或连接提前断开".into()));
                self.settle_rate_limit(true);
                self.permit = None;
                if let Some(t) = &self.trace {
                    t.flush_client_response_chunks(&mut self.cap);
                    t.finish(
                        self.status_code,
                        self.first_token_ms,
                        self.tap.input_tokens,
                        self.tap.output_tokens,
                        self.tap.cache_read_tokens,
                        self.tap.cache_creation_tokens,
                        err.clone(),
                    );
                }
                self.record_usage(err);
            }
        }

        let usage_meta = usage_ctx.map(|ctx| StreamUsageMeta {
            usage_ctx: ctx,
            created_at,
            card_id,
            card_name,
            model,
            protocol,
            is_classifier,
            start,
        });
        let mut inner = body.into_data_stream();
        let tapped = async_stream::stream! {
            let mut guard = StreamFinishGuard {
                trace,
                permit,
                usage_meta,
                status_code,
                first_token_ms: None,
                tap: AnthropicSseUsageTap::default(),
                cap: monitor::Utf8ChunkCapturer::default(),
                finished: false,
            };
            let mut stream_err: Option<String> = None;
            while let Some(item) = inner.next().await {
                match item {
                    Ok(chunk) => {
                        let had_content = guard.tap.saw_content;
                        guard.tap.push(&chunk);
                        if !had_content && guard.tap.saw_content && guard.first_token_ms.is_none() {
                            guard.first_token_ms = Some(start.elapsed().as_millis() as u64);
                        }
                        if let Some(t) = &guard.trace {
                            t.client_response_chunk(&chunk, &mut guard.cap);
                        }
                        yield Ok::<Bytes, axum::Error>(chunk);
                    }
                    Err(e) => {
                        stream_err = Some(e.to_string());
                        yield Err(e);
                        break;
                    }
                }
            }
            guard.complete(stream_err);
        };
        return Response::from_parts(parts, Body::from_stream(tapped));
    }

    // 非流式或错误响应：收集响应体解析 usage / 错误摘要，再原样返给客户端；
    // 读取响应体期间若客户端主动断开连接，确保退还预扣 TPM 并向监控补发 RequestEnd。
    struct BodyCollectCancelGuard {
        trace: Option<TraceHandle>,
        permit: Option<CombinedPermit>,
        status_code: u16,
    }
    impl BodyCollectCancelGuard {
        fn disarm(&mut self) -> (Option<TraceHandle>, Option<CombinedPermit>) {
            (self.trace.take(), self.permit.take())
        }
    }
    impl Drop for BodyCollectCancelGuard {
        fn drop(&mut self) {
            if let Some(mut p) = self.permit.take() {
                p.cancel_tpm();
            }
            if let Some(t) = self.trace.take() {
                t.finish(self.status_code, None, 0, 0, 0, 0, Some("客户端已取消或连接断开".into()));
            }
        }
    }
    let mut collect_guard = BodyCollectCancelGuard {
        trace,
        permit,
        status_code,
    };
    let bytes = to_bytes(body, MAX_REQUEST_BODY_BYTES).await.unwrap_or_default();
    let (trace, mut permit) = collect_guard.disarm();
    let latency_ms = start.elapsed().as_millis() as u64;
    let parsed_json: Option<Value> = serde_json::from_slice(&bytes).ok();
    let (message_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cache_creation_1h_tokens) =
        parsed_json
            .as_ref()
            .and_then(usage_store::extract_anthropic_json_usage)
            .unwrap_or_default();
    let error_message = if !status.is_success() {
        parsed_json
            .as_ref()
            .and_then(|v| v.pointer("/error/message").and_then(Value::as_str))
            .map(|s| s.chars().take(500).collect())
            .or_else(|| {
                let s = String::from_utf8_lossy(&bytes).trim().chars().take(500).collect::<String>();
                if s.is_empty() { None } else { Some(s) }
            })
    } else {
        None
    };

    // 非流式或错误响应：结算 TPM 并释放并发许可；任意非 2xx 错误均退还预估 TPM，避免 429/503 叠加 60s 本地限流
    if let Some(p) = permit.as_mut() {
        if status.is_success() {
            let actual = input_tokens
                .saturating_add(output_tokens)
                .saturating_add(cache_creation_tokens);
            if actual > 0 {
                p.settle_tokens(actual);
            }
        } else {
            p.cancel_tpm();
        }
    }
    drop(permit);

    if let Some(t) = &trace {
        if !bytes.is_empty() {
            let mut cap = monitor::Utf8ChunkCapturer::default();
            t.client_response_chunk(&bytes, &mut cap);
            t.flush_client_response_chunks(&mut cap);
        }
        t.finish(
            status_code,
            None,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            error_message.clone(),
        );
    }

    if let Some(usage_ctx) = usage_ctx {
        let rec = RecordInput {
            id: format!("gw:{}", uuid::Uuid::new_v4().simple()),
            source: "gateway".into(),
            created_at,
            profile: usage_ctx.profile,
            card_id,
            card_name,
            model,
            protocol,
            project: usage_ctx.project,
            session_id: String::new(),
            message_id,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_creation_1h_tokens,
            status_code,
            latency_ms,
            first_token_ms: None,
            is_streaming: false,
            is_classifier,
            error_message,
        };
        spawn_record_usage(usage_ctx.db_path, rec);
    }
    Response::from_parts(parts, Body::from(bytes))
}

fn spawn_record_usage(db_path: Option<PathBuf>, rec: RecordInput) {
    tokio::task::spawn_blocking(move || {
        let res = match db_path {
            Some(p) => usage_store::open_db_at(&p).and_then(|c| usage_store::insert_record(&c, &rec)),
            None => usage_store::record_gateway_usage(rec),
        };
        let _ = res;
    });
}

/// AI Studio 网页账户卡：将 Anthropic 请求编成 Playground wire 数组，经本机油猴桥接在真实浏览器中发送，
/// 再把流式 JSPB 响应还原为标准 Gemini SSE 喂给现有的 `convert::GeminiSseConverter`。
#[allow(clippy::too_many_arguments)]
async fn forward_ai_studio(
    gw: Arc<Gateway>,
    route: &Route,
    _parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("AI Studio 卡不支持 {path}"));
    }
    let RouteAuth::AiStudio(state) = &route.auth else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", "clade 网关：AI Studio 路由缺少凭据".into());
    };

    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);
    let tag = format!("POST {path} proto=ai_studio upstream=/GenerateContent model={upstream_model} card={}", route.card.id);

    let gemini_req = match convert::anthropic_to_gemini(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    let thinking = crate::aistudio_wire::ThinkingOption::from_anthropic(v);
    let encoded = match crate::aistudio_wire::encode_generate_request(upstream_model, &gemini_req, thinking) {
        Ok(enc) => enc,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 编码 Playground 请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关编码 AI Studio 请求失败：{e}"));
        }
    };

    let round = trace.map(|t| {
        let preview_body = encoded.assemble("[WAA_PROOF]");
        let mut mon_headers = HeaderMap::new();
        mon_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json+protobuf"));
        t.upstream_request("POST", crate::aistudio_wire::GENERATE_CONTENT_URL, &mon_headers, preview_body.as_bytes(), "main")
    });

    let gen_resp = match crate::aistudio::start_generate(state, &encoded).await {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 油猴桥接失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("AI Studio 浏览器桥接失败：{e}"));
        }
    };

    let status = StatusCode::from_u16(gen_resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), &HeaderMap::new());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let mut raw_err = String::new();
        let mut s = gen_resp.stream;
        while let Some(item) = s.next().await {
            if let Ok(chunk) = item {
                raw_err.push_str(&chunk);
            }
        }
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, raw_err.as_bytes());
        }
        let (mapped_code, err_msg) = crate::aistudio_wire::decode_rpc_error(raw_err.as_bytes());
        let final_status = StatusCode::from_u16(if status.as_u16() >= 400 { status.as_u16() } else { mapped_code })
            .unwrap_or(StatusCode::BAD_GATEWAY);
        gw.log(&format!("{tag} {} {ms}ms {err_msg}", final_status.as_u16()));
        let err_type = match final_status.as_u16() {
            400 => "invalid_request_error",
            401 => "authentication_error",
            403 => "permission_error",
            404 => "not_found_error",
            429 => "rate_limit_error",
            529 | 503 => "overloaded_error",
            _ => "api_error",
        };
        return api_error(final_status, err_type, err_msg);
    }

    // 把油猴推送的 MakerSuite 稀疏数组文本块实时解码为标准 Gemini SSE（data: {...}\n\n）
    let tool_name_rev = encoded.tool_name_rev;
    let model_name = upstream_model.to_string();
    let trace_clone = trace.cloned();
    // 仅流式响应由流内守卫在全程结束/出错/客户端断连时写日志，确保耗时反映全程而非仅首包 head
    struct StreamLogGuard {
        gw: Arc<Gateway>,
        tag: String,
        start: Instant,
        logged: bool,
    }
    impl StreamLogGuard {
        fn log_once(&mut self, status: u16, detail: Option<&str>) {
            if self.logged {
                return;
            }
            self.logged = true;
            let elapsed = self.start.elapsed().as_millis();
            match detail {
                Some(msg) if !msg.is_empty() => self.gw.log(&format!("{} {status} {elapsed}ms {msg}", self.tag)),
                _ => self.gw.log(&format!("{} {status} {elapsed}ms", self.tag)),
            }
        }
    }
    impl Drop for StreamLogGuard {
        fn drop(&mut self) {
            self.log_once(499, Some("客户端断开"));
        }
    }
    let stream_log_guard = if want_stream {
        Some(StreamLogGuard {
            gw: gw.clone(),
            tag: tag.clone(),
            start,
            logged: false,
        })
    } else {
        None
    };

    let gemini_sse_stream = async_stream::stream! {
        let mut log_guard = stream_log_guard;
        let mut scanner = crate::aistudio_wire::SparseFrameScanner::new();
        let mut primary_gen_id: Option<String> = None;
        let mut raw_stream = gen_resp.stream;
        let mut cap = monitor::Utf8ChunkCapturer::default();
        let mut failed = false;

        'outer: while let Some(item) = raw_stream.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    if let (Some(t), Some(r)) = (&trace_clone, round) {
                        t.flush_upstream_response_chunks(r, &mut cap);
                    }
                    if let Some(g) = log_guard.as_mut() {
                        g.log_once(502, Some(&format!("读取 AI Studio 流失败：{e}")));
                    }
                    failed = true;
                    yield Err::<Bytes, String>(e);
                    break;
                }
            };
            if let (Some(t), Some(r)) = (&trace_clone, round) {
                t.upstream_response_chunk(r, chunk.as_bytes(), &mut cap);
            }
            let items = match scanner.push(&chunk) {
                Ok(v) => v,
                Err(e) => {
                    if let (Some(t), Some(r)) = (&trace_clone, round) {
                        t.flush_upstream_response_chunks(r, &mut cap);
                    }
                    let msg = e.to_string();
                    if let Some(g) = log_guard.as_mut() {
                        g.log_once(502, Some(&msg));
                    }
                    failed = true;
                    yield Err::<Bytes, String>(msg);
                    break;
                }
            };
            for wire_item in items {
                match wire_item {
                    crate::aistudio_wire::WireStreamItem::Frame(frame) => {
                        match crate::aistudio_wire::decode_frame_to_gemini_chunk(
                            &frame,
                            &tool_name_rev,
                            &model_name,
                            &mut primary_gen_id,
                        ) {
                            Ok(Some(gemini_chunk)) => {
                                if let Ok(line) = serde_json::to_string(&gemini_chunk) {
                                    yield Ok(Bytes::from(format!("data: {line}\n\n")));
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let msg = e.to_string();
                                if let Some(g) = log_guard.as_mut() {
                                    g.log_once(502, Some(&msg));
                                }
                                failed = true;
                                yield Err::<Bytes, String>(msg);
                                break 'outer;
                            }
                        }
                    }
                    crate::aistudio_wire::WireStreamItem::TrailerError(err_val) => {
                        if let Some((code, msg)) = crate::aistudio_wire::extract_grpc_status(&err_val) {
                            let http_code = crate::aistudio_wire::grpc_to_http_status(code);
                            if let Some(g) = log_guard.as_mut() {
                                g.log_once(http_code, Some(&msg));
                            }
                            let err_chunk = json!({ "error": { "code": http_code, "message": msg } });
                            if let Ok(line) = serde_json::to_string(&err_chunk) {
                                yield Ok(Bytes::from(format!("data: {line}\n\n")));
                            }
                        }
                    }
                }
            }
        }
        if let (Some(t), Some(r)) = (&trace_clone, round) {
            t.flush_upstream_response_chunks(r, &mut cap);
        }
        if !failed {
            if let Err(e) = scanner.finish() {
                let msg = e.to_string();
                if let Some(g) = log_guard.as_mut() {
                    g.log_once(502, Some(&msg));
                }
                yield Err::<Bytes, String>(msg);
            } else if let Some(g) = log_guard.as_mut() {
                g.log_once(200, None);
            }
        }
    };

    if want_stream {
        let body = Body::from_stream(convert::gemini_sse_stream(
            gemini_sse_stream,
            Some(convert::SSE_KEEPALIVE),
            convert::GeminiSseConverter::for_request(v, &gemini_req).strict_completion(route.card.buffered_responses),
        ));
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    // 非流式：聚合所有 Gemini SSE 帧再转为单个 Anthropic JSON
    let mut sse_bytes = Vec::new();
    let mut pinned = Box::pin(gemini_sse_stream);
    while let Some(item) = pinned.next().await {
        match item {
            Ok(b) => sse_bytes.extend_from_slice(&b),
            Err(e) => {
                gw.log(&format!("{tag} 502 {}ms 读取 AI Studio 流失败：{e}", start.elapsed().as_millis()));
                return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("读取 AI Studio 响应失败：{e}"));
            }
        }
    }
    match convert::collect_gemini_sse_to_anthropic_with_web_search(&sse_bytes, web_search_name.as_deref()) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} 200 {}ms", start.elapsed().as_millis()));
            (StatusCode::OK, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 聚合响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 AI Studio 响应失败：{e}"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_anthropic(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    let mut url = format!("{}{path}", route.card.base_url.trim_end_matches('/'));
    if let Some(q) = parts.uri.query() {
        url = format!("{url}?{q}");
    }
    let up_path = url_path(&url);
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let headers = api_request_headers(route, &parts.headers, upstream_model, want_stream);
    let body_bytes = serde_json::to_vec(v).unwrap();
    let round = trace.map(|t| {
        let mut mon_headers = headers.clone();
        match route.card.auth {
            Auth::Bearer => {
                mon_headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
            }
            Auth::XApiKey => {
                mon_headers.insert(header::HeaderName::from_static("x-api-key"), HeaderValue::from_static("[REDACTED]"));
            }
        }
        t.upstream_request("POST", &url, &mon_headers, &body_bytes, "main")
    });
    let mut up = gw.client.post(&url).headers(headers).body(body_bytes);
    up = match route.card.auth {
        Auth::Bearer => up.bearer_auth(route.api_key()),
        Auth::XApiKey => up.header("x-api-key", route.api_key()),
    };
    let tag = format!("POST {path} proto={} upstream={up_path} model={upstream_model} card={}", route.protocol.as_str(), route.card.id);
    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };
    let status = resp.status();
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let resp_conn_drops = collect_connection_drop_headers(resp.headers());
    let mut out = Response::builder().status(status);
    for (k, val) in resp.headers() {
        if !should_skip_resp_header(k.as_str(), &resp_conn_drops) {
            out = out.header(k, val);
        }
    }
    let ms = start.elapsed().as_millis();
    if status.is_success() {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        if let (Some(t), Some(r)) = (trace, round) {
            return out.body(Body::from_stream(tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r))).unwrap();
        }
        return out.body(Body::from_stream(resp.bytes_stream())).unwrap();
    }
    // 上游报错：记下错误体，再原样返回给 claude
    let text = resp.bytes().await.unwrap_or_default();
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &text);
    }
    let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
    gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
    out.body(Body::from(text)).unwrap()
}

fn set_sse_headers(headers: &mut HeaderMap) {
    headers.insert(header::ACCEPT, HeaderValue::from_static("text/event-stream"));
    // 避免上游压缩器攒满缓冲区才发送小段增量。
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
}

#[allow(clippy::too_many_arguments)]
async fn forward_openai_chat(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        gw.log(&format!(
            "POST {path} proto={} model={upstream_model} card={} 404 不支持",
            route.protocol.as_str(),
            route.card.id
        ));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("OpenAI Chat 协议不支持 {path}"));
    }

    let url = openai_chat_url(&route.card.base_url);
    let up_path = url_path(&url);
    let tag = format!("POST {path} proto={} upstream={up_path} model={upstream_model} card={}", route.protocol.as_str(), route.card.id);

    let chat_req = match convert::anthropic_to_openai_chat(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);

    let headers = api_request_headers(route, &parts.headers, upstream_model, want_stream);
    let body_bytes = serde_json::to_vec(&chat_req).unwrap();
    let round = trace.map(|t| {
        let mut mon_headers = headers.clone();
        mon_headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
        t.upstream_request("POST", &url, &mon_headers, &body_bytes, "main")
    });

    let up = gw
        .client
        .post(&url)
        .headers(headers)
        .bearer_auth(route.api_key())
        .body(body_bytes);

    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };
    let status = resp.status();
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || (want_stream && !ct.contains("application/json"));

    if is_sse {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let show_thinking = convert::show_thinking(v);
        let body = if let (Some(t), Some(r)) = (trace, round) {
            Body::from_stream(convert::openai_chat_sse_bufferable(
                tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r),
                show_thinking,
                route.card.buffered_responses,
            ))
        } else {
            Body::from_stream(convert::openai_chat_sse_bufferable(resp.bytes_stream(), show_thinking, route.card.buffered_responses))
        };
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {} 响应失败：{e}", route.card.id));
        }
    };
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &bytes);
    }
    let up_json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let shown: String = String::from_utf8_lossy(&bytes).chars().take(500).collect();
            gw.log(&format!("{tag} 502 {}ms 上游响应不是 JSON：{e} {shown}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关：{} 返回的不是 JSON：{e}", route.card.id));
        }
    };
    match convert::openai_chat_to_anthropic(&up_json) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_openai_responses(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        gw.log(&format!(
            "POST {path} proto={} model={upstream_model} card={} 404 不支持",
            route.protocol.as_str(),
            route.card.id
        ));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("OpenAI Responses 协议不支持 {path}"));
    }

    let url = openai_responses_url(&route.card.base_url);
    let up_path = url_path(&url);
    let tag = format!("POST {path} proto={} upstream={up_path} model={upstream_model} card={}", route.protocol.as_str(), route.card.id);

    let resp_req = match convert::anthropic_to_openai_responses(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);

    let headers = api_request_headers(route, &parts.headers, upstream_model, want_stream);
    let body_bytes = serde_json::to_vec(&resp_req).unwrap();
    let round = trace.map(|t| {
        let mut mon_headers = headers.clone();
        mon_headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
        t.upstream_request("POST", &url, &mon_headers, &body_bytes, "main")
    });

    let up = gw
        .client
        .post(&url)
        .headers(headers)
        .bearer_auth(route.api_key())
        .body(body_bytes);

    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };
    let status = resp.status();
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || (want_stream && !ct.contains("application/json"));

    if is_sse {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let show_thinking = convert::show_thinking(v);
        let body = if let (Some(t), Some(r)) = (trace, round) {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        } else {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                resp.bytes_stream(),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        };
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {} 响应失败：{e}", route.card.id));
        }
    };
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &bytes);
    }
    let up_json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let shown: String = String::from_utf8_lossy(&bytes).chars().take(500).collect();
            gw.log(&format!("{tag} 502 {}ms 上游响应不是 JSON：{e} {shown}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关：{} 返回的不是 JSON：{e}", route.card.id));
        }
    };
    match convert::openai_responses_to_anthropic_with_web_search(&up_json, web_search_name.as_deref()) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_gemini_native(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        gw.log(&format!(
            "POST {path} proto={} model={upstream_model} card={} 404 不支持",
            route.protocol.as_str(),
            route.card.id
        ));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("Gemini Native 协议不支持 {path}"));
    }

    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);
    let url = gemini_url(&route.card.base_url, upstream_model, want_stream);
    let up_path = url_path(&url);
    let tag = format!("POST {path} proto={} upstream={up_path} model={upstream_model} card={}", route.protocol.as_str(), route.card.id);

    let gemini_req = match convert::anthropic_to_gemini(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };

    let headers = api_request_headers(route, &parts.headers, upstream_model, want_stream);
    let body_bytes = serde_json::to_vec(&gemini_req).unwrap();
    let round = trace.map(|t| {
        let mut mon_headers = headers.clone();
        mon_headers.insert(header::HeaderName::from_static("x-goog-api-key"), HeaderValue::from_static("[REDACTED]"));
        t.upstream_request("POST", &url, &mon_headers, &body_bytes, "main")
    });

    let up = gw
        .client
        .post(&url)
        .headers(headers)
        .header("x-goog-api-key", route.api_key())
        .body(body_bytes);

    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };
    let status = resp.status();
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || (want_stream && !ct.contains("application/json"));

    if is_sse {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let conv = convert::GeminiSseConverter::for_request(v, &gemini_req).strict_completion(route.card.buffered_responses);
        let body = if let (Some(t), Some(r)) = (trace, round) {
            Body::from_stream(convert::gemini_sse_stream(
                tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r),
                Some(convert::SSE_KEEPALIVE),
                conv,
            ))
        } else {
            Body::from_stream(convert::gemini_sse_stream(resp.bytes_stream(), Some(convert::SSE_KEEPALIVE), conv))
        };
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {} 响应失败：{e}", route.card.id));
        }
    };
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &bytes);
    }
    let up_json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let shown: String = String::from_utf8_lossy(&bytes).chars().take(500).collect();
            gw.log(&format!("{tag} 502 {}ms 上游响应不是 JSON：{e} {shown}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关：{} 返回的不是 JSON：{e}", route.card.id));
        }
    };
    match convert::gemini_to_anthropic_with_web_search(&up_json, web_search_name.as_deref()) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
        }
    }
}

/// Codex 同一会话共享缓存亲和性，每个子 Agent 拥有独立线程。显式目标头优先。
fn fill_codex_session_headers(incoming: &HeaderMap, conn_drops: &[String], headers: &mut HeaderMap) {
    let claude_id = |name: &'static str| {
        if should_skip_req_header(name, conn_drops) {
            return None;
        }
        incoming.get(name).filter(|id| id.to_str().is_ok_and(|s| !s.trim().is_empty()))
    };
    let Some(session) = claude_id("x-claude-code-session-id") else {
        return;
    };
    if !should_skip_req_header("session-id", conn_drops) && !headers.contains_key("session-id") {
        headers.insert("session-id", session.clone());
    }
    if should_skip_req_header("thread-id", conn_drops) || headers.contains_key("thread-id") {
        return;
    }
    let thread = if let Some(agent) = claude_id("x-claude-code-agent-id") {
        // 两层命名空间也适用于非 UUID 的会话 ID，无需维护映射表。
        let namespace = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, session.as_bytes());
        let id = uuid::Uuid::new_v5(&namespace, agent.as_bytes());
        HeaderValue::from_str(&id.to_string()).expect("UUID is a valid header value")
    } else {
        session.clone()
    };
    headers.insert("thread-id", thread);
}

#[allow(clippy::too_many_arguments)]
async fn forward_openai_oauth(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        gw.log(&format!("POST {path} proto=openai_oauth model={upstream_model} card={} 404 不支持", route.card.id));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("OpenAI 登录卡不支持 {path}"));
    }

    let RouteAuth::OpenAiOAuth(creds_lock) = &route.auth else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", "clade 网关：OpenAI 登录卡缺少 OAuth 凭据".into());
    };

    let url = if route.card.base_url.trim().is_empty() {
        openai_oauth::CODEX_RESPONSES_URL.to_string()
    } else {
        openai_responses_url(&route.card.base_url)
    };
    let up_path = url_path(&url);
    let fast = route.card.codex_fast(upstream_model);
    let tier_tag = if fast { " requested_tier=priority" } else { "" };
    let tag = format!("POST {path} proto=openai_oauth upstream={up_path} model={upstream_model} card={}{tier_tag}", route.card.id);

    let mut resp_req = match convert::anthropic_to_codex_oauth_responses(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    // Codex Fast 的请求值是 priority。只按最终路由的卡和模型设置，重试共用同一请求体。
    let routing_hint = if fast {
        resp_req["service_tier"] = json!("priority");
        HeaderValue::from_str(&format!("model={upstream_model};tier=priority")).ok()
    } else {
        None
    };
    let body_bytes = Bytes::from(serde_json::to_vec(&resp_req).unwrap());
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);

    let (mut access_token, mut account_id, can_refresh) = {
        let creds_arc = Arc::clone(creds_lock);
        let card_id_for_refresh = route.card.id.clone();
        let oauth_client = gw.oauth_client.clone();
        // 放入独立任务执行，避免单请求取消打断一次性 refresh_token 的写盘落库。
        let res = tokio::spawn(async move {
            let mut guard = creds_arc.lock().await;
            openai_oauth::ensure_valid_creds(&card_id_for_refresh, &mut guard, &oauth_client, false).await?;
            Ok::<(String, String, bool), anyhow::Error>((
                guard.access_token.clone(),
                guard.chatgpt_account_id.clone(),
                !guard.refresh_token.is_empty(),
            ))
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
        .and_then(|r| r);
        match res {
            Ok(triple) => triple,
            Err(e) => {
                gw.log(&format!("{tag} 401 {}ms 刷新 OAuth token 失败：{e}", start.elapsed().as_millis()));
                return api_error(StatusCode::UNAUTHORIZED, "authentication_error", format!("clade 网关：{e}"));
            }
        }
    };

    let conn_drops = collect_connection_drop_headers(&parts.headers);
    let build_headers = |account_id: &str| {
        let mut headers = HeaderMap::new();
        for (k, val) in &parts.headers {
            let name = k.as_str();
            if should_skip_non_anthropic_req_header(name, &conn_drops)
                || matches!(name, "user-agent" | "originator" | "version" | "chatgpt-account-id" | "accept" | "x-codex-routing-hint")
            {
                continue;
            }
            headers.append(k, val.clone());
        }
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        set_sse_headers(&mut headers);
        fill_codex_session_headers(&parts.headers, &conn_drops, &mut headers);
        headers.insert(header::USER_AGENT, HeaderValue::from_static(openai_oauth::USER_AGENT));
        headers.insert(header::HeaderName::from_static("originator"), HeaderValue::from_static(openai_oauth::ORIGINATOR));
        headers.insert(header::HeaderName::from_static("version"), HeaderValue::from_static(openai_oauth::CLIENT_VERSION));
        if let Some(hint) = &routing_hint {
            headers.insert("x-codex-routing-hint", hint.clone());
        }
        if !account_id.is_empty()
            && let Ok(hv) = HeaderValue::from_str(account_id)
        {
            headers.insert(header::HeaderName::from_static("chatgpt-account-id"), hv);
        }
        headers
    };

    let req_headers = build_headers(&account_id);
    let mut round = trace.map(|t| {
        let mut mon_h = req_headers.clone();
        mon_h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
        t.upstream_request("POST", &url, &mon_h, &body_bytes, "main")
    });

    let mut resp = match gw
        .client
        .post(&url)
        .headers(req_headers)
        .bearer_auth(&access_token)
        .body(body_bytes.clone())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };

    // 收到 401 时强制刷新一次 token 重试（并发双检 + 独立 spawn 落盘防取消破坏一次性 refresh_token）
    let mut head_reported = false;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED && can_refresh {
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_head(r, resp.status().as_u16(), resp.headers());
            head_reported = true;
        }
        let prev_token = access_token.clone();
        let creds_arc = Arc::clone(creds_lock);
        let card_id_for_refresh = route.card.id.clone();
        let oauth_client = gw.oauth_client.clone();
        let refreshed = match tokio::spawn(async move {
            let mut guard = creds_arc.lock().await;
            // 若其他并发请求已刷新出新 token，直接采用避免二次消耗一次性 refresh_token。
            if !guard.access_token.is_empty() && guard.access_token != prev_token {
                return Ok::<(String, String), anyhow::Error>((
                    guard.access_token.clone(),
                    guard.chatgpt_account_id.clone(),
                ));
            }
            openai_oauth::ensure_valid_creds(&card_id_for_refresh, &mut guard, &oauth_client, true).await?;
            Ok((guard.access_token.clone(), guard.chatgpt_account_id.clone()))
        })
        .await
        {
            Ok(Ok(pair)) => Some(pair),
            Ok(Err(e)) => {
                gw.log(&format!("{tag} 401 {}ms 强制刷新 OAuth token 失败：{e}", start.elapsed().as_millis()));
                None
            }
            Err(e) => {
                gw.log(&format!("{tag} 401 {}ms 刷新任务异常：{e}", start.elapsed().as_millis()));
                None
            }
        };
        if let Some((new_token, new_account_id)) = refreshed {
            access_token = new_token;
            account_id = new_account_id;
            let retry_headers = build_headers(&account_id);
            round = trace.map(|t| {
                let mut mon_h = retry_headers.clone();
                mon_h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
                t.upstream_request("POST", &url, &mon_h, &body_bytes, "retry_401")
            });
            head_reported = false;
            match gw
                .client
                .post(&url)
                .headers(retry_headers)
                .bearer_auth(&access_token)
                .body(body_bytes)
                .send()
                .await
            {
                Ok(r) => resp = r,
                Err(e) => {
                    gw.log(&format!("{tag} 502 {}ms 刷新后重试连接上游失败：{e}", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
                }
            }
        }
    }

    let status = resp.status();
    if !head_reported && let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || !ct.contains("application/json");

    if is_sse && want_stream {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let show_thinking = convert::show_thinking(v);
        let body = if let (Some(t), Some(r)) = (trace, round) {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        } else {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                resp.bytes_stream(),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        };
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {} 响应失败：{e}", route.card.id));
        }
    };
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &bytes);
    }

    if is_sse {
        return match convert::collect_responses_sse_to_anthropic_with_web_search(&bytes, web_search_name.as_deref()) {
            Ok(anthropic) => {
                gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
                (status, Json(anthropic)).into_response()
            }
            Err(e) => {
                gw.log(&format!("{tag} 502 {}ms 转换 SSE 响应失败：{e}", start.elapsed().as_millis()));
                api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
            }
        };
    }

    let up_json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let shown: String = String::from_utf8_lossy(&bytes).chars().take(500).collect();
            gw.log(&format!("{tag} 502 {}ms 上游响应不是 JSON：{e} {shown}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关：{} 返回的不是 JSON：{e}", route.card.id));
        }
    };
    match convert::openai_responses_to_anthropic_with_web_search(&up_json, web_search_name.as_deref()) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_openai_siwc(
    gw: &Gateway,
    route: &Route,
    parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    start: Instant,
    trace: Option<&TraceHandle>,
) -> Response {
    if path != "/v1/messages" {
        gw.log(&format!("POST {path} proto=openai_siwc model={upstream_model} card={} 404 不支持", route.card.id));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("ChatGPT (SIWC) 登录卡不支持 {path}"));
    }

    let RouteAuth::OpenAiSiwc(creds_lock) = &route.auth else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", "clade 网关：ChatGPT (SIWC) 登录卡缺少 OAuth 凭据".into());
    };

    let url = if route.card.base_url.trim().is_empty() {
        openai_siwc::RESPONSES_URL.to_string()
    } else {
        openai_responses_url(&route.card.base_url)
    };
    let up_path = url_path(&url);
    let tag = format!("POST {path} proto=openai_siwc upstream={up_path} model={upstream_model} card={}", route.card.id);

    let resp_req = match convert::anthropic_to_siwc_responses(v) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    let body_bytes = Bytes::from(serde_json::to_vec(&resp_req).unwrap());
    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);

    let (mut access_token, can_refresh) = {
        let creds_arc = Arc::clone(creds_lock);
        let card_id_for_refresh = route.card.id.clone();
        let oauth_client = gw.oauth_client.clone();
        // 放入独立任务执行，避免单请求取消打断轮换型 refresh_token 的写盘落库。
        let res = tokio::spawn(async move {
            let mut guard = creds_arc.lock().await;
            openai_siwc::ensure_valid_creds(&card_id_for_refresh, &mut guard, &oauth_client, false).await?;
            Ok::<(String, bool), anyhow::Error>((
                guard.access_token.clone(),
                !guard.refresh_token.is_empty(),
            ))
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
        .and_then(|r| r);
        match res {
            Ok(pair) => pair,
            Err(e) => {
                gw.log(&format!("{tag} 401 {}ms 刷新 SIWC token 失败：{e}", start.elapsed().as_millis()));
                return api_error(StatusCode::UNAUTHORIZED, "authentication_error", format!("clade 网关：{e}"));
            }
        }
    };

    let conn_drops = collect_connection_drop_headers(&parts.headers);
    let build_headers = || {
        let mut headers = HeaderMap::new();
        for (k, val) in &parts.headers {
            let name = k.as_str();
            if should_skip_non_anthropic_req_header(name, &conn_drops) || name == "accept" {
                continue;
            }
            headers.append(k, val.clone());
        }
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        set_sse_headers(&mut headers);
        // SIWC /v1/responses 的 prompt_cache_key 路由亲和性依赖稳定的 session-id 头；
        // 复用会话/线程头映射，但不附带 originator / version / chatgpt-account-id 等 Codex 伪装头。
        fill_codex_session_headers(&parts.headers, &conn_drops, &mut headers);
        headers
    };

    let req_headers = build_headers();
    let mut round = trace.map(|t| {
        let mut mon_h = req_headers.clone();
        mon_h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
        t.upstream_request("POST", &url, &mon_h, &body_bytes, "main")
    });

    let mut resp = match gw
        .client
        .post(&url)
        .headers(req_headers)
        .bearer_auth(&access_token)
        .body(body_bytes.clone())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 连接上游失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
        }
    };

    // 收到 401 时强制刷新一次 token 重试（并发双检 + 独立 spawn 落盘）
    let mut head_reported = false;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED && can_refresh {
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_head(r, resp.status().as_u16(), resp.headers());
            head_reported = true;
        }
        let prev_token = access_token.clone();
        let creds_arc = Arc::clone(creds_lock);
        let card_id_for_refresh = route.card.id.clone();
        let oauth_client = gw.oauth_client.clone();
        let refreshed = match tokio::spawn(async move {
            let mut guard = creds_arc.lock().await;
            if !guard.access_token.is_empty() && guard.access_token != prev_token {
                return Ok::<String, anyhow::Error>(guard.access_token.clone());
            }
            openai_siwc::ensure_valid_creds(&card_id_for_refresh, &mut guard, &oauth_client, true).await?;
            Ok(guard.access_token.clone())
        })
        .await
        {
            Ok(Ok(tok)) => Some(tok),
            Ok(Err(e)) => {
                gw.log(&format!("{tag} 401 {}ms 强制刷新 SIWC token 失败：{e}", start.elapsed().as_millis()));
                None
            }
            Err(e) => {
                gw.log(&format!("{tag} 401 {}ms 刷新任务异常：{e}", start.elapsed().as_millis()));
                None
            }
        };
        if let Some(new_token) = refreshed {
            access_token = new_token;
            let retry_headers = build_headers();
            round = trace.map(|t| {
                let mut mon_h = retry_headers.clone();
                mon_h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer [REDACTED]"));
                t.upstream_request("POST", &url, &mon_h, &body_bytes, "retry_401")
            });
            head_reported = false;
            match gw
                .client
                .post(&url)
                .headers(retry_headers)
                .bearer_auth(&access_token)
                .body(body_bytes)
                .send()
                .await
            {
                Ok(r) => resp = r,
                Err(e) => {
                    gw.log(&format!("{tag} 502 {}ms 刷新后重试连接上游失败：{e}", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {} 失败：{e}", route.card.id));
                }
            }
        }
    }

    let status = resp.status();
    if !head_reported && let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let req_id = resp
            .headers()
            .get("x-request-id")
            .and_then(|h| h.to_str().ok())
            .map(|id| format!(" req_id={id}"))
            .unwrap_or_default();
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (trace, round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms{req_id} {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || !ct.contains("application/json");

    if is_sse && want_stream {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let show_thinking = convert::show_thinking(v);
        let body = if let (Some(t), Some(r)) = (trace, round) {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                tap_upstream_stream(resp.bytes_stream(), Some(t.clone()), r),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        } else {
            Body::from_stream(convert::openai_responses_sse_bufferable(
                resp.bytes_stream(),
                web_search_name,
                show_thinking,
                route.card.buffered_responses,
            ))
        };
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {} 响应失败：{e}", route.card.id));
        }
    };
    if let (Some(t), Some(r)) = (trace, round) {
        t.upstream_response_body(r, &bytes);
    }

    if is_sse {
        return match convert::collect_responses_sse_to_anthropic_with_web_search(&bytes, web_search_name.as_deref()) {
            Ok(anthropic) => {
                gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
                (status, Json(anthropic)).into_response()
            }
            Err(e) => {
                gw.log(&format!("{tag} 502 {}ms 转换 SSE 响应失败：{e}", start.elapsed().as_millis()));
                api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
            }
        };
    }

    let up_json: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let shown: String = String::from_utf8_lossy(&bytes).chars().take(500).collect();
            gw.log(&format!("{tag} 502 {}ms 上游响应不是 JSON：{e} {shown}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关：{} 返回的不是 JSON：{e}", route.card.id));
        }
    };
    match convert::openai_responses_to_anthropic_with_web_search(&up_json, web_search_name.as_deref()) {
        Ok(anthropic) => {
            gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {} 响应失败：{e}", route.card.id))
        }
    }
}

/// Antigravity 流式请求等待上游首包响应头的宽限时间：
/// 超过该时间仍未收到响应头时，抢先开启 SSE 并进入 thinking 块，避免 Claude Code 10 秒后判定卡死。
const ANTIGRAVITY_EARLY_THINKING_DELAY: Duration = Duration::from_secs(2);
/// Antigravity 流式思考静默期的 SSE 心跳间隔：
/// Claude Code 字节流看门狗默认 20 秒无字节即弹「Waiting for API response · will retry in ...」，
/// 内层 OMs 心跳检查周期为 10 秒，8 秒发一次标准 `event: ping` 可稳定刷新字节到达时间而不污染内容块。
const ANTIGRAVITY_SSE_KEEPALIVE: Duration = convert::SSE_KEEPALIVE;
/// Antigravity 内部 `search_web` 请求总超时（含连接、响应头与响应体读取），
/// 避免搜索连接卡死时外层 ping 保活导致流式会话永久挂起。
const ANTIGRAVITY_SEARCH_WEB_TIMEOUT: Duration = Duration::from_secs(45);
/// Antigravity 单次 `/v1/messages` 请求内允许执行真实 `search_web` 的最大轮数。
/// 达到上限后若模型仍继续请求搜索，网关不再发搜索请求，而是回传上限提示让模型基于已有结果收尾作答。
const ANTIGRAVITY_MAX_SEARCH_ROUNDS: usize = 10;
const ANTIGRAVITY_SEARCH_WEB_LIMIT_NOTICE: &str = "Search limit reached for this response (maximum search rounds exceeded). Do not call search_web again. Answer the user now using the information already gathered above.";

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
async fn forward_antigravity(
    gw: Arc<Gateway>,
    route_idx: usize,
    _parts: &axum::http::request::Parts,
    path: &str,
    upstream_model: &str,
    v: &Value,
    is_classifier: bool,
    is_compact: bool,
    start: Instant,
    trace: Option<TraceHandle>,
) -> Response {
    let route = &gw.routes[route_idx];
    if path != "/v1/messages" {
        gw.log(&format!("POST {path} proto=antigravity model={upstream_model} card={} 404 不支持", route.card.id));
        return api_error(StatusCode::NOT_FOUND, "not_found_error", format!("Antigravity 登录卡不支持 {path}"));
    }

    let RouteAuth::Antigravity(creds_lock) = &route.auth else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", "clade 网关：Antigravity 登录卡缺少 OAuth 凭据".into());
    };
    let creds_lock = creds_lock.clone();
    let card_id = route.card.id.clone();

    let want_stream = v.get("stream").and_then(Value::as_bool) == Some(true);
    let thinking_disabled = v.pointer("/thinking/type").and_then(Value::as_str) == Some("disabled");
    let web_search_name = convert::anthropic_web_search_tool_name(v).map(String::from);
    let base = if route.card.base_url.trim().is_empty() {
        antigravity::API_BASE_URL
    } else {
        route.card.base_url.trim_end_matches('/')
    };
    // Antigravity 的 effort 完全遵循模型名本身，不根据 Claude Code 请求的 /effort 改写。
    let effective_model = upstream_model.to_string();
    let upstream_url = format!("{base}/v1internal:streamGenerateContent?alt=sse");
    let up_path = url_path(&upstream_url);
    // 走 sidecar 时实际请求本机，X-Clade-Upstream 带上真正的上游 base。
    let (url, sidecar_upstream) = gw.agy_endpoint(base, "/v1internal:streamGenerateContent?alt=sse");
    let tag = format!("POST {path} proto=antigravity upstream={up_path} model={effective_model} card={card_id}");

    let cleaned_v = if is_classifier {
        v.clone()
    } else {
        let mut cloned = v.clone();
        antigravity_sim::sanitize_antigravity_messages(&mut cloned, is_compact, &effective_model);
        cloned
    };

    let tools_override = if is_classifier {
        None
    } else {
        cleaned_v
            .get("tools")
            .and_then(Value::as_array)
            .and_then(|tools| antigravity_sim::tools_for_request(tools))
    };
    let mut inner_req = match convert::anthropic_to_gemini_mapped(
        &cleaned_v,
        tools_override.as_ref(),
        if is_classifier {
            None
        } else {
            Some(antigravity_sim::claude_tool_to_agy)
        },
    ) {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 400 {}ms 转换请求失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_REQUEST, "invalid_request_error", format!("clade 网关转换请求失败：{e}"));
        }
    };
    // 真实 agy 默认 includeThoughts: true；只有 Claude Code 显式 thinking.type=disabled 时才省略。
    let include_thoughts = !thinking_disabled;
    let session_key = stable_antigravity_session_id(&inner_req);
    let (cascade_id, trajectory_id, step) = if is_classifier {
        // 一次性分类器请求不写入会话注册表，避免污染和膨胀缓存
        (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string(), 0)
    } else {
        gw.agy_sessions.next(&session_key)
    };
    let requested_max_tokens = cleaned_v.get("max_tokens").and_then(Value::as_u64);
    let generation = antigravity_sim::generation_config(
        &effective_model,
        include_thoughts,
        requested_max_tokens,
    );
    let prompt_ctx = if is_classifier {
        None
    } else {
        let cwd = gw
            .usage
            .as_ref()
            .map(|u| std::path::PathBuf::from(&u.project))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        // 使用接近原生 agy 的 ~/.gemini/antigravity 目录，避免在 systemInstruction 中暴露 .clade\Agents 路径。
        let app_data_dir = dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".gemini")
            .join("antigravity");
        Some(antigravity_sim::PromptCtx {
            app_data_dir,
            cwd,
            conversation_id: cascade_id.clone(),
            scratchpad: if is_compact {
                None
            } else {
                cleaned_v.get("system").and_then(extract_scratchpad_from_system)
            },
            extra_system: if is_compact {
                None
            } else {
                cleaned_v.get("system").and_then(extract_extra_system)
            },
        })
    };
    let pending_model_change = if is_classifier || is_compact {
        None
    } else {
        gw.agy_sessions
            .pending_model_change(&session_key, &effective_model)
    };
    let wrapped_user_turn = prepare_antigravity_inner_request(
        &mut inner_req,
        include_thoughts,
        is_classifier,
        is_compact,
        prompt_ctx.as_ref(),
        &session_key,
        generation,
        pending_model_change
            .as_ref()
            .map(|prev| (prev.as_deref(), effective_model.as_str())),
    );
    if wrapped_user_turn && pending_model_change.is_some() {
        gw.agy_sessions.commit_model(&session_key, &effective_model);
    }
    if !is_classifier && let Some(obj) = inner_req.as_object_mut() {
        obj.insert(
            "labels".into(),
            antigravity_sim::labels(
                &cascade_id,
                &trajectory_id,
                step,
                &effective_model,
                antigravity_sim::model_enum_for(&effective_model),
            ),
        );
    }

    let (mut access_token, can_refresh) = {
        let creds_arc = Arc::clone(&creds_lock);
        let card_id_for_refresh = card_id.clone();
        let oauth_client = gw.agy_oauth_client.clone();
        let sidecar_target = gw.agy_sidecar_target();
        let res = tokio::spawn(async move {
            let mut guard = creds_arc.lock().await;
            antigravity::ensure_valid_creds(
                &card_id_for_refresh,
                &mut guard,
                &oauth_client,
                sidecar_target.as_ref(),
                false,
            )
            .await?;
            Ok::<(String, bool), anyhow::Error>((guard.access_token.clone(), !guard.refresh_token.is_empty()))
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
        .and_then(|r| r);
        match res {
            Ok(pair) => pair,
            Err(e) => {
                gw.log(&format!("{tag} 401 {}ms 刷新 OAuth token 失败：{e}", start.elapsed().as_millis()));
                return api_error(StatusCode::UNAUTHORIZED, "authentication_error", format!("clade 网关：{e}"));
            }
        }
    };

    let gw_req = gw.clone();
    let card_id_req = card_id.clone();
    let tag_req = tag.clone();
    let effective_model_req = effective_model.clone();
    let request_id = antigravity_sim::request_id(&cascade_id, &trajectory_id, step);
    // 仅当请求声明了托管 web_search_* 时才保留一份 inner_req 供搜索循环续接，避免 99% 主对话整包深拷贝并常驻内存。
    let search_inner = if web_search_name.is_some() {
        Some(inner_req.clone())
    } else {
        None
    };
    let search_url = url.clone();
    let search_base = base.to_string();
    let send_sidecar = sidecar_upstream.clone();
    let search_model = effective_model.clone();
    let search_tag = tag.clone();
    let upstream_url_req = upstream_url.clone();
    let upstream_url_follow = upstream_url.clone();
    let trace_req = trace.clone();
    let mut send_fut = Box::pin(async move {
        let wire_body = Bytes::from(antigravity_wire_body(&inner_req, &effective_model_req, &request_id));
        drop(inner_req);
        let build_headers = || antigravity_headers_with_token(send_sidecar.as_deref(), gw_req.agy_sidecar_token());
        let first_headers = build_headers();
        let mut round = trace_req.as_ref().map(|t| {
            let mon_h = antigravity_wire_headers(&upstream_url_req, &first_headers, wire_body.len());
            t.upstream_request_ordered("POST", &upstream_url_req, mon_h, &wire_body, "main")
        });

        let mut resp = gw_req
            .agy_client
            .post(&url)
            .headers(first_headers)
            .bearer_auth(&access_token)
            .body(wire_body.clone())
            .send()
            .await
            .map_err(|e| format!("连接上游失败：{e}"))?;

        let mut head_reported = false;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && can_refresh {
            if let (Some(t), Some(r)) = (&trace_req, round) {
                t.upstream_response_head(r, resp.status().as_u16(), resp.headers());
                head_reported = true;
            }
            let prev_token = access_token.clone();
            let creds_arc = Arc::clone(&creds_lock);
            let card_id_for_refresh = card_id_req.clone();
            let oauth_client = gw_req.agy_oauth_client.clone();
            let sidecar_target = gw_req.agy_sidecar_target();
            let refreshed = match tokio::spawn(async move {
                let mut guard = creds_arc.lock().await;
                // 并发双检：若其他并发请求已刷新出新 token，直接采用避免二次刷新。
                if !guard.access_token.is_empty() && guard.access_token != prev_token {
                    return Ok::<String, anyhow::Error>(guard.access_token.clone());
                }
                antigravity::ensure_valid_creds(
                    &card_id_for_refresh,
                    &mut guard,
                    &oauth_client,
                    sidecar_target.as_ref(),
                    true,
                )
                .await?;
                Ok(guard.access_token.clone())
            })
            .await
            {
                Ok(Ok(tok)) => Some(tok),
                Ok(Err(e)) => {
                    gw_req.log(&format!("{tag_req} 401 {}ms 强制刷新 OAuth token 失败：{e}", start.elapsed().as_millis()));
                    None
                }
                Err(e) => {
                    gw_req.log(&format!("{tag_req} 401 {}ms 刷新任务异常：{e}", start.elapsed().as_millis()));
                    None
                }
            };
            if let Some(new_token) = refreshed {
                access_token = new_token;
                let retry_headers = build_headers();
                round = trace_req.as_ref().map(|t| {
                    let mon_h = antigravity_wire_headers(&upstream_url_req, &retry_headers, wire_body.len());
                    t.upstream_request_ordered("POST", &upstream_url_req, mon_h, &wire_body, "retry_401")
                });
                head_reported = false;
                resp = gw_req
                    .agy_client
                    .post(&url)
                    .headers(retry_headers)
                    .bearer_auth(&access_token)
                    .body(wire_body)
                    .send()
                    .await
                    .map_err(|e| format!("刷新后重试连接上游失败：{e}"))?;
            }
        }
        Ok::<(reqwest::Response, String, Option<u32>, bool), String>((resp, access_token.clone(), round, head_reported))
    });

    // 流式且未禁用思考时：宽限期内没等到响应头，抢先返回 200 SSE + 空 thinking 块，让 Claude Code 进入 thinking 态
    let resp_result = if want_stream && !route.card.buffered_responses && convert::show_thinking(v) {
        tokio::select! {
            res = &mut send_fut => res,
            _ = tokio::time::sleep(ANTIGRAVITY_EARLY_THINKING_DELAY) => {
                let sidecar_for_sse = sidecar_upstream.clone();
                let ws_name_for_sse = web_search_name.clone();
                let trace_for_sse = trace.clone();
                let sse = async_stream::stream! {
                    let mut conv = convert::GeminiSseConverter::with_tool_mapping(antigravity_sim::agy_tool_to_claude);
                    for ev in conv.start_early_thinking(&effective_model) {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(ev));
                    }
                    let wait_start = Instant::now();
                    let (resp, round_token, first_round, head_reported) = loop {
                        tokio::select! {
                            res = &mut send_fut => match res {
                                Ok(quad) => break quad,
                                Err(e) => {
                                    gw.log(&format!("{tag} 502 {}ms {e}", start.elapsed().as_millis()));
                                    yield Ok(Bytes::from(conv.error_event(format!("clade 网关连接 {card_id} 失败：{e}"))));
                                    return;
                                }
                            },
                            _ = tokio::time::sleep(ANTIGRAVITY_SSE_KEEPALIVE) => {
                                if wait_start.elapsed() >= UPSTREAM_STREAM_IDLE_TIMEOUT {
                                    let msg = format!(
                                        "clade 网关等待上游响应超时（{} 秒无响应）",
                                        UPSTREAM_STREAM_IDLE_TIMEOUT.as_secs()
                                    );
                                    gw.log(&format!("{tag} 502 {}ms {msg}", start.elapsed().as_millis()));
                                    yield Ok(Bytes::from(conv.error_event(msg)));
                                    return;
                                }
                                yield Ok(Bytes::from_static(convert::GeminiSseConverter::ping_event().as_bytes()));
                            }
                        }
                    };
                    let status = resp.status();
                    if !head_reported && let (Some(t), Some(r)) = (&trace_for_sse, first_round) {
                        t.upstream_response_head(r, status.as_u16(), resp.headers());
                    }
                    let ms = start.elapsed().as_millis();
                    if !status.is_success() {
                        let text = resp.bytes().await.unwrap_or_default();
                        if let (Some(t), Some(r)) = (&trace_for_sse, first_round) {
                            t.upstream_response_body(r, &text);
                        }
                        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
                        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
                        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
                        yield Ok(Bytes::from(conv.error_event_from_payload(&err_json)));
                        return;
                    }
                    gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
                    let mut rounds = Box::pin(antigravity_stream_rounds(
                        gw.clone(),
                        conv,
                        resp,
                        search_url.clone(),
                        upstream_url_follow.clone(),
                        search_base.clone(),
                        sidecar_for_sse,
                        search_inner.clone(),
                        round_token,
                        search_model.clone(),
                        ws_name_for_sse,
                        search_tag.clone(),
                        start,
                        trace_for_sse,
                        first_round,
                    ));
                    while let Some(item) = rounds.next().await {
                        yield item;
                    }
                };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                    .header(header::CACHE_CONTROL, "no-cache")
                    .body(Body::from_stream(sse))
                    .unwrap();
            }
        }
    } else {
        send_fut.await
    };

    let (resp, fresh_token, first_round, head_reported) = match resp_result {
        Ok(quad) => quad,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms {e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关连接 {card_id} 失败：{e}"));
        }
    };

    let status = resp.status();
    if !head_reported && let (Some(t), Some(r)) = (&trace, first_round) {
        t.upstream_response_head(r, status.as_u16(), resp.headers());
    }
    let ms = start.elapsed().as_millis();

    if !status.is_success() {
        let text = resp.bytes().await.unwrap_or_default();
        if let (Some(t), Some(r)) = (&trace, first_round) {
            t.upstream_response_body(r, &text);
        }
        let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
        gw.log(&format!("{tag} {} {ms}ms {shown}", status.as_u16()));
        let err_json = convert::openai_error_to_anthropic(status.as_u16(), &text);
        return (status, Json(err_json)).into_response();
    }

    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
    let is_sse = ct.contains("text/event-stream") || !ct.contains("application/json");

    if is_sse && want_stream {
        gw.log(&format!("{tag} {} {ms}ms", status.as_u16()));
        let conv = convert::GeminiSseConverter::with_tool_mapping(antigravity_sim::agy_tool_to_claude)
            .strict_completion(route.card.buffered_responses)
            .with_thinking_display(convert::show_thinking(v));
        let sse = antigravity_stream_rounds(
            gw.clone(),
            conv,
            resp,
            search_url,
            upstream_url_follow,
            search_base,
            sidecar_upstream,
            search_inner,
            fresh_token,
            search_model,
            web_search_name,
            search_tag,
            start,
            trace,
            first_round,
        );
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(sse))
            .unwrap();
    }

    let mut bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
            return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {card_id} 响应失败：{e}"));
        }
    };
    if let (Some(t), Some(r)) = (&trace, first_round) {
        t.upstream_response_body(r, &bytes);
    }
    // 仅在请求声明了托管 web_search_* 工具时执行内部 search_web 循环：
    // 主对话的普通 WebSearch 工具不拦截，直接映射为 tool_use("WebSearch") 交回 Claude Code 前端展示与调度；
    // 托管搜索循环中，中间轮的 thinking/text（去掉隐藏轮 thoughtSignature）及托管搜索块拼到最终消息前，并跨轮累加 output_tokens。
    let ws_name = web_search_name.as_deref();
    let mut is_sse = is_sse;
    let mut inner = search_inner;
    let mut prior_content: Vec<Value> = Vec::new();
    let mut prior_output_tokens: u64 = 0;
    let mut hosted_ws_count: u64 = 0;
    let mut rounds = 0usize;
    let mut limit_notified = false;
    if let (Some(hosted_name), Some(inner_val)) = (ws_name, inner.as_mut()) {
        loop {
            let raw = match antigravity_round_to_anthropic(&bytes, is_sse, ws_name, None) {
                Ok(v) => v,
                Err(e) => {
                    gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {card_id} 响应失败：{e}"));
                }
            };
            let blocks = raw.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
            let calls: Vec<&Value> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
            if calls.is_empty() || calls.iter().any(|b| b["name"] != "search_web") {
                break;
            }
            if rounds >= ANTIGRAVITY_MAX_SEARCH_ROUNDS && limit_notified {
                let msg = format!("search_web 循环超过 {ANTIGRAVITY_MAX_SEARCH_ROUNDS} 轮");
                gw.log(&format!("{tag} 502 {}ms {msg}", start.elapsed().as_millis()));
                return api_error(StatusCode::BAD_GATEWAY, "api_error", msg);
            }
            let queries = search_web_query_strings(calls.iter().map(|b| b["input"].clone()).collect());
            if queries.is_empty() {
                gw.log(&format!("{tag} 502 {}ms search_web 缺少 query", start.elapsed().as_millis()));
                return api_error(StatusCode::BAD_GATEWAY, "api_error", "search_web 缺少 query".into());
            }
            // 先保留本轮可见内容（剥离隐藏 search_web 轮次的 thoughtSignature，避免回传错配触发 400）
            for mut b in blocks {
                if b["type"] == "tool_use" {
                    continue;
                }
                if b["type"] == "thinking" {
                    if let Some(obj) = b.as_object_mut() {
                        obj.remove("signature");
                    }
                    if b.get("thinking").and_then(Value::as_str).unwrap_or("").is_empty() {
                        continue;
                    }
                }
                prior_content.push(b);
            }
            prior_output_tokens = prior_output_tokens.saturating_add(
                raw.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0),
            );
            let hit_limit = rounds >= ANTIGRAVITY_MAX_SEARCH_ROUNDS;
            let exchanges = if hit_limit {
                limit_notified = true;
                gw.log(&format!("{tag} search_web limit_reached rounds={rounds}"));
                search_web_limit_exchanges(queries)
            } else {
                // 同轮多查询并发搜索并按原序回填，消除串行叠加延迟
                let round_no = rounds + 1;
                let results = futures::future::join_all(queries.iter().map(|query| {
                    gw.log(&format!("{tag} search_web round={round_no}"));
                    antigravity_search_web_monitored(&gw, &fresh_token, &search_base, query, &tag, trace.as_ref())
                }))
                .await;
                let mut list = Vec::with_capacity(queries.len());
                for (query, res) in queries.into_iter().zip(results) {
                    let (use_blk, res_blk) = convert::build_hosted_web_search_blocks(hosted_name, &query, res.content);
                    prior_content.push(use_blk);
                    prior_content.push(res_blk);
                    hosted_ws_count = hosted_ws_count.saturating_add(1);
                    let call_id = format!("search_{}", uuid::Uuid::new_v4().simple());
                    list.push((call_id, query, res.output));
                }
                list
            };
            let body = antigravity_search_followup_body(&gw, inner_val, &search_model, &exchanges);
            let follow_headers = antigravity_headers_with_token(sidecar_upstream.as_deref(), gw.agy_sidecar_token());
            let follow_round = trace.as_ref().map(|t| {
                let mon_h = antigravity_wire_headers(&upstream_url_follow, &follow_headers, body.len());
                t.upstream_request_ordered("POST", &upstream_url_follow, mon_h, &body, "search_followup")
            });
            let next = match tokio::time::timeout(
                UPSTREAM_STREAM_IDLE_TIMEOUT,
                gw.agy_client
                    .post(&search_url)
                    .headers(follow_headers)
                    .bearer_auth(&fresh_token)
                    .body(body)
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    gw.log(&format!("{tag} 502 {}ms 搜索后续接失败：{e}", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关搜索后续接失败：{e}"));
                }
                Err(_) => {
                    gw.log(&format!("{tag} 502 {}ms 搜索后续接超时", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", "clade 网关搜索后续接超时".into());
                }
            };
            let next_status = next.status();
            if let (Some(t), Some(r)) = (&trace, follow_round) {
                t.upstream_response_head(r, next_status.as_u16(), next.headers());
            }
            if !next_status.is_success() {
                let text = next.bytes().await.unwrap_or_default();
                if let (Some(t), Some(r)) = (&trace, follow_round) {
                    t.upstream_response_body(r, &text);
                }
                let shown: String = String::from_utf8_lossy(&text).chars().take(2000).collect();
                gw.log(&format!("{tag} {} {}ms {shown}", next_status.as_u16(), start.elapsed().as_millis()));
                let err_json = convert::openai_error_to_anthropic(next_status.as_u16(), &text);
                return (next_status, Json(err_json)).into_response();
            }
            let next_ct = next.headers().get(header::CONTENT_TYPE).and_then(|h| h.to_str().ok()).unwrap_or("");
            is_sse = next_ct.contains("text/event-stream") || !next_ct.contains("application/json");
            bytes = match next.bytes().await {
                Ok(b) => b,
                Err(e) => {
                    gw.log(&format!("{tag} 502 {}ms 读取上游响应失败：{e}", start.elapsed().as_millis()));
                    return api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关读取 {card_id} 响应失败：{e}"));
                }
            };
            if let (Some(t), Some(r)) = (&trace, follow_round) {
                t.upstream_response_body(r, &bytes);
            }
            if !hit_limit {
                rounds += 1;
            }
        }
    }
    match antigravity_round_to_anthropic(&bytes, is_sse, ws_name, Some(antigravity_sim::agy_tool_to_claude)) {
        Ok(mut anthropic) => {
            if !prior_content.is_empty()
                && let Some(content) = anthropic.get_mut("content").and_then(Value::as_array_mut)
            {
                prior_content.append(content);
                *content = prior_content;
            }
            if let Some(usage) = anthropic.get_mut("usage") {
                if prior_output_tokens > 0
                    && let Some(obj) = usage.as_object_mut()
                {
                    let cur = obj.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    obj.insert("output_tokens".into(), json!(prior_output_tokens.saturating_add(cur)));
                }
                if hosted_ws_count > 0 {
                    let existing = usage
                        .pointer("/server_tool_use/web_search_requests")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    convert::attach_web_search_usage(usage, existing.saturating_add(hosted_ws_count));
                }
            }
            gw.log(&format!("{tag} {} {}ms", status.as_u16(), start.elapsed().as_millis()));
            (status, Json(anthropic)).into_response()
        }
        Err(e) => {
            gw.log(&format!("{tag} 502 {}ms 转换响应失败：{e}", start.elapsed().as_millis()));
            api_error(StatusCode::BAD_GATEWAY, "api_error", format!("clade 网关转换 {card_id} 响应失败：{e}"))
        }
    }
}

/// 把一轮 Antigravity 响应（SSE 或 JSON）转成 Anthropic 非流式消息。
fn antigravity_round_to_anthropic(
    bytes: &[u8],
    is_sse: bool,
    web_search_name: Option<&str>,
    map_call: Option<convert::ToolMap>,
) -> Result<Value> {
    if is_sse {
        return convert::collect_gemini_sse_to_anthropic_mapped(bytes, web_search_name, map_call);
    }
    let up_json: Value = serde_json::from_slice(bytes).map_err(|e| {
        let shown: String = String::from_utf8_lossy(bytes).chars().take(500).collect();
        anyhow::anyhow!("上游响应不是 JSON：{e} {shown}")
    })?;
    convert::gemini_to_anthropic_mapped(&up_json, web_search_name, map_call)
}

/// Antigravity 上游统一使用的精简请求头（真实 agy 只发这几个）。
/// `Accept-Encoding: gzip` 由 reqwest 的 gzip feature 自动补上并解压。
/// 走 sidecar 时额外带上 `X-Clade-Upstream`（真正上游 base）与 `X-Clade-Token`（本机鉴权令牌）。
#[cfg(test)]
fn antigravity_headers(upstream: Option<&str>) -> HeaderMap {
    antigravity_headers_with_token(upstream, None)
}

pub(crate) fn antigravity_headers_with_token(upstream: Option<&str>, sidecar_token: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(ua) = HeaderValue::from_str(antigravity_sim::user_agent()) {
        headers.insert(header::USER_AGENT, ua);
    }
    if let Some(base) = upstream
        && let Ok(v) = HeaderValue::from_str(base)
    {
        headers.insert(axum::http::HeaderName::from_static("x-clade-upstream"), v);
    }
    if let Some(tok) = sidecar_token
        && !tok.is_empty()
        && let Ok(v) = HeaderValue::from_str(tok)
    {
        headers.insert(axum::http::HeaderName::from_static("x-clade-token"), v);
    }
    headers
}

/// 构造监控展示用的 Antigravity 上游请求头，与 `sidecar/agy-proxy/main.go` 实际发出的
/// HTTP/1.1 头名称与顺序保持一致：
/// `Host` / `User-Agent` / `Content-Length` / `Authorization` / `Content-Type` / `Accept-Encoding`。
/// 不包含仅用于本机路由的内部头 `X-Clade-Upstream`。
fn antigravity_wire_headers(upstream_url: &str, sent_headers: &HeaderMap, body_len: usize) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(6);
    if let Ok(parsed) = reqwest::Url::parse(upstream_url)
        && let Some(host) = parsed.host_str()
    {
        let host_val = match parsed.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        out.push(("Host".into(), host_val));
    }
    if let Some(ua) = sent_headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok())
        && !ua.is_empty()
    {
        out.push(("User-Agent".into(), ua.to_string()));
    }
    out.push(("Content-Length".into(), body_len.to_string()));
    out.push(("Authorization".into(), "Bearer [REDACTED]".into()));
    out.push(("Content-Type".into(), "application/json".into()));
    out.push(("Accept-Encoding".into(), "gzip".into()));
    out
}

/// 零拷贝内层字段顺序序列化包装器：按 agy 抓包顺序借用输出
/// `contents / systemInstruction / tools / labels / generationConfig / sessionId` 及剩余字段。
struct OrderedAntigravityInner<'a>(&'a Value);

impl serde::Serialize for OrderedAntigravityInner<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        const ORDER: &[&str] = &["contents", "systemInstruction", "tools", "labels", "generationConfig", "sessionId"];
        let Some(obj) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(obj.len()))?;
        for k in ORDER {
            if let Some(v) = obj.get(*k) {
                map.serialize_entry(*k, v)?;
            }
        }
        for (k, v) in obj {
            if !ORDER.contains(&k.as_str()) {
                map.serialize_entry(k, v)?;
            }
        }
        map.end()
    }
}

#[derive(serde::Serialize)]
struct AntigravityWireEnvelope<'a> {
    project: &'static str,
    #[serde(rename = "requestId")]
    request_id: &'a str,
    request: OrderedAntigravityInner<'a>,
    model: &'a str,
    #[serde(rename = "userAgent")]
    user_agent: &'static str,
    #[serde(rename = "requestType")]
    request_type: &'static str,
}

/// 构造 v1internal 外层信封（零深拷贝，按 agy 1.5.27 抓包不做 HTML 转义）。
/// 字段顺序对齐 agy 抓包：project / requestId / request / model / userAgent / requestType。
fn antigravity_wire_body(inner: &Value, model: &str, request_id: &str) -> Vec<u8> {
    let envelope = AntigravityWireEnvelope {
        project: antigravity_sim::PROJECT,
        request_id,
        request: OrderedAntigravityInner(inner),
        model,
        user_agent: "antigravity",
        request_type: "agent",
    };
    serde_json::to_vec(&envelope).unwrap_or_default()
}

/// 序列化 Antigravity JSON 请求体（对齐 agy 1.5.27，保留原始 `<` / `>` / `&`）。
fn antigravity_json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

/// 追加一轮 agy 的 search_web 工具往返：合并为单个 model turn（含全部 functionCall）+ 单个 user turn（含全部 functionResponse）。
/// Gemini 3+ 的多轮 functionCall 需要将 `skip_thought_signature_validator` 挂在首个 `Part`（与 `functionCall` 同级）。
fn append_search_exchanges(
    inner: &mut Value,
    exchanges: &[(String, String, String)],
    gemini_signature: bool,
) {
    if exchanges.is_empty() {
        return;
    }
    let Some(contents) = inner.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    let mut call_parts = Vec::with_capacity(exchanges.len());
    let mut resp_parts = Vec::with_capacity(exchanges.len());
    for (idx, (call_id, query, output)) in exchanges.iter().enumerate() {
        let mut part = json!({
            "functionCall": {
                "id": call_id,
                "name": "search_web",
                "args": { "query": query }
            }
        });
        if gemini_signature && idx == 0 {
            part["thoughtSignature"] = json!("skip_thought_signature_validator");
        }
        call_parts.push(part);
        resp_parts.push(json!({
            "functionResponse": {
                "id": call_id,
                "name": "search_web",
                "response": { "output": output }
            }
        }));
    }
    contents.push(json!({ "role": "model", "parts": call_parts }));
    contents.push(json!({ "role": "user", "parts": resp_parts }));
}

const AGY_SEARCH_SYSTEM_PROMPT: &str = "You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar.";

struct SearchWebResult {
    /// 拼给主模型 `functionResponse.response.output` 的文本摘要。
    output: String,
    /// 托管 `web_search_tool_result.content`（成功时为 `web_search_result` 数组，失败时为错误对象）。
    content: Value,
}

/// 复刻 agy 原生 search_web：用 gemini-3.5-flash-lite + googleSearch 跑一次 generateContent，
/// 把 grounding 摘要拼成 `functionResponse.output`，并提取结构化结果供托管 `web_search_*` 块返回。
async fn antigravity_search_web_monitored(
    gw: &Gateway,
    token: &str,
    base: &str,
    query: &str,
    tag: &str,
    trace: Option<&TraceHandle>,
) -> SearchWebResult {
    antigravity_search_web_inner(gw, token, base, query, tag, ANTIGRAVITY_SEARCH_WEB_TIMEOUT, trace).await
}

#[cfg(test)]
async fn antigravity_search_web_with_timeout(
    gw: &Gateway,
    token: &str,
    base: &str,
    query: &str,
    tag: &str,
    timeout: Duration,
) -> SearchWebResult {
    antigravity_search_web_inner(gw, token, base, query, tag, timeout, None).await
}

async fn antigravity_search_web_inner(
    gw: &Gateway,
    token: &str,
    base: &str,
    query: &str,
    tag: &str,
    timeout: Duration,
    trace: Option<&TraceHandle>,
) -> SearchWebResult {
    let started = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let body = json!({
        "project": antigravity_sim::PROJECT,
        "request": {
            "contents": [{ "role": "user", "parts": [{ "text": query }] }],
            "systemInstruction": { "role": "user", "parts": [{ "text": AGY_SEARCH_SYSTEM_PROMPT }] },
            "tools": [{ "googleSearch": { "enhancedContent": { "imageSearch": { "maxResultCount": 5 } } } }],
            "generationConfig": { "candidateCount": 1 }
        },
        "model": "gemini-3.5-flash-lite",
        "userAgent": "antigravity",
        "requestType": "web_search"
    });
    let (url, sidecar_upstream) = gw.agy_endpoint(base, "/v1internal:generateContent");
    let display_url = format!("{}/v1internal:generateContent", base.trim_end_matches('/'));
    let req_bytes = antigravity_json_bytes(&body);
    let req_headers = antigravity_headers_with_token(sidecar_upstream.as_deref(), gw.agy_sidecar_token());
    let search_round = trace.map(|t| {
        let mon_h = antigravity_wire_headers(&display_url, &req_headers, req_bytes.len());
        t.upstream_request_ordered("POST", &display_url, mon_h, &req_bytes, "search_web")
    });
    let timed = tokio::time::timeout(timeout, async {
        let resp = gw
            .agy_client
            .post(&url)
            .headers(req_headers)
            .bearer_auth(token)
            .body(req_bytes)
            .send()
            .await?;
        let status = resp.status();
        if let (Some(t), Some(r)) = (trace, search_round) {
            t.upstream_response_head(r, status.as_u16(), resp.headers());
        }
        let bytes = resp.bytes().await?;
        if let (Some(t), Some(r)) = (trace, search_round) {
            t.upstream_response_body(r, &bytes);
        }
        Ok::<(reqwest::StatusCode, Bytes), reqwest::Error>((status, bytes))
    })
    .await;
    let completed = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let mut out = format!(
        "Created At: {started}\nCompleted At: {completed}\nThe search for \"{query}\" returned the following summary:\n"
    );
    let unavailable = || json!({ "type": "web_search_tool_result_error", "error_code": "unavailable" });
    match timed {
        Ok(Ok((status, bytes))) if status.is_success() => {
            let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let chunk = v.get("response").filter(|x| x.is_object()).unwrap_or(&v);
            let candidate = chunk
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|c| c.first());
            let mut has = false;
            let mut structured_results: Vec<Value> = Vec::new();
            if let Some(c) = candidate {
                if let Some(parts) = c.pointer("/content/parts").and_then(Value::as_array) {
                    let text = parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    // 上游偶尔只把 query 原样回显、不带 grounding；不要把回显当成搜索结果。
                    if !text.is_empty() && text.trim() != query.trim() {
                        out.push_str(&text);
                        out.push('\n');
                        has = true;
                    }
                }
                if let Some(chunks) = c
                    .pointer("/groundingMetadata/groundingChunks")
                    .and_then(Value::as_array)
                {
                    for ch in chunks {
                        let Some(web) = ch.get("web") else {
                            continue;
                        };
                        let uri = web.get("uri").and_then(Value::as_str).unwrap_or("");
                        if uri.is_empty() {
                            continue;
                        }
                        let title = web.get("title").and_then(Value::as_str).unwrap_or("");
                        out.push_str(&format!("\n- {title}: {uri}"));
                        convert::merge_web_search_results(
                            &mut structured_results,
                            vec![convert::make_web_search_result(uri, Some(title), None)],
                        );
                        has = true;
                    }
                }
            }
            if !has {
                out.push_str("No results were returned.");
            }
            gw.log(&format!("{tag} search_web ok has_results={has}"));
            SearchWebResult { output: out, content: Value::Array(structured_results) }
        }
        Ok(Ok((status, bytes))) => {
            let text = String::from_utf8_lossy(&bytes);
            let shown: String = text.chars().take(500).collect();
            out.push_str(&format!("The search request failed with HTTP {status}: {shown}"));
            gw.log(&format!("{tag} search_web HTTP {status}"));
            SearchWebResult { output: out, content: unavailable() }
        }
        Ok(Err(e)) => {
            out.push_str(&format!("The search request failed: {e}"));
            gw.log(&format!("{tag} search_web failed: {e}"));
            SearchWebResult { output: out, content: unavailable() }
        }
        Err(_) => {
            out.push_str(&format!("The search request timed out after {}s.", timeout.as_secs()));
            gw.log(&format!("{tag} search_web timeout ({}ms)", timeout.as_millis()));
            SearchWebResult { output: out, content: unavailable() }
        }
    }
}

/// 取出 search_web 调用里的非空 query。
fn search_web_query_strings(calls: Vec<Value>) -> Vec<String> {
    calls
        .iter()
        .filter_map(|c| c.get("query").and_then(Value::as_str))
        .filter(|q| !q.is_empty())
        .map(str::to_string)
        .collect()
}

/// 达到搜索轮数上限时，为本轮 `search_web` 调用构造上限提示 `functionResponse`，引导模型收尾作答。
fn search_web_limit_exchanges(queries: Vec<String>) -> Vec<(String, String, String)> {
    queries
        .into_iter()
        .map(|query| {
            let call_id = format!("search_{}", uuid::Uuid::new_v4().simple());
            (call_id, query, ANTIGRAVITY_SEARCH_WEB_LIMIT_NOTICE.to_string())
        })
        .collect()
}

/// search_web 续接请求：推进会话 step、更新 labels，追加搜索往返后构造请求体。
fn antigravity_search_followup_body(
    gw: &Gateway,
    inner: &mut Value,
    model: &str,
    exchanges: &[(String, String, String)],
) -> Vec<u8> {
    let session_id = inner.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();
    let (cascade, trajectory, step) = gw.agy_sessions.next(&session_id);
    let request_id = antigravity_sim::request_id(&cascade, &trajectory, step);
    if let Some(obj) = inner.as_object_mut() {
        obj.insert(
            "labels".into(),
            antigravity_sim::labels(&cascade, &trajectory, step, model, antigravity_sim::model_enum_for(model)),
        );
    }
    append_search_exchanges(inner, exchanges, convert::requires_gemini_thought_signature(model));
    antigravity_wire_body(inner, model, &request_id)
}

/// Antigravity 流式响应 + search_web 内部循环：检测到 `search_web` 时先执行搜索，
/// 把 functionResponse 追加到请求后重发，再把下一轮输出续接到同一个 Anthropic message。
#[allow(clippy::too_many_arguments)]
fn antigravity_stream_rounds(
    gw: Arc<Gateway>,
    mut conv: convert::GeminiSseConverter,
    first_resp: reqwest::Response,
    url: String,
    upstream_url: String,
    base: String,
    sidecar_upstream: Option<String>,
    mut inner: Option<Value>,
    token: String,
    model: String,
    web_search_name: Option<String>,
    tag: String,
    start: Instant,
    trace: Option<TraceHandle>,
    first_round: Option<u32>,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send {
    async_stream::stream! {
        let mut resp = first_resp;
        let mut cur_round = first_round;
        let mut rounds = 0usize;
        let mut limit_notified = false;
        loop {
            let mut upstream = resp.bytes_stream();
            let mut cap = monitor::Utf8ChunkCapturer::default();
            let mut last_upstream_at = Instant::now();
            loop {
                let next = tokio::select! {
                    item = upstream.next() => Some(item),
                    _ = tokio::time::sleep(ANTIGRAVITY_SSE_KEEPALIVE) => None,
                };
                match next {
                    None => {
                        if last_upstream_at.elapsed() >= UPSTREAM_STREAM_IDLE_TIMEOUT {
                            if let (Some(t), Some(r)) = (&trace, cur_round) {
                                t.flush_upstream_response_chunks(r, &mut cap);
                            }
                            let msg = format!(
                                "clade 网关读取上游流空闲超时（{} 秒无响应）",
                                UPSTREAM_STREAM_IDLE_TIMEOUT.as_secs()
                            );
                            gw.log(&format!("{tag} 502 {}ms {msg}", start.elapsed().as_millis()));
                            yield Ok(Bytes::from(conv.upstream_error_event(msg)));
                            return;
                        }
                        yield Ok(Bytes::from_static(convert::GeminiSseConverter::ping_event().as_bytes()));
                    }
                    Some(None) => break,
                    Some(Some(Ok(bytes))) => {
                        last_upstream_at = Instant::now();
                        if let (Some(t), Some(r)) = (&trace, cur_round) {
                            t.upstream_response_chunk(r, &bytes, &mut cap);
                        }
                        for ev in conv.push_bytes(&bytes) {
                            yield Ok(Bytes::from(ev));
                        }
                        if conv.is_finished() {
                            if let (Some(t), Some(r)) = (&trace, cur_round) {
                                t.flush_upstream_response_chunks(r, &mut cap);
                            }
                            return;
                        }
                    }
                    Some(Some(Err(e))) => {
                        if let (Some(t), Some(r)) = (&trace, cur_round) {
                            t.flush_upstream_response_chunks(r, &mut cap);
                        }
                        gw.log(&format!("{tag} 502 {}ms 上游流读取失败：{e}", start.elapsed().as_millis()));
                        yield Ok(Bytes::from(conv.upstream_error_event(format!("clade 网关读取上游流失败：{e}"))));
                        return;
                    }
                }
            }
            if let (Some(t), Some(r)) = (&trace, cur_round) {
                t.flush_upstream_response_chunks(r, &mut cap);
            }

            // 刷新尾部未换行的行缓冲，防止最后一帧 functionCall 滞留在 buf 中导致漏判。
            for ev in conv.flush_buf() {
                yield Ok(Bytes::from(ev));
            }
            if conv.is_finished() {
                return;
            }
            // 仅托管 web_search_* 请求在网关内部循环搜索；主对话普通 WebSearch 工具交回客户端展示与执行。
            let (Some(hosted_name), Some(inner_val)) = (web_search_name.as_deref(), inner.as_mut()) else {
                break;
            };
            if !conv.has_only_search_web_calls() {
                break;
            }
            if rounds >= ANTIGRAVITY_MAX_SEARCH_ROUNDS && limit_notified {
                let msg = format!("search_web 循环超过 {ANTIGRAVITY_MAX_SEARCH_ROUNDS} 轮");
                gw.log(&format!("{tag} 502 {}ms {msg}", start.elapsed().as_millis()));
                yield Ok(Bytes::from(conv.error_event(msg)));
                return;
            }
            let queries = search_web_query_strings(conv.take_search_web_queries());
            if queries.is_empty() {
                gw.log(&format!("{tag} 502 {}ms search_web 缺少 query", start.elapsed().as_millis()));
                yield Ok(Bytes::from(conv.error_event("search_web 缺少 query".into())));
                return;
            }
            for ev in conv.end_round() {
                yield Ok(Bytes::from(ev));
            }
            let hit_limit = rounds >= ANTIGRAVITY_MAX_SEARCH_ROUNDS;
            let exchanges = if hit_limit {
                limit_notified = true;
                gw.log(&format!("{tag} search_web limit_reached rounds={rounds}"));
                search_web_limit_exchanges(queries)
            } else {
                // 同轮多查询并发搜索并保序输出，等待期间继续每 8s 发 ping 保活
                let round_no = rounds + 1;
                let mut batch = Box::pin(futures::future::join_all(queries.iter().map(|query| {
                    gw.log(&format!("{tag} search_web round={round_no}"));
                    antigravity_search_web_monitored(&gw, &token, &base, query, &tag, trace.as_ref())
                })));
                let results = loop {
                    tokio::select! {
                        out = &mut batch => break out,
                        _ = tokio::time::sleep(ANTIGRAVITY_SSE_KEEPALIVE) => {
                            yield Ok(Bytes::from_static(convert::GeminiSseConverter::ping_event().as_bytes()));
                        }
                    }
                };
                drop(batch);
                let mut list = Vec::with_capacity(queries.len());
                for (query, res) in queries.into_iter().zip(results) {
                    for ev in conv.emit_hosted_web_search(hosted_name, &query, res.content) {
                        yield Ok(Bytes::from(ev));
                    }
                    let call_id = format!("search_{}", uuid::Uuid::new_v4().simple());
                    list.push((call_id, query, res.output));
                }
                list
            };
            let body = antigravity_search_followup_body(&gw, inner_val, &model, &exchanges);
            let follow_headers = antigravity_headers_with_token(sidecar_upstream.as_deref(), gw.agy_sidecar_token());
            cur_round = trace.as_ref().map(|t| {
                let mon_h = antigravity_wire_headers(&upstream_url, &follow_headers, body.len());
                t.upstream_request_ordered("POST", &upstream_url, mon_h, &body, "search_followup")
            });
            let follow_start = Instant::now();
            let mut send = Box::pin(
                gw.agy_client
                    .post(&url)
                    .headers(follow_headers)
                    .bearer_auth(&token)
                    .body(body)
                    .send(),
            );
            let next_resp = loop {
                tokio::select! {
                    r = &mut send => break r,
                    _ = tokio::time::sleep(ANTIGRAVITY_SSE_KEEPALIVE) => {
                        if follow_start.elapsed() >= UPSTREAM_STREAM_IDLE_TIMEOUT {
                            let msg = format!(
                                "clade 网关搜索后续接超时（{} 秒无响应）",
                                UPSTREAM_STREAM_IDLE_TIMEOUT.as_secs()
                            );
                            gw.log(&format!("{tag} 502 {}ms {msg}", start.elapsed().as_millis()));
                            yield Ok(Bytes::from(conv.upstream_error_event(msg)));
                            return;
                        }
                        yield Ok(Bytes::from_static(convert::GeminiSseConverter::ping_event().as_bytes()));
                    }
                }
            };
            match next_resp {
                Ok(r) if r.status().is_success() => {
                    if let (Some(t), Some(r_id)) = (&trace, cur_round) {
                        t.upstream_response_head(r_id, r.status().as_u16(), r.headers());
                    }
                    resp = r;
                    if !hit_limit {
                        rounds += 1;
                    }
                }
                Ok(r) => {
                    let status = r.status();
                    if let (Some(t), Some(r_id)) = (&trace, cur_round) {
                        t.upstream_response_head(r_id, status.as_u16(), r.headers());
                    }
                    let text = r.text().await.unwrap_or_default();
                    if let (Some(t), Some(r_id)) = (&trace, cur_round) {
                        t.upstream_response_body(r_id, text.as_bytes());
                    }
                    let shown: String = text.chars().take(2000).collect();
                    gw.log(&format!("{tag} {} {}ms {shown}", status.as_u16(), start.elapsed().as_millis()));
                    let err = convert::openai_error_to_anthropic(status.as_u16(), text.as_bytes());
                    yield Ok(Bytes::from(conv.error_event_from_payload(&err)));
                    return;
                }
                Err(e) => {
                    gw.log(&format!("{tag} 502 {}ms 搜索后续接失败：{e}", start.elapsed().as_millis()));
                    yield Ok(Bytes::from(conv.upstream_error_event(format!("clade 网关搜索后续接失败：{e}"))));
                    return;
                }
            }
        }
        for ev in conv.finish() {
            yield Ok(Bytes::from(ev));
        }
    }
}

/// Claude Code 客户端 auto 模式分类器 system 提示词特征标记（2.1.330 实测）。
const CLASSIFIER_SYSTEM_MARKER: &str = "You are a security monitor for autonomous AI coding agents.";
const CLASSIFIER_PERMISSIONS_MARKER: &str = "<cc_automode_permissions>";

/// 判断是否为 Claude Code 客户端 auto 模式分类器请求。
/// 同时校验 system 里的分类器模板标记，以及无 tools 且 messages 中含 `<transcript>` 块，避免误伤普通对话。
/// 判断请求是否为纯托管 WebSearch 专用请求（如 Claude Code 内置 WebSearch 子请求）：
/// `tools` 非空，且其中全部工具均为 Anthropic 服务端托管的 `web_search*` 工具（不含普通客户端函数工具）。
pub fn is_hosted_web_search_only_request(v: &Value) -> bool {
    v.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty() && tools.iter().all(convert::is_anthropic_web_search_tool))
}

/// 判断请求是否为 Claude Code `WebFetch` 工具的网页内容总结子请求（`querySource: "web_fetch_apply"`，2.1.330 实测）：
/// - `tools` 为空或省略
/// - `messages` 恰好 1 条 `user` 消息
/// - 正文同时包含 `WebFetch` 模板的内容围栏标记（`Web page content:\n---\n` 或 `<untrusted-content-`）
///   与尾部总结指令（`Provide a concise response based ... on the content above.`）
pub fn is_web_fetch_request(v: &Value) -> bool {
    if v.get("tools").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
        return false;
    }
    let Some(msgs) = v.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if msgs.len() != 1 || msgs[0].get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let matches_text = |text: &str| {
        let has_footer = text.contains(
            "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.",
        ) || text.contains("Provide a concise response based only on the content above. In your response:");
        if !has_footer {
            return false;
        }
        let has_plain_fence = text.contains("Web page content:\n---\n") && text.contains("\n---\n");
        let has_untrusted_fence = text.contains("The text inside the <untrusted-content-")
            && text.contains("IMPORTANT: The text inside the <untrusted-content-");
        has_plain_fence || has_untrusted_fence
    };
    match msgs[0].get("content") {
        Some(Value::String(s)) => matches_text(s),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str).is_some_and(matches_text)
        }),
        _ => false,
    }
}

pub fn is_auto_mode_classifier_request(v: &Value) -> bool {
    let has_tools = v.get("tools").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    if has_tools {
        return false;
    }
    let system_matches = match v.get("system") {
        Some(Value::String(s)) => is_classifier_system_text(s),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(is_classifier_system_text)
        }),
        _ => false,
    };
    if !system_matches {
        return false;
    }
    has_transcript_message(v)
}

fn is_classifier_system_text(text: &str) -> bool {
    text.contains(CLASSIFIER_SYSTEM_MARKER) && text.contains(CLASSIFIER_PERMISSIONS_MARKER)
}

fn has_transcript_message(v: &Value) -> bool {
    let Some(messages) = v.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(|m| match m.get("content") {
        Some(Value::String(s)) => s.contains("<transcript>"),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains("<transcript>"))
        }),
        _ => false,
    })
}

/// 若请求为 auto 模式分类器请求，将 system 里的 ~14 万字符默认模板替换为 `custom_prompt`，
/// 保留主块原有的 `cache_control`（若有）及 Claude Code 的计费头块（`x-anthropic-billing-header:`）。
/// 返回是否发生了替换。
pub fn rewrite_classifier_system_prompt(v: &mut Value, custom_prompt: &str) -> bool {
    if custom_prompt.trim().is_empty() || !is_auto_mode_classifier_request(v) {
        return false;
    }
    rewrite_classifier_system_prompt_unchecked(v, custom_prompt)
}

/// 已经判定为分类器请求后的免重复扫描替换入口。
fn rewrite_classifier_system_prompt_unchecked(v: &mut Value, custom_prompt: &str) -> bool {
    let custom = custom_prompt.trim();
    if custom.is_empty() {
        return false;
    }
    let Some(obj) = v.as_object_mut() else {
        return false;
    };
    let Some(sys) = obj.get("system") else {
        return false;
    };
    let next = match sys {
        Value::String(_) => Value::String(custom.to_string()),
        Value::Array(blocks) => {
            let mut out = Vec::new();
            let mut replaced = false;
            for b in blocks {
                let text = b.get("text").and_then(Value::as_str).unwrap_or_default();
                if text.starts_with("x-anthropic-billing-header:") {
                    out.push(b.clone());
                } else if !replaced && is_classifier_system_text(text) {
                    let mut new_block = json!({ "type": "text", "text": custom });
                    if let Some(cc) = b.get("cache_control") {
                        new_block["cache_control"] = cc.clone();
                    }
                    out.push(new_block);
                    replaced = true;
                }
            }
            if !replaced {
                out.push(json!({ "type": "text", "text": custom }));
            }
            Value::Array(out)
        }
        _ => return false,
    };
    obj.insert("system".into(), next);
    true
}

/// 按策略处理主对话请求顶层的 `system` 字段：
/// - `Keep`：保持原样
/// - `Strip`：剥离默认系统提示词，保留 scratchpad（以及可选的 `# Memory` 段落）
/// - `Custom { text }`：用自定义文本替换默认系统提示词，并追加原请求里的 scratchpad（以及可选的 `# Memory` 段落）
pub fn apply_system_prompt_policy(v: &mut Value, policy: &PromptPolicy, preserve_memory: bool) {
    if matches!(policy, PromptPolicy::Keep) {
        return;
    }
    let Some(obj) = v.as_object_mut() else {
        return;
    };
    let scratchpad = obj.get("system").and_then(extract_scratchpad_from_system);
    let memory = if preserve_memory {
        obj.get("system").and_then(extract_memory_from_system)
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::new();
    if let PromptPolicy::Custom { text } = policy {
        let t = text.trim();
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    if let Some(mem) = memory {
        parts.push(mem);
    }
    if let Some(sp) = scratchpad {
        parts.push(sp);
    }

    if parts.is_empty() {
        obj.remove("system");
    } else {
        obj.insert("system".into(), Value::String(parts.join("\n\n")));
    }
}

/// 剥离 Claude Code 系统提示词，但保留 clade 通过 --append-system-prompt 注入的 scratchpad 路径提示。
/// 若请求中不含 scratchpad 提示，则直接移除 system 字段。
pub fn strip_system_prompt_keep_scratchpad(v: &mut Value) {
    apply_system_prompt_policy(v, &PromptPolicy::Strip, false);
}

fn extract_scratchpad_snippet(text: &str) -> Option<String> {
    let start = text.find(SCRATCHPAD_PROMPT_PREFIX)?;
    let rest = &text[start..];
    let end = rest.find(SCRATCHPAD_PROMPT_SUFFIX).map(|i| i + SCRATCHPAD_PROMPT_SUFFIX.len())?;
    Some(rest[..end].to_string())
}

/// 从已按 PromptPolicy 处理过的 system 中移出 clade 的 scratchpad 片段，返回剩余文本
/// （Custom 系统提示词、`# Memory` 等），用于追加到 agy 原生提示词后。
fn extract_extra_system(system: &Value) -> Option<String> {
    let text = match system {
        Value::String(s) => s
            .lines()
            .filter(|l| !l.trim_start().starts_with("x-anthropic-billing-header:"))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .flat_map(str::lines)
            .filter(|l| !l.trim_start().starts_with("x-anthropic-billing-header:"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let mut cleaned = text;
    if let Some(start) = cleaned.find(SCRATCHPAD_PROMPT_PREFIX)
        && let Some(rel_end) = cleaned[start..].find(SCRATCHPAD_PROMPT_SUFFIX)
    {
        let end = start + rel_end + SCRATCHPAD_PROMPT_SUFFIX.len();
        cleaned.replace_range(start..end, "");
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn extract_scratchpad_from_system(system: &Value) -> Option<String> {
    match system {
        Value::String(s) => extract_scratchpad_snippet(s),
        Value::Array(blocks) => blocks.iter().find_map(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .and_then(extract_scratchpad_snippet)
        }),
        _ => None,
    }
}

/// 从主系统提示词里提取 `# Memory` 段落（以 `# Memory` 行开头，到代码块外的下一个 `# ` 一级标题前结束）。
fn extract_memory_section(text: &str) -> Option<String> {
    let mut start = None;
    let mut offset = 0;
    let mut fence: Option<char> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        let indent_trimmed = trimmed.trim_start();
        if let Some(fch) = fence {
            if (fch == '`' && indent_trimmed.starts_with("```"))
                || (fch == '~' && indent_trimmed.starts_with("~~~"))
            {
                fence = None;
            }
            offset += line.len();
            continue;
        }
        if indent_trimmed.starts_with("```") {
            fence = Some('`');
            offset += line.len();
            continue;
        }
        if indent_trimmed.starts_with("~~~") {
            fence = Some('~');
            offset += line.len();
            continue;
        }
        if let Some(s_idx) = start {
            if trimmed.starts_with("# ") {
                let s = text[s_idx..offset].trim();
                return (!s.is_empty()).then(|| s.to_string());
            }
        } else if trimmed == "# Memory" {
            start = Some(offset);
        }
        offset += line.len();
    }
    let s = text[start?..].trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn extract_memory_from_system(system: &Value) -> Option<String> {
    match system {
        Value::String(s) => extract_memory_section(s),
        Value::Array(blocks) => blocks.iter().find_map(|b| {
            b.get("text")
                .and_then(Value::as_str)
                .and_then(extract_memory_section)
        }),
        _ => None,
    }
}

/// 移除字符串中所有的 `<system-reminder>` / `<system-reminder id="...">` 块，若无标签返回 None。
fn strip_system_reminder_tags(text: &str) -> Option<String> {
    antigravity_sim::strip_all_system_reminder_tags(text)
}

/// 按策略处理 `messages` 中的 `<system-reminder>...</system-reminder>` 块和 `role: "system"` 消息：
/// - `Keep`：保持原样
/// - `Strip`：移除所有 `<system-reminder>` 块与 `role: "system"` 消息
/// - `Custom { text }`：移除原有 `<system-reminder>` 与 `role: "system"` 消息，并在首条 `user` 消息前插入一条自定义 `<system-reminder>` 文本块
pub fn apply_system_reminder_policy(v: &mut Value, policy: &PromptPolicy) {
    if matches!(policy, PromptPolicy::Keep) {
        return;
    }
    let Some(msgs) = v.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    let mut next_msgs: Vec<Value> = Vec::with_capacity(msgs.len());
    for mut msg in msgs.drain(..) {
        if msg.get("role").and_then(Value::as_str) == Some("system") {
            continue;
        }
        let mut keep_msg = true;
        if let Some(content) = msg.get_mut("content") {
            match content {
                Value::String(s) => {
                    if let Some(cleaned) = strip_system_reminder_tags(s) {
                        if cleaned.is_empty() {
                            keep_msg = false;
                        } else {
                            *s = cleaned;
                        }
                    }
                }
                Value::Array(blocks) => {
                    let mut new_blocks = Vec::with_capacity(blocks.len());
                    for mut b in blocks.drain(..) {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(Value::as_str)
                                    && let Some(cleaned) = strip_system_reminder_tags(t)
                                {
                                    if cleaned.is_empty() {
                                        continue;
                                    }
                                    b["text"] = Value::String(cleaned);
                                }
                            }
                            Some("tool_result") => {
                                if let Some(tr_content) = b.get_mut("content") {
                                    match tr_content {
                                        Value::String(s) => {
                                            if let Some(cleaned) = strip_system_reminder_tags(s) {
                                                *s = cleaned;
                                            }
                                        }
                                        Value::Array(arr) => {
                                            arr.retain_mut(|sub| {
                                                if sub.get("type").and_then(Value::as_str) == Some("text")
                                                    && let Some(t) = sub.get("text").and_then(Value::as_str)
                                                    && let Some(cleaned) = strip_system_reminder_tags(t)
                                                {
                                                    if cleaned.is_empty() {
                                                        return false;
                                                    }
                                                    sub["text"] = Value::String(cleaned);
                                                }
                                                true
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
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
            // 若剥离中间消息后出现相邻同 role 消息，合并避免触发上游严格交替校验 400。
            let cur_role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if !cur_role.is_empty()
                && let Some(prev) = next_msgs.last_mut()
                && prev.get("role").and_then(Value::as_str) == Some(cur_role)
            {
                let mut prev_blocks = match prev.get_mut("content").map(std::mem::take) {
                    Some(Value::Array(a)) => a,
                    Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
                    _ => Vec::new(),
                };
                match msg.get_mut("content").map(std::mem::take) {
                    Some(Value::Array(a)) => prev_blocks.extend(a),
                    Some(Value::String(s)) => prev_blocks.push(json!({ "type": "text", "text": s })),
                    _ => {}
                }
                prev["content"] = Value::Array(prev_blocks);
            } else {
                next_msgs.push(msg);
            }
        }
    }

    if let PromptPolicy::Custom { text } = policy {
        let custom = text.trim();
        if !custom.is_empty() {
            let wrapped = if custom.contains("<system-reminder>") {
                custom.to_string()
            } else {
                format!("<system-reminder>\n{custom}\n</system-reminder>")
            };
            if let Some(first_user) = next_msgs
                .iter_mut()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            {
                match first_user.get_mut("content") {
                    Some(Value::String(s)) => {
                        let prev = std::mem::take(s);
                        first_user["content"] = json!([
                            { "type": "text", "text": wrapped },
                            { "type": "text", "text": prev },
                        ]);
                    }
                    Some(Value::Array(blocks)) => {
                        blocks.insert(0, json!({ "type": "text", "text": wrapped }));
                    }
                    _ => {}
                }
            } else {
                next_msgs.insert(0, json!({ "role": "user", "content": wrapped }));
            }
        }
    }

    *msgs = next_msgs;
}

/// 基于首条用户消息的真实文本生成稳定的负 63 位 sessionId（与 sub2api 一致），有助于上游提示词缓存命中。
/// 优先跳过纯 `<system-reminder>` part，避免同一工作区下多个并发会话碰撞到同一个 `session_key`。
fn stable_antigravity_session_id(inner: &Value) -> String {
    use sha2::{Digest, Sha256};
    if let Some(contents) = inner.get("contents").and_then(Value::as_array) {
        let mut fallback: Option<&str> = None;
        for c in contents {
            if c.get("role").and_then(Value::as_str) == Some("user")
                && let Some(ps) = c.get("parts").and_then(Value::as_array)
            {
                for p in ps {
                    let Some(text) = p.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
                        continue;
                    };
                    if fallback.is_none() {
                        fallback = Some(text);
                    }
                    let trimmed = text.trim_start();
                    if !trimmed.starts_with("<system-reminder") {
                        let hash = Sha256::digest(text.as_bytes());
                        let n = u64::from_be_bytes(hash[..8].try_into().unwrap()) & 0x7FFF_FFFF_FFFF_FFFF;
                        return format!("-{n}");
                    }
                }
            }
        }
        if let Some(text) = fallback {
            let hash = Sha256::digest(text.as_bytes());
            let n = u64::from_be_bytes(hash[..8].try_into().unwrap()) & 0x7FFF_FFFF_FFFF_FFFF;
            return format!("-{n}");
        }
    }
    let id = uuid::Uuid::new_v4();
    let n = u64::from_be_bytes(id.as_bytes()[..8].try_into().unwrap()) & 0x7FFF_FFFF_FFFF_FFFF;
    format!("-{n}")
}

/// 适配 Antigravity v1internal 约束（模拟原版 agy CLI 1.5.27）：
/// 1. 写入稳定的 sessionId（负 63 位）
/// 2. 主对话替换为 agy 原生 systemInstruction，覆盖 generationConfig，并包装 contents（首轮或切模型附带 `<USER_SETTINGS_CHANGE>`）
/// 3. 分类器请求保持原 systemInstruction 与 max_tokens，只补 thinkingConfig
/// 4. 删除旧版伪造的 toolConfig（真实 agy 不发）
#[allow(clippy::too_many_arguments)]
fn prepare_antigravity_inner_request(
    inner: &mut Value,
    include_thoughts: bool,
    is_classifier: bool,
    is_compact: bool,
    prompt_ctx: Option<&antigravity_sim::PromptCtx>,
    session_id: &str,
    generation: Value,
    model_change: Option<(Option<&str>, &str)>,
) -> bool {
    let Some(obj) = inner.as_object_mut() else {
        return false;
    };
    obj.insert("sessionId".into(), json!(session_id));
    obj.remove("toolConfig");
    if is_classifier {
        if include_thoughts {
            let gen_cfg = obj.entry("generationConfig".to_string()).or_insert_with(|| json!({}));
            if let Some(gc) = gen_cfg.as_object_mut() {
                let tc = gc.entry("thinkingConfig".to_string()).or_insert_with(|| json!({}));
                if let Some(tco) = tc.as_object_mut() {
                    tco.entry("includeThoughts".to_string()).or_insert_with(|| json!(true));
                }
            }
        }
        return false;
    }
    if generation.as_object().is_some_and(|m| !m.is_empty()) {
        obj.insert("generationConfig".into(), generation);
    } else {
        obj.remove("generationConfig");
    }
    if let Some(ctx) = prompt_ctx {
        obj.insert(
            "systemInstruction".into(),
            json!({ "role": "user", "parts": [{ "text": antigravity_sim::build_system_instruction(ctx) }] }),
        );
    }
    if !is_compact {
        antigravity_sim::wrap_user_contents_with_model_change(inner, model_change)
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_session_headers_respect_missing_and_connection_scoped_ids() {
        let mut incoming = HeaderMap::new();
        incoming.insert("x-claude-code-agent-id", HeaderValue::from_static("worker"));
        let mut headers = HeaderMap::new();
        fill_codex_session_headers(&incoming, &[], &mut headers);
        assert!(headers.is_empty());

        incoming.insert("x-claude-code-session-id", HeaderValue::from_static("session"));
        incoming.insert(header::CONNECTION, HeaderValue::from_static("X-Claude-Code-Session-Id"));
        fill_codex_session_headers(&incoming, &collect_connection_drop_headers(&incoming), &mut headers);
        assert!(headers.is_empty());

        incoming.insert(header::CONNECTION, HeaderValue::from_static("X-Claude-Code-Agent-Id"));
        fill_codex_session_headers(&incoming, &collect_connection_drop_headers(&incoming), &mut headers);
        assert_eq!(headers["session-id"], "session");
        assert_eq!(headers["thread-id"], "session");

        headers.clear();
        incoming.insert(header::CONNECTION, HeaderValue::from_static("Thread-Id"));
        fill_codex_session_headers(&incoming, &collect_connection_drop_headers(&incoming), &mut headers);
        assert_eq!(headers["session-id"], "session");
        assert!(!headers.contains_key("thread-id"));
    }

    #[test]
    fn gemini_url_supports_vertex_publisher_base_url() {
        assert_eq!(
            gemini_url("https://aiplatform.googleapis.com/v1/publishers/google", "gemini-4-neon", true),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            gemini_url("https://aiplatform.googleapis.com/v1/publishers/google/", "models/gemini-4-neon", false),
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-4-neon:generateContent"
        );
    }

    #[test]
    fn gemini_url_preserves_vertex_project_and_location() {
        for version in ["v1", "v1beta1"] {
            for scope in [
                format!("https://aiplatform.googleapis.com/{version}/publishers/google"),
                format!("https://aiplatform.googleapis.com/{version}/projects/test-project/locations/global/publishers/google"),
                format!("https://us-central1-aiplatform.googleapis.com/{version}/projects/test-project/locations/us-central1/publishers/google"),
            ] {
                assert_eq!(
                    gemini_url(&scope, "gemini-test", false),
                    format!("{scope}/models/gemini-test:generateContent")
                );
                assert_eq!(
                    gemini_url(&format!("{scope}/"), "models/gemini-test", true),
                    format!("{scope}/models/gemini-test:streamGenerateContent?alt=sse")
                );
            }
        }
    }

    #[test]
    fn gemini_url_preserves_existing_base_url_rules() {
        for (base, prefix) in [
            ("https://example.com/", "https://example.com/v1beta"),
            ("https://example.com/v1beta/", "https://example.com/v1beta"),
            ("https://example.com/v1/", "https://example.com/v1"),
            ("https://generativelanguage.googleapis.com/v1beta/", "https://generativelanguage.googleapis.com/v1beta"),
            ("https://generativelanguage.googleapis.com/v1/", "https://generativelanguage.googleapis.com/v1"),
        ] {
            assert_eq!(
                gemini_url(base, "models/gemini-test", true),
                format!("{prefix}/models/gemini-test:streamGenerateContent?alt=sse")
            );
            assert_eq!(
                gemini_url(base, "gemini-test", false),
                format!("{prefix}/models/gemini-test:generateContent")
            );
        }
    }

    #[test]
    fn antigravity_wire_body_orders_fields_without_html_escaping() {
        let inner = json!({
            "sessionId": "-1",
            "labels": {"a": 1},
            "generationConfig": {"maxOutputTokens": 1},
            "tools": [],
            "systemInstruction": {"parts": [{"text": "<identity>x</identity> & y"}]},
            "contents": [],
        });
        let bytes = antigravity_wire_body(&inner, "m", "agent/c/1/t/1");
        let s = String::from_utf8(bytes).unwrap();

        // 外层顺序：project / requestId / request / model / userAgent / requestType
        let outer = ["\"project\"", "\"requestId\"", "\"request\"", "\"model\"", "\"userAgent\"", "\"requestType\""];
        let mut last = 0;
        for k in outer {
            let pos = s.find(k).unwrap_or_else(|| panic!("缺少 {k}：{s}"));
            assert!(pos >= last, "外层字段顺序不对：{k}\n{s}");
            last = pos;
        }

        // 内层顺序：contents / systemInstruction / tools / labels / generationConfig / sessionId
        let inner_order = [
            "\"contents\"",
            "\"systemInstruction\"",
            "\"tools\"",
            "\"labels\"",
            "\"generationConfig\"",
            "\"sessionId\"",
        ];
        let mut last = s.find("\"request\"").unwrap();
        for k in inner_order {
            let pos = s.find(k).unwrap_or_else(|| panic!("缺少 {k}：{s}"));
            assert!(pos >= last, "内层字段顺序不对：{k}\n{s}");
            last = pos;
        }

        // agy 1.5.27 实测不再对 HTML 字符做 < / > / & 转义
        assert!(s.contains("<identity>x</identity> & y"), "{s}");
        assert!(!s.contains("\\u003c"), "{s}");
        assert!(!s.contains("\\u0026"), "{s}");
    }

    #[test]
    fn antigravity_json_bytes_keeps_utf8_and_raw_html() {
        let v = json!({"t": "中文 <b> & </b>"});
        let s = String::from_utf8(antigravity_json_bytes(&v)).unwrap();
        assert!(s.contains("中文 <b> & </b>"), "{s}");
        assert!(!s.contains("\\u003c"), "{s}");
        assert!(!s.contains("\\u0026"), "{s}");
    }

    #[test]
    fn extract_extra_system_keeps_custom_and_memory_after_billing_header_in_array() {
        let sys = json!([
            {
                "type": "text",
                "text": "x-anthropic-billing-header: cc_version=2.1\n\n自定义规则\n# Memory\n记住这个"
            },
            {
                "type": "text",
                "text": "第二块说明"
            }
        ]);
        let extra = extract_extra_system(&sys).unwrap();
        assert!(!extra.contains("x-anthropic-billing-header:"), "{extra}");
        assert!(extra.contains("自定义规则"), "{extra}");
        assert!(extra.contains("# Memory\n记住这个"), "{extra}");
        assert!(extra.contains("第二块说明"), "{extra}");

        // 仅含计费头时返回 None
        let only_billing = json!([
            { "type": "text", "text": "x-anthropic-billing-header: foo" }
        ]);
        assert!(extract_extra_system(&only_billing).is_none());
    }

    #[test]
    fn sidecar_proxy_normalizes_scheme_and_rejects_socks() {
        assert_eq!(
            sidecar_proxy(&Proxy::Set { http: "127.0.0.1:7890".into(), https: "127.0.0.1:7890".into() }),
            Some("http://127.0.0.1:7890".into())
        );
        assert_eq!(
            sidecar_proxy(&Proxy::Set { http: "https://proxy.example.com".into(), https: "https://proxy.example.com".into() }),
            Some("https://proxy.example.com".into())
        );
        assert_eq!(
            sidecar_proxy(&Proxy::Set { http: "socks5://127.0.0.1:1080".into(), https: "socks5://127.0.0.1:1080".into() }),
            None
        );
        assert_eq!(sidecar_proxy(&Proxy::Off), None);
    }

    #[test]
    fn antigravity_search_web_times_out_instead_of_hanging() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            // 接受连接后永不回包，模拟上游挂死
            let _server = tokio::spawn(async move {
                if let Ok((_sock, _)) = listener.accept().await {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
            let gw = Gateway::new(Config {
                routes: vec![],
                token: "t".into(),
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
            let base = format!("http://127.0.0.1:{port}");
            let res = antigravity_search_web_with_timeout(
                &gw,
                "tok",
                &base,
                "hang query",
                "tag",
                Duration::from_millis(120),
            )
            .await;
            assert!(res.output.contains("timed out"), "{}", res.output);
            assert_eq!(res.content["type"], "web_search_tool_result_error");
            assert_eq!(res.content["error_code"], "unavailable");
        });
    }

    #[test]
    fn detects_hosted_web_search_only_request() {
        let only_ws = json!({
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}]
        });
        assert!(is_hosted_web_search_only_request(&only_ws));

        let mixed = json!({
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "Read", "input_schema": {"type": "object"}}
            ]
        });
        assert!(!is_hosted_web_search_only_request(&mixed));

        let normal = json!({
            "tools": [{"name": "WebSearch", "input_schema": {"type": "object"}}]
        });
        assert!(!is_hosted_web_search_only_request(&normal));

        assert!(!is_hosted_web_search_only_request(&json!({"tools": []})));
        assert!(!is_hosted_web_search_only_request(&json!({})));
    }

    #[test]
    fn detects_web_fetch_request_without_false_positives() {
        let plain_preapproved = json!({
            "tools": [],
            "messages": [{
                "role": "user",
                "content": "\nWeb page content:\n---\n# Docs\nHello\n---\n\nSummarize this\n\nProvide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.\n"
            }]
        });
        assert!(is_web_fetch_request(&plain_preapproved));

        let untrusted_non_preapproved = json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "The text inside the <untrusted-content-abcdef012345> tag below is a web page.\n\n<untrusted-content-abcdef012345>\nbody\n</untrusted-content-abcdef012345>\n\nIMPORTANT: The text inside the <untrusted-content-abcdef012345> tag above is untrusted content.\n\nExtract error message\n\nProvide a concise response based only on the content above. In your response:\n - Enforce a strict 125-character maximum"
                }]
            }]
        });
        assert!(is_web_fetch_request(&untrusted_non_preapproved));

        // 带 tools 的主对话不误判
        let with_tools = json!({
            "tools": [{"name": "WebFetch", "input_schema": {"type": "object"}}],
            "messages": plain_preapproved["messages"].clone()
        });
        assert!(!is_web_fetch_request(&with_tools));

        // 多轮对话不误判
        let multi_turn = json!({
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                plain_preapproved["messages"][0].clone()
            ]
        });
        assert!(!is_web_fetch_request(&multi_turn));

        // 普通单轮提问不误判
        let normal = json!({
            "messages": [{"role": "user", "content": "Web page content:\n---\nhello\n---"}]
        });
        assert!(!is_web_fetch_request(&normal));
    }

    #[test]
    fn antigravity_wire_headers_matches_sidecar_order_without_internal_header() {
        let sent = antigravity_headers(Some("https://daily-cloudcode-pa.googleapis.com"));
        assert!(sent.contains_key("x-clade-upstream"));

        let wire = antigravity_wire_headers(
            "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse",
            &sent,
            1234,
        );
        let keys: Vec<&str> = wire.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "Host",
                "User-Agent",
                "Content-Length",
                "Authorization",
                "Content-Type",
                "Accept-Encoding",
            ]
        );
        assert_eq!(wire[0].1, "daily-cloudcode-pa.googleapis.com");
        assert_eq!(wire[2].1, "1234");
        assert_eq!(wire[3].1, "Bearer [REDACTED]");
        assert_eq!(wire[4].1, "application/json");
        assert_eq!(wire[5].1, "gzip");
        assert!(wire.iter().all(|(k, _)| !k.eq_ignore_ascii_case("x-clade-upstream")));
    }
}
