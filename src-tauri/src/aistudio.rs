//! AI Studio 网页账户卡：通过本机油猴桥接（Tampermonkey / Violentmonkey）在真实浏览器会话内执行
//! Google AI Studio Playground 请求与官方 WAA proof 计算，零第三方二进制、零进程注入。
//!
//! 跨进程架构：
//! - 固定本机端口 `127.0.0.1:47821`（可用 `CLADE_AISTUDIO_BRIDGE_PORT` 覆盖）运行自选举 Bridge 服务；
//! - GUI 启动时拉起 Bridge；若 GUI 未运行，首个 `clade.exe` 网关进程自动绑定端口成为 Host，
//!   其余 `clade.exe` 进程检测健康后经本机 HTTP 复用同一个 Bridge，多个终端共享同一组浏览器标签页；
//! - 油猴脚本通过 `GM_xmlhttpRequest`（穿透页面 CSP）长轮询领取任务，在真实页面中调用官方 WAA
//!   与 `XMLHttpRequest` 流式回传，不再保存或搬运任何 Google Cookie。

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use crate::aistudio_wire::{self, EncodedGenerateRequest};
use crate::core;

pub const DEFAULT_BRIDGE_PORT: u16 = 47821;
const USERSCRIPT_TEMPLATE: &str = include_str!("../resources/clade-aistudio-bridge.user.js");
const CLIENT_STALE_SECS: u64 = 45;
const POLL_WAIT_SECS: u64 = 15;
const POLL_WAIT_UNREADY_SECS: u64 = 2;

// ---------- 凭据（只保存绑定的账号信息，不存 Cookie） ----------

/// AI Studio 卡的绑定凭据（兼容旧版含 `storageState` 的 JSON，多余字段自动忽略）。
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct AiStudioCreds {
    pub email: String,
    pub auth_user: u8,
    /// Free / Pro / Ultra / Plus
    pub tier: String,
}

pub fn load_creds(card_id: &str) -> Result<Option<AiStudioCreds>> {
    crate::oauth::load_creds_json(card_id)
}

pub fn save_creds(card_id: &str, creds: &AiStudioCreds) -> Result<()> {
    crate::oauth::save_creds_json(card_id, creds)
}

pub fn logout(card_id: &str) -> Result<()> {
    crate::oauth::delete_creds(card_id)
}

pub fn bind_account(card_id: &str, email: &str, auth_user: u8, tier: &str) -> Result<AiStudioCreds> {
    let email = email.trim().to_string();
    let creds = AiStudioCreds {
        email,
        auth_user: auth_user.min(9),
        tier: tier.trim().to_string(),
    };
    save_creds(card_id, &creds)?;
    Ok(creds)
}

pub fn auth_status(card_id: &str) -> Result<core::AuthStatus> {
    let Some(creds) = load_creds(card_id)? else {
        return Ok(core::AuthStatus::default());
    };
    Ok(core::AuthStatus {
        logged_in: true,
        email: creds.email,
        org_name: String::new(),
        subscription_type: if creds.tier == "Unknown" { String::new() } else { creds.tier },
    })
}

// ---------- Bridge 配置与油猴脚本渲染 ----------

pub fn bridge_port() -> u16 {
    std::env::var("CLADE_AISTUDIO_BRIDGE_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_BRIDGE_PORT)
}

/// 读取或首次生成本机 Bridge 共享令牌（存 Windows 凭据管理器，支持环境变量覆盖供测试使用）。
pub fn bridge_token() -> Result<String> {
    if let Ok(env_tok) = std::env::var("CLADE_AISTUDIO_BRIDGE_TOKEN") {
        let trimmed = env_tok.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    static CACHED: OnceLock<String> = OnceLock::new();
    if let Some(tok) = CACHED.get() {
        return Ok(tok.clone());
    }
    let entry = keyring::Entry::new("clade", "aistudio:bridge_token")?;
    let tok = match entry.get_password() {
        Ok(existing) if !existing.trim().is_empty() => existing.trim().to_string(),
        _ => {
            let fresh = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
            entry.set_password(&fresh).context("保存 AI Studio Bridge 令牌到凭据管理器失败")?;
            fresh
        }
    };
    let _ = CACHED.set(tok.clone());
    Ok(tok)
}

/// 渲染可直接粘贴进油猴（Tampermonkey / Violentmonkey）的完整脚本。
pub fn render_userscript() -> Result<String> {
    let port = bridge_port();
    let token = bridge_token()?;
    // 安全转义 token 中的引号与反斜杠，避免环境变量自定义特殊字符破坏脚本语法
    let escaped_token = serde_json::to_string(&token)?;
    let inner_token = escaped_token
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&token);
    Ok(USERSCRIPT_TEMPLATE
        .replace("{{PORT}}", &port.to_string())
        .replace("{{TOKEN}}", inner_token))
}

// ---------- Bridge 数据结构 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BridgeClientInfo {
    pub client_id: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub auth_user: u8,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub has_api_key: bool,
    #[serde(default)]
    pub has_waa: bool,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub last_seen_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    pub running: bool,
    pub port: u16,
    pub clients: Vec<BridgeClientInfo>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RegisterPayload {
    client_id: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    auth_user: u8,
    #[serde(default)]
    tier: String,
    #[serde(default)]
    has_api_key: bool,
    #[serde(default)]
    has_waa: bool,
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    page_url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct BridgeTask {
    task_id: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_suffix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    g1_tier_header: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct TaskEvent {
    #[serde(default)]
    seq: u64,
    kind: String,
    #[serde(default)]
    status: u16,
    #[serde(default)]
    text: String,
    #[serde(default)]
    error: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RpcListModelsReq {
    #[serde(default)]
    email: String,
    #[serde(default)]
    auth_user: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RpcListModelsResp {
    status: u16,
    models_raw: String,
    tier_raw: String,
    email: String,
    auth_user: u8,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RpcGenerateReq {
    #[serde(default)]
    email: String,
    #[serde(default)]
    auth_user: u8,
    url: String,
    body_prefix: String,
    body_suffix: String,
    prompt: String,
    digest: String,
    #[serde(default)]
    g1_tier_header: String,
}

// ---------- 本机 Bridge 服务端实现 ----------

/// 单个任务事件有界通道容量（防止慢消费者 + 大多模态响应导致内存无界增长）。
const TASK_EVENT_CHANNEL_CAP: usize = 256;
/// Bridge 生成流空闲超时：超过该时长未收到任何 chunk/head/done 即判定上游卡死。
const GENERATE_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

struct ClientSlot {
    info: BridgeClientInfo,
    last_seen: Instant,
    queue: VecDeque<BridgeTask>,
    notify: Arc<Notify>,
    in_flight: usize,
    poll_gen: u64,
}

struct TaskEntry {
    client_id: String,
    tx: mpsc::Sender<TaskEvent>,
    last_seq: Option<u64>,
    dispatched: bool,
}

struct BridgeState {
    token: String,
    clients: Mutex<HashMap<String, ClientSlot>>,
    tasks: Mutex<HashMap<String, TaskEntry>>,
}

impl BridgeState {
    fn new(token: String) -> Arc<Self> {
        Arc::new(Self {
            token,
            clients: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
        })
    }

    fn auth_ok(&self, headers: &HeaderMap) -> bool {
        headers
            .get("x-clade-token")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t == self.token)
    }

    /// 清理超时离线客户端，并立即向其关联的所有活跃/排队任务通知失败，避免网关永久挂死。
    fn prune_stale_and_fail(&self) {
        let limit = Duration::from_secs(CLIENT_STALE_SECS);
        let removed_ids: Vec<String> = {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let mut stale = Vec::new();
            map.retain(|id, slot| {
                if slot.last_seen.elapsed() > limit {
                    stale.push(id.clone());
                    false
                } else {
                    true
                }
            });
            stale
        };
        for cid in removed_ids {
            self.fail_tasks_for_client(&cid, "浏览器 AI Studio 标签页心跳超时已断开");
        }
    }

    fn fail_tasks_for_client(&self, client_id: &str, reason: &str) {
        let senders: Vec<mpsc::Sender<TaskEvent>> = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = tasks
                .iter()
                .filter(|(_, e)| e.client_id == client_id)
                .map(|(k, _)| k.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| tasks.remove(&id).map(|e| e.tx))
                .collect()
        };
        for tx in senders {
            let _ = tx.try_send(TaskEvent {
                seq: u64::MAX,
                kind: "error".into(),
                status: 0,
                text: String::new(),
                error: reason.to_string(),
            });
        }
    }

    fn list_clients(&self) -> Vec<BridgeClientInfo> {
        self.prune_stale_and_fail();
        let map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<BridgeClientInfo> = map.values().map(|s| s.info.clone()).collect();
        list.sort_by(|a, b| b.ready.cmp(&a.ready).then_with(|| a.email.cmp(&b.email)));
        list
    }

    /// 挑选匹配目标邮箱（或未指定邮箱时最就绪）且负载最轻的在线油猴客户端，并把任务入队。
    fn enqueue_task(
        &self,
        target_email: &str,
        target_auth_user: u8,
        require_waa: bool,
        task: BridgeTask,
    ) -> Result<(String, mpsc::Receiver<TaskEvent>), String> {
        self.prune_stale_and_fail();
        let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return Err("没有已连接的 AI Studio 浏览器标签页，请打开 https://aistudio.google.com 并确认油猴脚本已启用".into());
        }

        let want_email = target_email.trim();
        let chosen_id = if !want_email.is_empty() {
            // 同邮箱多标签页时按「已就绪 > auth_user 匹配 > 有 API Key > 当前队列+在途最少」负载均衡挑选
            map.iter()
                .filter(|(_, s)| s.info.email.eq_ignore_ascii_case(want_email))
                .max_by_key(|(_, s)| {
                    (
                        s.info.ready,
                        s.info.auth_user == target_auth_user,
                        s.info.has_api_key,
                        std::cmp::Reverse(s.queue.len().saturating_add(s.in_flight)),
                    )
                })
                .map(|(id, _)| id.clone())
                // 若唯一在线标签页尚未识别出邮箱且 auth_user 一致，作为兼容回退
                .or_else(|| {
                    if map.len() == 1
                        && map
                            .values()
                            .next()
                            .is_some_and(|s| s.info.email.is_empty() && s.info.auth_user == target_auth_user)
                    {
                        map.keys().next().cloned()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| {
                    let online: Vec<String> = map
                        .values()
                        .map(|s| if s.info.email.is_empty() { "未识别邮箱".into() } else { s.info.email.clone() })
                        .collect();
                    format!(
                        "未找到邮箱为 {want_email} 的在线 AI Studio 标签页（当前在线：{}）",
                        online.join("、")
                    )
                })?
        } else {
            map.iter()
                .max_by_key(|(_, s)| {
                    (
                        s.info.ready,
                        s.info.has_api_key,
                        std::cmp::Reverse(s.queue.len().saturating_add(s.in_flight)),
                    )
                })
                .map(|(id, _)| id.clone())
                .unwrap()
        };

        let slot = map.get_mut(&chosen_id).unwrap();
        if require_waa && !slot.info.has_waa {
            return Err("AI Studio 标签页尚未捕获 WAA 服务，请在浏览器聊天页刷新一次（Ctrl+R）后再试".into());
        }

        let (tx, rx) = mpsc::channel(TASK_EVENT_CHANNEL_CAP);
        let task_id = task.task_id.clone();
        self.tasks.lock().unwrap_or_else(|e| e.into_inner()).insert(
            task_id.clone(),
            TaskEntry {
                client_id: chosen_id,
                tx,
                last_seq: None,
                dispatched: false,
            },
        );
        slot.queue.push_back(task);
        slot.notify.notify_one();
        Ok((task_id, rx))
    }

    fn remove_task(&self, task_id: &str) {
        let removed = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(task_id);
        if let Some(entry) = removed {
            let mut map = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(&entry.client_id) {
                if entry.dispatched {
                    slot.in_flight = slot.in_flight.saturating_sub(1);
                } else {
                    slot.queue.retain(|t| t.task_id != task_id);
                }
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid bridge token" }))).into_response()
}

async fn handle_health(State(st): State<Arc<BridgeState>>, headers: HeaderMap) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    Json(json!({ "ok": true, "clients": st.list_clients().len() })).into_response()
}

async fn handle_clients(State(st): State<Arc<BridgeState>>, headers: HeaderMap) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    Json(json!({ "clients": st.list_clients() })).into_response()
}

async fn handle_register(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Json(body): Json<RegisterPayload>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    if body.client_id.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing clientId" }))).into_response();
    }
    st.prune_stale_and_fail();
    let info = BridgeClientInfo {
        client_id: body.client_id.clone(),
        email: body.email.trim().to_string(),
        auth_user: body.auth_user.min(9),
        tier: body.tier.trim().to_string(),
        has_api_key: body.has_api_key,
        has_waa: body.has_waa,
        ready: body.ready,
        page_url: body.page_url,
        last_seen_ms: now_ms(),
    };
    let mut map = st.clients.lock().unwrap_or_else(|e| e.into_inner());
    match map.get_mut(&body.client_id) {
        Some(slot) => {
            slot.info = info;
            slot.last_seen = Instant::now();
        }
        None => {
            map.insert(
                body.client_id,
                ClientSlot {
                    info,
                    last_seen: Instant::now(),
                    queue: VecDeque::new(),
                    notify: Arc::new(Notify::new()),
                    in_flight: 0,
                    poll_gen: 0,
                },
            );
        }
    }
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct UnregisterPayload {
    #[serde(rename = "clientId")]
    client_id: String,
}

async fn handle_unregister(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Json(body): Json<UnregisterPayload>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    st.clients
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&body.client_id);
    st.fail_tasks_for_client(&body.client_id, "浏览器 AI Studio 标签页已关闭");
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct PollQuery {
    client_id: String,
}

/// 弹出队头第一个仍活跃（未被下游取消）的任务并标记为 dispatched。
fn pop_live_task(st: &BridgeState, slot: &mut ClientSlot) -> Option<BridgeTask> {
    let mut tasks = st.tasks.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(task) = slot.queue.pop_front() {
        if let Some(entry) = tasks.get_mut(&task.task_id) {
            entry.dispatched = true;
            slot.in_flight = slot.in_flight.saturating_add(1);
            return Some(task);
        }
    }
    None
}

async fn handle_poll(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Query(q): Query<PollQuery>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    let (notify, wait_secs, my_gen) = {
        let mut map = st.clients.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(&q.client_id) else {
            return StatusCode::NO_CONTENT.into_response();
        };
        slot.last_seen = Instant::now();
        slot.info.last_seen_ms = now_ms();
        slot.poll_gen = slot.poll_gen.wrapping_add(1);
        let my_gen = slot.poll_gen;
        // 唤醒可能滞留的旧世代 poll，使其看到世代过期后立即 204 退出，避免偷领新任务
        slot.notify.notify_waiters();
        if let Some(task) = pop_live_task(&st, slot) {
            return Json(task).into_response();
        }
        let secs = if slot.info.ready && !slot.info.email.is_empty() {
            POLL_WAIT_SECS
        } else {
            POLL_WAIT_UNREADY_SECS
        };
        (slot.notify.clone(), secs, my_gen)
    };

    let _ = tokio::time::timeout(Duration::from_secs(wait_secs), notify.notified()).await;

    let mut map = st.clients.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = map.get_mut(&q.client_id) {
        slot.last_seen = Instant::now();
        slot.info.last_seen_ms = now_ms();
        // 仅最新世代的 poll 才允许领任务，防止超时孤儿 poll 偷走并丢弃任务
        if slot.poll_gen != my_gen {
            return StatusCode::NO_CONTENT.into_response();
        }
        if let Some(task) = pop_live_task(&st, slot) {
            return Json(task).into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_task_event(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    AxumPath(task_id): AxumPath<String>,
    Json(event): Json<TaskEvent>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    let is_final = event.kind == "done" || event.kind == "error";
    let (tx_opt, client_id_opt, duplicate) = {
        let mut tasks = st.tasks.lock().unwrap_or_else(|e| e.into_inner());
        match tasks.get_mut(&task_id) {
            Some(entry) => {
                // 对客户端重试的同一 seq 事件幂等去重，防止重复拼块
                let dup = !is_final && entry.last_seq.is_some_and(|prev| event.seq <= prev);
                if !dup {
                    entry.last_seq = Some(event.seq);
                }
                (Some(entry.tx.clone()), Some(entry.client_id.clone()), dup)
            }
            None => (None, None, false),
        }
    };

    // 同步刷新所属客户端心跳，避免持续超过 45 秒的长生成被 prune_stale 误判离线
    if let Some(ref cid) = client_id_opt {
        let mut map = st.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(cid) {
            slot.last_seen = Instant::now();
            slot.info.last_seen_ms = now_ms();
        }
    }

    let cancel = if duplicate {
        false
    } else if let Some(tx) = tx_opt {
        let closed = tokio::time::timeout(Duration::from_secs(10), tx.send(event))
            .await
            .map(|r| r.is_err())
            .unwrap_or(true);
        if is_final || closed {
            st.remove_task(&task_id);
        }
        closed
    } else {
        true
    };
    Json(json!({ "ok": true, "cancel": cancel })).into_response()
}

async fn handle_rpc_list_models(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Json(req): Json<RpcListModelsReq>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    let task_id = format!("lm-{}", uuid::Uuid::new_v4().simple());
    let task = BridgeTask {
        task_id: task_id.clone(),
        kind: "list_models".into(),
        url: None,
        body_prefix: None,
        body_suffix: None,
        prompt: None,
        digest: None,
        g1_tier_header: None,
    };
    let (_, mut rx) = match st.enqueue_task(&req.email, req.auth_user, false, task) {
        Ok(pair) => pair,
        Err(msg) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": msg }))).into_response(),
    };

    let waited = tokio::time::timeout(Duration::from_secs(45), async {
        while let Some(ev) = rx.recv().await {
            if ev.kind == "error" {
                return Err(ev.error);
            }
            if ev.kind == "done" {
                return Ok((ev.status, ev.text));
            }
        }
        Err("浏览器油猴未返回模型列表结果".into())
    })
    .await;

    st.remove_task(&task_id);

    match waited {
        Ok(Ok((status, text))) => {
            let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
            let resp = RpcListModelsResp {
                status,
                models_raw: parsed.get("modelsRaw").and_then(Value::as_str).unwrap_or_default().to_string(),
                tier_raw: parsed.get("tierRaw").and_then(Value::as_str).unwrap_or_default().to_string(),
                email: parsed.get("email").and_then(Value::as_str).unwrap_or_default().to_string(),
                auth_user: parsed.get("authUser").and_then(Value::as_u64).unwrap_or(0).min(9) as u8,
            };
            Json(resp).into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response(),
        Err(_) => (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": "等待浏览器油猴拉取模型超时（45 秒）" }))).into_response(),
    }
}

async fn handle_rpc_generate(
    State(st): State<Arc<BridgeState>>,
    headers: HeaderMap,
    Json(req): Json<RpcGenerateReq>,
) -> Response {
    if !st.auth_ok(&headers) {
        return unauthorized();
    }
    let task_id = format!("gen-{}", uuid::Uuid::new_v4().simple());
    let task = BridgeTask {
        task_id: task_id.clone(),
        kind: "generate".into(),
        url: Some(req.url),
        body_prefix: Some(req.body_prefix),
        body_suffix: Some(req.body_suffix),
        prompt: Some(req.prompt),
        digest: Some(req.digest),
        g1_tier_header: if req.g1_tier_header.is_empty() { None } else { Some(req.g1_tier_header) },
    };
    let (_, mut rx) = match st.enqueue_task(&req.email, req.auth_user, true, task) {
        Ok(pair) => pair,
        Err(msg) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": msg }))).into_response(),
    };

    let st_cleanup = st.clone();
    let tid_cleanup = task_id.clone();
    let stream = async_stream::stream! {
        struct DropGuard { st: Arc<BridgeState>, tid: String }
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.st.remove_task(&self.tid);
            }
        }
        let _guard = DropGuard { st: st_cleanup, tid: tid_cleanup };
        let mut last_event_at = Instant::now();

        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Some(ev)) => {
                    last_event_at = Instant::now();
                    let is_end = ev.kind == "done" || ev.kind == "error";
                    if let Ok(mut line) = serde_json::to_string(&ev) {
                        line.push('\n');
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(line));
                    }
                    if is_end {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    if last_event_at.elapsed() >= GENERATE_STREAM_IDLE_TIMEOUT {
                        let ev = TaskEvent {
                            seq: u64::MAX,
                            kind: "error".into(),
                            status: 0,
                            text: String::new(),
                            error: format!("AI Studio 响应流空闲超时（{} 秒无数据）", GENERATE_STREAM_IDLE_TIMEOUT.as_secs()),
                        };
                        if let Ok(mut line) = serde_json::to_string(&ev) {
                            line.push('\n');
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(line));
                        }
                        break;
                    }
                    // 定期发送空行探测下游断连，确保客户端取消时及时触发 DropGuard 清理任务
                    yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"\n"));
                }
            }
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-ndjson")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn is_allowed_cors_origin(headers: &HeaderMap) -> bool {
    headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|o| o.eq_ignore_ascii_case("https://aistudio.google.com"))
}

async fn add_cors_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let allow_origin = is_allowed_cors_origin(req.headers());
    if req.method() == axum::http::Method::OPTIONS {
        let mut builder = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("access-control-allow-methods", "GET, POST, OPTIONS")
            .header("access-control-allow-headers", "X-Clade-Token, Content-Type");
        if allow_origin {
            builder = builder
                .header("access-control-allow-origin", "https://aistudio.google.com")
                .header("access-control-allow-private-network", "true");
        }
        return builder.body(Body::empty()).unwrap();
    }
    let mut resp = next.run(req).await;
    if allow_origin {
        let headers = resp.headers_mut();
        headers.insert(
            "access-control-allow-origin",
            axum::http::HeaderValue::from_static("https://aistudio.google.com"),
        );
        headers.insert(
            "access-control-allow-private-network",
            axum::http::HeaderValue::from_static("true"),
        );
    }
    resp
}

fn build_bridge_router(state: Arc<BridgeState>) -> Router {
    Router::new()
        .route("/bridge/health", get(handle_health))
        .route("/bridge/clients", get(handle_clients))
        .route("/bridge/register", post(handle_register))
        .route("/bridge/unregister", post(handle_unregister))
        .route("/bridge/poll", get(handle_poll))
        .route("/bridge/task/{task_id}/event", post(handle_task_event))
        .route("/bridge/rpc/list_models", post(handle_rpc_list_models))
        .route("/bridge/rpc/generate", post(handle_rpc_generate))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(axum::middleware::from_fn(add_cors_headers))
        .with_state(state)
}

// ---------- 自选举启动（本进程 Host 或复用已运行 Host） ----------

static BRIDGE_START_LOCK: Mutex<()> = Mutex::new(());

fn local_blocking_client() -> Result<&'static reqwest::blocking::Client> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = reqwest::blocking::Client::builder()
        .no_proxy()
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(2))
        .pool_idle_timeout(Some(Duration::from_secs(60)))
        .build()?;
    let _ = CLIENT.set(built);
    Ok(CLIENT.get().unwrap())
}

fn local_async_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = reqwest::Client::builder()
        .no_proxy()
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(2))
        .pool_idle_timeout(Some(Duration::from_secs(60)))
        .build()?;
    let _ = CLIENT.set(built);
    Ok(CLIENT.get().unwrap())
}

fn probe_bridge_health(port: u16, token: &str) -> bool {
    let Ok(client) = local_blocking_client() else { return false };
    client
        .get(format!("http://127.0.0.1:{port}/bridge/health"))
        .header("X-Clade-Token", token)
        .timeout(Duration::from_secs(2))
        .send()
        .is_ok_and(|r| r.status().is_success())
}

/// 在独立后台线程中拉起 Bridge Host（GUI 启动时调用，不阻塞调用线程，忽略端口已被其他 clade 进程占用的情况）。
pub fn start_bridge_background() {
    let _ = std::thread::Builder::new()
        .name("clade-aistudio-bootstrap".into())
        .spawn(|| {
            let _ = ensure_bridge_running();
        });
}

/// 确保 `127.0.0.1:<port>` 上有健康的 clade AI Studio Bridge（若已有其他 clade 进程在运行则直接复用）。
pub fn ensure_bridge_running() -> Result<()> {
    let _guard = BRIDGE_START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let port = bridge_port();
    let token = bridge_token()?;
    if probe_bridge_health(port, &token) {
        return Ok(());
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let std_listener = match std::net::TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            // 并发竞态下可能刚被另一个 clade 进程绑上，再探测一次
            if probe_bridge_health(port, &token) {
                return Ok(());
            }
            bail!("AI Studio Bridge 端口 127.0.0.1:{port} 已被其他程序占用：{e}");
        }
    };
    std_listener.set_nonblocking(true)?;

    let state = BridgeState::new(token.clone());
    std::thread::Builder::new()
        .name("clade-aistudio-bridge".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else { return };
                let app = build_bridge_router(state);
                let _ = axum::serve(listener, app).await;
            });
        })
        .context("启动 AI Studio Bridge 后台线程失败")?;

    // 等待端口就绪
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if probe_bridge_health(port, &token) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    bail!("启动本机 AI Studio Bridge 超时（127.0.0.1:{port} 未就绪）")
}

// ---------- GUI / 同步调用接口 ----------

pub fn bridge_status() -> Result<BridgeStatus> {
    let port = bridge_port();
    ensure_bridge_running()?;
    let token = bridge_token()?;
    let client = local_blocking_client()?;
    let resp = client
        .get(format!("http://127.0.0.1:{port}/bridge/clients"))
        .header("X-Clade-Token", &token)
        .timeout(Duration::from_secs(5))
        .send()
        .context("查询 AI Studio Bridge 状态失败")?;
    if !resp.status().is_success() {
        bail!("查询 AI Studio Bridge 返回 HTTP {}", resp.status().as_u16());
    }
    let v: Value = resp.json().context("解析 AI Studio Bridge 客户端列表失败")?;
    let clients: Vec<BridgeClientInfo> = v
        .get("clients")
        .and_then(|c| serde_json::from_value(c.clone()).ok())
        .unwrap_or_default();
    Ok(BridgeStatus { running: true, port, clients })
}

/// 通过在线油猴标签页拉取 Playground 聊天模型列表，并顺带更新卡绑定的邮箱与套餐。
pub fn fetch_models(card_id: &str) -> Result<Vec<core::CardModel>> {
    ensure_bridge_running()?;
    let port = bridge_port();
    let token = bridge_token()?;
    let mut creds = load_creds(card_id)?.unwrap_or_default();

    let client = local_blocking_client()?;
    let resp = client
        .post(format!("http://127.0.0.1:{port}/bridge/rpc/list_models"))
        .header("X-Clade-Token", &token)
        .json(&RpcListModelsReq {
            email: creds.email.clone(),
            auth_user: creds.auth_user,
        })
        .timeout(Duration::from_secs(55))
        .send()
        .context("连接本机 AI Studio Bridge 失败")?;

    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if !status.is_success() {
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| format!("HTTP {}：{text}", status.as_u16()));
        bail!("{msg}");
    }

    let data: RpcListModelsResp = serde_json::from_str(&text).context("解析 Bridge ListModels 响应失败")?;
    if data.status != 200 {
        let (_, err_msg) = aistudio_wire::decode_rpc_error(data.models_raw.as_bytes());
        bail!("AI Studio ListModels 返回 HTTP {}：{err_msg}", data.status);
    }

    let (tier_code, tier_name) = aistudio_wire::parse_benefit_tier(&data.tier_raw);
    if !data.email.trim().is_empty() && creds.email.trim().is_empty() {
        creds.email = data.email.trim().to_string();
    }
    creds.auth_user = data.auth_user;
    if !data.tier_raw.trim().is_empty() {
        creds.tier = tier_name;
    }
    if !creds.email.trim().is_empty() {
        let _ = save_creds(card_id, &creds);
    }

    aistudio_wire::parse_list_models(&data.models_raw, tier_code)
}

// ---------- 网关异步流式调用 ----------

/// 网关持有的 AI Studio 路由状态。
pub struct AiStudioRoute {
    pub card_id: String,
    pub creds: Mutex<AiStudioCreds>,
}

impl AiStudioRoute {
    pub fn new(card_id: String, creds: AiStudioCreds) -> Arc<Self> {
        Arc::new(Self { card_id, creds: Mutex::new(creds) })
    }
}

/// 经油猴执行 `GenerateContent` 后的响应流（原始 MakerSuite 文本增量块）。
pub struct GenerateStreamResponse {
    pub status: u16,
    pub stream: Pin<Box<dyn Stream<Item = Result<String, String>> + Send>>,
}

/// 从原始字节行缓冲切出下一条完整 `\n` 结尾行（去除尾部 `\r` 与首尾空白），绝不在多字节 UTF-8 中间截断。
fn take_next_ndjson_line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let pos = buf.iter().position(|&b| b == b'\n')?;
    let mut line: Vec<u8> = buf.drain(..=pos).collect();
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(line)
}

/// 经本机 Bridge 派发一次 `GenerateContent` 任务，等到上游 HTTP 状态码到达后返回增量文本流。
pub async fn start_generate(route: &AiStudioRoute, req: &EncodedGenerateRequest) -> Result<GenerateStreamResponse> {
    let port = bridge_port();
    let token = bridge_token()?;
    let creds = route.creds.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let g1_tier = aistudio_wire::tier_request_header(&creds.tier).unwrap_or("").to_string();

    let payload = RpcGenerateReq {
        email: creds.email,
        auth_user: creds.auth_user,
        url: aistudio_wire::GENERATE_CONTENT_URL.to_string(),
        body_prefix: req.body_prefix.clone(),
        body_suffix: req.body_suffix.clone(),
        prompt: req.binding_prompt.clone(),
        digest: req.digest.clone(),
        g1_tier_header: g1_tier,
    };

    let client = local_async_client()?;
    let rpc_url = format!("http://127.0.0.1:{port}/bridge/rpc/generate");
    // 热路径直接向本机 Bridge 发请求，免去全局锁与多余 /bridge/health 往返；仅连接失败时才拉起 Bridge 并重试一次。
    let resp = match client
        .post(&rpc_url)
        .header("X-Clade-Token", &token)
        .json(&payload)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            tokio::task::spawn_blocking(ensure_bridge_running)
                .await
                .context("启动 AI Studio Bridge 任务失败")??;
            client
                .post(&rpc_url)
                .header("X-Clade-Token", &token)
                .json(&payload)
                .send()
                .await
                .context("连接本机 AI Studio Bridge 失败")?
        }
    };

    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| format!("Bridge 返回 HTTP {code}：{text}"));
        bail!("{msg}");
    }

    // 消费 NDJSON 事件（原始字节切行再 JSON 解析，杜绝多字节 UTF-8 跨片损坏），直到拿到首个 head 或报错
    let mut byte_stream = resp.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut initial_chunks: Vec<String> = Vec::new();
    let mut upstream_status: Option<u16> = None;
    let mut finished_early = false;

    let head_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while upstream_status.is_none() {
        let Some(next) = tokio::time::timeout_at(head_deadline, byte_stream.next())
            .await
            .context("等待浏览器油猴计算 WAA 并连接 AI Studio 超时（60 秒）")?
        else {
            bail!("AI Studio Bridge 提前断开连接");
        };
        let bytes = next.map_err(|e| anyhow::anyhow!("读取 Bridge 响应流失败：{e}"))?;
        line_buf.extend_from_slice(&bytes);

        while let Some(line) = take_next_ndjson_line(&mut line_buf) {
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let ev: TaskEvent = serde_json::from_slice(&line).context("解析 Bridge 事件失败")?;
            match ev.kind.as_str() {
                "error" => bail!("{}", if ev.error.is_empty() { "浏览器油猴执行失败".into() } else { ev.error }),
                "head" => {
                    if ev.status == 0 {
                        bail!("浏览器向 AI Studio 发起请求失败（HTTP status=0）");
                    }
                    upstream_status = Some(ev.status);
                }
                "chunk" => {
                    if !ev.text.is_empty() {
                        initial_chunks.push(ev.text);
                    }
                }
                "done" => {
                    upstream_status = Some(if ev.status == 0 { 502 } else { ev.status });
                    finished_early = true;
                }
                _ => {}
            }
        }
    }

    let status = upstream_status.unwrap_or(502);
    let stream = async_stream::stream! {
        for c in initial_chunks {
            yield Ok(c);
        }
        if finished_early {
            return;
        }
        let mut buf = line_buf;
        let mut idle_deadline = tokio::time::Instant::now() + GENERATE_STREAM_IDLE_TIMEOUT;
        loop {
            let next = match tokio::time::timeout_at(idle_deadline, byte_stream.next()).await {
                Ok(n) => n,
                Err(_) => {
                    yield Err(format!("读取 AI Studio 响应流空闲超时（{} 秒无数据）", GENERATE_STREAM_IDLE_TIMEOUT.as_secs()));
                    return;
                }
            };
            let Some(item) = next else {
                break;
            };
            let bytes = match item {
                Ok(b) => b,
                Err(e) => {
                    yield Err(format!("读取 Bridge 响应流失败：{e}"));
                    return;
                }
            };
            // 仅收到非空白真实数据时刷新空闲超时，忽略 Bridge 定期发送的 `\n` 断连探测空行
            if bytes.iter().any(|b| !b.is_ascii_whitespace()) {
                idle_deadline = tokio::time::Instant::now() + GENERATE_STREAM_IDLE_TIMEOUT;
            }
            buf.extend_from_slice(&bytes);
            while let Some(line) = take_next_ndjson_line(&mut buf) {
                if line.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let ev = match serde_json::from_slice::<TaskEvent>(&line) {
                    Ok(ev) => ev,
                    Err(e) => {
                        yield Err(format!("解析 Bridge 事件失败：{e}"));
                        return;
                    }
                };
                match ev.kind.as_str() {
                    "chunk" => {
                        if !ev.text.is_empty() {
                            yield Ok(ev.text);
                        }
                    }
                    "error" => {
                        yield Err(if ev.error.is_empty() { "浏览器油猴执行失败".into() } else { ev.error });
                        return;
                    }
                    "done" => return,
                    _ => {}
                }
            }
        }
        yield Err("AI Studio 响应流在未收到结束信号前提前中断".to_string());
    };

    Ok(GenerateStreamResponse {
        status,
        stream: Box::pin(stream),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bridge_roundtrip_register_list_models_and_streaming_generate() {
        let token = "test-bridge-token-123".to_string();
        let state = BridgeState::new(token.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = build_bridge_router(state.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{port}");

        // 1. 假油猴注册
        let r = client
            .post(format!("{base}/bridge/register"))
            .header("X-Clade-Token", &token)
            .json(&RegisterPayload {
                client_id: "tab-test".into(),
                email: "tester@example.com".into(),
                auth_user: 0,
                tier: "Pro".into(),
                has_api_key: true,
                has_waa: true,
                ready: true,
                page_url: "https://aistudio.google.com/prompts/new_chat".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);

        // 2. 启动后台假油猴 poll 线程响应一次 generate 任务
        let poll_client = client.clone();
        let poll_base = base.clone();
        let poll_token = token.clone();
        let worker = tokio::spawn(async move {
            let resp = poll_client
                .get(format!("{poll_base}/bridge/poll?client_id=tab-test"))
                .header("X-Clade-Token", &poll_token)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let task: BridgeTask = resp.json().await.unwrap();
            assert_eq!(task.kind, "generate");
            assert_eq!(task.g1_tier_header.as_deref(), Some("TIER1"));

            let post_ev = |ev: TaskEvent| {
                let c = poll_client.clone();
                let u = format!("{poll_base}/bridge/task/{}/event", task.task_id);
                let t = poll_token.clone();
                async move {
                    let r = c.post(u).header("X-Clade-Token", &t).json(&ev).send().await.unwrap();
                    assert_eq!(r.status(), 200);
                }
            };
            post_ev(TaskEvent { seq: 0, kind: "head".into(), status: 200, text: String::new(), error: String::new() }).await;
            post_ev(TaskEvent {
                seq: 1,
                kind: "chunk".into(),
                status: 0,
                text: r#"[[[[[[[[,"hello"]],"model"],1]]]]]"#.into(),
                error: String::new(),
            })
            .await;
            post_ev(TaskEvent { seq: 2, kind: "done".into(), status: 200, text: String::new(), error: String::new() }).await;
        });

        // 3. 发起 /bridge/rpc/generate 并消费 NDJSON
        let resp = client
            .post(format!("{base}/bridge/rpc/generate"))
            .header("X-Clade-Token", &token)
            .json(&RpcGenerateReq {
                email: "tester@example.com".into(),
                auth_user: 0,
                url: aistudio_wire::GENERATE_CONTENT_URL.into(),
                body_prefix: "[".into(),
                body_suffix: "]".into(),
                prompt: "hi".into(),
                digest: "abc".into(),
                g1_tier_header: "TIER1".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        let lines: Vec<TaskEvent> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].kind, "head");
        assert_eq!(lines[0].status, 200);
        assert_eq!(lines[1].kind, "chunk");
        assert!(lines[1].text.contains("hello"));
        assert_eq!(lines[2].kind, "done");

        worker.await.unwrap();
        server.abort();
    }
}
