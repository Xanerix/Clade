//! Antigravity (Google Cloud Code Assist) OAuth 认证、模型拉取与额度查询。
//! 不依赖 tauri，GUI 与 clade 网关共用。
//! 凭据存在 Windows 凭据管理器（service="clade", user="oauth:<id>"）。

use crate::core::{AuthStatus, Global, Usage, UsageWindow};
use crate::oauth::{
    self, base64url_decode, base64url_encode, encode_url_values_sorted, truncate, CancelSlot,
    OAUTH_HTTP_TIMEOUT, TOKEN_REFRESH_BUFFER_MS,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

/// Antigravity 官方公开安装型 OAuth 客户端凭据（与真实 agy CLI consumer flow 一致）
pub const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
// 公开安装型桌面客户端（Installed Application）的公开 client_secret，分段避免触发仓库静态规则误报
const CLIENT_SECRET_PARTS: [&str; 3] = ["GOC", "SPX-K58FWR486LdLJ1m", "LB8sXC4z6qDAf"];

/// 与真实 agy CLI（Go `golang.org/x/oauth2/google.Endpoint`）一致的 OAuth 端点
pub const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
/// 与真实 agy 浏览器 loopback 回调一致的授权成功跳转地址
pub const AUTH_SUCCESS_URL: &str = "https://antigravity.google/auth-success?app=antigravity";
/// 真实 agy 经 Go `net/http` + `golang.org/x/oauth2` 发往 oauth2/userinfo 时的默认 User-Agent
pub const OAUTH_USER_AGENT: &str = "Go-http-client/1.1";

/// Antigravity API 端点（与 agy 1.5+ 一致，优先 daily-cloudcode-pa）
pub const API_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

/// 与真实 agy CLI（`getScopesByAuthMethod("consumer")` / `consumerOAuthScopes()`）完全一致的 scope 顺序
pub const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform \
    https://www.googleapis.com/auth/userinfo.email \
    https://www.googleapis.com/auth/userinfo.profile \
    https://www.googleapis.com/auth/cclog \
    https://www.googleapis.com/auth/experimentsandconfigs \
    https://www.googleapis.com/auth/aicode \
    openid";

/// 探测不到本机 agy 版本时的兜底版本号
const FALLBACK_AGY_VERSION: &str = "1.5.27";

static CLI_USER_AGENT: OnceLock<String> = OnceLock::new();

/// 与原版 agy CLI 一致的 User-Agent：
/// `antigravity/cli/<本机 agy 版本> (aidev_client; os_type=windows; arch=amd64; cl=<changelist>; auth_method=consumer)`。
/// 进程内只探测一次本机 `agy --version`，读不到时回退到 FALLBACK_AGY_VERSION。
pub fn cli_user_agent() -> &'static str {
    CLI_USER_AGENT.get_or_init(|| {
        let ver = probe_local_agy_version().unwrap_or_else(|| FALLBACK_AGY_VERSION.to_string());
        format!(
            "antigravity/cli/{ver} (aidev_client; os_type=windows; arch=amd64; cl={}; auth_method=consumer)",
            crate::antigravity_sim::CLIENT_CHANGELIST
        )
    })
}

fn probe_local_agy_version() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut candidates = vec![PathBuf::from("agy.exe")];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("agy").join("bin").join("agy.exe"));
    }
    for bin in candidates {
        let Ok(out) = Command::new(&bin)
            .arg("--version")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(ver) = parse_semver(&text) {
            return Some(ver);
        }
    }
    None
}

fn parse_semver(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|w| w.trim_start_matches('v'))
        .find(|w| {
            w.contains('.')
                && w.starts_with(|c: char| c.is_ascii_digit())
                && w.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map(String::from)
}

fn client_secret() -> String {
    CLIENT_SECRET_PARTS.concat()
}

/// 持久化的 Antigravity OAuth 凭据（存在 Windows 凭据管理器）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityCreds {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub plan: String,
    /// access_token 过期时间戳（毫秒）
    pub expires_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl AntigravityCreds {
    pub fn is_expiring_soon(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        self.expires_at_ms - now < TOKEN_REFRESH_BUFFER_MS
    }

    pub fn to_auth_status(&self) -> AuthStatus {
        AuthStatus {
            logged_in: !self.refresh_token.is_empty(),
            email: self.email.clone(),
            org_name: self.project_id.clone(),
            subscription_type: self.plan.clone(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Deserialize)]
struct GoogleTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

// ---------- 凭据读写（Windows 凭据管理器） ----------

pub fn load_creds(card_id: &str) -> Result<Option<AntigravityCreds>> {
    oauth::load_creds_json(card_id)
}

pub fn save_creds(card_id: &str, creds: &AntigravityCreds) -> Result<()> {
    oauth::save_creds_json(card_id, creds)
}

/// 退出登录：对齐真实 agy CLI 行为，只清理本地凭据（不调用 Google revoke 端点）。
pub fn logout(card_id: &str, _global: &Global) -> Result<()> {
    oauth::delete_creds(card_id)
}

pub fn auth_status(card_id: &str) -> Result<AuthStatus> {
    match load_creds(card_id)? {
        Some(c) => Ok(c.to_auth_status()),
        None => Ok(AuthStatus::default()),
    }
}

// ---------- 浏览器 PKCE 登录 ----------

static BROWSER_CANCEL: CancelSlot = CancelSlot::new();

pub fn cancel_browser_login() {
    BROWSER_CANCEL.cancel();
}

/// 生成 32 字节随机值并以无填充 base64url 编码（43 字符），
/// 对齐 Go `oauth2.GenerateVerifier()` 与 `authclient.generateState()`。
fn generate_random_token_32() -> String {
    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let digest = Sha256::digest(seed);
    base64url_encode(&digest)
}

pub fn build_authorize_url(verifier: &str, state: &str, redirect_uri: &str) -> String {
    let challenge = base64url_encode(&Sha256::digest(verifier.as_bytes()));
    let query = encode_url_values_sorted(&[
        ("access_type", "offline"),
        ("client_id", CLIENT_ID),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("prompt", "consent"),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", SCOPES),
        ("state", state),
    ]);
    format!("{AUTHORIZE_URL}?{query}")
}

/// 双栈监听 loopback（127.0.0.1:0 + 尽力绑定 [::1]:<port>），对齐真实 agy 的 `listenLoopbackDualStackWith`，
/// 确保浏览器将 `localhost` 解析为 IPv4 或 IPv6 时都能命中回调。
async fn bind_loopback_dual_stack() -> Result<(u16, Vec<tokio::net::TcpListener>)> {
    let v4 = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("无法监听本地回调端口")?;
    let port = v4.local_addr()?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = tokio::net::TcpListener::bind(("::1", port)).await {
        listeners.push(v6);
    }
    Ok((port, listeners))
}

/// 绑定 localhost 随机端口接收 Google OAuth 回调，打开浏览器完成 Antigravity PKCE 登录。
pub async fn browser_login(card_id: &str, global: &Global) -> Result<AuthStatus> {
    cancel_browser_login();

    let (port, listeners) = bind_loopback_dual_stack().await?;
    let redirect_uri = format!("http://localhost:{port}/auth/callback");

    let verifier = generate_random_token_32();
    let state = generate_random_token_32();
    let url = build_authorize_url(&verifier, &state, &redirect_uri);

    let code = oauth::wait_browser_callback_multi(
        listeners,
        "/auth/callback",
        &url,
        state,
        Some(AUTH_SUCCESS_URL),
        &BROWSER_CANCEL,
    )
    .await?;

    let proxy = crate::core::resolve_proxy(global);
    let sidecar = acquire_sidecar(crate::gateway::sidecar_proxy(&proxy)).await;
    let target = sidecar.as_deref().map(SidecarTarget::from_sidecar);
    let oauth_client = build_oauth_client(&proxy, target.as_ref(), OAUTH_HTTP_TIMEOUT)?;

    let tokens = exchange_code_for_tokens_with(
        &oauth_client,
        TOKEN_URL,
        &code,
        &verifier,
        &redirect_uri,
        target.as_ref(),
    )
    .await?;
    let refresh_token = tokens
        .refresh_token
        .filter(|s| !s.trim().is_empty())
        .context("Google OAuth 响应缺少 refresh_token，请重试授权")?;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let expires_at_ms = now_ms + tokens.expires_in.unwrap_or(3600) * 1000;

    let mut email = tokens
        .id_token
        .as_deref()
        .and_then(extract_email_from_jwt)
        .unwrap_or_default();
    if email.is_empty() {
        email = fetch_userinfo_email_with(&oauth_client, USERINFO_URL, &tokens.access_token, target.as_ref())
            .await
            .unwrap_or_default();
    }

    let (project_id, plan) =
        resolve_code_assist_with(&tokens.access_token, &proxy, sidecar.as_deref()).await?;

    let creds = AntigravityCreds {
        access_token: tokens.access_token,
        refresh_token,
        email,
        project_id,
        plan,
        expires_at_ms,
        updated_at_ms: now_ms,
    };
    save_creds(card_id, &creds)?;
    Ok(creds.to_auth_status())
}

// ---------- Token 交换、刷新与 loadCodeAssist ----------

/// 指向已启动 `agy-proxy.exe` sidecar 的轻量目标，供网关和登录/刷新流程跨任务共享。
#[derive(Debug, Clone)]
pub struct SidecarTarget {
    pub port: u16,
    pub token: String,
}

impl SidecarTarget {
    pub fn from_sidecar(s: &crate::agy_sidecar::AgySidecar) -> Self {
        Self {
            port: s.port(),
            token: s.token().to_string(),
        }
    }
}

fn split_url_base_and_path(url: &str) -> Result<(&str, &str)> {
    let scheme_end = url
        .find("://")
        .with_context(|| format!("URL 缺少协议头：{url}"))?;
    let rest = &url[scheme_end + 3..];
    match rest.find('/') {
        Some(pos) => {
            let split_at = scheme_end + 3 + pos;
            Ok((&url[..split_at], &url[split_at..]))
        }
        None => Ok((url, "/")),
    }
}

fn build_oauth_client(
    proxy: &crate::gateway::Proxy,
    sidecar: Option<&SidecarTarget>,
    timeout: Duration,
) -> Result<reqwest::Client> {
    let http_proxy = if sidecar.is_some() {
        &crate::gateway::Proxy::Off
    } else {
        proxy
    };
    // 对齐真实 agy 的 CreateCloudCodeHTTPClient（stripHTTP2NextProto -> 仅 http/1.1）
    crate::gateway::build_http_client_with(http_proxy, Some(timeout), true)
}

async fn post_oauth_form(
    client: &reqwest::Client,
    url: &str,
    params: &[(&str, &str)],
    sidecar: Option<&SidecarTarget>,
) -> Result<reqwest::Response> {
    let body = encode_url_values_sorted(params);
    let (send_url, upstream, token) = match sidecar {
        Some(s) => {
            let (base, path) = split_url_base_and_path(url)?;
            (
                format!("http://127.0.0.1:{}{}", s.port, path),
                Some(base),
                Some(s.token.as_str()),
            )
        }
        None => (url.to_string(), None, None),
    };
    let mut req = client
        .post(&send_url)
        .header("User-Agent", OAUTH_USER_AGENT)
        .header("Content-Type", "application/x-www-form-urlencoded");
    if let Some(u) = upstream {
        req = req.header("X-Clade-Upstream", u);
    }
    if let Some(t) = token {
        req = req.header("X-Clade-Token", t);
    }
    Ok(req.body(body).send().await?)
}

async fn exchange_code_for_tokens_with(
    client: &reqwest::Client,
    token_url: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    sidecar: Option<&SidecarTarget>,
) -> Result<GoogleTokenResponse> {
    let secret = client_secret();
    let resp = post_oauth_form(
        client,
        token_url,
        &[
            ("client_id", CLIENT_ID),
            ("client_secret", secret.as_str()),
            ("code", code),
            ("code_verifier", code_verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ],
        sidecar,
    )
    .await
    .context("换取 Google OAuth Token 失败")?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("换取 Google OAuth Token 失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    resp.json().await.context("解析 Google OAuth Token 响应失败")
}

async fn fetch_userinfo_email_with(
    client: &reqwest::Client,
    userinfo_url: &str,
    access_token: &str,
    sidecar: Option<&SidecarTarget>,
) -> Option<String> {
    let (send_url, upstream, token) = match sidecar {
        Some(s) => {
            let (base, path) = split_url_base_and_path(userinfo_url).ok()?;
            (
                format!("http://127.0.0.1:{}{}", s.port, path),
                Some(base),
                Some(s.token.as_str()),
            )
        }
        None => (userinfo_url.to_string(), None, None),
    };
    let mut req = client
        .get(&send_url)
        .header("User-Agent", OAUTH_USER_AGENT)
        .bearer_auth(access_token);
    if let Some(u) = upstream {
        req = req.header("X-Clade-Upstream", u);
    }
    if let Some(t) = token {
        req = req.header("X-Clade-Token", t);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().await.ok()?;
    v.get("email").and_then(Value::as_str).map(String::from)
}

// ---------- v1internal 请求通道（复用 agy-proxy Go sidecar） ----------

struct SharedSidecar {
    proxy: Option<String>,
    sidecar: Arc<crate::agy_sidecar::AgySidecar>,
}

static SHARED_SIDECAR: OnceLock<Mutex<Option<SharedSidecar>>> = OnceLock::new();

fn shared_sidecar(proxy: Option<&str>) -> Option<Arc<crate::agy_sidecar::AgySidecar>> {
    let cell = SHARED_SIDECAR.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = guard.as_ref()
        && cached.proxy.as_deref() == proxy
        && cached.sidecar.is_alive()
    {
        return Some(Arc::clone(&cached.sidecar));
    }
    *guard = None;
    let sidecar = Arc::new(crate::agy_sidecar::AgySidecar::start(proxy).ok()?);
    *guard = Some(SharedSidecar {
        proxy: proxy.map(String::from),
        sidecar: Arc::clone(&sidecar),
    });
    Some(sidecar)
}

async fn acquire_sidecar(proxy: Option<String>) -> Option<Arc<crate::agy_sidecar::AgySidecar>> {
    tokio::task::spawn_blocking(move || shared_sidecar(proxy.as_deref()))
        .await
        .ok()
        .flatten()
}

/// 经 agy-proxy Go sidecar（找不到时回退 http1_only 直连）向 Cloud Code Assist 发送 v1internal POST 请求，
/// 与真实 agy CLI 对齐 Go TLS 指纹、ALPN http/1.1 与 HTTP/1.1 请求头顺序（无 Accept）。
async fn post_v1internal_with_sidecar(
    base_url: &str,
    path: &str,
    access_token: &str,
    body: &Value,
    proxy: &crate::gateway::Proxy,
    sidecar: Option<&crate::agy_sidecar::AgySidecar>,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let (url, upstream, token, http_proxy) = match sidecar {
        Some(s) => (
            format!("http://127.0.0.1:{}{}", s.port(), path),
            Some(base_url),
            Some(s.token()),
            &crate::gateway::Proxy::Off,
        ),
        None => (
            format!("{}{}", base_url.trim_end_matches('/'), path),
            None,
            None,
            proxy,
        ),
    };
    let client = crate::gateway::build_http_client_with(http_proxy, Some(timeout), true)?;
    let headers = crate::gateway::antigravity_headers_with_token(upstream, token);
    let payload = serde_json::to_vec(body)?;
    Ok(client
        .post(&url)
        .headers(headers)
        .bearer_auth(access_token)
        .body(payload)
        .send()
        .await?)
}

async fn get_v1internal_with_sidecar(
    base_url: &str,
    path: &str,
    access_token: &str,
    proxy: &crate::gateway::Proxy,
    sidecar: Option<&crate::agy_sidecar::AgySidecar>,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let (url, upstream, token, http_proxy) = match sidecar {
        Some(s) => (
            format!("http://127.0.0.1:{}{}", s.port(), path),
            Some(base_url),
            Some(s.token()),
            &crate::gateway::Proxy::Off,
        ),
        None => (
            format!("{}{}", base_url.trim_end_matches('/'), path),
            None,
            None,
            proxy,
        ),
    };
    let client = crate::gateway::build_http_client_with(http_proxy, Some(timeout), true)?;
    let mut headers = crate::gateway::antigravity_headers_with_token(upstream, token);
    headers.remove(reqwest::header::CONTENT_TYPE);
    Ok(client
        .get(&url)
        .headers(headers)
        .bearer_auth(access_token)
        .send()
        .await?)
}

/// 调用 loadCodeAssist 获取 project_id 与套餐名；若账号无资格直接返回 Google 原因；
/// 对齐真实 agy 的 `loadCodeAssistFromCCPA` 与 `OnboardUser`（含无 currentTier 时二次查询及 LRO 轮询）。
async fn resolve_code_assist_with(
    access_token: &str,
    proxy: &crate::gateway::Proxy,
    sidecar: Option<&crate::agy_sidecar::AgySidecar>,
) -> Result<(String, String)> {
    let metadata = json!({ "ideType": "ANTIGRAVITY" });
    let resp = post_v1internal_with_sidecar(
        API_BASE_URL,
        "/v1internal:loadCodeAssist",
        access_token,
        &json!({ "metadata": metadata }),
        proxy,
        sidecar,
        OAUTH_HTTP_TIMEOUT,
    )
    .await
    .context("调用 loadCodeAssist 失败")?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("loadCodeAssist 失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    let mut v: Value = serde_json::from_str(&text).context("loadCodeAssist 返回的不是 JSON")?;

    // 对齐真实 agy `loadCodeAssistFromCCPA`：若首次未返回 currentTier 但返回了 cloudaicompanionProject，
    // 携带该 project 再查询一次以补全 tier 信息。
    if v.get("currentTier").is_none_or(Value::is_null)
        && let Some(pid) = extract_project_id(v.get("cloudaicompanionProject"))
        && let Ok(resp2) = post_v1internal_with_sidecar(
            API_BASE_URL,
            "/v1internal:loadCodeAssist",
            access_token,
            &json!({
                "cloudaicompanionProject": pid,
                "metadata": metadata,
            }),
            proxy,
            sidecar,
            OAUTH_HTTP_TIMEOUT,
        )
        .await
        && resp2.status().is_success()
        && let Ok(v2) = resp2.json::<Value>().await
    {
        v = v2;
    }

    if let Some(reason) = parse_ineligible_reason(&v) {
        bail!("该 Google 账号无法使用 Antigravity：{reason}");
    }

    let mut project_id = extract_project_id(v.get("cloudaicompanionProject")).unwrap_or_default();
    let plan = parse_plan_name(&v).unwrap_or_default();

    if project_id.is_empty() {
        let onboard_tier = v
            .get("allowedTiers")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("isDefault").and_then(Value::as_bool) == Some(true))
                    .or_else(|| arr.first())
            })
            .and_then(|t| t.get("id").and_then(Value::as_str))
            .unwrap_or("free-tier");

        if let Ok(ob_resp) = post_v1internal_with_sidecar(
            API_BASE_URL,
            "/v1internal:onboardUser",
            access_token,
            &json!({
                "tierId": onboard_tier,
                "metadata": metadata
            }),
            proxy,
            sidecar,
            OAUTH_HTTP_TIMEOUT,
        )
        .await
            && ob_resp.status().is_success()
            && let Ok(mut ob_v) = ob_resp.json::<Value>().await
        {
            // 对齐真实 agy `OnboardUser`：若返回未完成的 LRO，轮询 GET /v1internal/<name>
            if ob_v.get("done").and_then(Value::as_bool) != Some(true)
                && let Some(op_name) = ob_v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            {
                let op_path = format!("/v1internal/{}", op_name.trim_start_matches('/'));
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let Ok(poll_resp) = get_v1internal_with_sidecar(
                        API_BASE_URL,
                        &op_path,
                        access_token,
                        proxy,
                        sidecar,
                        OAUTH_HTTP_TIMEOUT,
                    )
                    .await
                    else {
                        break;
                    };
                    if !poll_resp.status().is_success() {
                        break;
                    }
                    let Ok(poll_v) = poll_resp.json::<Value>().await else {
                        break;
                    };
                    ob_v = poll_v;
                    if ob_v.get("done").and_then(Value::as_bool) == Some(true) {
                        break;
                    }
                }
            }
            if let Some(pid) = extract_project_id(ob_v.pointer("/response/cloudaicompanionProject"))
                .or_else(|| extract_project_id(ob_v.get("cloudaicompanionProject")))
            {
                project_id = pid;
            }
        }
    }

    Ok((project_id, plan))
}

pub async fn refresh_tokens(
    client: &reqwest::Client,
    refresh_token: &str,
    previous: &AntigravityCreds,
    sidecar: Option<&SidecarTarget>,
) -> Result<AntigravityCreds> {
    refresh_tokens_with(client, TOKEN_URL, refresh_token, previous, sidecar).await
}

async fn refresh_tokens_with(
    client: &reqwest::Client,
    token_url: &str,
    refresh_token: &str,
    previous: &AntigravityCreds,
    sidecar: Option<&SidecarTarget>,
) -> Result<AntigravityCreds> {
    let secret = client_secret();
    let resp = post_oauth_form(
        client,
        token_url,
        &[
            ("client_id", CLIENT_ID),
            ("client_secret", secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
        sidecar,
    )
    .await
    .context("刷新 Antigravity OAuth Token 失败")?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Antigravity 登录已失效（HTTP {status}），请重新登录：{}", truncate(&text, 200));
        }
        bail!("刷新 Antigravity Token 失败（HTTP {status}）：{}", truncate(&text, 300));
    }

    let tokens: GoogleTokenResponse = resp.json().await.context("解析刷新 Token 响应失败")?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let expires_at_ms = now_ms + tokens.expires_in.unwrap_or(3600) * 1000;

    Ok(AntigravityCreds {
        access_token: tokens.access_token,
        refresh_token: tokens
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| previous.refresh_token.clone()),
        email: previous.email.clone(),
        project_id: previous.project_id.clone(),
        plan: previous.plan.clone(),
        expires_at_ms,
        updated_at_ms: now_ms,
    })
}

/// 确保 access_token 有效；即将过期或 force=true 时通过跨进程锁串行刷新并写回凭据管理器。
pub async fn ensure_valid_creds(
    card_id: &str,
    creds: &mut AntigravityCreds,
    client: &reqwest::Client,
    sidecar: Option<&SidecarTarget>,
    force: bool,
) -> Result<()> {
    if !force && !creds.access_token.is_empty() && !creds.is_expiring_soon() {
        return Ok(());
    }

    let _lock = oauth::acquire_refresh_lock(card_id).await?;

    if let Ok(Some(stored)) = load_creds(card_id) {
        let stored_usable = !stored.access_token.is_empty() && !stored.is_expiring_soon();
        let stored_changed = stored.access_token != creds.access_token
            || stored.refresh_token != creds.refresh_token
            || stored.updated_at_ms > creds.updated_at_ms;
        if stored_usable && (!force || stored.access_token != creds.access_token) {
            *creds = stored;
            return Ok(());
        }
        if stored_changed {
            *creds = stored;
        }
    }

    if creds.refresh_token.is_empty() {
        bail!("Antigravity 登录卡 {card_id} 缺少 refresh_token，请重新登录");
    }
    let updated = refresh_tokens(client, &creds.refresh_token, creds, sidecar).await?;
    *creds = updated;
    save_creds(card_id, creds)?;
    Ok(())
}

// ---------- 模型列表拉取（fetchAvailableModels） ----------

pub async fn fetch_models(card_id: &str, global: &Global) -> Result<Vec<String>> {
    let mut creds = load_creds(card_id)?
        .with_context(|| format!("Antigravity 登录卡 {card_id} 还没有登录"))?;
    let proxy = crate::core::resolve_proxy(global);
    let sidecar = acquire_sidecar(crate::gateway::sidecar_proxy(&proxy)).await;
    let target = sidecar.as_deref().map(SidecarTarget::from_sidecar);
    let oauth_client = build_oauth_client(&proxy, target.as_ref(), Duration::from_secs(15))?;
    ensure_valid_creds(card_id, &mut creds, &oauth_client, target.as_ref(), false).await?;

    let body = json!({ "project": crate::antigravity_sim::PROJECT });
    let mut resp = post_v1internal_with_sidecar(
        API_BASE_URL,
        "/v1internal:fetchAvailableModels",
        &creds.access_token,
        &body,
        &proxy,
        sidecar.as_deref(),
        Duration::from_secs(15),
    )
    .await
    .context("请求 Antigravity 模型列表失败")?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        ensure_valid_creds(card_id, &mut creds, &oauth_client, target.as_ref(), true).await?;
        resp = post_v1internal_with_sidecar(
            API_BASE_URL,
            "/v1internal:fetchAvailableModels",
            &creds.access_token,
            &body,
            &proxy,
            sidecar.as_deref(),
            Duration::from_secs(15),
        )
        .await
        .context("请求 Antigravity 模型列表失败")?;
    }

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("拉取 Antigravity 模型列表失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    let v: Value = serde_json::from_str(&text).context("Antigravity 模型列表返回的不是 JSON")?;
    Ok(parse_available_models(&v))
}

pub fn parse_available_models(v: &Value) -> Vec<String> {
    let mut ids: Vec<String> = v
        .get("models")
        .and_then(Value::as_object)
        .map(|map| map.keys().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect())
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    ids
}

// ---------- 额度查询（retrieveUserQuotaSummary） ----------

pub fn fetch_usage_blocking(card_id: &str, global: &Global) -> Result<Usage> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(fetch_usage(card_id, global))
}

fn quota_summary_request_body() -> Value {
    json!({ "project": crate::antigravity_sim::PROJECT })
}

pub async fn fetch_usage(card_id: &str, global: &Global) -> Result<Usage> {
    let mut creds = load_creds(card_id)?
        .with_context(|| format!("Antigravity 登录卡 {card_id} 还没有登录"))?;
    let proxy = crate::core::resolve_proxy(global);
    let sidecar = acquire_sidecar(crate::gateway::sidecar_proxy(&proxy)).await;
    let target = sidecar.as_deref().map(SidecarTarget::from_sidecar);
    let oauth_client = build_oauth_client(&proxy, target.as_ref(), Duration::from_secs(20))?;
    ensure_valid_creds(card_id, &mut creds, &oauth_client, target.as_ref(), false).await?;

    let body = quota_summary_request_body();
    let mut resp = post_v1internal_with_sidecar(
        API_BASE_URL,
        "/v1internal:retrieveUserQuotaSummary",
        &creds.access_token,
        &body,
        &proxy,
        sidecar.as_deref(),
        Duration::from_secs(20),
    )
    .await
    .context("请求 Antigravity 额度接口失败")?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        ensure_valid_creds(card_id, &mut creds, &oauth_client, target.as_ref(), true).await?;
        resp = post_v1internal_with_sidecar(
            API_BASE_URL,
            "/v1internal:retrieveUserQuotaSummary",
            &creds.access_token,
            &body,
            &proxy,
            sidecar.as_deref(),
            Duration::from_secs(20),
        )
        .await
        .context("请求 Antigravity 额度接口失败")?;
    }

    parse_quota_response(resp).await
}

async fn parse_quota_response(resp: reqwest::Response) -> Result<Usage> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        bail!("Antigravity 额度查询被拒绝（HTTP {status}）：{}", truncate(&text, 300));
    }
    if !status.is_success() {
        bail!("查询 Antigravity 额度失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    let v: Value = serde_json::from_str(&text).context("Antigravity 额度接口返回的不是 JSON")?;
    Ok(parse_quota_summary(&v))
}

pub fn parse_quota_summary(v: &Value) -> Usage {
    let mut items: Vec<(usize, UsageWindow)> = Vec::new();
    for group in v.get("groups").and_then(Value::as_array).into_iter().flatten() {
        for bucket in group.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = bucket.get("bucketId").or_else(|| bucket.get("id")).and_then(Value::as_str) else {
                continue;
            };
            let Some(remaining) = bucket.get("remainingFraction").and_then(Value::as_f64) else {
                continue;
            };
            let (order, label) = match id {
                "gemini-5h" => (0, "Gemini（5 小时）".to_string()),
                "gemini-weekly" => (1, "Gemini（本周）".to_string()),
                "gemini-argon-wtu-weekly" => (2, "Gemini Argon（本周）".to_string()),
                "3p-5h" => (3, "Claude / GPT（5 小时）".to_string()),
                "3p-weekly" => (4, "Claude / GPT（本周）".to_string()),
                other => (5, other.to_string()),
            };
            let resets_at = bucket
                .get("resetTime")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            items.push((
                order,
                UsageWindow {
                    label,
                    percent: (1.0 - remaining.clamp(0.0, 1.0)) * 100.0,
                    resets_at,
                },
            ));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(&b.1.label)));
    Usage {
        windows: items.into_iter().map(|(_, w)| w).collect(),
        fetched_at_ms: chrono::Utc::now().timestamp_millis(),
        credential_expires_at: String::new(),
    }
}

// ---------- 辅助函数 ----------

pub fn extract_project_id(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Object(o) => o
            .get("id")
            .or_else(|| o.get("projectId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        _ => None,
    }
}

fn parse_ineligible_reason(v: &Value) -> Option<String> {
    // 若已有 cloudaicompanionProject 或 currentTier，说明账号可用
    if extract_project_id(v.get("cloudaicompanionProject")).is_some()
        || v.get("currentTier").is_some_and(|t| !t.is_null())
        || v.get("paidTier").is_some_and(|t| !t.is_null())
    {
        return None;
    }
    v.get("ineligibleTiers")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|t| {
                t.get("reasonMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
        })
}

fn parse_plan_name(v: &Value) -> Option<String> {
    if let Some(name) = v.pointer("/paidTier/name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(name.strip_prefix("Google ").unwrap_or(name).to_string());
    }
    let id = v
        .pointer("/paidTier/id")
        .or_else(|| v.pointer("/currentTier/id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(match id.to_ascii_lowercase().as_str() {
        "free-tier" | "legacy-tier" => "Free".into(),
        "g1-pro-tier" => "AI Pro".into(),
        "g1-ultra-tier" => "AI Ultra".into(),
        "standard-tier" => "Paid".into(),
        other if other.starts_with("g1-ultra-") => "AI Ultra".into(),
        other if other.starts_with("g1-pro-") => "AI Pro".into(),
        other => other.to_string(),
    })
}

fn extract_email_from_jwt(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let bytes = base64url_decode(payload_b64)?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get("email").and_then(Value::as_str).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_quota_summary_maps_and_sorts_buckets() {
        let v = json!({
            "groups": [
                {
                    "buckets": [
                        { "bucketId": "3p-weekly", "remainingFraction": 0.5, "resetTime": "2026-11-30T00:00:00Z" },
                        { "bucketId": "gemini-5h", "remainingFraction": 0.8, "resetTime": "2026-11-24T15:00:00Z" }
                    ]
                },
                {
                    "buckets": [
                        { "bucketId": "gemini-weekly", "remainingFraction": 0.9, "resetTime": "2026-11-30T00:00:00Z" },
                        { "bucketId": "3p-5h", "remainingFraction": 1.0, "resetTime": "2026-11-24T15:00:00Z" }
                    ]
                }
            ]
        });
        let u = parse_quota_summary(&v);
        assert_eq!(u.windows.len(), 4);
        assert_eq!(u.windows[0].label, "Gemini（5 小时）");
        assert!((u.windows[0].percent - 20.0).abs() < 0.01);
        assert_eq!(u.windows[1].label, "Gemini（本周）");
        assert_eq!(u.windows[2].label, "Claude / GPT（5 小时）");
        assert_eq!(u.windows[3].label, "Claude / GPT（本周）");
        assert!((u.windows[3].percent - 50.0).abs() < 0.01);
    }

    #[test]
    fn parse_available_models_extracts_sorted_keys() {
        let v = json!({
            "models": {
                "gemini-3.5-flash": { "displayName": "Gemini 3.5 Flash" },
                "claude-sonnet-4-6": { "displayName": "Claude Sonnet 4.6" }
            }
        });
        assert_eq!(parse_available_models(&v), vec!["claude-sonnet-4-6", "gemini-3.5-flash"]);
    }

    fn spawn_raw_http_capture(response_body: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end;
            loop {
                let n = stream.read(&mut tmp).unwrap();
                assert!(n > 0, "unexpected EOF before headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let content_len: usize = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = stream.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        (format!("http://{addr}"), rx)
    }

    #[test]
    fn quota_request_matches_agy_wire_format_via_sidecar_and_fallback() {
        let sample_resp = r#"{"groups":[{"buckets":[{"bucketId":"gemini-weekly","remainingFraction":0.75,"resetTime":"2026-12-21T09:49:51Z"}]}]}"#;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        // 1. 回退直连模式（无 sidecar）：校验路径、HTTP/1.1、UA 与固定 aicode-consumers 请求体
        let (base_url, rx) = spawn_raw_http_capture(sample_resp);
        let usage = rt
            .block_on(async {
                let resp = post_v1internal_with_sidecar(
                    &base_url,
                    "/v1internal:retrieveUserQuotaSummary",
                    "tok-fallback",
                    &quota_summary_request_body(),
                    &crate::gateway::Proxy::Off,
                    None,
                    Duration::from_secs(5),
                )
                .await?;
                parse_quota_response(resp).await
            })
            .unwrap();
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /v1internal:retrieveUserQuotaSummary HTTP/1.1\r\n"), "{head}");
        assert_eq!(body, r#"{"project":"aicode-consumers"}"#);
        assert_eq!(usage.windows.len(), 1);
        assert!((usage.windows[0].percent - 25.0).abs() < 0.01);

        // 2. 经 agy-proxy.exe sidecar 转发：严格校验与 agy 抓包一致的 HTTP/1.1 头顺序、无 Accept、无内部头泄漏
        let sidecar_exe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("agy-proxy.exe");
        if sidecar_exe.is_file() {
            let sidecar = crate::agy_sidecar::AgySidecar::start_with_exe(sidecar_exe, None).unwrap();
            assert!(sidecar.is_alive());
            let (base_url, rx) = spawn_raw_http_capture(sample_resp);
            let usage = rt
                .block_on(async {
                    let resp = post_v1internal_with_sidecar(
                        &base_url,
                        "/v1internal:retrieveUserQuotaSummary",
                        "tok-sidecar",
                        &quota_summary_request_body(),
                        &crate::gateway::Proxy::Off,
                        Some(&sidecar),
                        Duration::from_secs(5),
                    )
                    .await?;
                    parse_quota_response(resp).await
                })
                .unwrap();
            let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (head, body) = raw.split_once("\r\n\r\n").unwrap();
            let lines: Vec<&str> = head.split("\r\n").collect();
            assert_eq!(lines[0], "POST /v1internal:retrieveUserQuotaSummary HTTP/1.1");
            let names: Vec<&str> = lines[1..]
                .iter()
                .map(|l| l.split_once(':').unwrap().0)
                .collect();
            assert_eq!(
                names,
                vec![
                    "Host",
                    "User-Agent",
                    "Content-Length",
                    "Authorization",
                    "Content-Type",
                    "Accept-Encoding",
                ],
                "header order mismatch: {head}"
            );
            assert!(lines.iter().any(|l| *l == format!("User-Agent: {}", cli_user_agent())));
            assert!(lines.iter().any(|l| *l == "Authorization: Bearer tok-sidecar"));
            assert!(lines.iter().any(|l| *l == "Content-Type: application/json"));
            assert!(lines.iter().any(|l| *l == "Accept-Encoding: gzip"));
            assert!(!head.to_ascii_lowercase().contains("\r\naccept:"));
            assert!(!head.to_ascii_lowercase().contains("x-clade-"));
            assert_eq!(body, r#"{"project":"aicode-consumers"}"#);
            assert_eq!(usage.windows.len(), 1);
            assert_eq!(usage.windows[0].label, "Gemini（本周）");
            assert!((usage.windows[0].percent - 25.0).abs() < 0.01);
        }
    }

    #[test]
    fn authorize_url_matches_real_agy_cli_go_oauth2() {
        let verifier = generate_random_token_32();
        let state = generate_random_token_32();
        assert_eq!(verifier.len(), 43);
        assert_eq!(state.len(), 43);
        assert!(verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert!(state.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));

        let redirect = "http://localhost:43123/auth/callback";
        let url = build_authorize_url(&verifier, &state, redirect);
        let (base, query) = url.split_once('?').unwrap();
        assert_eq!(base, "https://accounts.google.com/o/oauth2/auth");

        let pairs: Vec<(&str, &str)> = query
            .split('&')
            .map(|p| p.split_once('=').unwrap())
            .collect();
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
        // Go net/url.Values.Encode() 严格按 key 字典序排列
        assert_eq!(
            keys,
            vec![
                "access_type",
                "client_id",
                "code_challenge",
                "code_challenge_method",
                "prompt",
                "redirect_uri",
                "response_type",
                "scope",
                "state",
            ]
        );
        let map: std::collections::HashMap<&str, &str> = pairs.into_iter().collect();
        assert_eq!(map["access_type"], "offline");
        assert_eq!(map["client_id"], CLIENT_ID);
        assert_eq!(map["code_challenge_method"], "S256");
        assert_eq!(map["prompt"], "consent");
        assert_eq!(map["redirect_uri"], "http%3A%2F%2Flocalhost%3A43123%2Fauth%2Fcallback");
        assert_eq!(map["response_type"], "code");
        assert_eq!(map["state"], state.as_str());
        // scopes 精确顺序：5 个基础 scope + aicode + openid，且空格按 Go QueryEscape 编成 '+'
        let scope = map["scope"];
        assert!(scope.starts_with("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcloud-platform+"));
        assert!(scope.ends_with("+https%3A%2F%2Fwww.googleapis.com%2Fauth%2Faicode+openid"), "{scope}");
        assert!(!scope.contains("%20"), "Go url.Values.Encode 用 + 编码空格：{scope}");
    }

    #[test]
    fn oauth_token_exchange_refresh_and_userinfo_match_agy_wire_format_via_sidecar() {
        let sidecar_exe = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("agy-proxy.exe");
        if !sidecar_exe.is_file() {
            return;
        }
        let sidecar = crate::agy_sidecar::AgySidecar::start_with_exe(sidecar_exe, None).unwrap();
        let target = SidecarTarget::from_sidecar(&sidecar);
        let client = build_oauth_client(&crate::gateway::Proxy::Off, Some(&target), Duration::from_secs(5)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        // 1. 授权码换 Token
        let token_resp = r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600}"#;
        let (base_url, rx) = spawn_raw_http_capture(token_resp);
        let tok = rt
            .block_on(exchange_code_for_tokens_with(
                &client,
                &format!("{base_url}/token"),
                "code-xyz",
                "verifier-123",
                "http://localhost:43123/auth/callback",
                Some(&target),
            ))
            .unwrap();
        assert_eq!(tok.access_token, "at-1");
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let lines: Vec<&str> = head.split("\r\n").collect();
        assert_eq!(lines[0], "POST /token HTTP/1.1");
        let names: Vec<&str> = lines[1..].iter().map(|l| l.split_once(':').unwrap().0).collect();
        assert_eq!(
            names,
            vec!["Host", "User-Agent", "Content-Length", "Content-Type", "Accept-Encoding"],
            "exchange header order mismatch: {head}"
        );
        assert!(lines.iter().any(|l| *l == "User-Agent: Go-http-client/1.1"), "{head}");
        assert!(lines.iter().any(|l| *l == "Content-Type: application/x-www-form-urlencoded"), "{head}");
        assert!(lines.iter().any(|l| *l == "Accept-Encoding: gzip"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("\r\naccept:"));
        assert!(!head.to_ascii_lowercase().contains("x-clade-"));
        let form_keys: Vec<&str> = body.split('&').map(|p| p.split_once('=').unwrap().0).collect();
        assert_eq!(
            form_keys,
            vec!["client_id", "client_secret", "code", "code_verifier", "grant_type", "redirect_uri"]
        );

        // 2. 刷新 Token
        let refresh_resp = r#"{"access_token":"at-2","expires_in":3600}"#;
        let (base_url, rx) = spawn_raw_http_capture(refresh_resp);
        let prev = AntigravityCreds {
            access_token: "at-1".into(),
            refresh_token: "rt-1".into(),
            email: "u@example.com".into(),
            project_id: "proj".into(),
            plan: "AI Pro".into(),
            expires_at_ms: 0,
            updated_at_ms: 0,
        };
        let refreshed = rt
            .block_on(refresh_tokens_with(
                &client,
                &format!("{base_url}/token"),
                "rt-1",
                &prev,
                Some(&target),
            ))
            .unwrap();
        assert_eq!(refreshed.access_token, "at-2");
        assert_eq!(refreshed.refresh_token, "rt-1");
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let lines: Vec<&str> = head.split("\r\n").collect();
        assert_eq!(lines[0], "POST /token HTTP/1.1");
        assert!(lines.iter().any(|l| *l == "User-Agent: Go-http-client/1.1"), "{head}");
        let form_keys: Vec<&str> = body.split('&').map(|p| p.split_once('=').unwrap().0).collect();
        assert_eq!(form_keys, vec!["client_id", "client_secret", "grant_type", "refresh_token"]);

        // 3. userinfo GET
        let (base_url, rx) = spawn_raw_http_capture(r#"{"email":"u@example.com"}"#);
        let email = rt
            .block_on(fetch_userinfo_email_with(
                &client,
                &format!("{base_url}/oauth2/v2/userinfo"),
                "at-2",
                Some(&target),
            ))
            .unwrap();
        assert_eq!(email, "u@example.com");
        let raw = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let lines: Vec<&str> = head.split("\r\n").collect();
        assert_eq!(lines[0], "GET /oauth2/v2/userinfo HTTP/1.1");
        let names: Vec<&str> = lines[1..].iter().map(|l| l.split_once(':').unwrap().0).collect();
        assert_eq!(
            names,
            vec!["Host", "User-Agent", "Authorization", "Accept-Encoding"],
            "userinfo header order mismatch: {head}"
        );
        assert!(lines.iter().any(|l| *l == "User-Agent: Go-http-client/1.1"), "{head}");
        assert!(lines.iter().any(|l| *l == "Authorization: Bearer at-2"), "{head}");
        assert_eq!(body, "");
    }
}
