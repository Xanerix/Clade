//! 网关出站/入站消息实时监控基础设施（不依赖 tauri，clade.exe 网关与 clade-gui 共用）。
//!
//! 架构设计：
//! - 网关侧（clade.exe）：每个聚合网关在本地 axum 上暴露 `/_clade/monitor/stream`（SSE）与
//!   `/_clade/monitor/health`，并用独立的随机 `monitor_token` 鉴权（与代理转发 token 隔离）。
//!   真实会话启动时在 `~/.clade/run/gw-<pid>-<port>.json` 登记，进程退出时清理。
//!   `MonitorHub` 维护订阅者原子计数：无订阅者时 `is_active() == false`，网关热路径零额外分配。
//! - 聚合侧（clade-gui）：按需开启监控，扫描 `~/.clade/run/` 自动发现运行中的所有网关，
//!   以 `no_proxy()` 建立本机 SSE 长连接，实时聚合双侧报文进内存环形缓冲（默认 200 条），
//!   并通过 80ms 节流回调批量推送给前端，不长期落盘。

use crate::core;
use anyhow::Result;
use axum::http::HeaderMap;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, watch};

/// GUI 内存环形缓冲保留的最大请求数
pub const MAX_TRACES_BUFFERED: usize = 200;
/// 监控端点的独立鉴权请求头
pub const MONITOR_TOKEN_HEADER: &str = "x-clade-monitor-token";
/// 活跃网关注册目录名（位于 `~/.clade/run/`）
const RUN_DIR_NAME: &str = "run";
/// 网关内部 broadcast 通道容量
const BROADCAST_CAPACITY: usize = 512;
/// GUI 侧扫描 `~/.clade/run/` 的周期
const DISCOVERY_INTERVAL: Duration = Duration::from_millis(1500);
/// GUI 侧批量推送给前端的节流窗口
const FLUSH_INTERVAL: Duration = Duration::from_millis(80);

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 敏感请求/响应头脱敏：绝不向监控流或导出文件暴露 API key、Bearer token 或 Cookie。
pub fn sanitize_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            let name = k.as_str().to_string();
            let raw = v.to_str().unwrap_or("<binary>");
            (name.clone(), sanitize_header_value(&name, raw))
        })
        .collect()
}

pub fn sanitize_header_value(name: &str, value: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower == "authorization" || lower == "proxy-authorization" {
        if let Some((scheme, _)) = value.trim().split_once(' ') {
            if !scheme.is_empty() {
                return format!("{scheme} [REDACTED]");
            }
        }
        return "[REDACTED]".into();
    }
    let sensitive = matches!(
        lower.as_str(),
        "x-api-key"
            | "x-goog-api-key"
            | "api-key"
            | "cookie"
            | "set-cookie"
            | "x-auth-token"
            | "x-clade-monitor-token"
    ) || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("password");
    if sensitive {
        "[REDACTED]".into()
    } else {
        value.to_string()
    }
}

/// 跨网络分片的 UTF-8 文本捕获器：缓存分片尾部未闭合的 1–3 个 UTF-8 字节，
/// 避免多字节字符跨 TCP 分片时产生 `\u{FFFD}`，不做长度截断。
#[derive(Debug, Default)]
pub struct Utf8ChunkCapturer {
    pending: Vec<u8>,
}

impl Utf8ChunkCapturer {
    pub fn push(&mut self, chunk: &[u8]) -> String {
        let combined: std::borrow::Cow<'_, [u8]> = if self.pending.is_empty() {
            std::borrow::Cow::Borrowed(chunk)
        } else {
            let mut v = std::mem::take(&mut self.pending);
            v.extend_from_slice(chunk);
            std::borrow::Cow::Owned(v)
        };

        let mut out = String::new();
        let mut rest: &[u8] = &combined;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        out.push_str(std::str::from_utf8(&rest[..valid_up_to]).unwrap());
                    }
                    match e.error_len() {
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid_up_to + bad_len..];
                        }
                        None => {
                            self.pending.extend_from_slice(&rest[valid_up_to..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn flush(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let rest = std::mem::take(&mut self.pending);
        let text = String::from_utf8_lossy(&rest).into_owned();
        if text.is_empty() { None } else { Some(text) }
    }
}

/// 网关发往监控订阅者的实时事件（双侧全链路 + 流式增量）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MonitorEvent {
    RequestStart {
        trace_id: String,
        gateway_id: String,
        profile: String,
        project: String,
        timestamp_ms: i64,
        method: String,
        path: String,
        query: Option<String>,
        requested_model: String,
        upstream_model: String,
        card_id: String,
        card_name: String,
        protocol: String,
        is_classifier: bool,
        is_streaming: bool,
        client_headers: Vec<(String, String)>,
        client_body: String,
        client_body_bytes: usize,
        client_body_truncated: bool,
    },
    RateLimitWait {
        trace_id: String,
        timestamp_ms: i64,
        waited_ms: u64,
    },
    UpstreamRequest {
        trace_id: String,
        round: u32,
        stage: String,
        timestamp_ms: i64,
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: String,
        body_bytes: usize,
        body_truncated: bool,
    },
    UpstreamResponseHead {
        trace_id: String,
        round: u32,
        timestamp_ms: i64,
        status: u16,
        headers: Vec<(String, String)>,
        elapsed_ms: u64,
    },
    UpstreamResponseChunk {
        trace_id: String,
        round: u32,
        timestamp_ms: i64,
        chunk: String,
        chunk_bytes: usize,
        truncated: bool,
    },
    ClientResponseHead {
        trace_id: String,
        timestamp_ms: i64,
        status: u16,
        headers: Vec<(String, String)>,
        elapsed_ms: u64,
    },
    ClientResponseChunk {
        trace_id: String,
        timestamp_ms: i64,
        chunk: String,
        chunk_bytes: usize,
        truncated: bool,
    },
    RequestEnd {
        trace_id: String,
        timestamp_ms: i64,
        status: u16,
        elapsed_ms: u64,
        first_token_ms: Option<u64>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
        error: Option<String>,
    },
}

// =========================================================================
// 网关侧：MonitorHub + 订阅者计数守卫
// =========================================================================

pub struct MonitorHub {
    pub gateway_id: String,
    pub profile: String,
    pub project: String,
    pub token: String,
    tx: broadcast::Sender<MonitorEvent>,
    subscribers: Arc<AtomicUsize>,
}

/// 持有订阅者计数，SSE 流结束或客户端断开时 Drop 自动减 1。
pub struct SubscriberGuard {
    subscribers: Arc<AtomicUsize>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.subscribers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MonitorHub {
    pub fn new(gateway_id: String, profile: String, project: String, token: String) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            gateway_id,
            profile,
            project,
            token,
            tx,
            subscribers: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 极低开销判断：无订阅者时热路径直接跳过所有监控逻辑。
    #[inline]
    pub fn is_active(&self) -> bool {
        self.subscribers.load(Ordering::Relaxed) > 0
    }

    pub fn authorized(&self, headers: &HeaderMap) -> bool {
        headers
            .get(MONITOR_TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == self.token)
    }

    pub fn subscribe(&self) -> (broadcast::Receiver<MonitorEvent>, SubscriberGuard) {
        self.subscribers.fetch_add(1, Ordering::SeqCst);
        (
            self.tx.subscribe(),
            SubscriberGuard {
                subscribers: self.subscribers.clone(),
            },
        )
    }

    #[inline]
    pub fn emit(&self, ev: MonitorEvent) {
        if self.is_active() {
            let _ = self.tx.send(ev);
        }
    }
}

// =========================================================================
// 网关注册表（~/.clade/run/gw-<pid>-<port>.json）
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayRegistration {
    pub id: String,
    pub pid: u32,
    pub port: u16,
    pub monitor_token: String,
    pub profile: String,
    pub project: String,
    pub started_at: i64,
}

pub fn run_dir() -> PathBuf {
    core::root().join(RUN_DIR_NAME)
}

fn reg_file_path(dir: &Path, pid: u32, port: u16) -> PathBuf {
    dir.join(format!("gw-{pid}-{port}.json"))
}

pub fn register_gateway(reg: &GatewayRegistration) -> Result<PathBuf> {
    register_gateway_in(&run_dir(), reg)
}

pub fn register_gateway_in(dir: &Path, reg: &GatewayRegistration) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = reg_file_path(dir, reg.pid, reg.port);
    let tmp = dir.join(format!("gw-{}-{}.tmp", reg.pid, reg.port));
    fs::write(&tmp, serde_json::to_vec_pretty(reg)?)?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// 清理当前进程写入的所有网关注册文件（`clade.exe` 退出时调用）。
pub fn cleanup_current_process_registrations() {
    let dir = run_dir();
    let prefix = format!("gw-{}-", std::process::id());
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".json") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn remove_registration(id: &str) {
    let path = run_dir().join(format!("{id}.json"));
    let _ = fs::remove_file(path);
}

/// 扫描活跃网关并自动移除已退出进程的僵尸注册文件。
pub fn discover_gateways() -> Vec<GatewayRegistration> {
    discover_gateways_in(&run_dir())
}

pub fn discover_gateways_in(dir: &Path) -> Vec<GatewayRegistration> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut alive = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(reg) = serde_json::from_slice::<GatewayRegistration>(&bytes) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        if is_pid_alive(reg.pid) {
            alive.push(reg);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    alive.sort_by_key(|r| r.started_at);
    alive
}

#[cfg(windows)]
pub fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
pub fn is_pid_alive(_pid: u32) -> bool {
    true
}

// =========================================================================
// GUI 侧聚合模型与管理器
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveGatewaySession {
    pub id: String,
    pub pid: u32,
    pub port: u16,
    pub profile: String,
    pub project: String,
    pub started_at: i64,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRound {
    pub round: u32,
    pub stage: String,
    pub started_at: i64,
    pub method: String,
    pub url: String,
    pub request_headers: Vec<(String, String)>,
    pub request_body: String,
    pub request_body_bytes: usize,
    pub request_body_truncated: bool,
    pub response_status: Option<u16>,
    pub response_headers: Vec<(String, String)>,
    pub response_body: String,
    pub response_body_bytes: usize,
    pub response_body_truncated: bool,
    pub response_elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorTrace {
    pub trace_id: String,
    pub gateway_id: String,
    pub profile: String,
    pub project: String,
    pub started_at: i64,
    pub updated_at: i64,
    /// "pending" | "streaming" | "done" | "error"
    pub status: String,
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub requested_model: String,
    pub upstream_model: String,
    pub card_id: String,
    pub card_name: String,
    pub protocol: String,
    pub is_classifier: bool,
    pub is_streaming: bool,
    pub client_headers: Vec<(String, String)>,
    pub client_body: String,
    pub client_body_bytes: usize,
    pub client_body_truncated: bool,
    pub upstream_rounds: Vec<UpstreamRound>,
    pub client_response_status: Option<u16>,
    pub client_response_headers: Vec<(String, String)>,
    pub client_response_body: String,
    pub client_response_body_bytes: usize,
    pub client_response_body_truncated: bool,
    pub elapsed_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
    #[serde(default)]
    pub rate_limit_wait_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorSnapshot {
    pub enabled: bool,
    pub sessions: Vec<LiveGatewaySession>,
    pub traces: Vec<MonitorTrace>,
}

/// 推送给前端的实时增量载荷
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MonitorPush {
    Sessions { sessions: Vec<LiveGatewaySession> },
    Traces { traces: Vec<MonitorTrace> },
    Cleared,
}

/// 纯内存状态缓冲（支持环形淘汰）
#[derive(Default)]
pub struct MonitorStore {
    pub enabled: bool,
    pub generation: u64,
    pub sessions: HashMap<String, LiveGatewaySession>,
    pub traces: VecDeque<MonitorTrace>,
    pub dirty_ids: HashSet<String>,
    pub max_traces: usize,
}

impl MonitorStore {
    pub fn new(max_traces: usize) -> Self {
        Self {
            enabled: false,
            generation: 0,
            sessions: HashMap::new(),
            traces: VecDeque::new(),
            dirty_ids: HashSet::new(),
            max_traces: max_traces.max(1),
        }
    }

    pub fn sessions_sorted(&self) -> Vec<LiveGatewaySession> {
        let mut list: Vec<LiveGatewaySession> = self.sessions.values().cloned().collect();
        list.sort_by_key(|s| s.started_at);
        list
    }

    pub fn traces_vec(&self) -> Vec<MonitorTrace> {
        self.traces.iter().cloned().collect()
    }

    pub fn clear(&mut self) {
        self.traces.clear();
        self.dirty_ids.clear();
    }

    /// 将单条网关监控事件合并进内存中的对应 `MonitorTrace`，返回受影响的 `trace_id`。
    pub fn apply_event(&mut self, ev: MonitorEvent) -> Option<String> {
        match ev {
            MonitorEvent::RequestStart {
                trace_id,
                gateway_id,
                profile,
                project,
                timestamp_ms,
                method,
                path,
                query,
                requested_model,
                upstream_model,
                card_id,
                card_name,
                protocol,
                is_classifier,
                is_streaming,
                client_headers,
                client_body,
                client_body_bytes,
                client_body_truncated,
            } => {
                // 最新请求放队头，超出上限时淘汰队尾最老记录
                self.traces.push_front(MonitorTrace {
                    trace_id: trace_id.clone(),
                    gateway_id,
                    profile,
                    project,
                    started_at: timestamp_ms,
                    updated_at: timestamp_ms,
                    status: "pending".into(),
                    method,
                    path,
                    query,
                    requested_model,
                    upstream_model,
                    card_id,
                    card_name,
                    protocol,
                    is_classifier,
                    is_streaming,
                    client_headers,
                    client_body,
                    client_body_bytes,
                    client_body_truncated,
                    upstream_rounds: Vec::new(),
                    client_response_status: None,
                    client_response_headers: Vec::new(),
                    client_response_body: String::new(),
                    client_response_body_bytes: 0,
                    client_response_body_truncated: false,
                    elapsed_ms: None,
                    first_token_ms: None,
                    rate_limit_wait_ms: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    error: None,
                });
                while self.traces.len() > self.max_traces {
                    self.traces.pop_back();
                }
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::RateLimitWait {
                trace_id,
                timestamp_ms,
                waited_ms,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                trace.rate_limit_wait_ms = trace.rate_limit_wait_ms.saturating_add(waited_ms);
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::UpstreamRequest {
                trace_id,
                round,
                stage,
                timestamp_ms,
                method,
                url,
                headers,
                body,
                body_bytes,
                body_truncated,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                trace.upstream_rounds.push(UpstreamRound {
                    round,
                    stage,
                    started_at: timestamp_ms,
                    method,
                    url,
                    request_headers: headers,
                    request_body: body,
                    request_body_bytes: body_bytes,
                    request_body_truncated: body_truncated,
                    response_status: None,
                    response_headers: Vec::new(),
                    response_body: String::new(),
                    response_body_bytes: 0,
                    response_body_truncated: false,
                    response_elapsed_ms: None,
                });
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::UpstreamResponseHead {
                trace_id,
                round,
                timestamp_ms,
                status,
                headers,
                elapsed_ms,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                if let Some(r) = trace.upstream_rounds.iter_mut().find(|r| r.round == round) {
                    r.response_status = Some(status);
                    r.response_headers = headers;
                    r.response_elapsed_ms = Some(elapsed_ms);
                }
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::UpstreamResponseChunk {
                trace_id,
                round,
                timestamp_ms,
                chunk,
                chunk_bytes,
                truncated,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                if let Some(r) = trace.upstream_rounds.iter_mut().find(|r| r.round == round) {
                    r.response_body_bytes = r.response_body_bytes.saturating_add(chunk_bytes);
                    if !chunk.is_empty() {
                        r.response_body.push_str(&chunk);
                    }
                    if truncated {
                        r.response_body_truncated = true;
                    }
                }
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::ClientResponseHead {
                trace_id,
                timestamp_ms,
                status,
                headers,
                elapsed_ms,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                trace.client_response_status = Some(status);
                trace.client_response_headers = headers;
                if trace.elapsed_ms.is_none() {
                    trace.elapsed_ms = Some(elapsed_ms);
                }
                if trace.status == "pending" {
                    trace.status = if status >= 400 { "error".into() } else { "streaming".into() };
                }
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::ClientResponseChunk {
                trace_id,
                timestamp_ms,
                chunk,
                chunk_bytes,
                truncated,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                trace.client_response_body_bytes = trace.client_response_body_bytes.saturating_add(chunk_bytes);
                if !chunk.is_empty() {
                    trace.client_response_body.push_str(&chunk);
                }
                if truncated {
                    trace.client_response_body_truncated = true;
                }
                if trace.status == "pending" {
                    trace.status = "streaming".into();
                }
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
            MonitorEvent::RequestEnd {
                trace_id,
                timestamp_ms,
                status,
                elapsed_ms,
                first_token_ms,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                error,
            } => {
                let trace = self.traces.iter_mut().find(|t| t.trace_id == trace_id)?;
                trace.updated_at = timestamp_ms;
                trace.client_response_status = Some(status);
                trace.elapsed_ms = Some(elapsed_ms);
                trace.first_token_ms = first_token_ms;
                trace.input_tokens = input_tokens;
                trace.output_tokens = output_tokens;
                trace.cache_read_tokens = cache_read_tokens;
                trace.cache_creation_tokens = cache_creation_tokens;
                trace.error = error.clone();
                trace.status = if status >= 400 || error.is_some() {
                    "error".into()
                } else {
                    "done".into()
                };
                self.dirty_ids.insert(trace_id.clone());
                Some(trace_id)
            }
        }
    }

    pub fn take_dirty_traces(&mut self) -> Vec<MonitorTrace> {
        if self.dirty_ids.is_empty() {
            return Vec::new();
        }
        let ids: HashSet<String> = std::mem::take(&mut self.dirty_ids);
        self.traces
            .iter()
            .filter(|t| ids.contains(&t.trace_id))
            .cloned()
            .collect()
    }
}

pub type PushFn = Arc<dyn Fn(MonitorPush) + Send + Sync>;

/// GUI 侧全局监控协调器（按需启停、发现多网关并订阅 SSE）。
pub struct MonitorManager {
    store: Arc<Mutex<MonitorStore>>,
    cancel_tx: Mutex<Option<watch::Sender<bool>>>,
}

impl Default for MonitorManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorManager {
    pub fn new() -> Self {
        Self {
            store: Arc::new(Mutex::new(MonitorStore::new(MAX_TRACES_BUFFERED))),
            cancel_tx: Mutex::new(None),
        }
    }

    /// 刷新活跃会话清单并返回当前完整快照（即使未开启实时监控也能看到在线网关）。
    pub fn snapshot(&self) -> MonitorSnapshot {
        let discovered = discover_gateways();
        let mut st = self.store.lock().unwrap();
        sync_discovered_sessions(&mut st, &discovered);
        MonitorSnapshot {
            enabled: st.enabled,
            sessions: st.sessions_sorted(),
            traces: st.traces_vec(),
        }
    }

    pub fn refresh_sessions(&self) -> Vec<LiveGatewaySession> {
        let discovered = discover_gateways();
        let mut st = self.store.lock().unwrap();
        sync_discovered_sessions(&mut st, &discovered);
        st.sessions_sorted()
    }

    pub fn clear(&self, push: Option<&PushFn>) {
        self.store.lock().unwrap().clear();
        if let Some(p) = push {
            p(MonitorPush::Cleared);
        }
    }

    pub fn export_traces(&self, trace_ids: Option<&[String]>) -> Vec<MonitorTrace> {
        let st = self.store.lock().unwrap();
        match trace_ids {
            Some(ids) => {
                let set: HashSet<&str> = ids.iter().map(String::as_str).collect();
                st.traces
                    .iter()
                    .filter(|t| set.contains(t.trace_id.as_str()))
                    .cloned()
                    .collect()
            }
            None => st.traces_vec(),
        }
    }

    /// 开启或关闭实时监控；开启后立即扫描所有运行中的网关并建立本机 SSE 连接。
    pub fn set_enabled(&self, enabled: bool, push: PushFn) -> MonitorSnapshot {
        let mut cancel_slot = self.cancel_tx.lock().unwrap();
        if !enabled {
            if let Some(tx) = cancel_slot.take() {
                let _ = tx.send(true);
            }
            let discovered = discover_gateways();
            let mut st = self.store.lock().unwrap();
            st.enabled = false;
            st.generation = st.generation.wrapping_add(1);
            sync_discovered_sessions(&mut st, &discovered);
            for s in st.sessions.values_mut() {
                s.connected = false;
            }
            let snap = MonitorSnapshot {
                enabled: false,
                sessions: st.sessions_sorted(),
                traces: st.traces_vec(),
            };
            drop(st);
            push(MonitorPush::Sessions {
                sessions: snap.sessions.clone(),
            });
            return snap;
        }

        // 已经开启则直接返回快照
        if cancel_slot.is_some() {
            drop(cancel_slot);
            return self.snapshot();
        }

        let (tx, rx) = watch::channel(false);
        *cancel_slot = Some(tx);
        drop(cancel_slot);

        let discovered = discover_gateways();
        let (snap, generation) = {
            let mut st = self.store.lock().unwrap();
            st.enabled = true;
            st.generation = st.generation.wrapping_add(1);
            let generation = st.generation;
            sync_discovered_sessions(&mut st, &discovered);
            (
                MonitorSnapshot {
                    enabled: true,
                    sessions: st.sessions_sorted(),
                    traces: st.traces_vec(),
                },
                generation,
            )
        };

        let store_for_flush = self.store.clone();
        let push_for_flush = push.clone();
        let mut rx_flush = rx.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
            loop {
                tokio::select! {
                    res = rx_flush.changed() => {
                        if res.is_err() || *rx_flush.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let dirty = {
                            let mut st = store_for_flush.lock().unwrap();
                            if st.generation != generation {
                                break;
                            }
                            st.take_dirty_traces()
                        };
                        if !dirty.is_empty() {
                            push_for_flush(MonitorPush::Traces { traces: dirty });
                        }
                    }
                }
            }
        });

        let store_for_disc = self.store.clone();
        let push_for_disc = push.clone();
        let mut rx_disc = rx;
        tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
            let active_subs: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
            let mut ticker = tokio::time::interval(DISCOVERY_INTERVAL);

            loop {
                let regs = discover_gateways();
                let changed_sessions = {
                    let mut st = store_for_disc.lock().unwrap();
                    if st.generation != generation {
                        break;
                    }
                    if sync_discovered_sessions(&mut st, &regs) {
                        Some(st.sessions_sorted())
                    } else {
                        None
                    }
                };
                if let Some(sessions) = changed_sessions {
                    push_for_disc(MonitorPush::Sessions { sessions });
                }

                for reg in regs {
                    let should_spawn = active_subs.lock().unwrap().insert(reg.id.clone());
                    if !should_spawn {
                        continue;
                    }
                    let client = client.clone();
                    let store = store_for_disc.clone();
                    let push = push_for_disc.clone();
                    let active = active_subs.clone();
                    let mut sub_cancel = rx_disc.clone();
                    tokio::spawn(async move {
                        subscribe_gateway_sse(client, reg.clone(), store.clone(), push.clone(), generation, &mut sub_cancel).await;
                        active.lock().unwrap().remove(&reg.id);
                        let sessions = {
                            let mut st = store.lock().unwrap();
                            if st.generation != generation {
                                None
                            } else {
                                if !is_pid_alive(reg.pid) {
                                    remove_registration(&reg.id);
                                    st.sessions.remove(&reg.id);
                                } else if let Some(s) = st.sessions.get_mut(&reg.id) {
                                    s.connected = false;
                                }
                                Some(st.sessions_sorted())
                            }
                        };
                        if let Some(sessions) = sessions {
                            push(MonitorPush::Sessions { sessions });
                        }
                    });
                }

                tokio::select! {
                    res = rx_disc.changed() => {
                        if res.is_err() || *rx_disc.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {}
                }
            }
        });

        snap
    }

    pub fn stop(&self) {
        if let Some(tx) = self.cancel_tx.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        let mut st = self.store.lock().unwrap();
        st.enabled = false;
        st.generation = st.generation.wrapping_add(1);
        for s in st.sessions.values_mut() {
            s.connected = false;
        }
    }
}

impl Drop for MonitorManager {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.cancel_tx.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(true);
        }
    }
}

fn sync_discovered_sessions(st: &mut MonitorStore, discovered: &[GatewayRegistration]) -> bool {
    let mut changed = false;
    let alive_ids: HashSet<&str> = discovered.iter().map(|r| r.id.as_str()).collect();
    let before = st.sessions.len();
    st.sessions.retain(|id, _| alive_ids.contains(id.as_str()));
    if st.sessions.len() != before {
        changed = true;
    }
    for reg in discovered {
        if !st.sessions.contains_key(&reg.id) {
            st.sessions.insert(
                reg.id.clone(),
                LiveGatewaySession {
                    id: reg.id.clone(),
                    pid: reg.pid,
                    port: reg.port,
                    profile: reg.profile.clone(),
                    project: reg.project.clone(),
                    started_at: reg.started_at,
                    connected: false,
                },
            );
            changed = true;
        }
    }
    changed
}

async fn subscribe_gateway_sse(
    client: reqwest::Client,
    reg: GatewayRegistration,
    store: Arc<Mutex<MonitorStore>>,
    push: PushFn,
    generation: u64,
    cancel: &mut watch::Receiver<bool>,
) {
    let url = format!("http://127.0.0.1:{}/_clade/monitor/stream", reg.port);
    let resp = tokio::select! {
        res = cancel.changed() => {
            if res.is_err() || *cancel.borrow() {
                return;
            }
            return;
        }
        res = client.get(&url).header(MONITOR_TOKEN_HEADER, &reg.monitor_token).send() => match res {
            Ok(r) if r.status().is_success() => r,
            _ => return,
        }
    };

    {
        let mut st = store.lock().unwrap();
        if st.generation != generation {
            return;
        }
        if let Some(s) = st.sessions.get_mut(&reg.id) {
            s.connected = true;
        }
        let sessions = st.sessions_sorted();
        drop(st);
        push(MonitorPush::Sessions { sessions });
    }

    let mut stream = resp.bytes_stream();
    // 按原始字节缓冲到 `\n` 再解码，避免多字节 UTF-8 字符被 TCP 分片拆开导致 `\u{FFFD}`
    let mut buf: Vec<u8> = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();

    loop {
        let next = tokio::select! {
            res = cancel.changed() => {
                if res.is_err() || *cancel.borrow() {
                    break;
                }
                continue;
            }
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let Ok(bytes) = chunk else {
            break;
        };
        buf.extend_from_slice(&bytes);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            if line_bytes.last() == Some(&b'\n') {
                line_bytes.pop();
            }
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if line.is_empty() {
                if !data_lines.is_empty() {
                    let payload = data_lines.join("\n");
                    data_lines.clear();
                    if let Ok(ev) = serde_json::from_str::<MonitorEvent>(&payload) {
                        let mut st = store.lock().unwrap();
                        if st.generation != generation {
                            return;
                        }
                        st.apply_event(ev);
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    #[test]
    fn sanitize_headers_redacts_secrets_and_preserves_safe_headers() {
        let mut h = HeaderMap::new();
        h.insert(HeaderName::from_static("authorization"), HeaderValue::from_static("Bearer sk-secret-123"));
        h.insert(HeaderName::from_static("x-api-key"), HeaderValue::from_static("sk-ant-999"));
        h.insert(HeaderName::from_static("x-goog-api-key"), HeaderValue::from_static("AIzaSySecret"));
        h.insert(HeaderName::from_static("x-clade-monitor-token"), HeaderValue::from_static("mon-secret"));
        h.insert(HeaderName::from_static("content-type"), HeaderValue::from_static("application/json"));
        h.insert(HeaderName::from_static("anthropic-version"), HeaderValue::from_static("2023-06-01"));

        let out: HashMap<String, String> = sanitize_headers(&h).into_iter().collect();
        assert_eq!(out["authorization"], "Bearer [REDACTED]");
        assert_eq!(out["x-api-key"], "[REDACTED]");
        assert_eq!(out["x-goog-api-key"], "[REDACTED]");
        assert_eq!(out["x-clade-monitor-token"], "[REDACTED]");
        assert_eq!(out["content-type"], "application/json");
        assert_eq!(out["anthropic-version"], "2023-06-01");
    }

    #[test]
    fn utf8_chunk_capturer_preserves_multibyte_across_chunks_without_truncation() {
        let raw = "你好，世界！hello".as_bytes();
        let mut cap = Utf8ChunkCapturer::default();
        let mut out = String::new();
        // 故意按 1 字节和 2 字节拆分，确保所有 3 字节汉字都跨分片
        for piece in [&raw[..1], &raw[1..3], &raw[3..5], &raw[5..8], &raw[8..]] {
            out.push_str(&cap.push(piece));
        }
        if let Some(tail) = cap.flush() {
            out.push_str(&tail);
        }
        assert_eq!(out, "你好，世界！hello");

        // 超过 512 KB 的长文本也完整保留、不截断
        let big = "a".repeat(700 * 1024);
        let mut cap2 = Utf8ChunkCapturer::default();
        let captured = cap2.push(big.as_bytes());
        assert_eq!(captured.len(), big.len());
    }

    #[test]
    fn store_aggregates_dual_side_events_and_evicts_ring_buffer() {
        let mut st = MonitorStore::new(2);
        for i in 0..3 {
            let tid = format!("t-{i}");
            st.apply_event(MonitorEvent::RequestStart {
                trace_id: tid.clone(),
                gateway_id: "gw-1".into(),
                profile: "dev".into(),
                project: "proj".into(),
                timestamp_ms: 1000 + i,
                method: "POST".into(),
                path: "/v1/messages".into(),
                query: None,
                requested_model: "cl-claude-c--m".into(),
                upstream_model: "m".into(),
                card_id: "c".into(),
                card_name: "Card".into(),
                protocol: "openai_chat".into(),
                is_classifier: false,
                is_streaming: true,
                client_headers: vec![("content-type".into(), "application/json".into())],
                client_body: r#"{"model":"m"}"#.into(),
                client_body_bytes: 13,
                client_body_truncated: false,
            });
            st.apply_event(MonitorEvent::UpstreamRequest {
                trace_id: tid.clone(),
                round: 1,
                stage: "main".into(),
                timestamp_ms: 1010 + i,
                method: "POST".into(),
                url: "https://api.example.com/v1/chat/completions".into(),
                headers: vec![("authorization".into(), "Bearer [REDACTED]".into())],
                body: r#"{"messages":[]}"#.into(),
                body_bytes: 15,
                body_truncated: false,
            });
            st.apply_event(MonitorEvent::UpstreamResponseHead {
                trace_id: tid.clone(),
                round: 1,
                timestamp_ms: 1020 + i,
                status: 200,
                headers: vec![],
                elapsed_ms: 20,
            });
            st.apply_event(MonitorEvent::UpstreamResponseChunk {
                trace_id: tid.clone(),
                round: 1,
                timestamp_ms: 1025 + i,
                chunk: "data: {\"ok\":1}\n\n".into(),
                chunk_bytes: 16,
                truncated: false,
            });
            st.apply_event(MonitorEvent::ClientResponseHead {
                trace_id: tid.clone(),
                timestamp_ms: 1026 + i,
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
                elapsed_ms: 26,
            });
            st.apply_event(MonitorEvent::ClientResponseChunk {
                trace_id: tid.clone(),
                timestamp_ms: 1030 + i,
                chunk: "event: message_start\n\n".into(),
                chunk_bytes: 22,
                truncated: false,
            });
            st.apply_event(MonitorEvent::RequestEnd {
                trace_id: tid,
                timestamp_ms: 1050 + i,
                status: 200,
                elapsed_ms: 50,
                first_token_ms: Some(26),
                input_tokens: 100,
                output_tokens: 40,
                cache_read_tokens: 50,
                cache_creation_tokens: 0,
                error: None,
            });
        }
        // 环形缓冲上限为 2，最老的 t-0 应被淘汰，保留 t-2（最新）和 t-1
        assert_eq!(st.traces.len(), 2);
        assert_eq!(st.traces[0].trace_id, "t-2");
        assert_eq!(st.traces[1].trace_id, "t-1");
        assert_eq!(st.traces[0].status, "done");
        assert_eq!(st.traces[0].upstream_rounds.len(), 1);
        assert_eq!(st.traces[0].upstream_rounds[0].response_status, Some(200));
        assert_eq!(st.traces[0].input_tokens, 100);
        assert_eq!(st.traces[0].output_tokens, 40);
    }
}
